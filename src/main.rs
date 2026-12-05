use clap::Parser;
use tokio::net::TcpListener;
use tracing::info;
use tracing::level_filters::LevelFilter;

use rpi_monitor::api;
use rpi_monitor::collectors::LinuxCollector;
use rpi_monitor::config::Config;
use rpi_monitor::hub::TelemetryHub;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let max_level = std::env::var("RUST_LOG")
        .ok()
        .as_deref()
        .map(parse_log_level)
        .unwrap_or(LevelFilter::INFO);

    tracing_subscriber::fmt()
        .with_max_level(max_level)
        .with_ansi(false)
        .init();

    let config = Config::parse();
    let collector = LinuxCollector::with_process_interval(
        config.top_processes as usize,
        config.process_interval(),
        config.enable_smartctl,
    );
    let hub = TelemetryHub::new(Box::new(collector), config.sample_interval());
    let app = api::router(hub);

    let listener = TcpListener::bind(config.bind).await?;
    info!(
        bind = %config.bind,
        interval_ms = config.interval_ms,
        process_interval_ms = config.process_interval_ms,
        top_processes = config.top_processes,
        enable_smartctl = config.enable_smartctl,
        "rpi-monitor listening (idle until clients connect)"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
}

fn parse_log_level(raw: &str) -> LevelFilter {
    match raw.trim().to_ascii_lowercase().as_str() {
        "off" => LevelFilter::OFF,
        "error" => LevelFilter::ERROR,
        "warn" => LevelFilter::WARN,
        "debug" => LevelFilter::DEBUG,
        "trace" => LevelFilter::TRACE,
        _ => LevelFilter::INFO,
    }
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

    info!("shutdown signal received");
}
