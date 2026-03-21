//! 托盘菜单管理模块
//!
//! 负责系统托盘图标和菜单的创建、更新和事件处理。

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use tauri::menu::{CheckMenuItem, Menu, MenuBuilder, MenuItem};
use tauri::{Emitter, Manager};

use crate::app_config::AppType;
use crate::error::AppError;
use crate::forwarder::{ForwarderStatus, ForwarderTokenUsage};
use crate::store::AppState;

const FORWARDER_INFO_PREFIX: &str = "forwarder_info_";
const FORWARDER_REFRESH_INTERVAL_SECS: u64 = 10;

/// 托盘菜单文本（国际化）
#[derive(Clone, Copy)]
pub struct TrayTexts {
    pub show_main: &'static str,
    pub no_provider_hint: &'static str,
    pub quit: &'static str,
    pub _auto_label: &'static str,
    pub forwarder_label: &'static str,
    pub forwarder_stopped: &'static str,
}

impl TrayTexts {
    pub fn from_language(language: &str) -> Self {
        match language {
            "en" => Self {
                show_main: "Open main window",
                no_provider_hint: "  (No providers yet, please add them from the main window)",
                quit: "Quit",
                _auto_label: "Auto (Failover)",
                forwarder_label: "Forwarder",
                forwarder_stopped: "  Stopped",
            },
            "ja" => Self {
                show_main: "メインウィンドウを開く",
                no_provider_hint:
                    "  (プロバイダーがまだありません。メイン画面から追加してください)",
                quit: "終了",
                _auto_label: "自動 (フェイルオーバー)",
                forwarder_label: "フォワーダー",
                forwarder_stopped: "  停止",
            },
            _ => Self {
                show_main: "打开主界面",
                no_provider_hint: "  (无供应商，请在主界面添加)",
                quit: "退出",
                _auto_label: "自动 (故障转移)",
                forwarder_label: "转发器",
                forwarder_stopped: "  未运行",
            },
        }
    }
}

/// 托盘应用分区配置
pub struct TrayAppSection {
    pub app_type: AppType,
    pub prefix: &'static str,
    pub header_id: &'static str,
    pub empty_id: &'static str,
    pub header_label: &'static str,
    pub log_name: &'static str,
}

/// Auto 菜单项后缀
pub const AUTO_SUFFIX: &str = "auto";

pub const TRAY_SECTIONS: [TrayAppSection; 3] = [
    TrayAppSection {
        app_type: AppType::Claude,
        prefix: "claude_",
        header_id: "claude_header",
        empty_id: "claude_empty",
        header_label: "Claude",
        log_name: "Claude",
    },
    TrayAppSection {
        app_type: AppType::Codex,
        prefix: "codex_",
        header_id: "codex_header",
        empty_id: "codex_empty",
        header_label: "Codex",
        log_name: "Codex",
    },
    TrayAppSection {
        app_type: AppType::Gemini,
        prefix: "gemini_",
        header_id: "gemini_header",
        empty_id: "gemini_empty",
        header_label: "Gemini",
        log_name: "Gemini",
    },
];

fn app_name_for_tray(app_type: &str) -> &'static str {
    match app_type {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" => "Gemini",
        "opencode" => "OpenCode",
        "openclaw" => "OpenClaw",
        _ => "Unknown",
    }
}

fn format_bytes_compact(bytes: u64) -> String {
    let value = bytes as f64;
    if value <= 0.0 {
        return "0B".to_string();
    }

    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut scaled = value;
    let mut idx = 0usize;
    while scaled >= 1024.0 && idx < units.len() - 1 {
        scaled /= 1024.0;
        idx += 1;
    }

    if idx == 0 {
        format!("{:.0}{}", scaled, units[idx])
    } else if scaled >= 10.0 {
        format!("{:.0}{}", scaled, units[idx])
    } else {
        format!("{:.1}{}", scaled, units[idx])
    }
}

