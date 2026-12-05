use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use tower_http::cors::CorsLayer;
use tower_http::trace::TraceLayer;
use tracing::{debug, warn};

use crate::hub::TelemetryHub;
use crate::model::{HealthResponse, ProcessInfo, SystemInfo, TelemetrySnapshot};

pub fn router(hub: Arc<TelemetryHub>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/system", get(system_info))
        .route("/api/snapshot", get(snapshot))
        .route("/api/processes", get(processes))
        .route("/api/ws", get(ws_handler))
        .route("/api/stream", get(sse_handler))
        .layer(CorsLayer::permissive())
        .layer(TraceLayer::new_for_http())
        .with_state(hub)
}

async fn health(State(hub): State<Arc<TelemetryHub>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        active_listeners: hub.active_listeners(),
        sampler_running: hub.is_sampler_running(),
        interval_ms: hub.interval().as_millis() as u64,
    })
}

async fn system_info(State(hub): State<Arc<TelemetryHub>>) -> Json<SystemInfo> {
    Json(hub.system_info().await)
}

async fn snapshot(State(hub): State<Arc<TelemetryHub>>) -> Json<TelemetrySnapshot> {
    let snap = hub.snapshot().await;
    Json((*snap).clone())
}

#[derive(Debug, Deserialize)]
struct ProcessQuery {
    sort: Option<String>,
    limit: Option<usize>,
}

async fn processes(
    State(hub): State<Arc<TelemetryHub>>,
    Query(query): Query<ProcessQuery>,
) -> Json<Vec<ProcessInfo>> {
    let snap = hub.snapshot().await;
    let mut list = snap.processes.clone();

    match query.sort.as_deref() {
        Some("mem") | Some("memory") => {
            list.sort_by_key(|p| std::cmp::Reverse(p.memory_rss_bytes));
        }
        Some("gpu") => {
            list.sort_by(|a, b| {
                b.gpu_percent
                    .unwrap_or(-1.0)
                    .total_cmp(&a.gpu_percent.unwrap_or(-1.0))
                    .then_with(|| b.cpu_percent.total_cmp(&a.cpu_percent))
            });
        }
        Some("cpu") => {
            list.sort_by(|a, b| b.cpu_percent.total_cmp(&a.cpu_percent));
        }
        _ => {}
    }

    if let Some(limit) = query.limit {
        list.truncate(limit);
    }

    Json(list)
}

async fn ws_handler(
    ws: WebSocketUpgrade,
    State(hub): State<Arc<TelemetryHub>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, hub))
}

async fn handle_ws(socket: WebSocket, hub: Arc<TelemetryHub>) {
    let mut sub = hub.subscribe();
    let (mut ws_tx, mut ws_rx) = socket.split();

    loop {
        tokio::select! {
            maybe_snap = sub.next() => {
                let Some(snap) = maybe_snap else {
                    break;
                };
                match serde_json::to_string(&*snap) {
                    Ok(payload) => {
                        if ws_tx.send(Message::Text(payload.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "failed to serialize telemetry snapshot");
                    }
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Ping(data))) => {
                        if ws_tx.send(Message::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        debug!("websocket client closed connection");
                        break;
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        debug!(error = %err, "websocket receive error");
                        break;
                    }
                }
            }
        }
    }
}

async fn sse_handler(
    State(hub): State<Arc<TelemetryHub>>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let sub = hub.subscribe();
    let stream = futures_util::stream::unfold(sub, |mut sub| async move {
        let snap = sub.next().await?;
        let data = serde_json::to_string(&*snap).unwrap_or_else(|_| "{}".to_string());
        let event = Event::default().event("telemetry").data(data);
        Some((Ok(event), sub))
    });

    Sse::new(stream).keep_alive(KeepAlive::default())
}
