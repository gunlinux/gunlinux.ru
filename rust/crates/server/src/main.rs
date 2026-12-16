//! Server binary — wires persistence repositories into the web layer and
//! serves the axum application on port 8000.

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use domain::{
    CategoryRepository, IconRepository, PostRepository, TagRepository, UserRepository,
    VisitRepository,
};
use persistence::migrator::{Migrator, MigratorTrait};
use persistence::repositories::{
    CategoryRepository as SeaCategoryRepository, IconRepository as SeaIconRepository,
    PostRepository as SeaPostRepository, TagRepository as SeaTagRepository,
    UserRepository as SeaUserRepository, VisitRepository as SeaVisitRepository,
};
use web::app::AppState;
use web::cache::Cache;

mod db_perf;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let settings = Arc::new(web::settings::get_settings().clone());

    // Error reporting is opt-in: unset/empty SENTRY_DSN keeps it disabled.
    let _sentry = settings
        .sentry_dsn
        .as_deref()
        .filter(|dsn| !dsn.is_empty())
        .map(|dsn| {
            // sentry's reqwest uses rustls without a bundled provider; the
            // workspace already compiles `ring` (via sqlx/rustls).
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
            let mut options = sentry::ClientOptions::new().environment(settings.env.clone());
            if let Some(release) = sentry::release_name!() {
                options = options.release(release);
            }
            sentry::init((dsn.to_string(), options))
        });

    use tracing_subscriber::prelude::*;

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .with(db_perf::DbQueryLayer::new(
            settings.sentry_dsn.clone(),
            settings.env.clone(),
            settings.sentry_traces_sample_rate,
        ))
        .with(
            sentry::integrations::tracing::ErrorLayer::new()
                .with_filter(tracing_subscriber::filter::LevelFilter::ERROR),
        )
        .init();

    // PostgreSQL only (SQLite support was removed). DATABASE_URL is required —
    // the server has no embedded-DB fallback; production and dev both supply
    // it (host `.env` via docker --env-file, or the repo `.env` for local runs).
    let database_url = std::env::var("DATABASE_URL")
        .context("DATABASE_URL must be set (postgres:// connection string)")?;

    let db = persistence::pool::connect(&database_url)
        .await
        .with_context(|| format!("connect to database: {database_url}"))?;

    // Apply migrations (baseline). Production cutover stamps this on the
    // existing PostgreSQL DB rather than re-running schema creation.
    Migrator::up(&db, None)
        .await
        .context("apply database migrations")?;
    tracing::info!("migrations applied");

    let posts: Arc<dyn PostRepository> = Arc::new(SeaPostRepository::new(db.clone()));
    let tags: Arc<dyn TagRepository> = Arc::new(SeaTagRepository::new(db.clone()));
    let users: Arc<dyn UserRepository> = Arc::new(SeaUserRepository::new(db.clone()));
    let categories: Arc<dyn CategoryRepository> = Arc::new(SeaCategoryRepository::new(db.clone()));
    let icons: Arc<dyn IconRepository> = Arc::new(SeaIconRepository::new(db.clone()));
    let visits: Arc<dyn VisitRepository> = Arc::new(SeaVisitRepository::new(db.clone()));

    let mut state = AppState::new(
        posts,
        tags,
        users,
        categories,
        icons,
        visits,
        settings.clone(),
    );
    // Redis backend when REDIS_URL is set (in `.env` or the environment);
    // falls back to the in-memory cache otherwise or on connect failure.
    state.cache = Cache::connect(settings.redis_url.as_deref()).await;

    let addr: SocketAddr = std::env::var("BIND_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:8000".to_string())
        .parse()
        .context("invalid BIND_ADDR")?;

    tracing::info!("starting gunlinux.ru (rust) on {addr}");
    web::app::run(state, addr).await.context("serve")?;
    Ok(())
}
