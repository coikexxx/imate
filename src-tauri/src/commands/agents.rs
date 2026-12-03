use tauri::State;

use crate::error::{AppError, AppResult};
use crate::store::agents::{self, Agent, NewAgent};
use crate::store::projects;
use super::runtime::{lock, AppState};

#[tauri::command]
pub fn create_agent(
    state: State<'_, AppState>,
    project_id: String,
    input: NewAgent,
) -> AppResult<Agent> {
    let runtime = state.runtime_lock()?;
    let conn = lock(&state)?;
    if input.is_leader {
        runtime.ensure_project_idle(&project_id)?;
        if projects::get(&conn, &project_id)?.status != "idle" {
            return Err(AppError::Invalid("请在项目空闲时更换组长".into()));
        }
    }
    crate::cli_config::ensure_selectable(&conn, &input.cli)?;
    let tx = conn.unchecked_transaction()?;
    let agent = agents::create(&tx, &project_id, &input)?;
    tx.commit()?;
    Ok(agent)
}

#[tauri::command]
pub fn update_agent(state: State<'_, AppState>, id: String, input: NewAgent) -> AppResult<Agent> {
    state.update_member(&id, &input)
}

impl AppState {
    pub(super) fn update_member(&self, id: &str, input: &NewAgent) -> AppResult<Agent> {
        let runtime = self.runtime_lock()?;
        let conn = self.db_lock()?;
        let old = agents::get(&conn, id)?;
        crate::cli_config::ensure_cli_change_allowed(&conn, &old.cli, &input.cli)?;
        let permission = crate::execution_permissions::normalize(&input.cli, input.execution_permission.as_deref())?;
        // 切换 CLI 也会更换执行权限策略，包括未显式选择档位的成员。
        let permission_changed = old.cli != input.cli || permission != old.execution_permission.as_deref();
        let leader_changed = old.is_leader != input.is_leader;
        let model = input.model.as_deref().map(str::trim).filter(|model| !model.is_empty());
        if permission_changed || leader_changed || old.model.as_deref() != model {
            runtime.ensure_project_idle(&old.project_id)?;
        }
        if (permission_changed || leader_changed) && projects::get(&conn, &old.project_id)?.status != "idle" {
            return Err(AppError::Invalid(if leader_changed {
                "请在项目空闲时更换组长".into()
            } else {
                "请在项目空闲时修改成员 CLI 或执行权限".into()
            }));
        }
        let tx = conn.unchecked_transaction()?;
        let agent = agents::update(&tx, id, input)?;
        tx.commit()?;
        Ok(agent)
    }
}

#[tauri::command]
pub fn delete_agent(state: State<'_, AppState>, id: String) -> AppResult<()> {
    let runtime = state.runtime_lock()?;
    let conn = lock(&state)?;
    runtime.ensure_project_idle(&agents::get(&conn, &id)?.project_id)?;
    let tx = conn.unchecked_transaction()?;
    agents::delete(&tx, &id)?;
    tx.commit()?;
    Ok(())
}

#[tauri::command]
pub fn reset_agent_session(state: State<'_, AppState>, id: String) -> AppResult<Agent> {
    let runtime = state.runtime_lock()?;
    let conn = lock(&state)?;
    let existing = agents::get(&conn, &id)?;
    runtime.ensure_project_idle(&existing.project_id)?;
    let tx = conn.unchecked_transaction()?;
    agents::set_session(&tx, &id, None)?;
    projects::touch(&tx, &existing.project_id)?;
    tx.commit()?;
    agents::get(&conn, &id)
}

