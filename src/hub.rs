use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{self, MissedTickBehavior};
use tracing::{debug, info};

use crate::collector::TelemetryCollector;
use crate::model::{SystemInfo, TelemetrySnapshot};

const BROADCAST_CAPACITY: usize = 16;

struct HubState {
    active_listeners: usize,
    stop_tx: Option<oneshot::Sender<()>>,
    sampler_handle: Option<JoinHandle<()>>,
    latest: Option<(Instant, Arc<TelemetrySnapshot>)>,
}

/// On-demand telemetry hub.
///
/// When `active_listeners == 0`, no background timer or collector task runs.
/// The first streaming subscriber starts a single shared sampler loop; when
/// the last subscriber drops, the sampler stops immediately.
pub struct TelemetryHub {
    collector: Arc<Mutex<Box<dyn TelemetryCollector>>>,
    interval: Duration,
    tx: broadcast::Sender<Arc<TelemetrySnapshot>>,
    state: Mutex<HubState>,
}

impl TelemetryHub {
    pub fn new(collector: Box<dyn TelemetryCollector>, interval: Duration) -> Arc<Self> {
        let (tx, _rx) = broadcast::channel(BROADCAST_CAPACITY);
        Arc::new(Self {
            collector: Arc::new(Mutex::new(collector)),
            interval,
            tx,
            state: Mutex::new(HubState {
                active_listeners: 0,
                stop_tx: None,
                sampler_handle: None,
                latest: None,
            }),
        })
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub fn active_listeners(&self) -> usize {
        self.state.lock().expect("hub state lock poisoned").active_listeners
    }

    pub fn is_sampler_running(&self) -> bool {
        self.state
            .lock()
            .expect("hub state lock poisoned")
            .sampler_handle
            .is_some()
    }

    /// Subscribe to the live telemetry stream.
    ///
    /// Starts the background sampler if this is the first active listener.
    /// Dropping the returned [`Subscription`] automatically unsubscribes and
    /// stops the sampler when the listener count returns to zero.
    pub fn subscribe(self: &Arc<Self>) -> Subscription {
        let rx = self.tx.subscribe();
        let initial;

        {
            let mut state = self.state.lock().expect("hub state lock poisoned");
            state.active_listeners += 1;
            let count = state.active_listeners;

            if count == 1 {
                let (stop_tx, stop_rx) = oneshot::channel();
                let hub_clone = Arc::clone(self);
                let handle = tokio::spawn(async move {
                    run_sampler(hub_clone, stop_rx).await;
                });
                state.stop_tx = Some(stop_tx);
                state.sampler_handle = Some(handle);
                initial = None;
                info!(interval_ms = self.interval.as_millis(), "first listener connected; started telemetry sampler");
            } else {
                initial = state.latest.as_ref().map(|(_, snap)| Arc::clone(snap));
                debug!(active_listeners = count, "listener connected");
            }
        }

        Subscription {
            hub: Arc::clone(self),
            rx,
            initial,
        }
    }

    /// Collect static system information on demand.
    pub async fn system_info(&self) -> SystemInfo {
        let collector = Arc::clone(&self.collector);
        tokio::task::spawn_blocking(move || {
            let guard = collector.lock().expect("collector lock poisoned");
            guard.collect_system_info()
        })
        .await
        .expect("system_info task panicked")
    }

    /// Return a telemetry snapshot.
    ///
    /// If the background sampler is active and has a fresh snapshot, returns it
    /// without extra work. Otherwise performs a single on-demand collection
    /// without starting the background sampler.
    pub async fn snapshot(&self) -> Arc<TelemetrySnapshot> {
        {
            let state = self.state.lock().expect("hub state lock poisoned");
            if state.sampler_handle.is_some()
                && let Some((captured_at, snap)) = &state.latest
                && captured_at.elapsed() <= self.interval
            {
                return Arc::clone(snap);
            }
        }

        self.collect_once().await
    }

    async fn collect_once(&self) -> Arc<TelemetrySnapshot> {
        let collector = Arc::clone(&self.collector);
        let snapshot = tokio::task::spawn_blocking(move || {
            let mut guard = collector.lock().expect("collector lock poisoned");
            guard.collect_snapshot()
        })
        .await
        .expect("collect_snapshot task panicked");

        Arc::new(snapshot)
    }

    fn release_listener(&self) {
        let mut state = self.state.lock().expect("hub state lock poisoned");
        state.active_listeners = state.active_listeners.saturating_sub(1);

        if state.active_listeners == 0 {
            if let Some(stop_tx) = state.stop_tx.take() {
                let _ = stop_tx.send(());
            }
            if let Some(handle) = state.sampler_handle.take() {
                handle.abort();
            }
            state.latest = None;
            info!("last listener disconnected; stopped telemetry sampler");
        } else {
            debug!(active_listeners = state.active_listeners, "listener disconnected");
        }
    }
}

async fn run_sampler(hub: Arc<TelemetryHub>, mut stop_rx: oneshot::Receiver<()>) {
    let mut ticker = time::interval(hub.interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = &mut stop_rx => break,
            _ = ticker.tick() => {
                let snapshot = tokio::select! {
                    biased;
                    _ = &mut stop_rx => break,
                    snap = hub.collect_once() => snap,
                };

                {
                    let mut state = hub.state.lock().expect("hub state lock poisoned");
                    if state.active_listeners == 0 {
                        break;
                    }
                    state.latest = Some((Instant::now(), Arc::clone(&snapshot)));
                }

                let _ = hub.tx.send(snapshot);
            }
        }
    }
}

/// RAII handle for a live telemetry subscriber.
pub struct Subscription {
    hub: Arc<TelemetryHub>,
    rx: broadcast::Receiver<Arc<TelemetrySnapshot>>,
    initial: Option<Arc<TelemetrySnapshot>>,
}

impl Subscription {
    /// Wait for the next telemetry snapshot.
    ///
    /// If a slow consumer lags behind, skipped frames are silently dropped and
    /// the latest available snapshot is returned.
    pub async fn next(&mut self) -> Option<Arc<TelemetrySnapshot>> {
        if let Some(snap) = self.initial.take() {
            return Some(snap);
        }

        loop {
            match self.rx.recv().await {
                Ok(snapshot) => return Some(snapshot),
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    debug!(skipped, "telemetry subscriber lagged; skipping older snapshots");
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.hub.release_listener();
    }
}
