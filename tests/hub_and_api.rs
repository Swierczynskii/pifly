use std::net::IpAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use tokio::time::{sleep, timeout};
use tower::ServiceExt;

use pifly::api;
use pifly::collector::TelemetryCollector;
#[cfg(target_os = "linux")]
use pifly::collectors::LinuxCollector;
use pifly::hub::{TelemetryHub, TooManyListeners};
#[cfg(target_os = "linux")]
use pifly::model::ProcessInfo;
use pifly::model::{HealthResponse, SystemInfo, TelemetrySnapshot};

struct CountingCollector {
    snapshot_calls: Arc<AtomicUsize>,
    system_calls: Arc<AtomicUsize>,
}

impl CountingCollector {
    fn new() -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let snapshot_calls = Arc::new(AtomicUsize::new(0));
        let system_calls = Arc::new(AtomicUsize::new(0));
        (
            Self {
                snapshot_calls: Arc::clone(&snapshot_calls),
                system_calls: Arc::clone(&system_calls),
            },
            snapshot_calls,
            system_calls,
        )
    }
}

impl TelemetryCollector for CountingCollector {
    fn collect_system_info(&self) -> SystemInfo {
        self.system_calls.fetch_add(1, Ordering::SeqCst);
        SystemInfo {
            hostname: Some("pi-test".to_string()),
            arch: "aarch64".to_string(),
            cpu_cores: 4,
            ..SystemInfo::default()
        }
    }

    fn collect_snapshot(&mut self) -> TelemetrySnapshot {
        let n = self.snapshot_calls.fetch_add(1, Ordering::SeqCst) + 1;
        TelemetrySnapshot {
            timestamp_unix_ms: n as u64 * 1000,
            ..TelemetrySnapshot::default()
        }
    }
}

async fn request_status(
    app: &axum::Router,
    uri: &str,
    host: Option<&str>,
    origin: Option<&str>,
) -> StatusCode {
    let mut builder = Request::builder().uri(uri);
    if let Some(host) = host {
        builder = builder.header(header::HOST, host);
    }
    if let Some(origin) = origin {
        builder = builder.header(header::ORIGIN, origin);
    }
    app.clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
        .status()
}

#[tokio::test]
async fn hub_stays_completely_idle_without_listeners() {
    let (collector, snap_calls, _) = CountingCollector::new();
    let hub = TelemetryHub::new(Box::new(collector), Duration::from_millis(25));

    assert_eq!(hub.active_listeners(), 0);
    assert!(!hub.is_sampler_running());

    sleep(Duration::from_millis(80)).await;

    assert_eq!(snap_calls.load(Ordering::SeqCst), 0);
    assert!(!hub.is_sampler_running());
}

#[tokio::test]
async fn hub_starts_on_first_listener_and_stops_when_last_disconnects() {
    let (collector, snap_calls, _) = CountingCollector::new();
    let hub = TelemetryHub::new(Box::new(collector), Duration::from_millis(30));

    let mut sub1 = hub.subscribe().unwrap();
    assert_eq!(hub.active_listeners(), 1);
    assert!(hub.is_sampler_running());

    let first = timeout(Duration::from_millis(200), sub1.next())
        .await
        .expect("timed out waiting for first snapshot")
        .expect("stream closed unexpectedly");
    assert_eq!(first.timestamp_unix_ms, 1000);

    let mut sub2 = hub.subscribe().unwrap();
    assert_eq!(hub.active_listeners(), 2);
    let second_initial = timeout(Duration::from_millis(200), sub2.next())
        .await
        .expect("timed out waiting for second subscriber")
        .expect("stream closed unexpectedly");
    assert_eq!(second_initial.timestamp_unix_ms, first.timestamp_unix_ms);

    drop(sub1);
    assert_eq!(hub.active_listeners(), 1);
    assert!(hub.is_sampler_running());

    let next_for_sub2 = timeout(Duration::from_millis(200), sub2.next())
        .await
        .expect("timed out waiting for next tick")
        .expect("stream closed unexpectedly");
    assert!(next_for_sub2.timestamp_unix_ms > first.timestamp_unix_ms);

    drop(sub2);
    assert_eq!(hub.active_listeners(), 0);
    assert!(!hub.is_sampler_running());

    sleep(Duration::from_millis(20)).await;
    let count_after_stop = snap_calls.load(Ordering::SeqCst);
    sleep(Duration::from_millis(100)).await;
    assert_eq!(snap_calls.load(Ordering::SeqCst), count_after_stop);
}

