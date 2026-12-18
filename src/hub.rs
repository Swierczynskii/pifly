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

/// Error returned by [`TelemetryHub::subscribe`] when the hub is at capacity
/// or shutting down.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooManyListeners;

impl fmt::Display for TooManyListeners {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("maximum telemetry listeners reached")
    }
}

impl std::error::Error for TooManyListeners {}

/// A captured snapshot paired with its pre-serialized JSON payload so multiple
/// streaming clients never serialize the same snapshot twice.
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

/// On-demand telemetry hub.
///
/// When `active_listeners == 0`, no background timer or collector task runs.
/// The first streaming subscriber starts a single shared sampler loop; when
/// the last subscriber drops, the sampler stops immediately.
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

    /// Signal graceful shutdown: stops the sampler and promptly wakes all
    /// active streaming subscribers so connections terminate cleanly.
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

    /// Subscribe to the live telemetry stream.
    ///
    /// Starts the background sampler if this is the first active listener.
    /// Dropping the returned [`Subscription`] automatically unsubscribes and
    /// stops the sampler when the listener count returns to zero.
    pub fn subscribe(self: &Arc<Self>) -> Result<Subscription, TooManyListeners> {
        let mut state = self.state.lock().expect("hub state lock poisoned");
        if state.shutting_down || state.active_listeners >= self.max_listeners {
            return Err(TooManyListeners);
        }

        // Subscribe while holding `state` so `rx` marks the exact current
        // `state.latest` frame as already seen (zero duplicate initial frame race).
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

    /// Collect static system information on demand.
    pub fn system_info(&self) -> SystemInfo {
        let guard = self.collector.lock().expect("collector lock poisoned");
        guard.collect_system_info()
    }

    /// Return a telemetry frame (snapshot + pre-serialized JSON).
    ///
    /// Reuses a fresh cached frame (within `self.interval`) whether produced by
    /// the background sampler or a recent on-demand call. Otherwise performs a
    /// single on-demand collection without starting the background sampler.
    pub fn snapshot_frame(&self) -> TelemetryFrame {
        {
            let state = self.state.lock().expect("hub state lock poisoned");
            if let Some((captured_at, frame)) = &state.latest
                && captured_at.elapsed() <= self.interval
            {
                return frame.clone();
            }
        }

        let frame = self.collect_frame();
        {
            let mut state = self.state.lock().expect("hub state lock poisoned");
            state.latest = Some((Instant::now(), frame.clone()));
        }
        frame
    }

    /// Return a telemetry snapshot.
    pub fn snapshot(&self) -> Arc<TelemetrySnapshot> {
        self.snapshot_frame().snapshot
    }

    fn collect_frame(&self) -> TelemetryFrame {
        let mut guard = self.collector.lock().expect("collector lock poisoned");
        TelemetryFrame::from_snapshot(guard.collect_snapshot())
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

                let frame = hub.collect_frame();

                {
                    let mut state = hub.state.lock().expect("hub state lock poisoned");
                    if state.shutting_down
                        || state.active_listeners == 0
                        || state.sampler_gen != generation
                    {
                        break;
                    }
                    state.latest = Some((Instant::now(), frame.clone()));
                    let _ = hub.tx.send_replace(Some(frame));
                }
            }
        }
    }
}

/// RAII handle for a live telemetry subscriber.
pub struct Subscription {
    hub: Arc<TelemetryHub>,
    rx: watch::Receiver<Option<TelemetryFrame>>,
    shutdown_rx: watch::Receiver<bool>,
    initial: Option<TelemetryFrame>,
}

impl Subscription {
    /// Wait for the next telemetry frame (snapshot + pre-serialized JSON).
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

    /// Wait for the next telemetry snapshot.
    pub async fn next(&mut self) -> Option<Arc<TelemetrySnapshot>> {
        self.next_frame().await.map(|f| f.snapshot)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.release_listener();
    }
}
