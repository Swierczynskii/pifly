use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::serve::Listener;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use pifly::api;
use pifly::collectors::LinuxCollector;
use pifly::config::Config;
use pifly::hub::TelemetryHub;
use pifly::{log_info, log_warn};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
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

struct LimitedListener {
    inner: TcpListener,
    semaphore: Arc<Semaphore>,
}

impl LimitedListener {
    fn new(inner: TcpListener, max_connections: usize) -> Self {
        Self {
            inner,
            semaphore: Arc::new(Semaphore::new(max_connections.max(1))),
        }
    }
}

impl Listener for LimitedListener {
    type Io = TrackedStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let permit = Arc::clone(&self.semaphore)
            .acquire_owned()
            .await
            .expect("connection semaphore closed");

        loop {
            match self.inner.accept().await {
                Ok((stream, addr)) => {
                    let _ = stream.set_nodelay(true);
                    configure_tcp_keepalive(&stream);
                    return (
                        TrackedStream {
                            inner: stream,
                            _permit: permit,
                        },
                        addr,
                    );
                }
                Err(err) => {
                    if is_transient_connection_error(&err) {
                        continue;
                    }
                    log_warn!("accept error (backing off): {err}");
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

fn is_transient_connection_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

#[cfg(target_os = "linux")]
fn configure_tcp_keepalive(stream: &TcpStream) {
    use std::os::fd::AsRawFd;

    let fd = stream.as_raw_fd();
    let set_opt = |level: libc::c_int, name: libc::c_int, val: libc::c_int| unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            (&raw const val).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    };

    set_opt(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    set_opt(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 15);
    set_opt(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 5);
    set_opt(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 3);
    set_opt(libc::IPPROTO_TCP, libc::TCP_USER_TIMEOUT, 30_000);
}

#[cfg(not(target_os = "linux"))]
fn configure_tcp_keepalive(_stream: &TcpStream) {}

struct TrackedStream {
    inner: TcpStream,
    _permit: OwnedSemaphorePermit,
}

impl AsyncRead for TrackedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for TrackedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }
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
