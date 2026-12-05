use clap::Parser;
use tokio::net::TcpListener;
use tracing::info;
use tracing_subscriber::EnvFilter;

use rpi_monitor::api;
use rpi_monitor::collectors::LinuxCollector;
use rpi_monitor::config::Config;
use rpi_monitor::hub::TelemetryHub;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let config = Config::parse();
    let collector = LinuxCollector::new(config.top_processes as usize, config.enable_smartctl);
    let hub = TelemetryHub::new(Box::new(collector), config.sample_interval());
    let app = api::router(hub);

    let listener = TcpListener::bind(config.bind).await?;
    info!(
        bind = %config.bind,
        interval_ms = config.interval_ms,
        top_processes = config.top_processes,
        enable_smartctl = config.enable_smartctl,
        "rpi-monitor listening (idle until clients connect)"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    Ok(())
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
