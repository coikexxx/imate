use std::path::Path;
use serde::Serialize;
use tauri::State;

use crate::error::AppResult;
use crate::project_setup::{self, NewProject};
use crate::store::agents::{self, Agent};
use crate::store::projects::{self, Project, ProjectSummary};
use super::runtime::{lock, require_project_cleanup_confirmed, AppState, RULES_DIGEST_PREFIX};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectDetail {
    pub project: Project,
    pub agents: Vec<Agent>,
    pub folder_exists: bool,
}


#[tauri::command]
pub fn list_projects(state: State<'_, AppState>) -> AppResult<Vec<ProjectSummary>> {
    let conn = lock(&state)?;
    projects::list(&conn)
}

#[tauri::command]
pub fn create_project(state: State<'_, AppState>, input: NewProject) -> AppResult<Project> {
    let conn = lock(&state)?;
    project_setup::create_full(&conn, &input)
}

#[tauri::command]
pub fn get_project(state: State<'_, AppState>, id: String) -> AppResult<ProjectDetail> {
    let conn = lock(&state)?;
    let project = projects::get(&conn, &id)?;
    let agents = agents::list(&conn, &id)?;
    let folder_exists = Path::new(&project.folder_path).is_dir();
    Ok(ProjectDetail {
        project,
        agents,
        folder_exists,
    })
}

#[tauri::command]
pub fn update_project(
    state: State<'_, AppState>,
    id: String,
    name: String,
    description: String,
    folder_path: String,
) -> AppResult<Project> {
    let runtime = state.runtime_lock()?;
    let conn = lock(&state)?;
    let project = projects::get(&conn, &id)?;
    let folder_changed = project.folder_path != folder_path.trim();
    if folder_changed {
        runtime.ensure_project_idle(&id)?;
    }
    let updated = projects::update(&conn, &id, &name, &description, &folder_path)?;
    if folder_changed {
        state.watch.remove(&id);
        conn.execute("DELETE FROM settings WHERE key=?1", [format!("{RULES_DIGEST_PREFIX}{id}")])?;
    }
    Ok(updated)
}

#[tauri::command]
pub fn delete_project(state: State<'_, AppState>, id: String) -> AppResult<()> {
    let runtime = state.runtime_lock()?;
    runtime.ensure_project_idle(&id)?;
    let conn = lock(&state)?;
    require_project_cleanup_confirmed(&conn, &id)?;
    state.watch.remove(&id);
    conn.execute("DELETE FROM settings WHERE key=?1", [format!("{RULES_DIGEST_PREFIX}{id}")])?;
    projects::delete(&conn, &id)
}

