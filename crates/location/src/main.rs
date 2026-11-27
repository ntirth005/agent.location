use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use location::{
    AgentLinkServer, AppConfig, CompositeSink, EventBufferSink, LocationEngine, MemoryStore,
    SaiyEventSink, build_router, resolve_runtime_dir,
};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{info, warn};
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
        let saiy_cfg = cfg.saiy.clone();

        let (saiy_sink, saiy_listener_and_lock) = if saiy_cfg.enabled {
            let runtime_dir = resolve_runtime_dir(
                (!saiy_cfg.runtime_dir.trim().is_empty()).then_some(saiy_cfg.runtime_dir.as_str()),
            );
            let sock_path = runtime_dir.join(&saiy_cfg.socket_name);
            let pid_path = runtime_dir.join(&saiy_cfg.pid_file);
            let agent_sock_path = runtime_dir.join(&saiy_cfg.agent_socket);
            let board_sock_path = runtime_dir.join(&saiy_cfg.board_socket);

            let (uds_listener, pid_lock) = AgentLinkServer::<CompositeSink>::bind_socket(&sock_path, &pid_path)?;
            let saiy_sink = Arc::new(SaiyEventSink::new(
                agent_sock_path,
                board_sock_path,
                saiy_cfg.queue_capacity,
            ));
            info!(
                location_sock = %sock_path.display(),
                pid_file = %pid_path.display(),
                "locationd Saiy agent_link socket bound"
            );
            (Some(saiy_sink), Some((uds_listener, pid_lock)))
        } else {
            (None, None)
        };

        // In Saiy UDS mode, do not fire HTTP webhooks to the conversation agent;
        // keep webhook_url strictly for standalone local harness usage.
        let webhook_url = if saiy_cfg.enabled {
            None
        } else {
            Some(cfg.events.webhook_url.clone())
        };

        let sink = Arc::new(CompositeSink::with_saiy(
            Arc::clone(&buffer),
            webhook_url,
            saiy_sink.clone(),
        ));
        let bind_addr = cfg.server.bind_addr.clone();
        let worker_threads = cfg.runtime.worker_threads;
        let engine = Arc::new(LocationEngine::new(cfg, store, sink));

        let pois_loaded = engine.memory().count_pois().await.unwrap_or(0);
        let valhalla_up = engine.valhalla_healthy().await;

        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let uds_task = if let Some((uds_listener, pid_lock)) = saiy_listener_and_lock {
            let server = Arc::new(AgentLinkServer::new(Arc::clone(&engine)));
            let mut uds_shutdown = shutdown_rx.clone();

            if let Some(ref saiy) = saiy_sink {
                let saiy_offer = Arc::clone(saiy);
                tokio::spawn(async move {
                    if let Err(err) = saiy_offer.send_agent_offer().await {
                        warn!(error = %err, "best-effort agent_offer skipped (agent.sock may start later)");
                    }
                });
            }

            Some(tokio::spawn(async move {
                let _lock = pid_lock;
                let res = server
                    .serve(uds_listener, async move {
                        let _ = uds_shutdown.wait_for(|&flag| flag).await;
                    })
                    .await;
                if let Err(err) = res {
                    warn!(error = %err, "agent_link server exited with error");
                }
            }))
        } else {
            None
        };

        let router = build_router(engine, buffer);
        let listener = TcpListener::bind(&bind_addr)
            .await
            .with_context(|| format!("failed to bind locationd on {bind_addr}"))?;

        info!(
            bind_addr = %bind_addr,
            pois_loaded,
            valhalla_up,
            worker_threads,
            saiy_enabled = saiy_cfg.enabled,
            "locationd HTTP/WebSocket server listening"
        );

        let mut http_shutdown = shutdown_rx.clone();
        let signal_task = tokio::spawn(async move {
            shutdown_signal().await;
            let _ = shutdown_tx.send(true);
        });

        axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = http_shutdown.wait_for(|&flag| flag).await;
            })
            .await
            .context("locationd server error")?;

        let _ = signal_task.await;
        if let Some(handle) = uds_task {
            let _ = handle.await;
        }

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
