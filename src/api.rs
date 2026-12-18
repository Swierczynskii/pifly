use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, RawQuery, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use serde::Serialize;

use crate::hub::{Subscription, TelemetryHub};
use crate::log_debug;
use crate::model::HealthResponse;

const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone)]
struct ApiState {
    hub: Arc<TelemetryHub>,
    allowed_origins: Arc<[String]>,
}

pub fn router(hub: Arc<TelemetryHub>) -> Router {
    router_with_cors(hub, Vec::new())
}

pub fn router_with_cors(hub: Arc<TelemetryHub>, allowed_origins: Vec<String>) -> Router {
    let state = ApiState {
        hub,
        allowed_origins: Arc::from(allowed_origins),
    };

    Router::new()
        .route("/api/health", get(health))
        .route("/api/system", get(system_info))
        .route("/api/snapshot", get(snapshot))
        .route("/api/processes", get(processes))
        .route("/api/ws", get(ws_handler))
        .route("/api/stream", get(sse_handler))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            security_and_cors_middleware,
        ))
        .with_state(state)
}

async fn security_and_cors_middleware(
    State(state): State<ApiState>,
    req: Request,
    next: Next,
) -> Response {
    let matched_origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .and_then(|origin| match_cors_origin(&state.allowed_origins, origin))
        .map(str::to_owned);

    let mut resp = if req.method() == Method::OPTIONS && matched_origin.is_some() {
        Response::builder()
            .status(StatusCode::NO_CONTENT)
            .header(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("GET, OPTIONS"),
            )
            .body(Body::empty())
            .unwrap_or_else(|_| StatusCode::NO_CONTENT.into_response())
    } else {
        next.run(req).await
    };

    let headers = resp.headers_mut();
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));

    if let Some(origin) = matched_origin
        && let Ok(val) = HeaderValue::from_str(&origin)
    {
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
        headers.insert(header::VARY, HeaderValue::from_static("Origin"));
    }

    resp
}

fn match_cors_origin<'a>(allowed: &[String], origin: &'a str) -> Option<&'a str> {
    if allowed.is_empty() {
        return None;
    }
    if allowed.iter().any(|a| a == origin) {
        return Some(origin);
    }
    if allowed.iter().any(|a| a == "*") {
        return Some("*");
    }
    None
}

fn is_ws_origin_allowed(headers: &HeaderMap, allowed_origins: &[String]) -> bool {
    let Some(origin_val) = headers.get(header::ORIGIN) else {
        // Non-browser clients (CLI tools, websocat) typically omit Origin.
        return true;
    };
    let Ok(origin) = origin_val.to_str() else {
        return false;
    };

    if match_cors_origin(allowed_origins, origin).is_some() {
        return true;
    }

    let Some(origin_host) = extract_origin_host_port(origin) else {
        return false;
    };
    let Some(req_host) = headers.get(header::HOST).and_then(|v| v.to_str().ok()) else {
        return false;
    };

    origin_host.eq_ignore_ascii_case(req_host.trim())
}

fn extract_origin_host_port(origin: &str) -> Option<&str> {
    let rest = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))?;
    if rest.is_empty()
        || rest.contains('/')
        || rest.contains('@')
        || rest.contains('?')
        || rest.contains('#')
    {
        return None;
    }
    Some(rest)
}

fn json_response<T: Serialize>(value: &T) -> Response {
    match serde_json::to_vec(value) {
        Ok(body) => json_bytes_response(Bytes::from(body)),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn json_bytes_response(body: Bytes) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )
        .body(Body::from(body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn parse_process_query(raw: Option<&str>) -> (Option<&str>, Option<usize>) {
    let mut sort = None;
    let mut limit = None;
    let Some(query) = raw else {
        return (sort, limit);
    };
    for pair in query.split('&') {
        let Some((key, val)) = pair.split_once('=') else {
            continue;
        };
        match key {
            "sort" if !val.is_empty() => sort = Some(val),
            "limit" => {
                if let Ok(n) = val.parse::<usize>() {
                    limit = Some(n);
                }
            }
            _ => {}
        }
    }
    (sort, limit)
}

async fn health(State(state): State<ApiState>) -> Response {
    json_response(&HealthResponse {
        status: "ok".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        active_listeners: state.hub.active_listeners(),
        sampler_running: state.hub.is_sampler_running(),
        interval_ms: state.hub.interval().as_millis() as u64,
    })
}

async fn system_info(State(state): State<ApiState>) -> Response {
    json_response(&state.hub.system_info())
}

async fn snapshot(State(state): State<ApiState>) -> Response {
    let frame = state.hub.snapshot_frame();
    json_bytes_response(Bytes::from(frame.json))
}

async fn processes(State(state): State<ApiState>, RawQuery(raw_query): RawQuery) -> Response {
    let (sort, limit) = parse_process_query(raw_query.as_deref());
    let snap = state.hub.snapshot();
    let mut list = snap.processes.clone();

    match sort {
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

    if let Some(limit) = limit {
        list.truncate(limit);
    }

    json_response(&list)
}

async fn ws_handler(State(state): State<ApiState>, req: Request) -> Response {
    let (mut parts, _body) = req.into_parts();

    if !is_ws_origin_allowed(&parts.headers, &state.allowed_origins) {
        return StatusCode::FORBIDDEN.into_response();
    }

    let ws = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(ws) => ws,
        Err(rejection) => return rejection.into_response(),
    };

    let sub = match state.hub.subscribe() {
        Ok(sub) => sub,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    ws.max_message_size(1024)
        .max_frame_size(1024)
        .read_buffer_size(4 * 1024)
        .write_buffer_size(16 * 1024)
        .max_write_buffer_size(64 * 1024)
        .on_upgrade(move |socket| handle_ws(socket, sub))
}

async fn handle_ws(mut socket: WebSocket, mut sub: Subscription) {
    loop {
        tokio::select! {
            maybe_frame = sub.next_frame() => {
                let Some(frame) = maybe_frame else {
                    let _ = tokio::time::timeout(
                        WS_CLOSE_TIMEOUT,
                        socket.send(Message::Close(None)),
                    ).await;
                    break;
                };
                let send_res = tokio::time::timeout(
                    WS_SEND_TIMEOUT,
                    socket.send(Message::Text(frame.json)),
                ).await;
                if !matches!(send_res, Ok(Ok(()))) {
                    break;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None => {
                        log_debug!("websocket client closed connection");
                        break;
                    }
                    Some(Ok(Message::Text(_) | Message::Binary(_))) => {
                        log_debug!("closing websocket after unexpected client payload");
                        let _ = tokio::time::timeout(
                            WS_CLOSE_TIMEOUT,
                            socket.send(Message::Close(None)),
                        ).await;
                        break;
                    }
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                    Some(Err(err)) => {
                        log_debug!("websocket receive error: {err}");
                        break;
                    }
                }
            }
        }
    }
}

async fn sse_handler(State(state): State<ApiState>) -> Response {
    let sub = match state.hub.subscribe() {
        Ok(sub) => sub,
        Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
    };

    let stream = futures_util::stream::unfold(sub, |mut sub| async move {
        let frame = sub.next_frame().await?;
        let event = Event::default()
            .event("telemetry")
            .data(frame.json.as_str());
        Some((Ok::<Event, Infallible>(event), sub))
    });

    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}
