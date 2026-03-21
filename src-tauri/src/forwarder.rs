use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{
        header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, TRANSFER_ENCODING},
        HeaderMap, Request, Response, StatusCode,
    },
    response::IntoResponse,
    routing::any,
    Router,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::async_runtime::JoinHandle;
use tokio::sync::oneshot;

use crate::app_config::AppType;
use crate::provider::Provider;
use crate::proxy::usage::parser::TokenUsage;
use crate::settings::ForwarderRouteRecord;

const MAX_BODY_SIZE: usize = 64 * 1024 * 1024;
const BANDWIDTH_WINDOW_MS: i64 = 10_000;

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ForwarderTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ForwarderTokenStatus {
    Unknown,
    Available,
    Partial,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwarderRouteStatus {
    pub app_type: String,
    pub provider_id: String,
    pub local_port: u16,
    pub local_url: String,
    pub upstream_base_url: String,
    pub connection_override: String,
    pub chain: String,
    pub request_count: u64,
    pub total_upload_bytes: u64,
    pub total_download_bytes: u64,
    pub upload_bps: f64,
    pub download_bps: f64,
    pub started_at_ms: i64,
    pub last_active_at_ms: Option<i64>,
    pub token_status: ForwarderTokenStatus,
    pub token_usage: Option<ForwarderTokenUsage>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwarderStatus {
    pub running: bool,
    pub route_count: usize,
    pub routes: Vec<ForwarderRouteStatus>,
    pub active_apps: Vec<String>,
    pub total_request_count: u64,
    pub total_upload_bytes: u64,
    pub total_download_bytes: u64,
    pub upload_bps: f64,
    pub download_bps: f64,
    pub started_at_ms: Option<i64>,
    pub token_status: ForwarderTokenStatus,
    pub token_usage: Option<ForwarderTokenUsage>,
}

#[derive(Debug, Clone)]
struct RouteConfig {
    app_type: String,
    provider_id: String,
    local_port: u16,
    upstream_base_url: String,
    connection_override: String,
}

#[derive(Clone)]
struct RouteRuntimeState {
    config: RouteConfig,
    metrics: Arc<Mutex<RouteMetrics>>,
}

#[derive(Debug, Clone)]
struct BandwidthSample {
    ts_ms: i64,
    upload_bytes: u64,
    download_bytes: u64,
}

#[derive(Debug, Default)]
struct RouteMetrics {
    started_at_ms: i64,
    last_active_at_ms: Option<i64>,
    request_count: u64,
    total_upload_bytes: u64,
    total_download_bytes: u64,
    samples: VecDeque<BandwidthSample>,
    token_usage: Option<ForwarderTokenUsage>,
    token_parse_hits: u64,
    token_parse_misses: u64,
}

struct RouteRuntime {
    config: RouteConfig,
    metrics: Arc<Mutex<RouteMetrics>>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

type RouteMap = HashMap<String, RouteRuntime>;

fn routes_store() -> &'static Mutex<RouteMap> {
    static STORE: OnceLock<Mutex<RouteMap>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn route_key(app_type: &str, provider_id: &str) -> String {
    format!("{app_type}:{provider_id}")
}

fn local_url(port: u16) -> String {
    format!("http://localhost:{port}")
}

fn read_preferred_route(app_type: &str, provider_id: &str) -> Option<ForwarderRouteRecord> {
    crate::settings::get_forwarder_routes()
        .into_iter()
        .find(|r| r.app_type == app_type && r.provider_id == provider_id)
}

fn persist_route(config: &RouteConfig) {
    let _ = crate::settings::upsert_forwarder_route(ForwarderRouteRecord {
        app_type: config.app_type.clone(),
        provider_id: config.provider_id.clone(),
        local_port: config.local_port,
        upstream_base_url: config.upstream_base_url.clone(),
        connection_override: config.connection_override.clone(),
    });
}

fn bind_listener(preferred_port: Option<u16>) -> Result<(std::net::TcpListener, u16), String> {
    if let Some(port) = preferred_port.filter(|p| *p > 0) {
        match std::net::TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => return Ok((listener, port)),
            Err(err) => {
                if err.kind() == std::io::ErrorKind::AddrInUse {
                    log::warn!("Forwarder 端口 {} 已被占用，自动分配新端口进行恢复", port);
                } else {
                    log::warn!("Forwarder 绑定偏好端口 {} 失败: {}", port, err);
                }
            }
        }
    }

    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| format!("Forwarder 端口绑定失败: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("读取 Forwarder 端口失败: {e}"))?
        .port();
    Ok((listener, port))
}

fn stop_runtime(runtime: &mut RouteRuntime) {
    if let Some(tx) = runtime.shutdown_tx.take() {
        let _ = tx.send(());
    }
    runtime.task.abort();
}

fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn parse_sse_events(body_text: &str) -> Vec<Value> {
    let mut events = Vec::new();
    for line in body_text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with("data:") {
            continue;
        }
        let payload = trimmed.trim_start_matches("data:").trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(payload) {
            events.push(value);
        }
    }
    events
}

fn parse_json_lines_usage(app_type: &str, body_text: &str) -> Option<TokenUsage> {
    for line in body_text.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
            if let Some(usage) = parse_token_usage_from_json(app_type, &value) {
                return Some(usage);
            }
        }
    }
    None
}

