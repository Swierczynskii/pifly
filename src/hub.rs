use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::Utf8Bytes;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{self, MissedTickBehavior};

use crate::collector::TelemetryCollector;
use crate::model::{SystemInfo, TelemetrySnapshot};
use crate::{log_debug, log_info};

pub const DEFAULT_MAX_LISTENERS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooManyListeners;

impl fmt::Display for TooManyListeners {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("maximum telemetry listeners reached")
    }
}

impl std::error::Error for TooManyListeners {}

#[derive(Debug, Clone)]
pub struct TelemetryFrame {
    pub snapshot: Arc<TelemetrySnapshot>,
    pub json: Utf8Bytes,
}

impl TelemetryFrame {
    fn from_snapshot(snapshot: TelemetrySnapshot) -> Self {
        let json = serde_json::to_string(&snapshot).unwrap_or_else(|_| "{}".to_string());
        Self {
            snapshot: Arc::new(snapshot),
            json: Utf8Bytes::from(json),
        }
    }
}

struct HubState {
    active_listeners: usize,
    shutting_down: bool,
    sampler_gen: u64,
    sampler_handle: Option<JoinHandle<()>>,
    latest: Option<(Instant, TelemetryFrame)>,
}

pub struct TelemetryHub {
    collector: Mutex<Box<dyn TelemetryCollector>>,
    interval: Duration,
    max_listeners: usize,
    tx: watch::Sender<Option<TelemetryFrame>>,
    shutdown_tx: watch::Sender<bool>,
    state: Mutex<HubState>,
}

impl TelemetryHub {
    pub fn new(collector: Box<dyn TelemetryCollector>, interval: Duration) -> Arc<Self> {
        Self::with_max_listeners(collector, interval, DEFAULT_MAX_LISTENERS)
    }