fn format_token_compact(tokens: u64) -> String {
    if tokens >= 10_000 {
        format!("{:.2}W TK", tokens as f64 / 10_000.0)
    } else if tokens >= 1_000 {
        format!("{:.2}K TK", tokens as f64 / 1_000.0)
    } else {
        format!("{tokens} TK")
    }
}

#[derive(Debug, Clone, Default)]
struct AppForwarderSummary {
    app_key: String,
    upload_bytes: u64,
    download_bytes: u64,
    output_tokens: Option<u64>,
    input_tokens: Option<u64>,
}

fn merge_token_usage_into_summary(summary: &mut AppForwarderSummary, usage: &ForwarderTokenUsage) {
    summary.output_tokens = Some(
        summary
            .output_tokens
            .unwrap_or(0)
            .saturating_add(usage.output_tokens),
    );
    summary.input_tokens = Some(
        summary
            .input_tokens
            .unwrap_or(0)
            .saturating_add(usage.input_tokens),
    );
}

fn build_forwarder_app_summaries(status: &ForwarderStatus) -> Vec<AppForwarderSummary> {
    if !status.running || status.routes.is_empty() {
        return Vec::new();
    }

    let mut grouped: std::collections::BTreeMap<String, AppForwarderSummary> =
        std::collections::BTreeMap::new();
    for route in &status.routes {
        let entry = grouped
            .entry(route.app_type.clone())
            .or_insert_with(|| AppForwarderSummary {
                app_key: route.app_type.clone(),
                ..AppForwarderSummary::default()
            });

        entry.upload_bytes = entry.upload_bytes.saturating_add(route.total_upload_bytes);
        entry.download_bytes = entry
            .download_bytes
            .saturating_add(route.total_download_bytes);

        if let Some(usage) = &route.token_usage {
            merge_token_usage_into_summary(entry, usage);
        }
    }

    let mut summaries: Vec<AppForwarderSummary> = grouped.into_values().collect();
    summaries.sort_by(|a, b| app_name_for_tray(&a.app_key).cmp(app_name_for_tray(&b.app_key)));
    summaries
}

fn app_out_line(summary: &AppForwarderSummary) -> String {
    let token = summary
        .output_tokens
        .map(format_token_compact)
        .unwrap_or_else(|| "-- TK".to_string());
    format!(
        "     OUT: {}  {}",
        format_bytes_compact(summary.upload_bytes),
        token
    )
}

fn app_in_line(summary: &AppForwarderSummary) -> String {
    let token = summary
        .input_tokens
        .map(format_token_compact)
        .unwrap_or_else(|| "-- TK".to_string());
    format!(
        "     IN: {}  {}",
        format_bytes_compact(summary.download_bytes),
        token
    )
}

fn handle_forwarder_info_event(event_id: &str) -> bool {
    event_id.starts_with(FORWARDER_INFO_PREFIX)
}

fn tray_menu_cache() -> &'static Mutex<Option<Menu<tauri::Wry>>> {
    static CACHE: OnceLock<Mutex<Option<Menu<tauri::Wry>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

fn cache_tray_menu(menu: &Menu<tauri::Wry>) {
    let mut guard = tray_menu_cache().lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some(menu.clone());
}

fn get_cached_tray_menu() -> Option<Menu<tauri::Wry>> {
    let guard = tray_menu_cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.clone()
}

fn get_text_menu_item(menu: &Menu<tauri::Wry>, id: &str) -> Option<MenuItem<tauri::Wry>> {
    menu.get(id).and_then(|item| item.as_menuitem().cloned())
}

fn set_menu_item_text_enabled(
    menu: &Menu<tauri::Wry>,
    id: &str,
    text: &str,
    enabled: bool,
) -> bool {
    let Some(item) = get_text_menu_item(menu, id) else {
        return false;
    };
    item.set_text(text).is_ok() && item.set_enabled(enabled).is_ok()
}