fn parse_u32_header(headers: &HeaderMap, key: &str) -> Option<u32> {
    headers
        .get(key)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|v| v.min(u32::MAX as u64) as u32)
}

fn parse_token_usage_from_headers(headers: &HeaderMap) -> Option<TokenUsage> {
    let input_tokens = parse_u32_header(headers, "x-usage-input-tokens")
        .or_else(|| parse_u32_header(headers, "x-prompt-tokens"))
        .or_else(|| parse_u32_header(headers, "x-input-tokens"));
    let output_tokens = parse_u32_header(headers, "x-usage-output-tokens")
        .or_else(|| parse_u32_header(headers, "x-completion-tokens"))
        .or_else(|| parse_u32_header(headers, "x-output-tokens"));
    let cache_read_tokens = parse_u32_header(headers, "x-usage-cache-read-tokens").unwrap_or(0);
    let cache_creation_tokens =
        parse_u32_header(headers, "x-usage-cache-creation-tokens").unwrap_or(0);

    if input_tokens.is_none() && output_tokens.is_none() {
        return None;
    }

    Some(TokenUsage {
        input_tokens: input_tokens.unwrap_or(0),
        output_tokens: output_tokens.unwrap_or(0),
        cache_read_tokens,
        cache_creation_tokens,
        model: None,
    })
}

fn parse_token_usage_from_json(app_type: &str, body: &Value) -> Option<TokenUsage> {
    let app_specific = match app_type {
        "claude" => TokenUsage::from_claude_response(body),
        "codex" | "opencode" | "openclaw" => TokenUsage::from_codex_response_auto(body),
        "gemini" => TokenUsage::from_gemini_response(body),
        _ => None,
    };

    app_specific
        .or_else(|| TokenUsage::from_claude_response(body))
        .or_else(|| TokenUsage::from_codex_response_auto(body))
        .or_else(|| TokenUsage::from_openai_response(body))
        .or_else(|| TokenUsage::from_openrouter_response(body))
        .or_else(|| TokenUsage::from_gemini_response(body))
}

fn parse_token_usage_from_events(app_type: &str, events: &[Value]) -> Option<TokenUsage> {
    let app_specific = match app_type {
        "claude" => TokenUsage::from_claude_stream_events(events),
        "codex" | "opencode" | "openclaw" => TokenUsage::from_codex_stream_events_auto(events),
        "gemini" => TokenUsage::from_gemini_stream_chunks(events),
        _ => None,
    };

    app_specific
        .or_else(|| TokenUsage::from_claude_stream_events(events))
        .or_else(|| TokenUsage::from_codex_stream_events_auto(events))
        .or_else(|| TokenUsage::from_openai_stream_events(events))
        .or_else(|| TokenUsage::from_gemini_stream_chunks(events))
}

