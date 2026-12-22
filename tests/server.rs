use std::time::Duration;

use pifly::api;
use pifly::collector::TelemetryCollector;
use pifly::hub::TelemetryHub;
use pifly::model::{SystemInfo, TelemetrySnapshot};
use pifly::server::LimitedListener;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{sleep, timeout};

struct DummyCollector;

impl TelemetryCollector for DummyCollector {
    fn collect_system_info(&self) -> SystemInfo {
        SystemInfo {
            hostname: Some("pi-test".to_string()),
            ..SystemInfo::default()
        }
    }

    fn collect_snapshot(&mut self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            timestamp_unix_ms: 1000,
            ..TelemetrySnapshot::default()
        }
    }
}

fn test_app(interval: Duration) -> axum::Router {
    let hub = TelemetryHub::new(Box::new(DummyCollector), interval);
    api::router(hub)
}

#[tokio::test]
async fn idle_connection_without_headers_times_out_and_releases_permit() {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let listener = LimitedListener::with_header_timeout(tcp, 1, Duration::from_millis(150));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, test_app(Duration::from_millis(50))).await;
    });

    let mut idle = TcpStream::connect(addr).await.unwrap();
    let mut buf = [0u8; 64];
    let closed = timeout(Duration::from_secs(2), idle.read(&mut buf))
        .await
        .expect("idle connection was not closed after header timeout");
    match closed {
        Ok(0) => {}
        Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected idle connection to close, got {other:?}"),
    }

    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(
        b"GET /api/health HTTP/1.1\r\nHost: 127.0.0.1:9100\r\nConnection: close\r\n\r\n",
    )
    .await
    .unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(2), conn.read_to_end(&mut response))
        .await
        .expect("health request did not complete after permit release")
        .unwrap();
    let response = String::from_utf8_lossy(&response);
    assert!(
        response.starts_with("HTTP/1.1 200"),
        "unexpected response: {response}"
    );
    assert!(response.contains("\"status\":\"ok\""));

    server.abort();
}

#[tokio::test]
async fn long_lived_stream_survives_header_timeout() {
    let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = tcp.local_addr().unwrap();
    let listener = LimitedListener::with_header_timeout(tcp, 2, Duration::from_millis(150));
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, test_app(Duration::from_millis(500))).await;
    });

    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(b"GET /api/stream HTTP/1.1\r\nHost: 127.0.0.1:9100\r\n\r\n")
        .await
        .unwrap();

    let mut received = Vec::new();
    let mut buf = [0u8; 4096];
    timeout(Duration::from_secs(2), async {
        while !String::from_utf8_lossy(&received).contains("event: telemetry") {
            let n = conn.read(&mut buf).await.unwrap();
            assert!(n > 0, "stream closed before first telemetry event");
            received.extend_from_slice(&buf[..n]);
        }
    })
    .await
    .expect("timed out waiting for initial stream event");

    sleep(Duration::from_millis(350)).await;

    let trailing = timeout(Duration::from_secs(2), async {
        let mut last = Vec::new();
        while !String::from_utf8_lossy(&last).contains("event: telemetry") {
            let n = conn.read(&mut buf).await.unwrap();
            assert!(n > 0, "long-lived stream closed after header timeout");
            last.extend_from_slice(&buf[..n]);
        }
    })
    .await;
    assert!(
        trailing.is_ok(),
        "stream stopped emitting telemetry after header timeout"
    );

    server.abort();
}