fn count_forwarder_info_rows(menu: &Menu<tauri::Wry>) -> Option<usize> {
    let mut idx = 0usize;
    loop {
        let app_exists = menu
            .get(&format!("{FORWARDER_INFO_PREFIX}app_{idx}"))
            .is_some();
        let out_exists = menu
            .get(&format!("{FORWARDER_INFO_PREFIX}out_{idx}"))
            .is_some();
        let in_exists = menu
            .get(&format!("{FORWARDER_INFO_PREFIX}in_{idx}"))
            .is_some();

        if app_exists || out_exists || in_exists {
            if app_exists && out_exists && in_exists {
                idx += 1;
                continue;
            }
            return None;
        }
        return Some(idx);
    }
}

fn try_refresh_forwarder_section_in_place(
    status: &ForwarderStatus,
    tray_texts: &TrayTexts,
) -> bool {
    let Some(menu) = get_cached_tray_menu() else {
        return false;
    };

    if !set_menu_item_text_enabled(&menu, "forwarder_header", tray_texts.forwarder_label, false) {
        return false;
    }

    let summaries = build_forwarder_app_summaries(status);
    if !status.running || summaries.is_empty() {
        let Some(existing_rows) = count_forwarder_info_rows(&menu) else {
            return false;
        };
        if existing_rows != 0 {
            return false;
        }
        return set_menu_item_text_enabled(
            &menu,
            "forwarder_detail",
            tray_texts.forwarder_stopped,
            false,
        );
    }

    if menu.get("forwarder_detail").is_some() {
        return false;
    }

    let Some(existing_rows) = count_forwarder_info_rows(&menu) else {
        return false;
    };
    if existing_rows != summaries.len() {
        return false;
    }

    for (idx, summary) in summaries.iter().enumerate() {
        if !set_menu_item_text_enabled(
            &menu,
            &format!("{FORWARDER_INFO_PREFIX}app_{idx}"),
            &format!("  {}", app_name_for_tray(&summary.app_key)),
            false,
        ) {
            return false;
        }
        if !set_menu_item_text_enabled(
            &menu,
            &format!("{FORWARDER_INFO_PREFIX}out_{idx}"),
            &app_out_line(summary),
            false,
        ) {
            return false;
        }
        if !set_menu_item_text_enabled(
            &menu,
            &format!("{FORWARDER_INFO_PREFIX}in_{idx}"),
            &app_in_line(summary),
            false,
        ) {
            return false;
        }
    }

    true
}

pub fn refresh_forwarder_tray_section(app: &tauri::AppHandle) {
    let app_settings = crate::settings::get_settings();
    let tray_texts = TrayTexts::from_language(app_settings.language.as_deref().unwrap_or("zh"));
    let status = crate::forwarder::get_status();

    if try_refresh_forwarder_section_in_place(&status, &tray_texts) {
        return;
    }

    if let Some(app_state) = app.try_state::<AppState>() {
        if let Ok(new_menu) = create_tray_menu(app, app_state.inner()) {
            if let Some(tray) = app.tray_by_id("main") {
                let _ = tray.set_menu(Some(new_menu));
            }
        }
    }
}