fn parse_token_usage_from_body(
    app_type: &str,
    upstream_headers: &HeaderMap,
    upstream_body: &[u8],
) -> Option<TokenUsage> {
    if upstream_body.is_empty() {
        return None;
    }

    let content_type = upstream_headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();

    let body_text = std::str::from_utf8(upstream_body).ok();
    let looks_like_stream = content_type.contains("text/event-stream")
        || body_text
            .map(|t| t.starts_with("data:") || t.contains("\ndata:"))
            .unwrap_or(false);

    if looks_like_stream {
        if let Some(text) = body_text {
            let events = parse_sse_events(text);
            if !events.is_empty() {
                return parse_token_usage_from_events(app_type, &events);
            }
            if let Some(usage) = parse_json_lines_usage(app_type, text) {
                return Some(usage);
            }
        }
    }

    serde_json::from_slice::<Value>(upstream_body)
        .ok()
        .and_then(|body| parse_token_usage_from_json(app_type, &body))
        .or_else(|| body_text.and_then(|text| parse_json_lines_usage(app_type, text)))
        .or_else(|| parse_token_usage_from_headers(upstream_headers))
}

fn push_metrics_sample(
    metrics: &mut RouteMetrics,
    now_ms: i64,
    upload_bytes: u64,
    download_bytes: u64,
) {
    metrics.samples.push_back(BandwidthSample {
        ts_ms: now_ms,
        upload_bytes,
        download_bytes,
    });
    while let Some(front) = metrics.samples.front() {
        if now_ms - front.ts_ms > BANDWIDTH_WINDOW_MS {
            let _ = metrics.samples.pop_front();
        } else {
            break;
        }
    }
}

fn compute_bandwidth_bps(metrics: &RouteMetrics, now_ms: i64) -> (f64, f64) {
    let mut upload = 0u64;
    let mut download = 0u64;
    for sample in &metrics.samples {
        if now_ms - sample.ts_ms <= BANDWIDTH_WINDOW_MS {
            upload += sample.upload_bytes;
            download += sample.download_bytes;
        }
    }
    let window_secs = BANDWIDTH_WINDOW_MS as f64 / 1000.0;
    (upload as f64 / window_secs, download as f64 / window_secs)
}

fn route_token_status(metrics: &RouteMetrics) -> ForwarderTokenStatus {
    if metrics.token_parse_hits == 0 {
        ForwarderTokenStatus::Unknown
    } else if metrics.token_parse_misses > 0 {
        ForwarderTokenStatus::Partial
    } else {
        ForwarderTokenStatus::Available
    }
}

fn update_route_metrics(
    metrics: &Arc<Mutex<RouteMetrics>>,
    upload_bytes: u64,
    download_bytes: u64,
    token_usage: Option<TokenUsage>,
) {
    let now_ms = now_epoch_ms();
    let mut guard = metrics.lock().unwrap_or_else(|e| e.into_inner());

    if guard.started_at_ms == 0 {
        guard.started_at_ms = now_ms;
    }
    guard.last_active_at_ms = Some(now_ms);
    guard.request_count = guard.request_count.saturating_add(1);
    guard.total_upload_bytes = guard.total_upload_bytes.saturating_add(upload_bytes);
    guard.total_download_bytes = guard.total_download_bytes.saturating_add(download_bytes);
    push_metrics_sample(&mut guard, now_ms, upload_bytes, download_bytes);

    match token_usage {
        Some(usage) => {
            guard.token_parse_hits = guard.token_parse_hits.saturating_add(1);
            let route_usage = guard
                .token_usage
                .get_or_insert_with(ForwarderTokenUsage::default);
            route_usage.input_tokens = route_usage
                .input_tokens
                .saturating_add(usage.input_tokens as u64);
            route_usage.output_tokens = route_usage
                .output_tokens
                .saturating_add(usage.output_tokens as u64);
            route_usage.cache_read_tokens = route_usage
                .cache_read_tokens
                .saturating_add(usage.cache_read_tokens as u64);
            route_usage.cache_creation_tokens = route_usage
                .cache_creation_tokens
                .saturating_add(usage.cache_creation_tokens as u64);
        }
        None => {
            guard.token_parse_misses = guard.token_parse_misses.saturating_add(1);
        }
    }
}

