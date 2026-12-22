use std::future::Future;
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
use tokio::time::Sleep;

use crate::log_warn;

pub const HTTP_HEADER_TIMEOUT: Duration = Duration::from_secs(10);

struct HeaderScan {
    state: u8,
}

impl HeaderScan {
    fn new() -> Self {
        Self { state: 0 }
    }

    fn feed(&mut self, bytes: &[u8]) -> bool {
        for &byte in bytes {
            let next = match (self.state, byte) {
                (0, b'\r') => 1,
                (0, b'\n') => 4,
                (1, b'\n') => 2,
                (1, b'\r') => 1,
                (2, b'\r') => 3,
                (2, b'\n') => return true,
                (3, b'\n') => return true,
                (3, b'\r') => 1,
                (4, b'\n') => return true,
                (4, b'\r') => 3,
                (_, b'\r') => 1,
                (_, b'\n') => 4,
                _ => 0,
            };
            self.state = next;
        }
        false
    }
}

pub struct LimitedListener {
    inner: TcpListener,
    semaphore: Arc<Semaphore>,
    header_timeout: Duration,
}

impl LimitedListener {
    pub fn new(inner: TcpListener, max_connections: usize) -> Self {
        Self::with_header_timeout(inner, max_connections, HTTP_HEADER_TIMEOUT)
    }

    pub fn with_header_timeout(
        inner: TcpListener,
        max_connections: usize,
        header_timeout: Duration,
    ) -> Self {
        Self {
            inner,
            semaphore: Arc::new(Semaphore::new(max_connections.max(1))),
            header_timeout,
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
                    let deadline = tokio::time::Instant::now() + self.header_timeout;
                    return (
                        TrackedStream {
                            inner: stream,
                            _permit: permit,
                            header_timer: Some(Box::pin(tokio::time::sleep_until(deadline))),
                            header_scan: HeaderScan::new(),
                            headers_complete: false,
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

pub struct TrackedStream {
    inner: TcpStream,
    _permit: OwnedSemaphorePermit,
    header_timer: Option<Pin<Box<Sleep>>>,
    header_scan: HeaderScan,
    headers_complete: bool,
}

impl TrackedStream {
    fn poll_header_timer(&mut self, cx: &mut Context<'_>) -> bool {
        let Some(timer) = self.header_timer.as_mut() else {
            return false;
        };
        if timer.as_mut().poll(cx).is_ready() {
            self.header_timer = None;
            true
        } else {
            false
        }
    }
}

fn header_timeout_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "timed out reading HTTP request headers",
    )
}

impl AsyncRead for TrackedStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.headers_complete {
            return Pin::new(&mut this.inner).poll_read(cx, buf);
        }

        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                let read = &buf.filled()[before..];
                if read.is_empty() {
                    return Poll::Ready(Ok(()));
                }
                if this.header_scan.feed(read) {
                    this.headers_complete = true;
                    this.header_timer = None;
                    return Poll::Ready(Ok(()));
                }
                if this.poll_header_timer(cx) {
                    return Poll::Ready(Err(header_timeout_error()));
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Pending => {
                if this.poll_header_timer(cx) {
                    return Poll::Ready(Err(header_timeout_error()));
                }
                Poll::Pending
            }
        }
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

#[cfg(test)]
mod tests {
    use super::HeaderScan;

    #[test]
    fn header_scan_waits_for_partial_headers_and_split_terminator() {
        let request = b"GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1:9100\r\n\r\n";
        for split in 1..request.len() {
            let mut scan = HeaderScan::new();
            assert!(!scan.feed(&request[..split]), "split {split}");
            assert!(scan.feed(&request[split..]), "split {split}");
        }
    }

    #[test]
    fn header_scan_accepts_supported_terminators() {
        let requests: &[&[u8]] = &[
            b"GET / HTTP/1.1\r\nHost: x\r\n\r\n",
            b"GET / HTTP/1.1\nHost: x\n\n",
            b"GET / HTTP/1.1\r\nHost: x\r\n\n",
            b"GET / HTTP/1.1\nHost: x\n\r\n",
        ];
        for request in requests {
            let mut scan = HeaderScan::new();
            assert!(scan.feed(request));
        }
    }

    #[test]
    fn header_scan_does_not_complete_on_single_line_ending() {
        for prefix in [
            &b"GET / HTTP/1.1\r\nHost: x\r\n"[..],
            &b"GET / HTTP/1.1\nHost: x\n"[..],
        ] {
            let mut scan = HeaderScan::new();
            assert!(!scan.feed(prefix));
            assert!(scan.feed(b"\r\n"));
        }
    }
}