pub fn start_forwarder_tray_updater(app: tauri::AppHandle) {
    static STARTED: OnceLock<()> = OnceLock::new();
    if STARTED.set(()).is_err() {
        return;
    }

    tauri::async_runtime::spawn(async move {
        let mut ticker =
            tokio::time::interval(Duration::from_secs(FORWARDER_REFRESH_INTERVAL_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;

        loop {
            ticker.tick().await;
            refresh_forwarder_tray_section(&app);
        }
    });
}

fn append_forwarder_section<'a>(
    app: &'a tauri::AppHandle,
    mut menu_builder: MenuBuilder<'a, tauri::Wry, tauri::AppHandle<tauri::Wry>>,
    tray_texts: &TrayTexts,
) -> Result<MenuBuilder<'a, tauri::Wry, tauri::AppHandle<tauri::Wry>>, AppError> {
    let status = crate::forwarder::get_status();

    let header = MenuItem::with_id(
        app,
        "forwarder_header",
        tray_texts.forwarder_label,
        false,
        None::<&str>,
    )
    .map_err(|e| AppError::Message(format!("创建 Forwarder 标题失败: {e}")))?;
    menu_builder = menu_builder.item(&header);

    if !status.running {
        let detail = MenuItem::with_id(
            app,
            "forwarder_detail",
            tray_texts.forwarder_stopped,
            false,
            None::<&str>,
        )
        .map_err(|e| AppError::Message(format!("创建 Forwarder 状态失败: {e}")))?;
        return Ok(menu_builder.item(&detail).separator());
    }

    let summaries = build_forwarder_app_summaries(&status);
    if summaries.is_empty() {
        let detail = MenuItem::with_id(
            app,
            "forwarder_detail",
            tray_texts.forwarder_stopped,
            false,
            None::<&str>,
        )
        .map_err(|e| AppError::Message(format!("创建 Forwarder 状态失败: {e}")))?;
        return Ok(menu_builder.item(&detail).separator());
    }

    for (idx, summary) in summaries.iter().enumerate() {
        let app_item = MenuItem::with_id(
            app,
            format!("{FORWARDER_INFO_PREFIX}app_{idx}"),
            format!("  {}", app_name_for_tray(&summary.app_key)),
            false,
            None::<&str>,
        )
        .map_err(|e| AppError::Message(format!("创建 Forwarder 应用项失败: {e}")))?;
        menu_builder = menu_builder.item(&app_item);

        let out_item = MenuItem::with_id(
            app,
            format!("{FORWARDER_INFO_PREFIX}out_{idx}"),
            app_out_line(summary),
            false,
            None::<&str>,
        )
        .map_err(|e| AppError::Message(format!("创建 Forwarder OUT 指标失败: {e}")))?;
        menu_builder = menu_builder.item(&out_item);

        let in_item = MenuItem::with_id(
            app,
            format!("{FORWARDER_INFO_PREFIX}in_{idx}"),
            app_in_line(summary),
            false,
            None::<&str>,
        )
        .map_err(|e| AppError::Message(format!("创建 Forwarder IN 指标失败: {e}")))?;
        menu_builder = menu_builder.item(&in_item);
    }

    Ok(menu_builder.separator())
}

/// 添加供应商分区到菜单
fn append_provider_section<'a>(
    app: &'a tauri::AppHandle,
    mut menu_builder: MenuBuilder<'a, tauri::Wry, tauri::AppHandle<tauri::Wry>>,
    manager: Option<&crate::provider::ProviderManager>,
    section: &TrayAppSection,
    tray_texts: &TrayTexts,
    _app_state: &AppState,
) -> Result<MenuBuilder<'a, tauri::Wry, tauri::AppHandle<tauri::Wry>>, AppError> {
    let Some(manager) = manager else {
        return Ok(menu_builder);
    };

    let header = MenuItem::with_id(
        app,
        section.header_id,
        section.header_label,
        false,
        None::<&str>,
    )
    .map_err(|e| AppError::Message(format!("创建{}标题失败: {e}", section.log_name)))?;
    menu_builder = menu_builder.item(&header);

    if manager.providers.is_empty() {
        let empty_hint = MenuItem::with_id(
            app,
            section.empty_id,
            tray_texts.no_provider_hint,
            false,
            None::<&str>,
        )
        .map_err(|e| AppError::Message(format!("创建{}空提示失败: {e}", section.log_name)))?;
        return Ok(menu_builder.item(&empty_hint));
    }

    // Auto (Failover) menu item is hidden from tray; the feature is still
    // accessible from the Settings page.  Keep the surrounding code intact so
    // it can be re-enabled easily in the future.

    let mut sorted_providers: Vec<_> = manager.providers.iter().collect();
    sorted_providers.sort_by(|(_, a), (_, b)| {
        match (a.sort_index, b.sort_index) {
            (Some(idx_a), Some(idx_b)) => return idx_a.cmp(&idx_b),
            (Some(_), None) => return std::cmp::Ordering::Less,
            (None, Some(_)) => return std::cmp::Ordering::Greater,
            _ => {}
        }

        match (a.created_at, b.created_at) {
            (Some(time_a), Some(time_b)) => return time_a.cmp(&time_b),
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            _ => {}
        }

        a.name.cmp(&b.name)
    });

    for (id, provider) in sorted_providers {
        let is_current = manager.current == *id;
        let item = CheckMenuItem::with_id(
            app,
            format!("{}{}", section.prefix, id),
            &provider.name,
            true,
            is_current,
            None::<&str>,
        )
        .map_err(|e| AppError::Message(format!("创建{}菜单项失败: {e}", section.log_name)))?;
        menu_builder = menu_builder.item(&item);
    }

    Ok(menu_builder)
}