fn classify_forward_error(err: &reqwest::Error) -> String {
    let msg = err.to_string().to_lowercase();
    if err.is_timeout() {
        return "连接上游超时".to_string();
    }
    if err.is_connect() {
        if msg.contains("certificate")
            || msg.contains("tls")
            || msg.contains("ssl")
            || msg.contains("sni")
        {
            return "上游 TLS/SNI 校验失败".to_string();
        }
        return "连接上游失败".to_string();
    }
    "请求转发失败".to_string()
}

fn build_authority_header(parsed_url: &url::Url) -> Result<String, String> {
    let host = parsed_url
        .host_str()
        .ok_or_else(|| "上游 URL 缺少主机名".to_string())?;
    let host_value = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    Ok(match parsed_url.port() {
        Some(port) => format!("{host_value}:{port}"),
        None => host_value,
    })
}

async fn handle_forward(
    State(state): State<Arc<RouteRuntimeState>>,
    request: Request<Body>,
) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let method = parts.method.clone();
    let headers = parts.headers.clone();
    let path_and_query = parts
        .uri
        .path_and_query()
        .map(|v| v.as_str().to_string())
        .unwrap_or_else(|| "/".to_string());

    let request_body = match to_bytes(body, MAX_BODY_SIZE).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "请求体过大，Forwarder 无法处理",
            )
                .into_response();
        }
    };

    let upstream_base = state.config.upstream_base_url.trim_end_matches('/');
    let upstream_url = format!("{upstream_base}{path_and_query}");
    let upstream_parsed = match url::Url::parse(&upstream_url) {
        Ok(url) => url,
        Err(err) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("上游 URL 无效，无法转发: {err}"),
            )
                .into_response();
        }
    };
    let authority = match build_authority_header(&upstream_parsed) {
        Ok(value) => value,
        Err(err) => return (StatusCode::BAD_REQUEST, err).into_response(),
    };
    let effective_url = match crate::proxy::http_client::apply_connection_override_to_url(
        &upstream_url,
        Some(state.config.connection_override.as_str()),
    ) {
        Ok(url) => url,
        Err(err) => return (StatusCode::BAD_REQUEST, err).into_response(),
    };

    let client = match crate::proxy::http_client::get_for_provider_with_override(
        None,
        Some(&effective_url),
        Some(state.config.connection_override.as_str()),
    ) {
        Ok(client) => client,
        Err(err) => return (StatusCode::BAD_REQUEST, err).into_response(),
    };

    let request_body_len = request_body.len() as u64;
    let mut req = client.request(method, &effective_url);
    for (name, value) in &headers {
        if name == HOST || name == CONTENT_LENGTH || name == CONNECTION {
            continue;
        }
        req = req.header(name, value);
    }
    req = req.header(HOST, authority);
    req = req.body(request_body);

    let upstream_resp = match req.send().await {
        Ok(resp) => resp,
        Err(err) => {
            update_route_metrics(&state.metrics, request_body_len, 0, None);
            let reason = classify_forward_error(&err);
            return (StatusCode::BAD_GATEWAY, reason).into_response();
        }
    };

    let status = upstream_resp.status();
    let upstream_headers = upstream_resp.headers().clone();
    let upstream_body = match upstream_resp.bytes().await {
        Ok(bytes) => bytes,
        Err(err) => {
            update_route_metrics(&state.metrics, request_body_len, 0, None);
            return (
                StatusCode::BAD_GATEWAY,
                format!("读取上游响应失败: {}", err),
            )
                .into_response();
        }
    };
    let token_usage = parse_token_usage_from_body(
        &state.config.app_type,
        &upstream_headers,
        upstream_body.as_ref(),
    );
    update_route_metrics(
        &state.metrics,
        request_body_len,
        upstream_body.len() as u64,
        token_usage,
    );

    let mut response = Response::builder()
        .status(status)
        .body(Body::from(upstream_body))
        .unwrap_or_else(|_| Response::new(Body::from("构建响应失败")));

    let target_headers: &mut HeaderMap = response.headers_mut();
    for (name, value) in &upstream_headers {
        if name == CONTENT_LENGTH || name == TRANSFER_ENCODING || name == CONNECTION {
            continue;
        }
        target_headers.insert(name, value.clone());
    }

    response
}

