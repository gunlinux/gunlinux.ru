//! Lightweight Sentry performance transactions for gunlinux.ru.
//!
//! The Sentry transaction envelope is built to match the parser in
//! bugs.gunlinux.ru: it reads `timestamp` as an RFC 3339 string for display,
//! but computes duration from `(timestamp.as_f64().unwrap_or(0.0) - start_timestamp)`.
//! We therefore keep `timestamp` as RFC 3339 and encode the measured duration
//! as a negative `start_timestamp` (`(0 - -duration) * 1000`), so the tracker
//! records the real millisecond duration while keeping Last Seen working.

use std::sync::OnceLock;
use std::time::Instant;

use axum::extract::{MatchedPath, Request, State};
use axum::http::header;
use axum::middleware::Next;
use axum::response::Response;
use chrono::{SecondsFormat, Utc};
use serde_json::json;
use uuid::Uuid;

use crate::app::AppState;

static HTTP_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn client() -> &'static reqwest::Client {
    HTTP_CLIENT.get_or_init(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        reqwest::Client::new()
    })
}

/// Middleware: measure request duration and send one Sentry transaction
/// asynchronously, fire-and-forget.
pub async fn track_request(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let dsn = state
        .settings
        .sentry_dsn
        .as_deref()
        .filter(|dsn| !dsn.is_empty())
        .map(str::to_owned);
    let Some(dsn) = dsn else {
        return next.run(request).await;
    };

    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
        .unwrap_or_else(|| "gunlinux.ru".to_string());
    let host = host.split(':').next().unwrap_or("gunlinux.ru");
    let host = if host == "127.0.0.1" || host == "localhost" {
        "gunlinux.ru"
    } else {
        host
    };
    let method = request.method().as_str().to_string();
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map(|path| path.as_str().to_string())
        .unwrap_or_else(|| request.uri().path().to_string());
    let mut name = format!("{host} {route}");

    let start = Instant::now();
    let response = next.run(request).await;
    // Collapse every 404 (unknown slugs and scanner paths) into one transaction
    // instead of one metric per requested URL.
    if response.status() == axum::http::StatusCode::NOT_FOUND {
        name = format!("{host} 404");
    }
    record_transaction(
        &dsn,
        &state.settings.env,
        state.settings.sentry_traces_sample_rate,
        &name,
        "http.server",
        &method,
        status_name(response.status()),
        start.elapsed().as_secs_f64(),
    );
    response
}

/// Send one transaction envelope to Sentry/bugs (fire-and-forget, sampled).
#[allow(clippy::too_many_arguments)]
pub fn record_transaction(
    dsn: &str,
    environment: &str,
    sample_rate: f32,
    name: &str,
    op: &str,
    method: &str,
    status: &str,
    duration_secs: f64,
) {
    if dsn.is_empty() || sample_rate <= 0.0 {
        return;
    }
    let event_id = Uuid::new_v4();
    if sample_rate < 1.0 && f32::from(event_id.as_bytes()[0]) / 256.0 >= sample_rate {
        return;
    }
    let Some((url, public_key, body)) = build_envelope(
        dsn,
        name,
        op,
        method,
        status,
        environment,
        duration_secs,
        event_id,
    ) else {
        return;
    };
    tokio::spawn(async move {
        let result = client()
            .post(url)
            .header(
                "X-Sentry-Auth",
                format!("Sentry sentry_version=7, sentry_key={public_key}"),
            )
            .header("Content-Type", "application/x-sentry-envelope")
            .body(body)
            .send()
            .await;
        match result {
            Ok(resp) if resp.status().is_success() => {}
            Ok(resp) => tracing::debug!("sentry performance ingest: HTTP {}", resp.status()),
            Err(e) => tracing::debug!("sentry performance send failed: {e}"),
        }
    });
}

fn status_name(status: axum::http::StatusCode) -> &'static str {
    match status.as_u16() {
        401 => "unauthenticated",
        403 => "permission_denied",
        404 => "not_found",
        409 => "already_exists",
        429 => "resource_exhausted",
        400..=499 => "invalid_argument",
        501 => "unimplemented",
        503 => "unavailable",
        500..=599 => "internal_error",
        200..=299 => "ok",
        _ => "unknown_error",
    }
}

/// Build `(url, sentry_key, envelope_bytes)` for one transaction.
#[allow(clippy::too_many_arguments)]
fn build_envelope(
    dsn: &str,
    name: &str,
    op: &str,
    method: &str,
    status: &str,
    environment: &str,
    duration_secs: f64,
    event_id: Uuid,
) -> Option<(String, String, Vec<u8>)> {
    let parsed = reqwest::Url::parse(dsn).ok()?;
    let public_key = parsed.username().to_string();
    let project_id = parsed.path().trim_matches('/');
    if public_key.is_empty() || project_id.is_empty() {
        return None;
    }
    let url = format!(
        "{}/api/{project_id}/envelope/",
        parsed.origin().ascii_serialization()
    );

    let event_id_simple = event_id.simple().to_string();
    let trace_id = Uuid::new_v4().simple().to_string();
    let timestamp = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let transaction = json!({
        "event_id": event_id_simple,
        "transaction": name,
        // bugs.gunlinux.ru computes duration as (timestamp_as_f64 - start_timestamp),
        // where timestamp is an RFC 3339 string (so as_f64() = 0.0).
        "start_timestamp": -duration_secs,
        "timestamp": timestamp,
        "platform": "other",
        "environment": environment,
        "release": format!("server@{}", env!("CARGO_PKG_VERSION")),
        "contexts": {"trace": {
            "op": op,
            "status": status,
            "trace_id": trace_id,
        }},
        "request": {"method": method},
    });
    let payload = serde_json::to_vec(&transaction).ok()?;
    let mut body = format!(
        "{{\"event_id\":\"{event_id_simple}\"}}\n{{\"type\":\"transaction\",\"length\":{}}}\n",
        payload.len()
    )
    .into_bytes();
    body.extend_from_slice(&payload);
    body.push(b'\n');

    Some((url, public_key, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_has_negative_start_and_rfc3339_timestamp() {
        let id = Uuid::nil();
        let (url, key, body) = build_envelope(
            "https://abc123@bugs.gunlinux.ru/1",
            "gunlinux.ru /{alias}",
            "http.server",
            "GET",
            "ok",
            "production",
            0.0123,
            id,
        )
        .unwrap();
        assert_eq!(url, "https://bugs.gunlinux.ru/api/1/envelope/");
        assert_eq!(key, "abc123");

        let text = String::from_utf8(body).unwrap();
        let mut lines = text.lines();
        let header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(header["event_id"], id.simple().to_string());
        let item_header: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(item_header["type"], "transaction");
        let txn: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(txn["transaction"], "gunlinux.ru /{alias}");
        assert_eq!(txn["start_timestamp"], -0.0123);
        assert!(txn["timestamp"].as_str().unwrap().ends_with('Z'));
        assert_eq!(txn["contexts"]["trace"]["op"], "http.server");
        assert_eq!(txn["request"]["method"], "GET");
    }
}