#[tokio::test]
async fn rest_endpoints_work_on_demand_without_starting_sampler() {
    let (collector, snap_calls, sys_calls) = CountingCollector::new();
    let hub = TelemetryHub::new(Box::new(collector), Duration::from_millis(50));
    let app = api::router(Arc::clone(&hub));

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/health")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let health: HealthResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(health.status, "ok");
    assert_eq!(health.active_listeners, 0);
    assert!(!health.sampler_running);
    assert_eq!(health.interval_ms, 50);

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/system")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let sys: SystemInfo = serde_json::from_slice(&body).unwrap();
    assert_eq!(sys.hostname.as_deref(), Some("pi-test"));
    assert_eq!(sys_calls.load(Ordering::SeqCst), 1);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/snapshot")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let snap: TelemetrySnapshot = serde_json::from_slice(&body).unwrap();
    assert_eq!(snap.timestamp_unix_ms, 1000);
    assert_eq!(snap_calls.load(Ordering::SeqCst), 1);
    assert!(!hub.is_sampler_running());

    sleep(Duration::from_millis(120)).await;
    assert_eq!(snap_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn sse_stream_emits_telemetry_and_stops_when_dropped() {
    let (collector, _snap_calls, _) = CountingCollector::new();
    let hub = TelemetryHub::new(Box::new(collector), Duration::from_millis(30));
    let app = api::router(Arc::clone(&hub));

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/stream")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hub.active_listeners(), 1);
    assert!(hub.is_sampler_running());

    let mut body = resp.into_body();
    let frame = timeout(Duration::from_millis(300), body.frame())
        .await
        .expect("timed out waiting for SSE frame")
        .expect("SSE stream ended early")
        .expect("SSE frame error");
    let text = String::from_utf8(frame.into_data().unwrap().to_vec()).unwrap();
    assert!(
        text.contains("event: telemetry"),
        "unexpected SSE frame: {text}"
    );
    assert!(
        text.contains("timestamp_unix_ms"),
        "unexpected SSE frame: {text}"
    );

    drop(body);
    assert_eq!(hub.active_listeners(), 0);
    assert!(!hub.is_sampler_running());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn live_linux_collector_and_processes_endpoint_work_without_root() {
    let hub = TelemetryHub::new(
        Box::new(LinuxCollector::new(10, false)),
        Duration::from_secs(1),
    );
    let app = api::router(Arc::clone(&hub));

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/system")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let sys: SystemInfo = serde_json::from_slice(&body).unwrap();
    assert!(sys.cpu_cores > 0);
    assert!(sys.total_memory_bytes > 0);

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/processes?sort=mem&limit=5")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let procs: Vec<ProcessInfo> = serde_json::from_slice(&body).unwrap();
    assert!(!procs.is_empty());
    assert!(procs.len() <= 5);
    for pair in procs.windows(2) {
        assert!(pair[0].memory_rss_bytes >= pair[1].memory_rss_bytes);
    }
    assert!(!hub.is_sampler_running());
}

#[tokio::test]
async fn max_listeners_enforced_and_recovers_after_drop() {
    let (collector, _, _) = CountingCollector::new();
    let hub = TelemetryHub::with_max_listeners(Box::new(collector), Duration::from_millis(50), 2);
    let app = api::router(Arc::clone(&hub));

    let resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stream")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    assert_eq!(hub.active_listeners(), 1);

    let resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stream")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(hub.active_listeners(), 2);

    let resp3 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stream")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp3.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(hub.active_listeners(), 2);
    assert!(matches!(hub.subscribe(), Err(TooManyListeners)));

    drop(resp1);
    assert_eq!(hub.active_listeners(), 1);

    let resp4 = app
        .oneshot(
            Request::builder()
                .uri("/api/stream")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp4.status(), StatusCode::OK);
    assert_eq!(hub.active_listeners(), 2);

    drop(resp2);
    drop(resp4);
    assert_eq!(hub.active_listeners(), 0);
    assert!(!hub.is_sampler_running());
}

#[tokio::test]
async fn cors_disabled_by_default_and_opt_in_allowlist_with_security_headers() {
    let (collector, _, _) = CountingCollector::new();
    let hub = TelemetryHub::new(Box::new(collector), Duration::from_millis(50));

    let default_app = api::router(Arc::clone(&hub));
    let resp = default_app
        .oneshot(
            Request::builder()
                .uri("/api/health")
                .header(header::HOST, "127.0.0.1:9100")
                .header(header::ORIGIN, "https://dashboard.local")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(
        resp.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );

    let cors_app = api::router_with_cors(hub, vec!["https://dashboard.local".to_string()]);

    let allowed = cors_app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/health")
                .header(header::HOST, "127.0.0.1:9100")
                .header(header::ORIGIN, "https://dashboard.local")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
    assert_eq!(
        allowed
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("https://dashboard.local")
    );
    assert_eq!(
        allowed
            .headers()
            .get(header::VARY)
            .and_then(|v| v.to_str().ok()),
        Some("Origin")
    );
    assert_eq!(
        allowed
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        allowed
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let preflight = cors_app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/api/health")
                .header(header::HOST, "127.0.0.1:9100")
                .header(header::ORIGIN, "https://dashboard.local")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        preflight
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .and_then(|v| v.to_str().ok()),
        Some("https://dashboard.local")
    );
    assert_eq!(
        preflight
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .and_then(|v| v.to_str().ok()),
        Some("GET, OPTIONS")
    );

    let disallowed = cors_app
        .oneshot(
            Request::builder()
                .uri("/api/health")
                .header(header::HOST, "127.0.0.1:9100")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(disallowed.status(), StatusCode::OK);
    assert!(
        disallowed
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .is_none()
    );
}

#[tokio::test]
async fn websocket_origin_cswsh_protection() {
    let (collector, _, _) = CountingCollector::new();
    let hub = TelemetryHub::new(Box::new(collector), Duration::from_millis(50));
    let app = api::router_with_cors(hub, vec!["https://dashboard.local".to_string()]);

    let ws_req = |origin: Option<&str>| {
        let mut builder = Request::builder()
            .uri("/api/ws")
            .header(header::HOST, "127.0.0.1:9100")
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==");
        if let Some(o) = origin {
            builder = builder.header(header::ORIGIN, o);
        }
        builder.body(Body::empty()).unwrap()
    };

    let evil = app
        .clone()
        .oneshot(ws_req(Some("https://evil.example")))
        .await
        .unwrap();
    assert_eq!(evil.status(), StatusCode::FORBIDDEN);

    let same_origin = app
        .clone()
        .oneshot(ws_req(Some("http://127.0.0.1:9100")))
        .await
        .unwrap();
    assert_ne!(same_origin.status(), StatusCode::FORBIDDEN);

    let allowlisted = app
        .clone()
        .oneshot(ws_req(Some("https://dashboard.local")))
        .await
        .unwrap();
    assert_ne!(allowlisted.status(), StatusCode::FORBIDDEN);

    let cli = app.oneshot(ws_req(None)).await.unwrap();
    assert_ne!(cli.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn on_demand_snapshot_caches_within_interval_without_starting_sampler() {
    let (collector, snap_calls, _) = CountingCollector::new();
    let hub = TelemetryHub::new(Box::new(collector), Duration::from_millis(200));
    let app = api::router(Arc::clone(&hub));

    let resp1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/snapshot")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp1.status(), StatusCode::OK);
    let snap1: TelemetrySnapshot =
        serde_json::from_slice(&resp1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(snap1.timestamp_unix_ms, 1000);
    assert_eq!(snap_calls.load(Ordering::SeqCst), 1);
    assert!(!hub.is_sampler_running());

    let resp2 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/snapshot")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp2.status(), StatusCode::OK);
    let snap2: TelemetrySnapshot =
        serde_json::from_slice(&resp2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(snap2.timestamp_unix_ms, 1000);
    assert_eq!(snap_calls.load(Ordering::SeqCst), 1);
    assert!(!hub.is_sampler_running());

    sleep(Duration::from_millis(230)).await;
    let resp3 = app
        .oneshot(
            Request::builder()
                .uri("/api/snapshot")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp3.status(), StatusCode::OK);
    let snap3: TelemetrySnapshot =
        serde_json::from_slice(&resp3.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(snap3.timestamp_unix_ms, 2000);
    assert_eq!(snap_calls.load(Ordering::SeqCst), 2);
    assert!(!hub.is_sampler_running());
}

struct SlowCountingCollector {
    snapshot_calls: Arc<AtomicUsize>,
    delay: Duration,
}

impl TelemetryCollector for SlowCountingCollector {
    fn collect_system_info(&self) -> SystemInfo {
        SystemInfo::default()
    }

    fn collect_snapshot(&mut self) -> TelemetrySnapshot {
        std::thread::sleep(self.delay);
        let n = self.snapshot_calls.fetch_add(1, Ordering::SeqCst) + 1;
        TelemetrySnapshot {
            timestamp_unix_ms: n as u64 * 1000,
            ..TelemetrySnapshot::default()
        }
    }
}

#[test]
fn concurrent_snapshot_frame_coalesces_after_cache_expiry() {
    let snapshot_calls = Arc::new(AtomicUsize::new(0));
    let hub = TelemetryHub::new(
        Box::new(SlowCountingCollector {
            snapshot_calls: Arc::clone(&snapshot_calls),
            delay: Duration::from_millis(80),
        }),
        Duration::from_millis(100),
    );

    let first = hub.snapshot_frame();
    assert_eq!(first.snapshot.timestamp_unix_ms, 1000);
    assert_eq!(snapshot_calls.load(Ordering::SeqCst), 1);

    std::thread::sleep(Duration::from_millis(120));

    let threads = 8;
    let barrier = Barrier::new(threads);
    let frames: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    hub.snapshot_frame()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });

    assert_eq!(snapshot_calls.load(Ordering::SeqCst), 2);
    for frame in &frames {
        assert_eq!(frame.snapshot.timestamp_unix_ms, 2000);
    }
}

#[tokio::test]
async fn graceful_shutdown_promptly_ends_active_sse_stream() {
    let (collector, _, _) = CountingCollector::new();
    let hub = TelemetryHub::new(Box::new(collector), Duration::from_secs(10));
    let app = api::router(Arc::clone(&hub));

    let resp = app
        .oneshot(
            Request::builder()
                .uri("/api/stream")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(hub.active_listeners(), 1);

    let mut body = resp.into_body();
    let first = timeout(Duration::from_millis(300), body.frame())
        .await
        .expect("timed out waiting for initial SSE frame")
        .expect("SSE stream ended before first frame")
        .expect("SSE frame error");
    assert!(first.is_data());

    hub.shutdown();

    let ended = timeout(Duration::from_millis(200), body.frame())
        .await
        .expect("SSE stream did not terminate promptly after hub.shutdown()");
    assert!(
        ended.is_none(),
        "expected SSE stream to close after shutdown"
    );

    drop(body);
    assert_eq!(hub.active_listeners(), 0);
    assert!(!hub.is_sampler_running());
    assert!(matches!(hub.subscribe(), Err(TooManyListeners)));
}

#[tokio::test]
async fn host_header_validation_allows_loopback_bind_and_allowed_hosts() {
    let (collector, _, _) = CountingCollector::new();
    let hub = TelemetryHub::new(Box::new(collector), Duration::from_millis(50));
    let app = api::router_with_security(
        Arc::clone(&hub),
        Vec::new(),
        "192.168.1.50".parse::<IpAddr>().unwrap(),
        vec![
            "pi.example.com".to_string(),
            "proxy.example.com:8443".to_string(),
            "[2001:0db8::1]".to_string(),
        ],
    );

    assert_eq!(
        request_status(&app, "/api/health", None, None).await,
        StatusCode::BAD_REQUEST
    );
    let duplicate_host = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/health")
                .header(header::HOST, "127.0.0.1:9100")
                .header(header::HOST, "evil.example:9100")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(duplicate_host.status(), StatusCode::BAD_REQUEST);

    for malformed in [
        "",
        "bad host",
        "localhost:abc",
        "localhost:0",
        "localhost:70000",
        "[::1",
        "[not-ipv6]",
        "http://localhost",
    ] {
        assert_eq!(
            request_status(&app, "/api/health", Some(malformed), None).await,
            StatusCode::BAD_REQUEST,
            "expected 400 for malformed Host '{malformed}'"
        );
    }

    for forbidden in [
        "evil.example:9100",
        "192.168.1.51:9100",
        "pi.example.com.evil.com",
        "proxy.example.com:9101",
        "proxy.example.com",
        "[2001:db8::2]",
    ] {
        assert_eq!(
            request_status(&app, "/api/health", Some(forbidden), None).await,
            StatusCode::FORBIDDEN,
            "expected 403 for disallowed Host '{forbidden}'"
        );
    }

    for allowed in [
        "127.0.0.1:9100",
        "localhost",
        "localhost:9100",
        "LOCALHOST:9100",
        "[::1]:9100",
        "[::1]",
        "[0:0:0:0:0:0:0:1]:9100",
        "192.168.1.50:9100",
        "192.168.1.50",
        "pi.example.com",
        "pi.example.com:1234",
        "proxy.example.com:8443",
        "[2001:db8::1]",
        "[2001:0db8:0:0:0:0:0:1]:9100",
    ] {
        assert_eq!(
            request_status(&app, "/api/health", Some(allowed), None).await,
            StatusCode::OK,
            "expected 200 for allowed Host '{allowed}'"
        );
    }

    let wildcard_app = api::router_with_security(
        Arc::clone(&hub),
        Vec::new(),
        "0.0.0.0".parse::<IpAddr>().unwrap(),
        Vec::new(),
    );
    assert_eq!(
        request_status(&wildcard_app, "/api/health", Some("0.0.0.0:9100"), None).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        request_status(&wildcard_app, "/api/health", Some("127.0.0.1:9100"), None).await,
        StatusCode::OK
    );
}

#[tokio::test]
async fn stream_and_data_endpoints_reject_disallowed_origins() {
    let (collector, snap_calls, _) = CountingCollector::new();
    let hub = TelemetryHub::new(Box::new(collector), Duration::from_millis(30));
    let app = api::router_with_cors(
        Arc::clone(&hub),
        vec!["https://dashboard.local".to_string()],
    );

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/stream")
                .header(header::HOST, "127.0.0.1:9100")
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(hub.active_listeners(), 0);
    assert!(!hub.is_sampler_running());
    sleep(Duration::from_millis(80)).await;
    assert_eq!(snap_calls.load(Ordering::SeqCst), 0);
    assert!(!hub.is_sampler_running());

    for path in ["/api/snapshot", "/api/processes"] {
        assert_eq!(
            request_status(
                &app,
                path,
                Some("127.0.0.1:9100"),
                Some("https://evil.example")
            )
            .await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request_status(&app, path, Some("127.0.0.1:9100"), Some("null")).await,
            StatusCode::FORBIDDEN
        );
    }
    assert_eq!(snap_calls.load(Ordering::SeqCst), 0);

    for path in ["/api/snapshot", "/api/processes"] {
        assert_eq!(
            request_status(
                &app,
                path,
                Some("127.0.0.1:9100"),
                Some("http://127.0.0.1:9100")
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(
            request_status(
                &app,
                path,
                Some("127.0.0.1:9100"),
                Some("https://dashboard.local")
            )
            .await,
            StatusCode::OK
        );
        assert_eq!(
            request_status(&app, path, Some("127.0.0.1:9100"), None).await,
            StatusCode::OK
        );
    }

    for origin in [
        Some("http://127.0.0.1:9100"),
        Some("https://dashboard.local"),
        None,
    ] {
        let resp = app
            .clone()
            .oneshot({
                let mut builder = Request::builder()
                    .uri("/api/stream")
                    .header(header::HOST, "127.0.0.1:9100");
                if let Some(origin) = origin {
                    builder = builder.header(header::ORIGIN, origin);
                }
                builder.body(Body::empty()).unwrap()
            })
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(hub.active_listeners(), 1);
        drop(resp);
        assert_eq!(hub.active_listeners(), 0);
        assert!(!hub.is_sampler_running());
    }
}

struct SlowBlockingCollector {
    snapshot_calls: Arc<AtomicUsize>,
    system_calls: Arc<AtomicUsize>,
    snapshot_delay: Duration,
    system_delay: Duration,
}

impl TelemetryCollector for SlowBlockingCollector {
    fn collect_system_info(&self) -> SystemInfo {
        std::thread::sleep(self.system_delay);
        self.system_calls.fetch_add(1, Ordering::SeqCst);
        SystemInfo {
            hostname: Some("slow-pi".to_string()),
            ..SystemInfo::default()
        }
    }

    fn collect_snapshot(&mut self) -> TelemetrySnapshot {
        std::thread::sleep(self.snapshot_delay);
        let n = self.snapshot_calls.fetch_add(1, Ordering::SeqCst) + 1;
        TelemetrySnapshot {
            timestamp_unix_ms: n as u64 * 1000,
            ..TelemetrySnapshot::default()
        }
    }
}

#[tokio::test]
async fn slow_blocking_snapshot_does_not_block_health() {
    let snapshot_calls = Arc::new(AtomicUsize::new(0));
    let system_calls = Arc::new(AtomicUsize::new(0));
    let hub = TelemetryHub::new(
        Box::new(SlowBlockingCollector {
            snapshot_calls: Arc::clone(&snapshot_calls),
            system_calls,
            snapshot_delay: Duration::from_millis(400),
            system_delay: Duration::from_millis(400),
        }),
        Duration::from_secs(10),
    );
    let app = api::router(Arc::clone(&hub));

    let snapshot_task = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .uri("/api/snapshot")
                    .header(header::HOST, "127.0.0.1:9100")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    });

    sleep(Duration::from_millis(30)).await;

    let started = std::time::Instant::now();
    let health = timeout(
        Duration::from_millis(200),
        app.oneshot(
            Request::builder()
                .uri("/api/health")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await
    .expect("health request blocked behind slow snapshot collection")
    .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert!(started.elapsed() < Duration::from_millis(200));

    let snapshot_resp = timeout(Duration::from_secs(2), snapshot_task)
        .await
        .expect("snapshot request did not complete")
        .unwrap();
    assert_eq!(snapshot_resp.status(), StatusCode::OK);
    let snap: TelemetrySnapshot = serde_json::from_slice(
        &snapshot_resp
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes(),
    )
    .unwrap();
    assert_eq!(snap.timestamp_unix_ms, 1000);
    assert_eq!(snapshot_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn slow_blocking_system_info_does_not_block_health() {
    let snapshot_calls = Arc::new(AtomicUsize::new(0));
    let system_calls = Arc::new(AtomicUsize::new(0));
    let hub = TelemetryHub::new(
        Box::new(SlowBlockingCollector {
            snapshot_calls,
            system_calls: Arc::clone(&system_calls),
            snapshot_delay: Duration::from_millis(400),
            system_delay: Duration::from_millis(400),
        }),
        Duration::from_secs(10),
    );
    let app = api::router(Arc::clone(&hub));

    let system_task = tokio::spawn({
        let app = app.clone();
        async move {
            app.oneshot(
                Request::builder()
                    .uri("/api/system")
                    .header(header::HOST, "127.0.0.1:9100")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
        }
    });

    sleep(Duration::from_millis(30)).await;

    let started = std::time::Instant::now();
    let health = timeout(
        Duration::from_millis(200),
        app.oneshot(
            Request::builder()
                .uri("/api/health")
                .header(header::HOST, "127.0.0.1:9100")
                .body(Body::empty())
                .unwrap(),
        ),
    )
    .await
    .expect("health request blocked behind slow system info collection")
    .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    assert!(started.elapsed() < Duration::from_millis(200));

    let system_resp = timeout(Duration::from_secs(2), system_task)
        .await
        .expect("system request did not complete")
        .unwrap();
    assert_eq!(system_resp.status(), StatusCode::OK);
    let sys: SystemInfo =
        serde_json::from_slice(&system_resp.into_body().collect().await.unwrap().to_bytes())
            .unwrap();
    assert_eq!(sys.hostname.as_deref(), Some("slow-pi"));
    assert_eq!(system_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn concurrent_async_snapshot_requests_coalesce() {
    let snapshot_calls = Arc::new(AtomicUsize::new(0));
    let hub = TelemetryHub::new(
        Box::new(SlowCountingCollector {
            snapshot_calls: Arc::clone(&snapshot_calls),
            delay: Duration::from_millis(80),
        }),
        Duration::from_millis(100),
    );

    let first = hub.snapshot_frame_async().await;
    assert_eq!(first.snapshot.timestamp_unix_ms, 1000);
    assert_eq!(snapshot_calls.load(Ordering::SeqCst), 1);

    sleep(Duration::from_millis(120)).await;

    let handles: Vec<_> = (0..8)
        .map(|_| {
            let hub = Arc::clone(&hub);
            tokio::spawn(async move { hub.snapshot_frame_async().await })
        })
        .collect();
    let mut frames = Vec::new();
    for handle in handles {
        frames.push(handle.await.unwrap());
    }

    assert_eq!(snapshot_calls.load(Ordering::SeqCst), 2);
    for frame in &frames {
        assert_eq!(frame.snapshot.timestamp_unix_ms, 2000);
    }
}