fn start_route(config: RouteConfig, preferred_port: Option<u16>) -> Result<RouteRuntime, String> {
    let (listener_std, port) = bind_listener(preferred_port)?;
    listener_std
        .set_nonblocking(true)
        .map_err(|e| format!("设置 Forwarder 监听器失败: {e}"))?;

    let metrics = Arc::new(Mutex::new(RouteMetrics {
        started_at_ms: now_epoch_ms(),
        ..RouteMetrics::default()
    }));

    let route_state = Arc::new(RouteRuntimeState {
        config: RouteConfig {
            local_port: port,
            ..config.clone()
        },
        metrics: metrics.clone(),
    });

    let app = Router::new()
        .fallback(any(handle_forward))
        .with_state(route_state);

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let task = tauri::async_runtime::spawn(async move {
        let listener = match tokio::net::TcpListener::from_std(listener_std) {
            Ok(listener) => listener,
            Err(err) => {
                log::error!("初始化 Forwarder 监听器失败: {err}");
                return;
            }
        };

        if let Err(err) = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
        {
            log::error!("Forwarder 服务异常退出: {err}");
        }
    });

    Ok(RouteRuntime {
        config: RouteConfig {
            local_port: port,
            ..config
        },
        metrics,
        shutdown_tx: Some(shutdown_tx),
        task,
    })
}

fn extract_base_url(app_type: &AppType, settings_config: &Value) -> Result<String, String> {
    match app_type {
        AppType::Claude => settings_config
            .get("env")
            .and_then(|v| v.get("ANTHROPIC_BASE_URL"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Claude 配置缺少 ANTHROPIC_BASE_URL".to_string()),
        AppType::Gemini => settings_config
            .get("env")
            .and_then(|v| v.get("GOOGLE_GEMINI_BASE_URL"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "Gemini 配置缺少 GOOGLE_GEMINI_BASE_URL".to_string()),
        AppType::OpenCode => settings_config
            .get("options")
            .and_then(|v| v.get("baseURL"))
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "OpenCode 配置缺少 options.baseURL".to_string()),
        AppType::OpenClaw => settings_config
            .get("baseUrl")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "OpenClaw 配置缺少 baseUrl".to_string()),
        AppType::Codex => {
            let config_toml = settings_config
                .get("config")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Codex 配置缺少 config.toml".to_string())?;

            let parsed: toml::Value = toml::from_str(config_toml)
                .map_err(|e| format!("解析 Codex config.toml 失败: {e}"))?;

            if let Some(provider_key) = parsed.get("model_provider").and_then(|v| v.as_str()) {
                if let Some(url) = parsed
                    .get("model_providers")
                    .and_then(|v| v.get(provider_key))
                    .and_then(|v| v.get("base_url"))
                    .and_then(|v| v.as_str())
                {
                    let trimmed = url.trim();
                    if !trimmed.is_empty() {
                        return Ok(trimmed.to_string());
                    }
                }
            }

            parsed
                .get("base_url")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "Codex 配置缺少有效 base_url".to_string())
        }
    }
}

fn rewrite_base_url(
    app_type: &AppType,
    settings_config: &mut Value,
    new_base_url: &str,
) -> Result<(), String> {
    match app_type {
        AppType::Claude => {
            let env = settings_config
                .get_mut("env")
                .and_then(|v| v.as_object_mut())
                .ok_or_else(|| "Claude 配置缺少 env 对象".to_string())?;
            env.insert("ANTHROPIC_BASE_URL".to_string(), json!(new_base_url));
        }
        AppType::Gemini => {
            let env = settings_config
                .get_mut("env")
                .and_then(|v| v.as_object_mut())
                .ok_or_else(|| "Gemini 配置缺少 env 对象".to_string())?;
            env.insert("GOOGLE_GEMINI_BASE_URL".to_string(), json!(new_base_url));
        }
        AppType::OpenCode => {
            let options = settings_config
                .get_mut("options")
                .and_then(|v| v.as_object_mut())
                .ok_or_else(|| "OpenCode 配置缺少 options 对象".to_string())?;
            options.insert("baseURL".to_string(), json!(new_base_url));
        }
        AppType::OpenClaw => {
            let obj = settings_config
                .as_object_mut()
                .ok_or_else(|| "OpenClaw 配置必须是对象".to_string())?;
            obj.insert("baseUrl".to_string(), json!(new_base_url));
        }
        AppType::Codex => {
            let config_toml = settings_config
                .get("config")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let updated =
                crate::codex_config::update_codex_toml_field(config_toml, "base_url", new_base_url)
                    .map_err(|e| format!("更新 Codex base_url 失败: {e}"))?;
            let obj = settings_config
                .as_object_mut()
                .ok_or_else(|| "Codex 配置必须是对象".to_string())?;
            obj.insert("config".to_string(), json!(updated));
        }
    }
    Ok(())
}