/// 处理供应商托盘事件
pub fn handle_provider_tray_event(app: &tauri::AppHandle, event_id: &str) -> bool {
    for section in TRAY_SECTIONS.iter() {
        if let Some(suffix) = event_id.strip_prefix(section.prefix) {
            // 处理 Auto 点击
            if suffix == AUTO_SUFFIX {
                log::info!("切换到{} Auto模式", section.log_name);
                let app_handle = app.clone();
                let app_type = section.app_type.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    if let Err(e) = handle_auto_click(&app_handle, &app_type) {
                        log::error!("切换{}Auto模式失败: {e}", section.log_name);
                    }
                });
                return true;
            }

            // 处理供应商点击
            log::info!("切换到{}供应商: {suffix}", section.log_name);
            let app_handle = app.clone();
            let provider_id = suffix.to_string();
            let app_type = section.app_type.clone();
            tauri::async_runtime::spawn_blocking(move || {
                if let Err(e) = handle_provider_click(&app_handle, &app_type, &provider_id) {
                    log::error!("切换{}供应商失败: {e}", section.log_name);
                }
            });
            return true;
        }
    }
    false
}

/// 处理 Auto 点击：启用 proxy 和 auto_failover
fn handle_auto_click(app: &tauri::AppHandle, app_type: &AppType) -> Result<(), AppError> {
    if let Some(app_state) = app.try_state::<AppState>() {
        let app_type_str = app_type.as_str();

        // 强一致语义：Auto 模式开启后立即切到队列 P1（P1→P2→...）
        // 若队列为空，则尝试把“当前供应商”自动加入队列作为 P1，避免用户陷入无法开启的死锁。
        let mut queue = app_state.db.get_failover_queue(app_type_str)?;
        if queue.is_empty() {
            let current_id =
                crate::settings::get_effective_current_provider(&app_state.db, app_type)?;
            let Some(current_id) = current_id else {
                return Err(AppError::Message(
                    "故障转移队列为空，且未设置当前供应商，无法启用 Auto 模式".to_string(),
                ));
            };
            app_state
                .db
                .add_to_failover_queue(app_type_str, &current_id)?;
            queue = app_state.db.get_failover_queue(app_type_str)?;
        }

        let p1_provider_id = queue
            .first()
            .map(|item| item.provider_id.clone())
            .ok_or_else(|| AppError::Message("故障转移队列为空，无法启用 Auto 模式".to_string()))?;

        // 真正启用 failover：启动代理服务 + 执行接管 + 开启 auto_failover
        let proxy_service = &app_state.proxy_service;

        // 1) 确保代理服务运行（会自动设置 proxy_enabled = true）
        let is_running = futures::executor::block_on(proxy_service.is_running());
        if !is_running {
            log::info!("[Tray] Auto 模式：启动代理服务");
            if let Err(e) = futures::executor::block_on(proxy_service.start()) {
                log::error!("[Tray] 启动代理服务失败: {e}");
                return Err(AppError::Message(format!("启动代理服务失败: {e}")));
            }
        }

        // 2) 执行 Live 配置接管（确保该 app 被代理接管）
        log::info!("[Tray] Auto 模式：对 {app_type_str} 执行接管");
        if let Err(e) =
            futures::executor::block_on(proxy_service.set_takeover_for_app(app_type_str, true))
        {
            log::error!("[Tray] 执行接管失败: {e}");
            return Err(AppError::Message(format!("执行接管失败: {e}")));
        }

        // 3) 设置 auto_failover_enabled = true
        app_state
            .db
            .set_proxy_flags_sync(app_type_str, true, true)?;

        // 3.1) 立即切到队列 P1（热切换：不写 Live，仅更新 DB/settings/备份）
        if let Err(e) = futures::executor::block_on(
            proxy_service.switch_proxy_target(app_type_str, &p1_provider_id),
        ) {
            log::error!("[Tray] Auto 模式切换到队列 P1 失败: {e}");
            return Err(AppError::Message(format!(
                "Auto 模式切换到队列 P1 失败: {e}"
            )));
        }

        // 4) 更新托盘菜单
        if let Ok(new_menu) = create_tray_menu(app, app_state.inner()) {
            if let Some(tray) = app.tray_by_id("main") {
                let _ = tray.set_menu(Some(new_menu));
            }
        }

        // 5) 发射事件到前端
        let event_data = serde_json::json!({
            "appType": app_type_str,
            "proxyEnabled": true,
            "autoFailoverEnabled": true,
            "providerId": p1_provider_id
        });
        if let Err(e) = app.emit("proxy-flags-changed", event_data.clone()) {
            log::error!("发射 proxy-flags-changed 事件失败: {e}");
        }
        // 发射 provider-switched 事件（保持向后兼容，Auto 切换也算一种切换）
        if let Err(e) = app.emit("provider-switched", event_data) {
            log::error!("发射 provider-switched 事件失败: {e}");
        }
    }
    Ok(())
}

