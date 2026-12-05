use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use tokio::time::{sleep, timeout};
use tower::ServiceExt;

use rpi_monitor::api;
use rpi_monitor::collector::TelemetryCollector;
use rpi_monitor::collectors::LinuxCollector;
use rpi_monitor::hub::TelemetryHub;
use rpi_monitor::model::{HealthResponse, ProcessInfo, SystemInfo, TelemetrySnapshot};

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

    let mut sub1 = hub.subscribe();
    assert_eq!(hub.active_listeners(), 1);
    assert!(hub.is_sampler_running());

    let first = timeout(Duration::from_millis(200), sub1.next())
        .await
        .expect("timed out waiting for first snapshot")
        .expect("stream closed unexpectedly");
    assert_eq!(first.timestamp_unix_ms, 1000);

    // Second subscriber shares the same sampler and receives the cached latest immediately.
    let mut sub2 = hub.subscribe();
    assert_eq!(hub.active_listeners(), 2);
    let second_initial = timeout(Duration::from_millis(200), sub2.next())
        .await
        .expect("timed out waiting for second subscriber")
        .expect("stream closed unexpectedly");
    assert_eq!(second_initial.timestamp_unix_ms, first.timestamp_unix_ms);

    // Drop first subscriber — sampler must keep running for sub2.
    drop(sub1);
    assert_eq!(hub.active_listeners(), 1);
    assert!(hub.is_sampler_running());

    let next_for_sub2 = timeout(Duration::from_millis(200), sub2.next())
        .await
        .expect("timed out waiting for next tick")
        .expect("stream closed unexpectedly");
    assert!(next_for_sub2.timestamp_unix_ms > first.timestamp_unix_ms);

    // Drop last subscriber — sampler must stop immediately.
    drop(sub2);
    assert_eq!(hub.active_listeners(), 0);
    assert!(!hub.is_sampler_running());

    // Give any in-flight work a brief moment to settle, then verify zero further ticks.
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

    // GET /api/health
    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/api/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let health: HealthResponse = serde_json::from_slice(&body).unwrap();
    assert_eq!(health.status, "ok");
    assert_eq!(health.active_listeners, 0);
    assert!(!health.sampler_running);
    assert_eq!(health.interval_ms, 50);

    // GET /api/system
    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/api/system").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let sys: SystemInfo = serde_json::from_slice(&body).unwrap();
    assert_eq!(sys.hostname.as_deref(), Some("pi-test"));
    assert_eq!(sys_calls.load(Ordering::SeqCst), 1);

    // GET /api/snapshot (on-demand, must not start background sampler)
    let resp = app
        .oneshot(Request::builder().uri("/api/snapshot").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let snap: TelemetrySnapshot = serde_json::from_slice(&body).unwrap();
    assert_eq!(snap.timestamp_unix_ms, 1000);
    assert_eq!(snap_calls.load(Ordering::SeqCst), 1);
    assert!(!hub.is_sampler_running());

    // Wait and ensure no background ticks happened.
    sleep(Duration::from_millis(120)).await;
    assert_eq!(snap_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn sse_stream_emits_telemetry_and_stops_when_dropped() {
    let (collector, _snap_calls, _) = CountingCollector::new();
    let hub = TelemetryHub::new(Box::new(collector), Duration::from_millis(30));
    let app = api::router(Arc::clone(&hub));

    let resp = app
        .oneshot(Request::builder().uri("/api/stream").body(Body::empty()).unwrap())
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
    assert!(text.contains("event: telemetry"), "unexpected SSE frame: {text}");
    assert!(text.contains("timestamp_unix_ms"), "unexpected SSE frame: {text}");

    drop(body);
    assert_eq!(hub.active_listeners(), 0);
    assert!(!hub.is_sampler_running());
}

#[tokio::test]
async fn live_linux_collector_and_processes_endpoint_work_without_root() {
    let hub = TelemetryHub::new(Box::new(LinuxCollector::new(10, false)), Duration::from_secs(1));
    let app = api::router(Arc::clone(&hub));

    let resp = app
        .clone()
        .oneshot(Request::builder().uri("/api/system").body(Body::empty()).unwrap())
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