pub fn ensure_route(
    app_type: &str,
    provider_id: &str,
    upstream_base_url: &str,
    connection_override: &str,
) -> Result<u16, String> {
    let key = route_key(app_type, provider_id);
    let mut routes = routes_store().lock().unwrap_or_else(|e| e.into_inner());

    if let Some(existing) = routes.get(&key) {
        if existing.config.upstream_base_url == upstream_base_url
            && existing.config.connection_override == connection_override
        {
            return Ok(existing.config.local_port);
        }
    }

    if let Some(existing) = routes.get_mut(&key) {
        stop_runtime(existing);
    }
    routes.remove(&key);

    let preferred_port = read_preferred_route(app_type, provider_id)
        .map(|r| r.local_port)
        .filter(|port| *port > 0)
        .filter(|port| {
            !routes
                .values()
                .any(|runtime| runtime.config.local_port == *port)
        });

    let runtime = start_route(
        RouteConfig {
            app_type: app_type.to_string(),
            provider_id: provider_id.to_string(),
            local_port: 0,
            upstream_base_url: upstream_base_url.to_string(),
            connection_override: connection_override.to_string(),
        },
        preferred_port,
    )?;

    let port = runtime.config.local_port;
    persist_route(&runtime.config);
    routes.insert(key, runtime);
    Ok(port)
}

pub fn remove_route(app_type: &str, provider_id: &str) {
    let key = route_key(app_type, provider_id);
    let mut routes = routes_store().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mut runtime) = routes.remove(&key) {
        stop_runtime(&mut runtime);
    }
    let _ = crate::settings::remove_forwarder_route(app_type, provider_id);
}