/// 处理供应商点击：关闭 auto_failover + 切换供应商
fn handle_provider_click(
    app: &tauri::AppHandle,
    app_type: &AppType,
    provider_id: &str,
) -> Result<(), AppError> {
    if let Some(app_state) = app.try_state::<AppState>() {
        let app_type_str = app_type.as_str();

        // 获取当前 proxy 状态，保持 enabled 不变，只关闭 auto_failover
        let (proxy_enabled, _) = app_state.db.get_proxy_flags_sync(app_type_str);
        app_state
            .db
            .set_proxy_flags_sync(app_type_str, proxy_enabled, false)?;

        // 切换供应商
        crate::commands::switch_provider(
            app_state.clone(),
            app_type_str.to_string(),
            provider_id.to_string(),
        )
        .map_err(AppError::Message)?;

        // 更新托盘菜单
        if let Ok(new_menu) = create_tray_menu(app, app_state.inner()) {
            if let Some(tray) = app.tray_by_id("main") {
                let _ = tray.set_menu(Some(new_menu));
            }
        }

        // 发射事件到前端
        let event_data = serde_json::json!({
            "appType": app_type_str,
            "proxyEnabled": proxy_enabled,
            "autoFailoverEnabled": false,
            "providerId": provider_id
        });
        if let Err(e) = app.emit("proxy-flags-changed", event_data.clone()) {
            log::error!("发射 proxy-flags-changed 事件失败: {e}");
        }
        // 发射 provider-switched 事件（保持向后兼容）
        if let Err(e) = app.emit("provider-switched", event_data) {
            log::error!("发射 provider-switched 事件失败: {e}");
        }
    }
    Ok(())
}

