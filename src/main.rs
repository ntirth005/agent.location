use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use location::{AppConfig, CompositeSink, EventBufferSink, LocationEngine, MemoryStore, build_router};
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::EnvFilter;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    let mut export_traffic = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" | "-c" => {
                if let Some(val) = args.next() {
                    config_path = Some(PathBuf::from(val));
                }
            }
            "export-predicted-traffic" => {
                export_traffic = true;
            }
            _ => {}
        }
    }

    let cfg = AppConfig::load(config_path.as_deref())?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cfg.runtime.worker_threads.max(1))
        .enable_all()
        .build()?;

    rt.block_on(async move {
        let store = MemoryStore::open(&cfg.runtime.db_path)?;

        if export_traffic {
            let csv = store.export_predicted_traffic_csv().await?;
            print!("{csv}");
            return Ok::<(), anyhow::Error>(());
        }

        let buffer = Arc::new(EventBufferSink::new(cfg.events.ring_buffer_capacity));
        let sink = Arc::new(CompositeSink::new(
            Arc::clone(&buffer),
            Some(cfg.events.webhook_url.clone()),
        ));
        let bind_addr = cfg.server.bind_addr.clone();
        let worker_threads = cfg.runtime.worker_threads;
        let engine = Arc::new(LocationEngine::new(cfg, store, sink));

        let pois_loaded = engine.memory().count_pois().await.unwrap_or(0);
        let valhalla_up = engine.valhalla_healthy().await;

        let router = build_router(engine, buffer);
        let listener = TcpListener::bind(&bind_addr)
            .await
            .with_context(|| format!("failed to bind locationd on {bind_addr}"))?;

        info!(
            bind_addr = %bind_addr,
            pois_loaded,
            valhalla_up,
            worker_threads,
            "locationd HTTP/WebSocket server listening"
        );

        axum::serve(listener, router)
            .with_graceful_shutdown(shutdown_signal())
            .await
            .context("locationd server error")?;

        Ok(())
    })
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("locationd received shutdown signal");
}
