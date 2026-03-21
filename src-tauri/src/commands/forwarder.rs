use tauri::State;

use crate::services::ProviderService;
use crate::store::AppState;

#[tauri::command]
pub fn get_forwarder_status(
    _state: State<'_, AppState>,
    _app: tauri::AppHandle,
) -> crate::forwarder::ForwarderStatus {
    crate::forwarder::get_status()
}

#[tauri::command]
pub fn refresh_forwarder_routes(
    state: State<'_, AppState>,
    _app: tauri::AppHandle,
) -> Result<crate::forwarder::ForwarderStatus, String> {
    ProviderService::restore_forwarder_routes_on_startup(state.inner())
        .map_err(|e| e.to_string())?;
    Ok(crate::forwarder::get_status())
}