pub fn get_status() -> ForwarderStatus {
    let now_ms = now_epoch_ms();
    let routes = routes_store().lock().unwrap_or_else(|e| e.into_inner());
    let mut total_request_count = 0u64;
    let mut total_upload_bytes = 0u64;
    let mut total_download_bytes = 0u64;
    let mut upload_bps = 0f64;
    let mut download_bps = 0f64;
    let mut started_at_ms: Option<i64> = None;
    let mut aggregate_token_usage = ForwarderTokenUsage::default();
    let mut has_token_usage = false;
    let mut has_token_available = false;
    let mut has_token_unknown = false;

    let mut entries: Vec<ForwarderRouteStatus> = routes
        .values()
        .map(|runtime| {
            let metrics = runtime.metrics.lock().unwrap_or_else(|e| e.into_inner());
            let (route_upload_bps, route_download_bps) = compute_bandwidth_bps(&metrics, now_ms);
            let token_status = route_token_status(&metrics);
            let token_usage = metrics.token_usage.clone();

            total_request_count = total_request_count.saturating_add(metrics.request_count);
            total_upload_bytes = total_upload_bytes.saturating_add(metrics.total_upload_bytes);
            total_download_bytes =
                total_download_bytes.saturating_add(metrics.total_download_bytes);
            upload_bps += route_upload_bps;
            download_bps += route_download_bps;

            if metrics.started_at_ms > 0 {
                started_at_ms = match started_at_ms {
                    Some(existing) => Some(existing.min(metrics.started_at_ms)),
                    None => Some(metrics.started_at_ms),
                };
            }

            match token_status {
                ForwarderTokenStatus::Unknown => has_token_unknown = true,
                ForwarderTokenStatus::Available => has_token_available = true,
                ForwarderTokenStatus::Partial => {
                    has_token_available = true;
                    has_token_unknown = true;
                }
            }

            if let Some(usage) = token_usage.clone() {
                has_token_usage = true;
                aggregate_token_usage.input_tokens = aggregate_token_usage
                    .input_tokens
                    .saturating_add(usage.input_tokens);
                aggregate_token_usage.output_tokens = aggregate_token_usage
                    .output_tokens
                    .saturating_add(usage.output_tokens);
                aggregate_token_usage.cache_read_tokens = aggregate_token_usage
                    .cache_read_tokens
                    .saturating_add(usage.cache_read_tokens);
                aggregate_token_usage.cache_creation_tokens = aggregate_token_usage
                    .cache_creation_tokens
                    .saturating_add(usage.cache_creation_tokens);
            }

            let local = local_url(runtime.config.local_port);
            ForwarderRouteStatus {
                app_type: runtime.config.app_type.clone(),
                provider_id: runtime.config.provider_id.clone(),
                local_port: runtime.config.local_port,
                local_url: local.clone(),
                upstream_base_url: runtime.config.upstream_base_url.clone(),
                connection_override: runtime.config.connection_override.clone(),
                chain: format!("{local} -> {}", runtime.config.upstream_base_url),
                request_count: metrics.request_count,
                total_upload_bytes: metrics.total_upload_bytes,
                total_download_bytes: metrics.total_download_bytes,
                upload_bps: route_upload_bps,
                download_bps: route_download_bps,
                started_at_ms: metrics.started_at_ms,
                last_active_at_ms: metrics.last_active_at_ms,
                token_status,
                token_usage,
            }
        })
        .collect();
    entries.sort_by(|a, b| {
        a.app_type
            .cmp(&b.app_type)
            .then(a.local_port.cmp(&b.local_port))
    });

    let mut active_apps: Vec<String> = entries.iter().map(|entry| entry.app_type.clone()).collect();
    active_apps.sort();
    active_apps.dedup();

    let token_status = if has_token_available && has_token_unknown {
        ForwarderTokenStatus::Partial
    } else if has_token_available {
        ForwarderTokenStatus::Available
    } else {
        ForwarderTokenStatus::Unknown
    };

    ForwarderStatus {
        running: !entries.is_empty(),
        route_count: entries.len(),
        routes: entries,
        active_apps,
        total_request_count,
        total_upload_bytes,
        total_download_bytes,
        upload_bps,
        download_bps,
        started_at_ms,
        token_status,
        token_usage: has_token_usage.then_some(aggregate_token_usage),
    }
}

pub fn apply_to_provider(app_type: &AppType, provider: &mut Provider) -> Result<(), String> {
    let override_value = provider
        .meta
        .as_ref()
        .and_then(|m| m.connection_override.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let Some(connection_override) = override_value else {
        remove_route(app_type.as_str(), &provider.id);
        return Ok(());
    };

    // Ensure connection override format is valid first.
    let _ =
        crate::proxy::connection_override::parse_connection_override(Some(&connection_override))
            .map_err(|e| format!("连接覆写地址无效: {e}"))?;

    let upstream_base_url = extract_base_url(app_type, &provider.settings_config)?;
    let port = ensure_route(
        app_type.as_str(),
        &provider.id,
        &upstream_base_url,
        &connection_override,
    )?;
    rewrite_base_url(
        app_type,
        &mut provider.settings_config,
        local_url(port).as_str(),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn extract_claude_base_url() {
        let settings = json!({
            "env": {
                "ANTHROPIC_BASE_URL": "https://api.anthropic.com"
            }
        });
        let url = extract_base_url(&AppType::Claude, &settings).unwrap();
        assert_eq!(url, "https://api.anthropic.com");
    }

    #[test]
    fn rewrite_openclaw_base_url() {
        let mut settings = json!({
            "baseUrl": "https://example.com/v1",
            "apiKey": "sk-test"
        });
        rewrite_base_url(&AppType::OpenClaw, &mut settings, "http://localhost:45678").unwrap();
        assert_eq!(
            settings.get("baseUrl").and_then(|v| v.as_str()),
            Some("http://localhost:45678")
        );
    }

    #[test]
    fn bind_listener_falls_back_when_preferred_port_is_occupied() {
        let occupied = TcpListener::bind(("127.0.0.1", 0)).expect("bind occupied listener");
        let occupied_port = occupied.local_addr().expect("occupied addr").port();

        let (_listener, assigned_port) =
            bind_listener(Some(occupied_port)).expect("bind with fallback");
        assert_ne!(assigned_port, occupied_port);
    }

    #[test]
    fn parse_token_usage_from_json_response() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "application/json".parse().unwrap());
        let body = br#"{"model":"o3","usage":{"input_tokens":120,"output_tokens":55,"cache_read_input_tokens":20}}"#;

        let usage = parse_token_usage_from_body("codex", &headers, body).expect("token usage");
        assert_eq!(usage.input_tokens, 120);
        assert_eq!(usage.output_tokens, 55);
        assert_eq!(usage.cache_read_tokens, 20);
    }

    #[test]
    fn parse_token_usage_from_sse_response() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, "text/event-stream".parse().unwrap());
        let body = br#"data: {"type":"response.completed","response":{"model":"o3","usage":{"input_tokens":30,"output_tokens":10}}}

