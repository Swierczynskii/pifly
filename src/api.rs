use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{FromRequestParts, RawQuery, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde::Serialize;

use crate::hub::{Subscription, TelemetryHub};
use crate::log_debug;
use crate::model::HealthResponse;

const WS_SEND_TIMEOUT: Duration = Duration::from_secs(10);
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq)]
enum HostPattern<'a> {
    Name(&'a str),
    V6(Ipv6Addr),
}

#[derive(Clone)]
enum HostRuleTarget {
    Name(String),
    V6(Ipv6Addr),
}

#[derive(Clone)]
struct HostRule {
    target: HostRuleTarget,
    port: Option<u16>,
}

impl HostRule {
    fn matches(&self, host: HostPattern<'_>, port: Option<u16>) -> bool {
        let host_matches = match (&self.target, host) {
            (HostRuleTarget::Name(expected), HostPattern::Name(actual)) => {
                expected.eq_ignore_ascii_case(actual)
            }
            (HostRuleTarget::V6(expected), HostPattern::V6(actual)) => *expected == actual,
            _ => false,
        };
        host_matches
            && match self.port {
                Some(required) => port == Some(required),
                None => true,
            }
    }
}

#[derive(Clone)]
struct ApiState {
    hub: Arc<TelemetryHub>,
    allowed_origins: Arc<[String]>,
    host_rules: Arc<[HostRule]>,
}

pub fn router(hub: Arc<TelemetryHub>) -> Router {
    router_with_security(hub, Vec::new(), IpAddr::V4(Ipv4Addr::LOCALHOST), Vec::new())
}

pub fn router_with_cors(hub: Arc<TelemetryHub>, allowed_origins: Vec<String>) -> Router {
    router_with_security(
        hub,
        allowed_origins,
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        Vec::new(),
    )
}

pub fn router_with_security(
    hub: Arc<TelemetryHub>,
    allowed_origins: Vec<String>,
    bind_ip: IpAddr,
    allowed_hosts: Vec<String>,
) -> Router {
    let state = ApiState {
        hub,
        allowed_origins: Arc::from(allowed_origins),
        host_rules: Arc::from(build_host_rules(bind_ip, &allowed_hosts)),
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

fn build_host_rules(bind_ip: IpAddr, allowed_hosts: &[String]) -> Vec<HostRule> {
    let mut rules = Vec::with_capacity(4 + allowed_hosts.len());
    for host in ["localhost", "127.0.0.1"] {
        rules.push(HostRule {
            target: HostRuleTarget::Name(host.to_string()),
            port: None,
        });
    }
    rules.push(HostRule {
        target: HostRuleTarget::V6(Ipv6Addr::LOCALHOST),
        port: None,
    });
    if !bind_ip.is_unspecified() && !bind_ip.is_loopback() {
        let target = match bind_ip {
            IpAddr::V4(ip) => HostRuleTarget::Name(ip.to_string()),
            IpAddr::V6(ip) => HostRuleTarget::V6(ip),
        };
        rules.push(HostRule { target, port: None });
    }
    for raw in allowed_hosts {
        if let Some((host, port)) = parse_host_header(raw.trim()) {
            let target = match host {
                HostPattern::Name(name) => HostRuleTarget::Name(name.to_string()),
                HostPattern::V6(ip) => HostRuleTarget::V6(ip),
            };
            rules.push(HostRule { target, port });
        }
    }
    rules
}

pub(crate) fn is_valid_host_entry(raw: &str) -> bool {
    parse_host_header(raw.trim()).is_some()
}

fn parse_port(raw: &str) -> Option<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = raw.parse::<u16>().ok()?;
    (port != 0).then_some(port)
}

fn parse_host_header(raw: &str) -> Option<(HostPattern<'_>, Option<u16>)> {
    if raw.is_empty() || raw.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return None;
    }
    if let Some(rest) = raw.strip_prefix('[') {
        let close = rest.find(']')?;
        let inner = &rest[..close];
        let ip = inner.parse::<Ipv6Addr>().ok()?;
        let after = &rest[close + 1..];
        let port = if after.is_empty() {
            None
        } else {
            Some(parse_port(after.strip_prefix(':')?)?)
        };
        return Some((HostPattern::V6(ip), port));
    }
    if raw.contains('[') || raw.contains(']') {
        return None;
    }
    let mut parts = raw.split(':');
    let host = parts.next()?;
    let port_str = parts.next();
    if parts.next().is_some() || host.is_empty() {
        return None;
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_')
    {
        return None;
    }
    if host.starts_with('.') || host.contains("..") {
        return None;
    }
    let port = match port_str {
        Some(p) => Some(parse_port(p)?),
        None => None,
    };
    Some((HostPattern::Name(host), port))
}

fn validate_host(headers: &HeaderMap, rules: &[HostRule]) -> Result<(), StatusCode> {
    let mut host_headers = headers.get_all(header::HOST).iter();
    let first = host_headers.next().ok_or(StatusCode::BAD_REQUEST)?;
    if host_headers.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let raw = first.to_str().map_err(|_| StatusCode::BAD_REQUEST)?;
    let (host, port) = parse_host_header(raw).ok_or(StatusCode::BAD_REQUEST)?;
    if rules.iter().any(|rule| rule.matches(host, port)) {
        Ok(())
    } else {
        Err(StatusCode::FORBIDDEN)
    }
}

fn apply_security_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

fn reject_with_security_headers(status: StatusCode) -> Response {
    let mut resp = status.into_response();
    apply_security_headers(resp.headers_mut());
    resp
}

async fn security_and_cors_middleware(
    State(state): State<ApiState>,
    req: Request,
    next: Next,
) -> Response {
    if let Err(status) = validate_host(req.headers(), &state.host_rules) {
        return reject_with_security_headers(status);
    }

    let path = req.uri().path();
    if matches!(
        path,
        "/api/ws" | "/api/stream" | "/api/snapshot" | "/api/processes"
    ) && !is_origin_allowed(req.headers(), &state.allowed_origins)
    {
        return reject_with_security_headers(StatusCode::FORBIDDEN);
    }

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

    apply_security_headers(resp.headers_mut());

    if let Some(origin) = matched_origin
        && let Ok(val) = HeaderValue::from_str(&origin)
    {
        resp.headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
        resp.headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Origin"));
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

fn is_origin_allowed(headers: &HeaderMap, allowed_origins: &[String]) -> bool {
    let Some(origin_val) = headers.get(header::ORIGIN) else {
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
    json_response(&state.hub.system_info_async().await)
}

async fn snapshot(State(state): State<ApiState>) -> Response {
    let frame = state.hub.snapshot_frame_async().await;
    json_bytes_response(Bytes::from(frame.json))
}

async fn processes(State(state): State<ApiState>, RawQuery(raw_query): RawQuery) -> Response {
    let (sort, limit) = parse_process_query(raw_query.as_deref());
    let snap = state.hub.snapshot_async().await;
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
