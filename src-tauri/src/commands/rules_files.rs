use std::path::Path;
use serde_json::{json, Value};
use tauri::{Manager, State};

use crate::error::{AppError, AppResult};
use crate::rules::{self, RuleDoc};
use crate::store::messages::{self, Message};
use crate::store::projects;
use crate::templates::{self, PersonaTemplate};
use super::runtime::{
    emit_events, load_rule_digest, lock, save_rule_digest, AppState,
};

/// 取项目文件夹路径。规章相关的 command 都从这里起步。
pub(super) fn project_folder(state: &State<'_, AppState>, project_id: &str) -> AppResult<String> {
    let conn = lock(state)?;
    Ok(projects::get(&conn, project_id)?.folder_path)
}

#[tauri::command]
pub fn list_rules(state: State<'_, AppState>, project_id: String) -> AppResult<Vec<RuleDoc>> {
    let folder = project_folder(&state, &project_id)?;
    rules::list(Path::new(&folder))
}

pub(super) fn emit_rule_notice(app: &tauri::AppHandle, state: &AppState, project_id: &str, message: Message) {
    let version = state.rules_version(project_id).unwrap_or_default();
    emit_events(app, vec![
        ("message:new", json!({"projectId": project_id, "runId": Value::Null, "message": message})),
        ("rules:changed", json!({"projectId": project_id, "version": version})),
    ]);
}

#[tauri::command]
pub fn save_rule(app: tauri::AppHandle, state: State<'_, AppState>, project_id: String, filename: String, content: String) -> AppResult<()> {
    let message = state.save_rule_for_project(&project_id, &filename, &content)?;
    emit_rule_notice(&app, state.inner(), &project_id, message);
    Ok(())
}

#[tauri::command]
pub fn delete_rule(app: tauri::AppHandle, state: State<'_, AppState>, project_id: String, filename: String) -> AppResult<()> {
    let message = state.delete_rule_for_project(&project_id, &filename)?;
    emit_rule_notice(&app, state.inner(), &project_id, message);
    Ok(())
}

#[tauri::command]
pub fn list_rule_templates() -> Vec<RuleDoc> {
    templates::rule_templates()
}

#[tauri::command]
pub fn list_persona_templates() -> Vec<PersonaTemplate> {
    templates::persona_templates()
}

#[tauri::command]
pub fn list_files(
    state: State<'_, AppState>,
    project_id: String,
    query: Option<String>,
) -> AppResult<crate::files::FileListing> {
    let folder = project_folder(&state, &project_id)?;
    crate::files::list_files_filtered(Path::new(&folder), query.as_deref())
}

#[tauri::command]
pub fn open_file(app: tauri::AppHandle, state: State<'_, AppState>, project_id: String, path: String) -> AppResult<()> {
    use tauri_plugin_opener::OpenerExt;
    let folder = project_folder(&state, &project_id)?;
    let target = crate::files::resolve_inside(Path::new(&folder), &path)?;
    app.opener()
        .open_path(crate::files::display_path(&target), None::<&str>)
        .map_err(|error| AppError::Invalid(format!("无法打开文件：{error}")))
}

#[tauri::command]
pub fn read_project_file(state: State<'_, AppState>, project_id: String, path: String) -> AppResult<crate::files::FilePreview> {
    let folder = project_folder(&state, &project_id)?;
    crate::files::read_file_preview(Path::new(&folder), &path)
}

#[tauri::command]
pub fn read_project_file_diff(state: State<'_, AppState>, project_id: String, path: String) -> AppResult<crate::files::FileDiff> {
    let folder = project_folder(&state, &project_id)?;
    crate::files::read_file_diff(Path::new(&folder), &path)
}

#[tauri::command]
pub fn revert_project_file(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    project_id: String,
    path: String,
) -> AppResult<()> {
    let folder = {
        let runtime = state.runtime_lock()?;
        runtime.ensure_project_idle(&project_id)?;
        let conn = lock(&state)?;
        let project = projects::get(&conn, &project_id)?;
        if matches!(project.status.as_str(), "discussing" | "executing") {
            return Err(AppError::Invalid("团队正在协作执行，请停止或等待当前轮次结束后再还原文件".into()));
        }
        project.folder_path
    };
    crate::files::revert_file(Path::new(&folder), &path)?;
    let changed = state.watch.remove_changed(&project_id, &path);
    emit_events(
        &app,
        vec![(
            "files:changed",
            serde_json::json!({
                "projectId": project_id,
                "paths": [path],
                "changed": changed,
            }),
        )],
    );
    Ok(())
}

#[tauri::command]
pub fn suggest_rule_lessons(state: State<'_, AppState>, project_id: String) -> AppResult<crate::orchestrator::lessons::RuleLessonReport> {
    let conn = lock(&state)?;
    crate::orchestrator::lessons::extract_project_lessons(&conn, &project_id)
}

#[tauri::command]
pub fn watch_project(app: tauri::AppHandle, state: State<'_, AppState>, project_id: String) -> AppResult<Vec<String>> {
    ensure_project_watch(&app, state.inner(), &project_id)?;
    Ok(state.watch.changed(&project_id))
}

