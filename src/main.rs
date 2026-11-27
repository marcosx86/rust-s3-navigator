use std::process::ExitCode;

use clap::Parser;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::signal;

use rust_s3_navigator::api::export_openapi_json;
use rust_s3_navigator::config::{CliArgs, load_config};
use rust_s3_navigator::telemetry::{init_tracing, probe_binary};
use rust_s3_navigator::{AppState, build_app};

#[tokio::main]
async fn main() -> ExitCode {
    let cli = CliArgs::parse();

    if let Some(ref output_path) = cli.export_openapi {
        match export_openapi_json() {
            Ok(json) => {
                if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty())
                    && let Err(err) = std::fs::create_dir_all(parent)
                {
                    eprintln!("Failed to create OpenAPI output directory: {err}");
                    return ExitCode::from(1);
                }
                if let Err(err) = std::fs::write(output_path, format!("{json}\n")) {
                    eprintln!(
                        "Failed to write OpenAPI schema to '{}': {err}",
                        output_path.display()
                    );
                    return ExitCode::from(1);
                }
                return ExitCode::SUCCESS;
            }
            Err(err) => {
                eprintln!("Failed to generate OpenAPI schema: {err}");
                return ExitCode::from(1);
            }
        }
    }

    let loaded = match load_config(&cli) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Configuration error: {}", err.message);
            return ExitCode::from(2);
        }
    };

    if cli.healthcheck {
        let port = loaded.global.server.listen_addr.port();
        return if run_local_healthcheck(port).await {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        };
    }

    if cli.validate_config {
        let state = AppState::from_loaded(loaded);
        let summary = serde_json::json!({
            "config_path": state.config.config_path(),
            "listen_addr": state.config.global().server.listen_addr,
            "cache_dir": state.config.global().cache.dir,
            "profiles": state.config.list_profiles().await,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&summary).unwrap_or_default()
        );
        return ExitCode::SUCCESS;
    }

    let global = loaded.global.clone();
    init_tracing(&global.server.log_level, global.server.log_format);

    if let Err(err) = std::fs::create_dir_all(&global.cache.dir) {
        tracing::error!(
            cache_dir = %global.cache.dir.display(),
            error = %err,
            "Failed to create cache directory"
        );
        return ExitCode::from(2);
    }

    let (ffmpeg, ffprobe) = tokio::join!(
        probe_binary(&global.media.ffmpeg_path),
        probe_binary(&global.media.ffprobe_path)
    );
    if !ffmpeg.available || !ffprobe.available {
        tracing::warn!(
            ffmpeg_available = ffmpeg.available,
            ffprobe_available = ffprobe.available,
            "ffmpeg or ffprobe is unavailable; media poster/streaming endpoints will report degraded readiness"
        );
    }

    let listen_addr = global.server.listen_addr;
    let state = AppState::from_loaded(loaded);
    if let Err(err) = state.media.range_proxy().ensure_started().await {
        tracing::error!(
            error = %err.message,
            "Failed to start internal loopback Range proxy"
        );
        return ExitCode::from(1);
    }
    state.streaming.start_reaper();
    let app = build_app(state);

    let listener = match TcpListener::bind(listen_addr).await {
        Ok(l) => l,
        Err(err) => {
            tracing::error!(%listen_addr, error = %err, "Failed to bind HTTP listener");
            return ExitCode::from(1);
        }
    };

    tracing::info!(
        %listen_addr,
        config_path = %global.config_path.display(),
        "rust-s3-navigator listening"
    );

    if let Err(err) = axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
        tracing::error!(error = %err, "HTTP server terminated with error");
        return ExitCode::from(1);
    }

    ExitCode::SUCCESS
}

async fn run_local_healthcheck(port: u16) -> bool {
    let Ok(Ok(mut stream)) = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        TcpStream::connect(("127.0.0.1", port)),
    )
    .await
    else {
        return false;
    };

    let req =
        format!("GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    if stream.write_all(req.as_bytes()).await.is_err() {
        return false;
    }

    let mut buf = [0u8; 256];
    let Ok(Ok(n)) =
        tokio::time::timeout(std::time::Duration::from_secs(3), stream.read(&mut buf)).await
    else {
        return false;
    };

    let head = String::from_utf8_lossy(&buf[..n]);
    head.starts_with("HTTP/1.1 200") || head.starts_with("HTTP/1.0 200")
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = signal::unix::signal(signal::unix::SignalKind::terminate()) {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("Shutdown signal received, draining connections");
}
