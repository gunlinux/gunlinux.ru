//! Capture sqlx query timing events as Sentry performance transactions.

use std::fmt::Debug;

use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

use web::performance::record_transaction;

pub struct DbQueryLayer {
    dsn: Option<String>,
    environment: String,
    sample_rate: f32,
}

impl DbQueryLayer {
    pub fn new(dsn: Option<String>, environment: String, sample_rate: f32) -> Self {
        Self {
            dsn,
            environment,
            sample_rate,
        }
    }
}

impl<S: Subscriber> Layer<S> for DbQueryLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let Some(dsn) = self.dsn.as_deref() else {
            return;
        };
        if event.metadata().target() != "sqlx::query" {
            return;
        }

        let mut fields = QueryFields::default();
        event.record(&mut fields);
        let Some(duration_secs) = fields.elapsed_secs else {
            return;
        };
        let sql = fields
            .statement
            .as_deref()
            .or(fields.summary.as_deref())
            .unwrap_or("query");
        let name = db_transaction_name(sql);
        record_transaction(
            dsn,
            &self.environment,
            self.sample_rate,
            &name,
            "db.query",
            "",
            "ok",
            duration_secs,
        );
    }
}

#[derive(Default)]
struct QueryFields {
    elapsed_secs: Option<f64>,
    statement: Option<String>,
    summary: Option<String>,
}

impl Visit for QueryFields {
    fn record_f64(&mut self, field: &Field, value: f64) {
        if field.name() == "elapsed_secs" {
            self.elapsed_secs = Some(value);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "db.statement" => self.statement = Some(value.to_string()),
            "summary" => self.summary = Some(value.to_string()),
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        let rendered = format!("{value:?}");
        let rendered = rendered
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .unwrap_or(&rendered)
            .to_string();
        match field.name() {
            "db.statement" => self.statement = Some(rendered),
            "summary" => self.summary = Some(rendered),
            _ => {}
        }
    }
}

fn db_transaction_name(sql: &str) -> String {
    let clean = sql
        .replace("\\n", " ")
        .replace("\\\"", "\"")
        .replace(['\n', '\r', '\t', '"'], " ");
    let tokens: Vec<&str> = clean.split_whitespace().collect();
    let op = tokens
        .first()
        .map(|token| token.to_uppercase())
        .unwrap_or_else(|| "QUERY".to_string());

    let table = tokens.windows(2).find_map(|pair| {
        let keyword = pair[0].to_uppercase();
        if matches!(keyword.as_str(), "FROM" | "INTO" | "UPDATE" | "JOIN") {
            let candidate = pair[1].trim_matches(|c| matches!(c, ',' | ';' | '(' | ')'));
            if !candidate.is_empty() && !candidate.starts_with('(') {
                return Some(candidate.to_string());
            }
        }
        None
    });

    match table {
        Some(table) => format!("gunlinux.ru DB {op} {table}"),
        None => format!("gunlinux.ru DB {op}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_names_are_grouped_by_operation_and_table() {
        assert_eq!(
            db_transaction_name("\n\nSELECT \"posts\".\"id\" FROM \"posts\" WHERE \"id\" = $1\n"),
            "gunlinux.ru DB SELECT posts"
        );
        assert_eq!(
            db_transaction_name("INSERT INTO \"posts\" (\"title\") VALUES ($1)"),
            "gunlinux.ru DB INSERT posts"
        );
        assert_eq!(
            db_transaction_name("UPDATE \"posts\" SET \"title\" = $1"),
            "gunlinux.ru DB UPDATE posts"
        );
        assert_eq!(db_transaction_name("BEGIN"), "gunlinux.ru DB BEGIN");
    }
}