/// 创建动态托盘菜单
pub fn create_tray_menu(
    app: &tauri::AppHandle,
    app_state: &AppState,
) -> Result<Menu<tauri::Wry>, AppError> {
    let app_settings = crate::settings::get_settings();
    let tray_texts = TrayTexts::from_language(app_settings.language.as_deref().unwrap_or("zh"));

    // Get visible apps setting, default to all visible
    let visible_apps = app_settings.visible_apps.unwrap_or_default();

    let mut menu_builder = MenuBuilder::new(app);

    // 顶部：打开主界面
    let show_main_item =
        MenuItem::with_id(app, "show_main", tray_texts.show_main, true, None::<&str>)
            .map_err(|e| AppError::Message(format!("创建打开主界面菜单失败: {e}")))?;
    menu_builder = menu_builder.item(&show_main_item).separator();
    menu_builder = append_forwarder_section(app, menu_builder, &tray_texts)?;

    // 直接添加所有供应商到主菜单（扁平化结构，更简单可靠）
    // Only add visible app sections
    for section in TRAY_SECTIONS.iter() {
        // Skip hidden apps
        if !visible_apps.is_visible(&section.app_type) {
            continue;
        }

        let app_type_str = section.app_type.as_str();
        let providers = app_state.db.get_all_providers(app_type_str)?;

        // 使用有效的当前供应商 ID（验证存在性，自动清理失效 ID）
        let current_id =
            crate::settings::get_effective_current_provider(&app_state.db, &section.app_type)?
                .unwrap_or_default();

        let manager = crate::provider::ProviderManager {
            providers,
            current: current_id,
        };

        menu_builder = append_provider_section(
            app,
            menu_builder,
            Some(&manager),
            section,
            &tray_texts,
            app_state,
        )?;

        // 在每个 section 后添加分隔符
        menu_builder = menu_builder.separator();
    }

    // 退出菜单（分隔符已在上面的 section 循环中添加）
    let quit_item = MenuItem::with_id(app, "quit", tray_texts.quit, true, None::<&str>)
        .map_err(|e| AppError::Message(format!("创建退出菜单失败: {e}")))?;

    menu_builder = menu_builder.item(&quit_item);

    let menu = menu_builder
        .build()
        .map_err(|e| AppError::Message(format!("构建菜单失败: {e}")))?;
    cache_tray_menu(&menu);
    Ok(menu)
}

#[cfg(target_os = "macos")]
pub fn apply_tray_policy(app: &tauri::AppHandle, dock_visible: bool) {
    use tauri::ActivationPolicy;

    let desired_policy = if dock_visible {
        ActivationPolicy::Regular
    } else {
        ActivationPolicy::Accessory
    };

    if let Err(err) = app.set_dock_visibility(dock_visible) {
        log::warn!("设置 Dock 显示状态失败: {err}");
    }

    if let Err(err) = app.set_activation_policy(desired_policy) {
        log::warn!("设置激活策略失败: {err}");
    }
}

