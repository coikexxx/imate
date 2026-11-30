use std::sync::Mutex;
use std::time::Duration;
use serde::Serialize;
use tauri::State;

use crate::adapters::RunMode;
use crate::cli_registry::{self, CliInfo};
use crate::error::{AppError, AppResult};
use super::runtime::{lock, AppState};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MemberCliInfo {
    #[serde(flatten)]
    cli: CliInfo,
    execution_permissions: Option<&'static crate::execution_permissions::PermissionProfile>,
}

/// 探测要逐个启动 CLI 取版本号，耗时较长，放到后台线程执行以免卡住界面。
#[tauri::command(async)]
pub fn list_clis() -> Vec<MemberCliInfo> {
    cli_registry::detect_all().into_iter().map(|cli| MemberCliInfo {
        execution_permissions: crate::execution_permissions::profile(&cli.id),
        cli,
    }).collect()
}

#[tauri::command]
pub fn get_network_proxy(state: State<'_, AppState>) -> AppResult<crate::proxy::ProxyState> {
    let conn = lock(&state)?;
    Ok(crate::proxy::state(crate::proxy::load(&conn)?))
}

#[tauri::command]
pub fn save_network_proxy(state: State<'_, AppState>, settings: crate::proxy::ProxySettings) -> AppResult<crate::proxy::ProxyState> {
    let conn = lock(&state)?;
    crate::proxy::save(&conn, &settings)?;
    Ok(crate::proxy::state(crate::proxy::load(&conn)?))
}

#[tauri::command]
pub fn get_runtime_settings(state: State<'_, AppState>) -> AppResult<crate::runtime_settings::RuntimeSettings> {
    let conn = lock(&state)?;
    crate::runtime_settings::load(&conn)
}

#[tauri::command]
pub fn save_runtime_settings(state: State<'_, AppState>, settings: crate::runtime_settings::RuntimeSettings) -> AppResult<crate::runtime_settings::RuntimeSettings> {
    let conn = lock(&state)?;
    crate::runtime_settings::save(&conn, &settings)
}

#[tauri::command]
pub fn get_dsh_settings(state: State<'_, AppState>) -> AppResult<crate::dsh_config::DshSettings> {
    let conn = lock(&state)?; crate::dsh_config::load(&conn)
}

#[tauri::command]
pub fn save_dsh_settings(state: State<'_, AppState>, settings: crate::dsh_config::DshSettings) -> AppResult<crate::dsh_config::DshSettings> {
    let conn = lock(&state)?; crate::dsh_config::save(&conn, &settings)?; Ok(settings)
}

#[tauri::command]
pub async fn list_dsh_models(state: State<'_, AppState>, profile: crate::dsh_config::Profile) -> AppResult<crate::dsh_config::DshCatalog> {
    let cli = cli_registry::resolve_cli("dsh")?;
    let mut settings = { let conn = state.db_lock()?; crate::dsh_config::load(&conn)? };
    settings.profile = profile;
    let proxy = { let conn = state.db_lock()?; crate::proxy::load(&conn)? };
    let environment = crate::proxy::resolve(&proxy)?.map(|proxy| crate::proxy::overrides(&proxy)).unwrap_or_default();
    let capture: crate::dsh_config::CatalogCapture = std::sync::Arc::new(Mutex::new(None));
    let adapter = crate::adapters::dsh::DshAdapter::new(cli.program.clone(), RunMode::Discuss).with_environment(&cli)
        .with_settings(settings).for_catalog(capture.clone());
    let adapter = crate::proxy::ProxyAdapter::new(Box::new(adapter), environment);
    let id = format!("dsh-catalog:{}", uuid::Uuid::new_v4());
    let cancellation = state.runtime_lock()?.reserve(&id, &id)?;
    let request = crate::adapters::TurnRequest { prompt: "读取模型目录".into(), session_id: None, cwd: std::env::temp_dir(), mode: RunMode::Discuss, model: None };
    let config = crate::runner::RunnerConfig { model_idle_timeout: Duration::from_secs(40), discuss_timeout: Duration::from_secs(45),
        stdout_close_grace: Duration::from_secs(3), ..Default::default() };
    let outcome = crate::runner::run_turn_managed(Box::new(adapter), request, cancellation, |_| {}, config, None, |_| Ok(())).await;
    state.runtime_lock()?.remove(&id, &id);
    if outcome.status != "ok" { return Err(AppError::Invalid("读取 Dsh 模型失败，请在 Dsh 中检查 profile、登录和网络后刷新".into())); }
    let catalog = capture.lock().map_err(|_| AppError::Invalid("Dsh 模型目录暂不可用".into()))?.take()
        .ok_or_else(|| AppError::Invalid("Dsh 没有返回可识别的模型目录".into()))?;
    Ok(catalog)
}


#[tauri::command]
pub async fn draft_rules(app: tauri::AppHandle, state: State<'_, AppState>, input: crate::assistant::DraftInput) -> AppResult<crate::assistant::DraftResponse> {
    crate::assistant::run_draft(app, &state, crate::assistant::DraftKind::Rules, input).await
}

#[tauri::command]
pub async fn draft_persona(app: tauri::AppHandle, state: State<'_, AppState>, input: crate::assistant::DraftInput) -> AppResult<crate::assistant::DraftResponse> {
    crate::assistant::run_draft(app, &state, crate::assistant::DraftKind::Persona, input).await
}

#[tauri::command]
pub async fn cancel_draft(state: State<'_, AppState>, draft_id: String) -> AppResult<()> {
    let run_id = state.close_draft(&draft_id)?;
    if let Some(run_id) = run_id {
        let key = format!("draft:{draft_id}");
        let start = tokio::time::Instant::now();
        while state.runtime_lock()?.current(&key, &run_id) {
            if start.elapsed() >= Duration::from_secs(8) { return Err(AppError::Invalid("助理仍在清理中，请检查残留进程".into())); }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    Ok(())
}