data: [DONE]
"#;

        let usage = parse_token_usage_from_body("codex", &headers, body).expect("token usage");
        assert_eq!(usage.input_tokens, 30);
        assert_eq!(usage.output_tokens, 10);
    }

    #[test]
    fn update_route_metrics_tracks_bytes_and_token_partial() {
        let metrics = Arc::new(Mutex::new(RouteMetrics {
            started_at_ms: now_epoch_ms(),
            ..RouteMetrics::default()
        }));

        update_route_metrics(
            &metrics,
            100,
            200,
            Some(TokenUsage {
                input_tokens: 10,
                output_tokens: 20,
                cache_read_tokens: 2,
                cache_creation_tokens: 0,
                model: None,
            }),
        );
        update_route_metrics(&metrics, 50, 80, None);

        let guard = metrics.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(guard.request_count, 2);
        assert_eq!(guard.total_upload_bytes, 150);
        assert_eq!(guard.total_download_bytes, 280);
        assert_eq!(route_token_status(&guard), ForwarderTokenStatus::Partial);

        let usage = guard.token_usage.as_ref().expect("route token usage");
        assert_eq!(usage.input_tokens, 10);
        assert_eq!(usage.output_tokens, 20);
        let (upload_bps, download_bps) = compute_bandwidth_bps(&guard, now_epoch_ms());
        assert!(upload_bps > 0.0);
        assert!(download_bps > 0.0);
    }

    #[tokio::test]
    async fn forward_http_preserves_semantic_host_authority_with_override_target() {
        let upstream_listener = TcpListener::bind("127.0.0.1:0").expect("bind upstream listener");
        let upstream_port = upstream_listener
            .local_addr()
            .expect("upstream addr")
            .port();

        let upstream = std::thread::spawn(move || {
            let (mut stream, _) = upstream_listener.accept().expect("accept upstream");
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).expect("read upstream request");
            let request_text = String::from_utf8_lossy(&buf[..n]).to_string();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .expect("write upstream response");
            request_text
        });

        let state = Arc::new(RouteRuntimeState {
            config: RouteConfig {
                app_type: "claude".to_string(),
                provider_id: "p1".to_string(),
                local_port: 0,
                upstream_base_url: "http://semantic.invalid:8443".to_string(),
                connection_override: format!("127.0.0.1:{upstream_port}"),
            },
            metrics: Arc::new(Mutex::new(RouteMetrics {
                started_at_ms: now_epoch_ms(),
                ..RouteMetrics::default()
            })),
        });

        let request = Request::builder()
            .method("POST")
            .uri("/v1/messages?stream=true")
            .header("content-type", "application/json")
            .header("x-forwarder-test", "1")
            .body(Body::from("{\"hello\":\"world\"}"))
            .expect("build request");

        let response = handle_forward(State(state), request).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), MAX_BODY_SIZE)
            .await
            .expect("read response body");
        assert_eq!(body, "ok");

        let request_text = upstream.join().expect("join upstream");
        let request_lower = request_text.to_lowercase();

        assert!(
            request_lower.contains("post /v1/messages?stream=true http/1.1"),
            "request path should be forwarded as-is, got: {request_text}"
        );
        assert!(
            request_lower.contains("host: semantic.invalid:8443"),
            "host/authority should keep upstream semantics, got: {request_text}"
        );
    }
}