/// 处理托盘菜单事件
pub fn handle_tray_menu_event(app: &tauri::AppHandle, event_id: &str) {
    log::info!("处理托盘菜单事件: {event_id}");

    match event_id {
        "show_main" => {
            if let Some(window) = app.get_webview_window("main") {
                #[cfg(target_os = "windows")]
                {
                    let _ = window.set_skip_taskbar(false);
                }
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
                #[cfg(target_os = "macos")]
                {
                    apply_tray_policy(app, true);
                }
            }
        }
        "quit" => {
            log::info!("退出应用");
            app.exit(0);
        }
        _ => {
            if handle_provider_tray_event(app, event_id) {
                return;
            }
            if handle_forwarder_info_event(event_id) {
                return;
            }
            log::warn!("未处理的菜单事件: {event_id}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::forwarder::{ForwarderRouteStatus, ForwarderTokenStatus, ForwarderTokenUsage};

    fn mock_forwarder_status() -> ForwarderStatus {
        ForwarderStatus {
            running: true,
            route_count: 2,
            routes: vec![
                ForwarderRouteStatus {
                    app_type: "codex".to_string(),
                    provider_id: "provider-1".to_string(),
                    local_port: 56101,
                    local_url: "http://localhost:56101".to_string(),
                    upstream_base_url: "https://example.com/v1".to_string(),
                    connection_override: "127.0.0.1:8080".to_string(),
                    chain: "http://localhost:56101 -> https://example.com/v1".to_string(),
                    request_count: 3,
                    total_upload_bytes: 1200,
                    total_download_bytes: 3400,
                    upload_bps: 20.0,
                    download_bps: 40.0,
                    started_at_ms: 1,
                    last_active_at_ms: Some(2),
                    token_status: ForwarderTokenStatus::Available,
                    token_usage: Some(ForwarderTokenUsage {
                        input_tokens: 100,
                        output_tokens: 50,
                        cache_read_tokens: 10,
                        cache_creation_tokens: 0,
                    }),
                },
                ForwarderRouteStatus {
                    app_type: "claude".to_string(),
                    provider_id: "provider-2".to_string(),
                    local_port: 56102,
                    local_url: "http://localhost:56102".to_string(),
                    upstream_base_url: "https://api.anthropic.com/v1".to_string(),
                    connection_override: "127.0.0.1:8081".to_string(),
                    chain: "http://localhost:56102 -> https://api.anthropic.com/v1".to_string(),
                    request_count: 2,
                    total_upload_bytes: 100 * 1024,
                    total_download_bytes: 4500 * 1024,
                    upload_bps: 0.0,
                    download_bps: 0.0,
                    started_at_ms: 1,
                    last_active_at_ms: Some(2),
                    token_status: ForwarderTokenStatus::Available,
                    token_usage: Some(ForwarderTokenUsage {
                        input_tokens: 25_600,
                        output_tokens: 1_420,
                        cache_read_tokens: 0,
                        cache_creation_tokens: 0,
                    }),
                },
            ],
            active_apps: vec!["codex".to_string(), "claude".to_string()],
            total_request_count: 5,
            total_upload_bytes: 1200 + 100 * 1024,
            total_download_bytes: 3400 + 4500 * 1024,
            upload_bps: 20.0,
            download_bps: 40.0,
            started_at_ms: Some(1),
            token_status: ForwarderTokenStatus::Available,
            token_usage: Some(ForwarderTokenUsage {
                input_tokens: 25_700,
                output_tokens: 1_470,
                cache_read_tokens: 10,
                cache_creation_tokens: 0,
            }),
        }
    }

    #[test]
    fn format_token_compact_uses_k_and_w() {
        assert_eq!(format_token_compact(1420), "1.42K TK");
        assert_eq!(format_token_compact(25_600), "2.56W TK");
    }

    #[test]
    fn build_forwarder_app_summaries_aggregates_per_app() {
        let status = mock_forwarder_status();
        let summaries = build_forwarder_app_summaries(&status);
        assert_eq!(summaries.len(), 2);

        let codex = summaries
            .iter()
            .find(|s| s.app_key == "codex")
            .expect("codex summary");
        assert_eq!(codex.upload_bytes, 1200);
        assert_eq!(codex.download_bytes, 3400);
        assert_eq!(codex.output_tokens, Some(50));
        assert_eq!(codex.input_tokens, Some(100));

        let claude = summaries
            .iter()
            .find(|s| s.app_key == "claude")
            .expect("claude summary");
        assert_eq!(claude.upload_bytes, 100 * 1024);
        assert_eq!(claude.download_bytes, 4500 * 1024);
        assert_eq!(claude.output_tokens, Some(1_420));
        assert_eq!(claude.input_tokens, Some(25_600));
    }

    #[test]
    fn app_lines_follow_expected_layout() {
        let status = mock_forwarder_status();
        let summaries = build_forwarder_app_summaries(&status);
        let claude = summaries
            .iter()
            .find(|s| s.app_key == "claude")
            .expect("claude summary");

        let out = app_out_line(claude);
        let input = app_in_line(claude);
        assert_eq!(out, "     OUT: 100KB  1.42K TK");
        assert_eq!(input, "     IN: 4.4MB  2.56W TK");
    }

    #[test]
    fn build_forwarder_app_summaries_skips_when_not_running() {
        let mut status = mock_forwarder_status();
        status.running = false;
        assert!(build_forwarder_app_summaries(&status).is_empty());
    }

    #[test]
    fn handle_forwarder_info_event_swallow_clicks() {
        assert!(handle_forwarder_info_event("forwarder_info_app_0"));
        assert!(handle_forwarder_info_event("forwarder_info_out_2"));
        assert!(!handle_forwarder_info_event("codex_provider_1"));
    }
}
