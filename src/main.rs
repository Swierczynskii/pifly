use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;

use pifly::api;
use pifly::collectors::LinuxCollector;
use pifly::config::Config;
use pifly::hub::TelemetryHub;
use pifly::server::LimitedListener;
use pifly::{log_info, log_warn};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .thread_keep_alive(Duration::from_secs(5))
        .build()?;
    runtime.block_on(run())
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::parse();
    if config.cors_origins.iter().any(|origin| origin == "*") {
        log_warn!(
            "--cors-origin '*' allows any cross-origin browser client and disables origin isolation"
        );
    }
    let collector = LinuxCollector::with_process_interval(
        config.top_processes as usize,
        config.process_interval(),
        config.enable_smartctl,
    );
    let hub = TelemetryHub::with_max_listeners(
        Box::new(collector),
        config.sample_interval(),
        config.max_listeners,
    );
    let app = api::router_with_security(
        Arc::clone(&hub),
        config.cors_origins.clone(),
        config.bind.ip(),
        config.allowed_hosts.clone(),
    );

    let max_connections = config.max_listeners.saturating_mul(2).max(64);
    let tcp_listener = TcpListener::bind(config.bind).await?;
    let listener = LimitedListener::new(tcp_listener, max_connections);

    log_info!(
        "pifly listening on {} (interval_ms={}, process_interval_ms={}, top_processes={}, max_listeners={}, max_connections={}, enable_smartctl={}, cors_origins={}, allowed_hosts={})",
        config.bind,
        config.interval_ms,
        config.process_interval_ms,
        config.top_processes,
        config.max_listeners,
        max_connections,
        config.enable_smartctl,
        config.cors_origins.len(),
        config.allowed_hosts.len(),
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal(hub))
        .await?;

    Ok(())
}

async fn shutdown_signal(hub: Arc<TelemetryHub>) {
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

    log_info!("shutdown signal received");
    hub.shutdown();
}