    pub fn with_max_listeners(
        collector: Box<dyn TelemetryCollector>,
        interval: Duration,
        max_listeners: usize,
    ) -> Arc<Self> {
        let (tx, _rx) = watch::channel(None);
        let (shutdown_tx, _shutdown_rx) = watch::channel(false);
        Arc::new(Self {
            collector: Mutex::new(collector),
            interval,
            max_listeners: max_listeners.max(1),
            tx,
            shutdown_tx,
            state: Mutex::new(HubState {
                active_listeners: 0,
                shutting_down: false,
                sampler_gen: 0,
                sampler_handle: None,
                latest: None,
            }),
        })
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub fn max_listeners(&self) -> usize {
        self.max_listeners
    }

    pub fn active_listeners(&self) -> usize {
        self.state
            .lock()
            .expect("hub state lock poisoned")
            .active_listeners
    }

    pub fn is_sampler_running(&self) -> bool {
        self.state
            .lock()
            .expect("hub state lock poisoned")
            .sampler_handle
            .is_some()
    }

    pub fn shutdown(&self) {
        let mut state = self.state.lock().expect("hub state lock poisoned");
        if state.shutting_down {
            return;
        }
        state.shutting_down = true;
        state.sampler_gen = state.sampler_gen.wrapping_add(1);
        if let Some(handle) = state.sampler_handle.take() {
            handle.abort();
        }
        let _ = self.shutdown_tx.send_replace(true);
        log_info!("telemetry hub shutting down");
    }

    pub fn subscribe(self: &Arc<Self>) -> Result<Subscription, TooManyListeners> {
        let mut state = self.state.lock().expect("hub state lock poisoned");
        if state.shutting_down || state.active_listeners >= self.max_listeners {
            return Err(TooManyListeners);
        }

        let rx = self.tx.subscribe();
        let shutdown_rx = self.shutdown_tx.subscribe();

        let fresh = state.latest.as_ref().and_then(|(captured_at, frame)| {
            let elapsed = captured_at.elapsed();
            if elapsed <= self.interval {
                Some((elapsed, frame.clone()))
            } else {
                None
            }
        });

        state.active_listeners += 1;
        let count = state.active_listeners;
        let initial = fresh.as_ref().map(|(_, frame)| frame.clone());

        if count == 1 {
            state.sampler_gen = state.sampler_gen.wrapping_add(1);
            let generation = state.sampler_gen;
            let initial_delay = fresh
                .as_ref()
                .map(|(elapsed, _)| self.interval.saturating_sub(*elapsed))
                .unwrap_or(Duration::ZERO);
            let hub_clone = Arc::clone(self);
            let handle = tokio::spawn(async move {
                run_sampler(hub_clone, generation, initial_delay).await;
            });
            state.sampler_handle = Some(handle);
            log_info!(
                "first listener connected; started telemetry sampler (interval_ms={})",
                self.interval.as_millis()
            );
        } else {
            log_debug!("listener connected (active_listeners={count})");
        }

        Ok(Subscription {
            hub: Arc::clone(self),
            rx,
            shutdown_rx,
            initial,
        })
    }

    pub fn system_info(&self) -> SystemInfo {
        let guard = self.collector.lock().expect("collector lock poisoned");
        guard.collect_system_info()
    }

    pub async fn system_info_async(self: &Arc<Self>) -> SystemInfo {
        let hub = Arc::clone(self);
        tokio::task::spawn_blocking(move || hub.system_info())
            .await
            .expect("system info collector task failed")
    }

    pub fn snapshot_frame(&self) -> TelemetryFrame {
        if let Some(frame) = self.fresh_frame() {
            return frame;
        }

        let mut guard = self.collector.lock().expect("collector lock poisoned");
        if let Some(frame) = self.fresh_frame() {
            return frame;
        }
        let frame = TelemetryFrame::from_snapshot(guard.collect_snapshot());
        {
            let mut state = self.state.lock().expect("hub state lock poisoned");
            state.latest = Some((Instant::now(), frame.clone()));
        }
        frame
    }

    pub async fn snapshot_frame_async(self: &Arc<Self>) -> TelemetryFrame {
        if let Some(frame) = self.fresh_frame() {
            return frame;
        }
        let hub = Arc::clone(self);
        tokio::task::spawn_blocking(move || hub.snapshot_frame())
            .await
            .expect("snapshot collector task failed")
    }

    fn fresh_frame(&self) -> Option<TelemetryFrame> {
        let state = self.state.lock().expect("hub state lock poisoned");
        let (captured_at, frame) = state.latest.as_ref()?;
        if captured_at.elapsed() <= self.interval {
            Some(frame.clone())
        } else {
            None
        }
    }

    pub fn snapshot(&self) -> Arc<TelemetrySnapshot> {
        self.snapshot_frame().snapshot
    }

    pub async fn snapshot_async(self: &Arc<Self>) -> Arc<TelemetrySnapshot> {
        self.snapshot_frame_async().await.snapshot
    }

    fn collect_and_publish_frame(&self, generation: u64) {
        let mut guard = self.collector.lock().expect("collector lock poisoned");
        let snapshot = guard.collect_snapshot();
        let frame = TelemetryFrame::from_snapshot(snapshot);
        let mut state = self.state.lock().expect("hub state lock poisoned");
        if state.shutting_down || state.active_listeners == 0 || state.sampler_gen != generation {
            return;
        }
        state.latest = Some((Instant::now(), frame.clone()));
        let _ = self.tx.send_replace(Some(frame));
    }

    async fn collect_and_publish_frame_async(self: &Arc<Self>, generation: u64) {
        let hub = Arc::clone(self);
        tokio::task::spawn_blocking(move || hub.collect_and_publish_frame(generation))
            .await
            .expect("frame collector task failed");
    }

    fn release_listener(&self) {
        let mut state = self.state.lock().expect("hub state lock poisoned");
        state.active_listeners = state.active_listeners.saturating_sub(1);

        if state.active_listeners == 0 {
            state.sampler_gen = state.sampler_gen.wrapping_add(1);
            if let Some(handle) = state.sampler_handle.take() {
                handle.abort();
                log_info!("last listener disconnected; stopped telemetry sampler");
            }
        } else {
            log_debug!(
                "listener disconnected (active_listeners={})",
                state.active_listeners
            );
        }
    }
}

async fn run_sampler(hub: Arc<TelemetryHub>, generation: u64, initial_delay: Duration) {
    let mut shutdown_rx = hub.shutdown_tx.subscribe();
    if *shutdown_rx.borrow() {
        return;
    }

    let start = time::Instant::now() + initial_delay;
    let mut ticker = time::interval_at(start, hub.interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = ticker.tick() => {
                {
                    let state = hub.state.lock().expect("hub state lock poisoned");
                    if state.shutting_down
                        || state.active_listeners == 0
                        || state.sampler_gen != generation
                    {
                        break;
                    }
                }

                hub.collect_and_publish_frame_async(generation).await;
            }
        }
    }
}

