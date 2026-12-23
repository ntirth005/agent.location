use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use location::{
    AgentLinkServer, AppConfig, CompositeSink, EventBufferSink, LocationEngine, MemoryStore,
    AgentEventSink, allow_origins, build_router, resolve_runtime_dir,
    workbench::{Workbench, build_workbench_router},
};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// Loads `KEY=VALUE` lines from a local `.env` (development convenience); never overrides
/// variables that are already set, so real deployment environments always win.
fn load_dotenv() {
    let Ok(raw) = std::fs::read_to_string(".env") else { return };
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            let v = v.trim().trim_matches('"').trim_matches('\'');
            if !k.is_empty() && std::env::var_os(k).is_none() {
                // SAFETY: runs single-threaded at process start, before the runtime is created.
                unsafe { std::env::set_var(k, v) };
            }
        }
    }
}

/// For the container health check: asks the running server, so the image needs no `curl`.
fn healthcheck() -> Result<()> {
    use std::io::{Read, Write};
    let port = std::env::var("PORT").unwrap_or_else(|_| "8765".to_string());
    let mut conn = std::net::TcpStream::connect(format!("127.0.0.1:{port}"))?;
    conn.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    conn.write_all(b"GET /health HTTP/1.0\r\n\r\n")?;
    let mut reply = [0u8; 12];
    conn.read_exact(&mut reply)?;
    anyhow::ensure!(reply.ends_with(b" 200"), "unhealthy");
    Ok(())
}

fn main() -> Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--healthcheck") {
        return healthcheck();
    }
    load_dotenv();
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
    require_real_token(&cfg)?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(cfg.runtime.worker_threads.max(1))
        .enable_all()
        .build()?;

    // First boot of a container: start from the road/POI database baked into the image.
    if let Ok(seed) = std::env::var("LOCATION_SEED_DB") {
        seed_database(Path::new(&seed), Path::new(&cfg.runtime.db_path))?;
    }

    rt.block_on(async move {
        let store = MemoryStore::open(&cfg.runtime.db_path)?;

        if export_traffic {
            let csv = store.export_predicted_traffic_csv().await?;
            print!("{csv}");
            return Ok::<(), anyhow::Error>(());
        }

        let buffer = Arc::new(EventBufferSink::new(cfg.events.ring_buffer_capacity));
        let link_cfg = cfg.agent_link.clone();

        let (agent_sink, link_listener_and_lock) = if link_cfg.enabled {
            let runtime_dir = resolve_runtime_dir(
                (!link_cfg.runtime_dir.trim().is_empty()).then_some(link_cfg.runtime_dir.as_str()),
            );
            let sock_path = runtime_dir.join(&link_cfg.socket_name);
            let pid_path = runtime_dir.join(&link_cfg.pid_file);
            let agent_sock_path = runtime_dir.join(&link_cfg.agent_socket);
            let board_sock_path = runtime_dir.join(&link_cfg.board_socket);

            let (uds_listener, pid_lock) = AgentLinkServer::<CompositeSink>::bind_socket(&sock_path, &pid_path)?;
            let agent_sink = Arc::new(AgentEventSink::new(
                agent_sock_path,
                board_sock_path,
                link_cfg.queue_capacity,
            ));
            info!(
                location_sock = %sock_path.display(),
                pid_file = %pid_path.display(),
                "locationd agent_link socket bound"
            );
            (Some(agent_sink), Some((uds_listener, pid_lock)))
        } else {
            (None, None)
        };

        // In UDS mode, do not fire HTTP webhooks to the conversation agent;
        // keep webhook_url strictly for standalone local harness usage.
        let webhook_url = if link_cfg.enabled {
            None
        } else {
            Some(cfg.events.webhook_url.clone())
        };

        let workbench_cfg = cfg.workbench.clone();
        let wb_state = Workbench::state_handle(&workbench_cfg);
        let mut composite = CompositeSink::with_agent(Arc::clone(&buffer), webhook_url, agent_sink.clone());
        if workbench_cfg.enabled {
            composite = composite.with_observer(wb_state.clone());
        }
        let sink = Arc::new(composite);
        let bind_addr = cfg.server.bind_addr.clone();
        let worker_threads = cfg.runtime.worker_threads;
        let engine = Arc::new(LocationEngine::new(cfg, store, sink));

        let pois_loaded = engine.memory().count_pois().await.unwrap_or(0);
        let valhalla_up = engine.valhalla_healthy().await;

        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        let uds_task = if let Some((uds_listener, pid_lock)) = link_listener_and_lock {
            let server = Arc::new(AgentLinkServer::new(Arc::clone(&engine)));
            let mut uds_shutdown = shutdown_rx.clone();

            if let Some(ref agent) = agent_sink {
                let agent_offer_sink = Arc::clone(agent);
                tokio::spawn(async move {
                    if let Err(err) = agent_offer_sink.send_agent_offer().await {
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

        let mut router = build_router(Arc::clone(&engine), buffer);
        if workbench_cfg.enabled {
            let wb = Workbench::new(Arc::clone(&engine), wb_state, workbench_cfg);
            wb.start().await.context("workbench startup failed")?;
            router = router.merge(build_workbench_router(wb));
        }
        let origins = std::env::var("LOCATION_ALLOWED_ORIGINS").unwrap_or_default();
        let router = allow_origins(router, &origins);
        let listener = TcpListener::bind(&bind_addr)
            .await
            .with_context(|| format!("failed to bind locationd on {bind_addr}"))?;

        info!(
            bind_addr = %bind_addr,
            pois_loaded,
            valhalla_up,
            worker_threads,
            agent_link_enabled = link_cfg.enabled,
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

/// Copies `seed` to `db` when `db` does not exist yet; an existing database is never touched.
fn seed_database(seed: &Path, db: &Path) -> Result<()> {
    if db.exists() || !seed.is_file() {
        return Ok(());
    }
    if let Some(dir) = db.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Copy then rename, so an interrupted boot cannot leave a truncated database behind.
    let tmp = db.with_extension("seeding");
    std::fs::copy(seed, &tmp)?;
    std::fs::rename(&tmp, db)?;
    info!(seed = %seed.display(), db = %db.display(), "seeded database");
    Ok(())
}

/// Refuses to expose the API on a network interface without a real secret: an empty token or the
/// placeholder shipped in this repository would let anyone in.
fn require_real_token(cfg: &AppConfig) -> Result<()> {
    let token = cfg.server.bearer_token.trim();
    let loopback = cfg
        .server
        .bind_addr
        .parse::<std::net::SocketAddr>()
        .is_ok_and(|a| a.ip().is_loopback());
    if !loopback && (token.is_empty() || token.starts_with("CHANGE_ME")) {
        anyhow::bail!(
            "set LOCATION_BEARER_TOKEN to a secret (e.g. `openssl rand -hex 32`) before binding {}",
            cfg.server.bind_addr
        );
    }
    Ok(())
}
