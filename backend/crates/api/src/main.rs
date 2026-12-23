mod config;
mod state;
mod routes;

use axum::{extract::DefaultBodyLimit, Router};
use std::net::SocketAddr;
use tower_http::cors::{Any, CorsLayer};
use tower_http::trace::TraceLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};
use novaclip_db::pool::create_pool;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv::dotenv().ok();

    tracing_subscriber::registry()
        .with(tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "novaclip_api=info,novaclip_worker=info,tower_http=info".into()))
        .with(tracing_subscriber::fmt::layer())
        .init();

    let cfg = config::Config::from_env()?;

    tracing::info!("Connecting to SQLite: {}", cfg.database_url);
    let db = create_pool(&cfg.database_url).await?;

    // Run migrations at startup
    tracing::info!("Running migrations...");
    sqlx::migrate!("../../migrations")
        .run(&db)
        .await
        .expect("Failed to run migrations");

    // Create the in-process job queue channel (replaces Redis)
    let (job_tx, job_rx) = tokio::sync::mpsc::channel::<uuid::Uuid>(256);

    // The queue lives in memory, so settle whatever the last run left behind.
    sqlx::query(
        "UPDATE tasks SET status = 'error', error_message = 'Interrupted by a restart. Resume to run it again.', \
         updated_at = datetime('now') WHERE status = 'processing'",
    )
    .execute(&db)
    .await?;
    let waiting: Vec<String> =
        sqlx::query_scalar("SELECT id FROM tasks WHERE status = 'queued' ORDER BY created_at ASC")
            .fetch_all(&db)
            .await?;

    // Spawn the worker loop inside the API process — no separate binary needed
    let db_for_worker = db.clone();
    tokio::spawn(async move {
        novaclip_worker::run_worker(db_for_worker, job_rx).await;
    });
    tracing::info!("In-process worker started");

    for id in waiting.iter().filter_map(|id| uuid::Uuid::parse_str(id).ok()) {
        job_tx.send(id).await.ok();
    }

    let state = state::AppState {
        db,
        job_tx,
        config: cfg.clone(),
    };

    // CORS
    let origins: Vec<axum::http::HeaderValue> = cfg.cors_origins.iter()
        .filter_map(|o| o.parse().ok())
        .collect();
    let cors = CorsLayer::new()
        .allow_origin(origins)
        .allow_methods(Any)
        .allow_headers(Any);

    let app = Router::new()
        .merge(routes::health_router())
        .merge(routes::tasks_router())
        .merge(routes::clips_router())
        .merge(routes::media_router().layer(DefaultBodyLimit::max(cfg.max_video_upload_bytes as usize)))
        .merge(routes::ai_edit_router())
        .merge(routes::youtube_router())
        // Thumbnail tools take base64 images, which exceed the 2 MB default.
        .merge(routes::mcp_router().layer(DefaultBodyLimit::max(30 * 1024 * 1024)))
        .layer(cors)
        .layer(TraceLayer::new_for_http())
        .with_state(state);

    let port: u16 = std::env::var("PORT")
        .ok().and_then(|p| p.parse().ok()).unwrap_or(8000);
    // There is no authentication, so only listen on this machine unless told otherwise.
    let host: std::net::IpAddr = std::env::var("HOST")
        .ok()
        .and_then(|h| h.parse().ok())
        .unwrap_or_else(|| std::net::Ipv4Addr::LOCALHOST.into());
    let addr = SocketAddr::from((host, port));

    tracing::info!("NovaClip API listening on {}", addr);
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}