pub struct Subscription {
    hub: Arc<TelemetryHub>,
    rx: watch::Receiver<Option<TelemetryFrame>>,
    shutdown_rx: watch::Receiver<bool>,
    initial: Option<TelemetryFrame>,
}

impl Subscription {
    pub async fn next_frame(&mut self) -> Option<TelemetryFrame> {
        if *self.shutdown_rx.borrow() {
            return None;
        }

        if let Some(frame) = self.initial.take() {
            return Some(frame);
        }

        loop {
            tokio::select! {
                biased;
                res = self.shutdown_rx.changed() => {
                    if res.is_err() || *self.shutdown_rx.borrow() {
                        return None;
                    }
                }
                res = self.rx.changed() => {
                    if res.is_err() {
                        return None;
                    }
                    if let Some(frame) = self.rx.borrow_and_update().clone() {
                        return Some(frame);
                    }
                }
            }
        }
    }

    pub async fn next(&mut self) -> Option<Arc<TelemetrySnapshot>> {
        self.next_frame().await.map(|f| f.snapshot)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.release_listener();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::model::ProcessInfo;

    struct OrderingCollector {
        calls: Arc<AtomicUsize>,
        barrier: Arc<Barrier>,
        large_name: String,
    }

    impl TelemetryCollector for OrderingCollector {
        fn collect_system_info(&self) -> SystemInfo {
            SystemInfo::default()
        }

        fn collect_snapshot(&mut self) -> TelemetrySnapshot {
            let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
            if call == 1 {
                self.barrier.wait();
                let processes = (0..4000)
                    .map(|pid| ProcessInfo {
                        pid,
                        name: self.large_name.clone(),
                        state: "S".to_string(),
                        cpu_percent: 0.0,
                        gpu_percent: None,
                        memory_rss_bytes: 0,
                        threads: 1,
                    })
                    .collect();
                TelemetrySnapshot {
                    timestamp_unix_ms: 1000,
                    processes,
                    ..TelemetrySnapshot::default()
                }
            } else {
                TelemetrySnapshot {
                    timestamp_unix_ms: 2000,
                    ..TelemetrySnapshot::default()
                }
            }
        }
    }

    #[test]
    fn sampler_publish_does_not_overwrite_newer_snapshot_frame() {
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(2));
        let hub = TelemetryHub::new(
            Box::new(OrderingCollector {
                calls: Arc::clone(&calls),
                barrier: Arc::clone(&barrier),
                large_name: "x".repeat(1024),
            }),
            Duration::ZERO,
        );
        {
            let mut state = hub.state.lock().expect("hub state lock poisoned");
            state.active_listeners = 1;
        }

        std::thread::scope(|scope| {
            let sampler = {
                let hub = Arc::clone(&hub);
                scope.spawn(move || hub.collect_and_publish_frame(0))
            };
            let snapshot = {
                let hub = Arc::clone(&hub);
                scope.spawn(move || {
                    barrier.wait();
                    hub.snapshot_frame().snapshot
                })
            };
            sampler.join().unwrap();
            let snapshot = snapshot.join().unwrap();
            assert_eq!(snapshot.timestamp_unix_ms, 2000);
        });

        let state = hub.state.lock().expect("hub state lock poisoned");
        let (_, frame) = state.latest.as_ref().expect("latest frame missing");
        assert_eq!(frame.snapshot.timestamp_unix_ms, 2000);
    }
}