/// 外部规章变化：写通知并告诉前端刷新。没有变化时什么都不发。
pub(super) fn emit_rule_sync(app: &tauri::AppHandle, state: &AppState, project_id: &str) {
    if let Ok(Some((message, version))) = state.sync_rules(project_id) {
        emit_events(app, vec![
            ("message:new", json!({"projectId": project_id, "runId": Value::Null, "message": message})),
            ("rules:changed", json!({"projectId": project_id, "version": version})),
        ]);
    }
}

/// 确保项目文件夹正在被监听。重复调用没有副作用。
pub fn ensure_project_watch(app: &tauri::AppHandle, state: &AppState, project_id: &str) -> AppResult<()> {
    let folder = {
        let conn = state.db_lock()?;
        projects::get(&conn, project_id)?.folder_path
    };
    let handle = app.clone();
    let id = project_id.to_string();
    let created = state.watch.ensure(project_id, Path::new(&folder), move |batch| {
        let state = handle.state::<AppState>();
        if !batch.paths.is_empty() {
            emit_events(&handle, vec![("files:changed", json!({
                "projectId": id, "paths": batch.paths, "changed": state.watch.changed(&id)}))]);
        }
        if batch.rules_touched {
            emit_rule_sync(&handle, state.inner(), &id);
        }
    })?;
    if created {
        // 应用没开着的时候规章也可能被改过，开始监听时先对一次账。
        emit_rule_sync(app, state, project_id);
    }
    Ok(())
}

/// 一条新指令开始：之前的高亮作废。监听启动失败不挡住发送。
pub(super) fn begin_change_window(app: &tauri::AppHandle, project_id: &str) {
    let state = app.state::<AppState>();
    let _ = ensure_project_watch(app, state.inner(), project_id);
    state.watch.reset_changed(project_id);
    emit_events(app, vec![("files:changed", json!({"projectId": project_id, "paths": [], "changed": []}))]);
}


impl AppState {
    pub fn save_rule_for_project(&self, project_id: &str, filename: &str, content: &str) -> AppResult<Message> {
        // 写文件、写通知、记摘要在同一把锁里，监听回调不会在中间插进来重复通知。
        let _guard = self.rules_lock()?;
        let folder = {
            let conn = self.db_lock()?;
            projects::get(&conn, project_id)?.folder_path
        };
        rules::validate_filename(filename)?;
        let path = Path::new(&folder);
        let existed = rules::rules_dir(path).join(filename).is_file();
        rules::save(path, filename, content)?;
        let operation = if existed { "替换" } else { "新增" };
        self.record_rule_notice(project_id, path, operation, filename, Some(content))
    }

    pub fn delete_rule_for_project(&self, project_id: &str, filename: &str) -> AppResult<Message> {
        let _guard = self.rules_lock()?;
        let folder = {
            let conn = self.db_lock()?;
            projects::get(&conn, project_id)?.folder_path
        };
        rules::validate_filename(filename)?;
        let path = Path::new(&folder);
        rules::delete(path, filename)?;
        self.record_rule_notice(project_id, path, "删除", filename, None)
    }

    fn record_rule_notice(&self, project_id: &str, folder: &Path, operation: &str, filename: &str, content: Option<&str>) -> AppResult<Message> {
        let current = rules::list(folder)?;
        let notice = rules::change_notice(operation, filename, content, &current);
        let conn = self.db_lock()?;
        let tx = conn.unchecked_transaction()?;
        let message = messages::insert(&tx, project_id, "system", None, "system", &notice)?;
        save_rule_digest(&tx, project_id, &rules::digest_map(&current))?;
        tx.commit()?;
        Ok(message)
    }

    /// 比对磁盘上的规章和上次记录的摘要。有外部变化时写一条系统消息并返回它。
    pub fn sync_rules(&self, project_id: &str) -> AppResult<Option<(Message, String)>> {
        let _guard = self.rules_lock()?;
        let folder = {
            let conn = self.db_lock()?;
            projects::get(&conn, project_id)?.folder_path
        };
        // 项目文件夹整个不在时由项目页提示重新选择，不当成规章被清空。
        if !Path::new(&folder).is_dir() {
            return Ok(None);
        }
        let current = rules::list(Path::new(&folder))?;
        let digest = rules::digest_map(&current);
        let conn = self.db_lock()?;
        let Some(previous) = load_rule_digest(&conn, project_id)? else {
            save_rule_digest(&conn, project_id, &digest)?;
            return Ok(None);
        };
        let Some(notice) = rules::external_change_notice(&previous, &current) else {
            return Ok(None);
        };
        let tx = conn.unchecked_transaction()?;
        let message = messages::insert(&tx, project_id, "system", None, "system", &notice)?;
        save_rule_digest(&tx, project_id, &digest)?;
        tx.commit()?;
        Ok(Some((message, rules::fingerprint(&current))))
    }

    pub fn rules_version(&self, project_id: &str) -> AppResult<String> {
        let folder = {
            let conn = self.db_lock()?;
            projects::get(&conn, project_id)?.folder_path
        };
        Ok(rules::fingerprint(&rules::list(Path::new(&folder))?))
    }

}
