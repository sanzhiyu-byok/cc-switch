use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{
        header::{CONNECTION, CONTENT_LENGTH, HOST, TRANSFER_ENCODING},
        HeaderMap, Request, Response, StatusCode,
    },
    response::IntoResponse,
    routing::any,
    Router,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use tauri::async_runtime::JoinHandle;
use tokio::sync::oneshot;

use crate::app_config::AppType;
use crate::provider::Provider;
use crate::settings::ForwarderRouteRecord;

const MAX_BODY_SIZE: usize = 64 * 1024 * 1024;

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
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForwarderStatus {
    pub running: bool,
    pub route_count: usize,
    pub routes: Vec<ForwarderRouteStatus>,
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
}

struct RouteRuntime {
    config: RouteConfig,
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
            let reason = classify_forward_error(&err);
            return (StatusCode::BAD_GATEWAY, reason).into_response();
        }
    };

    let status = upstream_resp.status();
    let upstream_headers = upstream_resp.headers().clone();
    let upstream_body = match upstream_resp.bytes().await {
        Ok(bytes) => bytes,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("读取上游响应失败: {}", err),
            )
                .into_response();
        }
    };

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

    let route_state = Arc::new(RouteRuntimeState {
        config: RouteConfig {
            local_port: port,
            ..config.clone()
        },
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
    let routes = routes_store().lock().unwrap_or_else(|e| e.into_inner());
    let mut entries: Vec<ForwarderRouteStatus> = routes
        .values()
        .map(|runtime| {
            let local = local_url(runtime.config.local_port);
            ForwarderRouteStatus {
                app_type: runtime.config.app_type.clone(),
                provider_id: runtime.config.provider_id.clone(),
                local_port: runtime.config.local_port,
                local_url: local.clone(),
                upstream_base_url: runtime.config.upstream_base_url.clone(),
                connection_override: runtime.config.connection_override.clone(),
                chain: format!("{local} -> {}", runtime.config.upstream_base_url),
            }
        })
        .collect();
    entries.sort_by(|a, b| {
        a.app_type
            .cmp(&b.app_type)
            .then(a.local_port.cmp(&b.local_port))
    });

    ForwarderStatus {
        running: !entries.is_empty(),
        route_count: entries.len(),
        routes: entries,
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
