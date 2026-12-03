use std::path::Path;
use std::sync::Mutex;

use serde_json::{json, Value};
use tauri::{Manager, State};

use crate::adapters::{AgentEvent, RunMode};
use crate::chat::ChatService;
use crate::cli_registry;
use crate::error::{AppError, AppResult};
use crate::store::agents;
use crate::store::messages::{self, Message};
use crate::store::{projects, runs};
use super::rules_files::begin_change_window;
use super::runtime::{
    configure_member_adapter, emit_events, load_owners, lock, make_adapter, remove_owner,
    require_project_cleanup_confirmed, save_owner, AppState, RuntimeSnapshot, SendMessageResponse,
    StartedMessage,
};
use super::team::{drive_team, AcceptedMessage};

impl AppState {
    pub fn prepare_send(&self, project_id: &str, content: &str, cli: &crate::cli_registry::ResolvedCli) -> AppResult<StartedMessage> {
        let mut runtime = self.runtime_lock()?;
        runtime.ensure_project_idle(project_id)?;
        let conn = self.db_lock()?;
        require_project_cleanup_confirmed(&conn, project_id)?;
        let project = projects::get(&conn, project_id)?;
        let folder = Path::new(&project.folder_path).canonicalize().map_err(|_| AppError::Invalid("项目目录不存在或无法读取".into()))?;
        if !folder.is_dir() { return Err(AppError::Invalid("项目路径不是文件夹".into())); }
        let roster = agents::list(&conn, project_id)?;
        let (agent, _) = crate::chat::resolve_recipient(content, &roster)?;
        if cli.info.id != agent.cli || !cli.info.supported { return Err(AppError::Invalid("成员 CLI 在发送前已改变，请重新发送".into())); }
        let reservation = crate::store::new_id();
        let cancellation = runtime.reserve(project_id, &reservation)?;
        if let Err(error) = runtime.reserve_directory(&folder, &reservation) {
            runtime.remove(project_id, &reservation); return Err(error);
        }
        let prepared = (|| {
            let tx = conn.unchecked_transaction()?;
            let user = messages::insert(&tx, project_id, "user", None, "chat", content.trim())?;
            let prepared = ChatService::send(&tx, project_id, user.id, false)?;
            let request = ChatService::request(&prepared, folder.clone());
            runtime.reserve_session(&prepared.agent.cli, request.session_id.as_deref(), &reservation)?;
            let baseline = request.session_id.as_deref().map(|id| runs::latest_usage(&tx, &prepared.agent.id, id)).transpose()?.flatten()
                .and_then(|value| serde_json::from_value(value).ok());
            let mode_str = if request.mode == RunMode::Discuss { "discuss" } else { "execute" };
            let mut adapter = make_adapter(cli, request.mode, baseline.clone())?;
            configure_member_adapter(adapter.as_mut(), &prepared.agent, false)?;
            let spec = adapter.build_command(&request);
            let command = serde_json::to_string(&json!({"program":spec.program, "args":spec.args}))
                .map_err(|e| AppError::Invalid(e.to_string()))?;
            let run = runs::insert_running(&tx, Some(&prepared.agent.id), mode_str, &command, request.session_id.as_deref())?;
            runs::set_requested_model(&tx, &run.id, request.model.as_deref())?;
            let placeholder = messages::insert(&tx, project_id, "assistant", Some(&prepared.agent.id), "chat", "")?;
            messages::set_run(&tx, placeholder.id, &run.id)?;
            save_owner(&tx, &self.new_owner(&run.id, Some(project_id), None, &folder))?;
            tx.execute("UPDATE projects SET status='executing',updated_at=?1 WHERE id=?2", rusqlite::params![crate::store::now_ms(), project_id])?;
            if content.trim().starts_with('@') {
                crate::orchestrator::open_direct_instruction_in(&tx, project_id, user.id, &prepared.agent.id)?;
            }
            tx.commit()?;
            Ok::<_, AppError>((prepared, request, baseline, run.id, placeholder.id, user))
        })();
        let (prepared, request, baseline, run_id, agent_message_id, user_message) = match prepared {
            Ok(value) => value,
            Err(error) => { runtime.remove(project_id, &reservation); return Err(error); }
        };
        // 用实际数据库 runId 替换原子预留号，取消 sender 保持不变。
        if let Some((id, _)) = runtime.runs.get_mut(project_id) { *id = run_id.clone(); }
        for id in runtime.directories.values_mut() { if id == &reservation { *id = run_id.clone(); } }
        for id in runtime.sessions.values_mut() { if id == &reservation { *id = run_id.clone(); } }
        runtime.generations.remove(&reservation); runtime.generations.insert(run_id.clone(), 0);
        runtime.snapshots.insert(project_id.into(), RuntimeSnapshot::new(
            project_id, &run_id, &prepared.agent.id, Some(agent_message_id), "直接对话",
        ));
        Ok(StartedMessage { prepared, request, run_id, user_message, agent_message_id, cancellation, baseline })
    }
    /// 用户消息和直接指令已经落库。这里只补运行预留、占位消息和执行回合。
    pub fn launch_existing_message(&self, project_id: &str, user_message_id: i64, cli: &crate::cli_registry::ResolvedCli) -> AppResult<StartedMessage> {
        let mut runtime = self.runtime_lock()?;
        runtime.ensure_project_idle(project_id)?;
        let conn = self.db_lock()?;
        require_project_cleanup_confirmed(&conn, project_id)?;
        let project = projects::get(&conn, project_id)?;
        let folder = Path::new(&project.folder_path).canonicalize().map_err(|_| AppError::Invalid("项目目录不存在或无法读取".into()))?;
        if !folder.is_dir() { return Err(AppError::Invalid("项目路径不是文件夹".into())); }
        let roster = agents::list(&conn, project_id)?;
        let user_message = messages::get(&conn, user_message_id)?;
        let (agent, _) = crate::chat::resolve_recipient(&user_message.content, &roster)?;
        if cli.info.id != agent.cli || !cli.info.supported { return Err(AppError::Invalid("成员 CLI 在发送前已改变，请重新发送".into())); }
        let reservation = crate::store::new_id();
        let cancellation = runtime.reserve(project_id, &reservation)?;
        if let Err(error) = runtime.reserve_directory(&folder, &reservation) {
            runtime.remove(project_id, &reservation);
            return Err(error);
        }
        let prepared_result = (|| {
            let tx = conn.unchecked_transaction()?;
            let prepared = ChatService::send(&tx, project_id, user_message_id, false)?;
            let request = ChatService::request(&prepared, folder.clone());
            runtime.reserve_session(&prepared.agent.cli, request.session_id.as_deref(), &reservation)?;
            let baseline = request.session_id.as_deref().map(|id| runs::latest_usage(&tx, &prepared.agent.id, id)).transpose()?.flatten()
                .and_then(|value| serde_json::from_value(value).ok());
            let mode_str = if request.mode == RunMode::Discuss { "discuss" } else { "execute" };
            let mut adapter = make_adapter(cli, request.mode, baseline.clone())?;
            configure_member_adapter(adapter.as_mut(), &prepared.agent, false)?;
            let spec = adapter.build_command(&request);
            let command = serde_json::to_string(&json!({"program": spec.program, "args": spec.args})).map_err(|e| AppError::Invalid(e.to_string()))?;
            let run = runs::insert_running(&tx, Some(&prepared.agent.id), mode_str, &command, request.session_id.as_deref())?;
            runs::set_requested_model(&tx, &run.id, request.model.as_deref())?;
            let placeholder = messages::insert(&tx, project_id, "assistant", Some(&prepared.agent.id), "chat", "")?;
            messages::set_run(&tx, placeholder.id, &run.id)?;
            save_owner(&tx, &self.new_owner(&run.id, Some(project_id), None, &folder))?;
            tx.execute("UPDATE projects SET status='executing',updated_at=?1 WHERE id=?2", rusqlite::params![crate::store::now_ms(), project_id])?;
            tx.commit()?;
            Ok::<_, AppError>((prepared, request, baseline, run.id, placeholder.id))
        })();
        let (prepared, request, baseline, run_id, agent_message_id) = match prepared_result {
            Ok(value) => value,
            Err(error) => { runtime.remove(project_id, &reservation); return Err(error); }
        };
        if let Some((id, _)) = runtime.runs.get_mut(project_id) { *id = run_id.clone(); }
        for id in runtime.directories.values_mut() { if id == &reservation { *id = run_id.clone(); } }
        for id in runtime.sessions.values_mut() { if id == &reservation { *id = run_id.clone(); } }
        runtime.generations.remove(&reservation); runtime.generations.insert(run_id.clone(), 0);
        runtime.snapshots.insert(project_id.into(), RuntimeSnapshot::new(
            project_id, &run_id, &prepared.agent.id, Some(agent_message_id), "直接对话",
        ));
        Ok(StartedMessage { prepared, request, run_id, user_message, agent_message_id, cancellation, baseline })
    }
    pub fn apply_project_event(&self, started: &StartedMessage, event: AgentEvent) -> AppResult<Vec<(&'static str, Value)>> {
        let mut runtime = self.runtime_lock()?;
        let project_id = &started.prepared.agent.project_id;
        if !runtime.accepts_events(project_id, &started.run_id) { return Ok(vec![]); }
        let conn = self.db_lock()?;
        ChatService::on_event(&conn, &started.prepared, &started.run_id, &event)?;
        let Some(snapshot) = runtime.snapshots.get_mut(project_id) else { return Ok(vec![]); };
        let mut emitted = Vec::new();
        let activity = match event {
            AgentEvent::TextDelta { text } => {
                let first_writing = snapshot.activities.last().map(|a| a.kind.as_str()) != Some("writing");
                snapshot.seq += 1; snapshot.partial_text.push_str(&text); snapshot.status = "talking".into();
                messages::update_content(&conn, started.agent_message_id, &snapshot.partial_text)?;
                emitted.push(("message:delta", json!({"projectId": project_id, "runId": started.run_id,
                    "agentId": started.prepared.agent.id, "seq": snapshot.seq, "text": text})));
                first_writing.then(|| ("writing", "正在生成回复…".to_string()))
            }
            AgentEvent::ToolUse { summary, .. } => {
                snapshot.status = "working".into();
                Some(("tool", summary))
            }
            AgentEvent::ToolState { active: true } => { snapshot.status = "working".into(); None }
            AgentEvent::ToolState { active: false } => {
                snapshot.status = "thinking".into();
                let was_tool = snapshot.activities.last().map(|a| a.kind.as_str()) == Some("tool");
                was_tool.then(|| ("thinking", "正在整理工具结果…".to_string()))
            }
            AgentEvent::Thinking { summary } => {
                snapshot.status = "thinking".into();
                Some(("thinking", summary))
            }
            AgentEvent::Error { .. } => { snapshot.status = "error".into(); None }
            _ => None,
        };
        if let Some((kind, text)) = activity {
            let entry = snapshot.push_activity(kind, text);
            emitted.push(("run:activity", json!({
                "projectId": project_id,
                "runId": started.run_id,
                "agentId": started.prepared.agent.id,
                "stage": snapshot.stage,
                "startedAt": snapshot.started_at,
                "entry": entry,
            })));
        }
        emitted.push(("agent:status", json!({"projectId": project_id, "runId": started.run_id,
            "agentId": started.prepared.agent.id, "status": snapshot.status})));
        Ok(emitted)
    }
    pub fn finish_project(&self, started: &StartedMessage, mut outcome: crate::runner::RunOutcome) -> AppResult<Vec<(&'static str, Value)>> {
        let mut runtime = self.runtime_lock()?;
        let project_id = &started.prepared.agent.project_id;
        if !runtime.current(project_id, &started.run_id) { return Ok(vec![]); }
        let was_cancelled = !runtime.accepts_events(project_id, &started.run_id);
        if was_cancelled && outcome.status == "ok" {
            outcome.status = "cancelled".into(); outcome.error = Some("回合已停止，文件修改不会自动撤销".into());
        }
        let conn = self.db_lock()?;
        let tx = conn.unchecked_transaction()?;
        let status = if outcome.cleanup_complete { outcome.status.as_str() } else { "interrupted" };
        let usage = outcome.usage.as_ref().map(serde_json::to_string).transpose().map_err(|e| AppError::Invalid(e.to_string()))?;
        if !runs::finish(&tx, &started.run_id, status, outcome.exit_code, usage.as_deref(), outcome.error.as_deref())? {
            // 停止已经把 run 写成终态时，仍然释放内存中的这一代。
            runtime.remove(project_id, &started.run_id);
            return Ok(vec![]);
        }
        let content = if outcome.status == "ok" { &outcome.final_text } else { &outcome.partial_text };
        let message = messages::update_content(&tx, started.agent_message_id, content)?;
        if outcome.status == "ok" { agents::finish_context(&tx, &started.prepared.agent.id,
            &started.prepared.agent.persona, started.prepared.snapshot_message_id)?; }
        let mut events = vec![("message:new", json!({"projectId":project_id,"runId":started.run_id,"message":message}))];
        if outcome.status != "ok" {
            let error = outcome.error.as_deref().unwrap_or("CLI 回合未完成");
            let system = messages::insert(&tx, project_id, "system", None, "system", error)?;
            events.push(("message:new", json!({"projectId":project_id,"runId":started.run_id,"message":system})));
        }
        tx.execute("UPDATE projects SET status=?1,updated_at=?2 WHERE id=?3",
            rusqlite::params![if outcome.status == "ok" { "idle" } else { "waiting_user" }, crate::store::now_ms(), project_id])?;
        let pending_owner = if outcome.cleanup_complete {
            remove_owner(&tx, &started.run_id)?; None
        } else {
            let mut owner = load_owners(&tx)?.into_iter().find(|owner| owner.run_id == started.run_id)
                .ok_or_else(|| AppError::Invalid("缺少待清理运行记录".into()))?;
            owner.cleanup_required = true; save_owner(&tx, &owner)?; Some(owner)
        };
        tx.commit()?;
        if let Ok(Some(active)) = crate::store::instructions::active_instruction(&conn, project_id) {
            if active.kind == "direct" {
                let _ = crate::orchestrator::finish_direct_instruction(&conn, &active.id, outcome.status == "ok");
            }
        }
        let seq = runtime.snapshots.get(project_id).map(|s| s.seq + 1).unwrap_or(1);
        runtime.remove(project_id, &started.run_id);
        if let Some(owner) = pending_owner { runtime.directories.insert(owner.folder_path.into(), owner.run_id); }
        events.push(("agent:status", json!({"projectId":project_id,"runId":started.run_id,
            "agentId":started.prepared.agent.id,"status":if outcome.status == "ok" || outcome.status == "cancelled" {"idle"} else {"error"}})));
        events.push(("run:finished", json!({"projectId":project_id,"runId":started.run_id,
            "agentId":started.prepared.agent.id,"seq":seq,"status":outcome.status,"error":outcome.error})));
        Ok(events)
    }
    pub fn rebuild_started(&self, started: &mut StartedMessage, cli: &crate::cli_registry::ResolvedCli, outcome: &crate::runner::RunOutcome) -> AppResult<Vec<(&'static str, Value)>> {
        let mut runtime = self.runtime_lock()?;
        let project_id = &started.prepared.agent.project_id;
        if !runtime.accepts_events(project_id, &started.run_id) { return Err(AppError::Invalid("回合已经停止".into())); }
        let conn = self.db_lock()?; let tx = conn.unchecked_transaction()?;
        runs::finish(&tx, &started.run_id, "failed", outcome.exit_code, None, outcome.error.as_deref())?;
        remove_owner(&tx, &started.run_id)?;
        agents::set_session(&tx, &started.prepared.agent.id, None)?;
        tx.execute("UPDATE projects SET status='idle' WHERE id=?1", [project_id])?;
        let prepared = ChatService::send(&tx, project_id, started.user_message.id, true)?;
        let request = ChatService::request(&prepared, started.request.cwd.clone());
        let mode_str = if request.mode == RunMode::Discuss { "discuss" } else { "execute" };
        let mut adapter = make_adapter(cli, request.mode, None)?;
        configure_member_adapter(adapter.as_mut(), &prepared.agent, false)?;
        let spec = adapter.build_command(&request);
        let run = runs::insert_running(&tx, Some(&prepared.agent.id), mode_str,
            &serde_json::to_string(&json!({"program":spec.program,"args":spec.args})).map_err(|e| AppError::Invalid(e.to_string()))?, None)?;
        runs::set_requested_model(&tx, &run.id, request.model.as_deref())?;
        // 占位消息之后由新运行产出，改链到新运行，不再指向失败的旧运行。
        messages::set_run(&tx, started.agent_message_id, &run.id)?;
        save_owner(&tx, &self.new_owner(&run.id, Some(project_id), None, &request.cwd))?;
        tx.execute("UPDATE projects SET status='executing' WHERE id=?1", [project_id])?; tx.commit()?;
        let old_id = started.run_id.clone();
        let seq = runtime.snapshots.get(project_id).map(|s| s.seq + 1).unwrap_or(1);
        if let Some((id, _)) = runtime.runs.get_mut(project_id) { *id = run.id.clone(); }
        for id in runtime.directories.values_mut() { if id == &old_id { *id = run.id.clone(); } }
        runtime.sessions.retain(|_, id| id != &old_id);
        runtime.generations.remove(&old_id); runtime.generations.insert(run.id.clone(), 0);
        runtime.snapshots.insert(project_id.clone(), RuntimeSnapshot::new(
            project_id.clone(), run.id.clone(), prepared.agent.id.clone(), Some(started.agent_message_id), "直接对话",
        ));
        let events = vec![("run:finished", json!({"projectId":project_id,"runId":old_id,"agentId":prepared.agent.id,
            "seq":seq,"status":"failed","error":null,
            "replacement":{"runId":run.id,"messageId":started.agent_message_id}}))];
        started.run_id = run.id; started.prepared = prepared; started.request = request; started.baseline = None;
        Ok(events)
    }
}

#[tauri::command]
pub fn list_messages(state: State<'_, AppState>, project_id: String, before_id: Option<i64>, limit: Option<usize>) -> AppResult<Vec<Message>> {
    let conn = lock(&state)?; projects::get(&conn, &project_id)?;
    messages::list(&conn, &project_id, before_id, limit.unwrap_or(50))
}

#[tauri::command]
pub async fn send_message(app: tauri::AppHandle, state: State<'_, AppState>, project_id: String, content: String) -> AppResult<SendMessageResponse> {
    let text = content.trim().to_string();
    if text.is_empty() { return Err(AppError::Invalid("消息不能为空".into())); }
    let instruction = match state.accept_team_message(&project_id, &text)? {
        AcceptedMessage::Queued(response) => {
            emit_events(&app, vec![("message:new", json!({"projectId": project_id, "runId": response.run_id, "message": &response.user_message}))]);
            return Ok(response);
        }
        AcceptedMessage::Instruction(instruction) => instruction,
        AcceptedMessage::Direct => return launch_direct_message(app, state, project_id, text).await,
    };
    if instruction.kind == "direct" {
        let launch_result: AppResult<SendMessageResponse> = async {
            let cli_id = {
                let conn = state.db_lock()?;
                agents::get(&conn, instruction.target_agent_id.as_deref().unwrap_or(""))?.cli
            };
            let cli = tauri::async_runtime::spawn_blocking(move || cli_registry::resolve_cli(&cli_id)).await
                .map_err(|e| AppError::Invalid(format!("CLI 探测失败：{e}")))??;
            let started = state.launch_existing_message(&project_id, instruction.source_message_id, &cli)?;
            spawn_direct(app.clone(), project_id.clone(), started, cli)
        }.await;
        return match launch_result {
            Ok(response) => Ok(response),
            Err(error) => {
                if let Ok(conn) = state.db_lock() {
                    let _ = crate::orchestrator::stop_instruction(&conn, &project_id);
                }
                Err(error)
            }
        };
    }
    begin_change_window(&app, &project_id);
    let user_message = {
        let conn = state.db_lock()?;
        messages::get(&conn, instruction.source_message_id)?
    };
    let specs = {
        let conn = state.db_lock()?;
        match crate::orchestrator::advance(&conn, &project_id) {
            Ok(specs) => specs,
            Err(error) => {
                let _ = crate::orchestrator::stop_instruction(&conn, &project_id);
                return Err(error);
            }
        }
    };
    let run_id = specs.first().map(|spec| spec.run_id.clone()).unwrap_or_default();
    emit_events(&app, vec![("message:new", json!({"projectId": &project_id, "runId": &run_id, "message": &user_message}))]);
    let worker_app = app.clone();
    let worker_project = project_id.clone();
    tauri::async_runtime::spawn(async move { drive_team(worker_app, worker_project, specs).await; });
    Ok(SendMessageResponse { run_id, user_message, agent_message_id: 0 })
}

pub(super) async fn launch_direct_message(app: tauri::AppHandle, state: State<'_, AppState>, project_id: String, content: String) -> AppResult<SendMessageResponse> {
    let cli_id = {
        let conn = state.db_lock()?;
        let roster = agents::list(&conn, &project_id)?;
        crate::chat::resolve_recipient(&content, &roster)?.0.cli.clone()
    };
    let cli = tauri::async_runtime::spawn_blocking(move || cli_registry::resolve_cli(&cli_id)).await
        .map_err(|e| AppError::Invalid(format!("CLI 探测失败：{e}")))??;
    let started = state.prepare_send(&project_id, &content, &cli)?;
    spawn_direct(app, project_id, started, cli)
}

pub(super) fn spawn_direct(app: tauri::AppHandle, project_id: String, started: StartedMessage, cli: crate::cli_registry::ResolvedCli) -> AppResult<SendMessageResponse> {
    begin_change_window(&app, &project_id);
    let response = SendMessageResponse { run_id: started.run_id.clone(), user_message: started.user_message.clone(), agent_message_id: started.agent_message_id };
    let initial_activity = app.state::<AppState>().runtime_lock().ok().and_then(|mut runtime| {
        let snap = runtime.snapshots.get_mut(&project_id)?;
        let entry = snap.push_activity("stage", "正在启动并思考…");
        Some((snap.stage.clone(), snap.started_at, entry))
    });
    let mut start_events = vec![
        ("message:new", json!({"projectId":project_id,"runId":started.run_id,"message":started.user_message})),
        ("agent:status", json!({"projectId":project_id,"runId":started.run_id,"agentId":started.prepared.agent.id,"status":"thinking"})),
    ];
    if let Some((stage, started_at, entry)) = initial_activity {
        start_events.push(("run:activity", json!({
            "projectId": project_id,
            "runId": started.run_id,
            "agentId": started.prepared.agent.id,
            "stage": stage,
            "startedAt": started_at,
            "entry": entry,
        })));
    }
    emit_events(&app, start_events);
    let rescue_project = project_id;
    let active_run_id = std::sync::Arc::new(Mutex::new(started.run_id.clone()));
    let worker_run_id = active_run_id.clone();
    let worker_app = app.clone();
    let worker = tauri::async_runtime::spawn(async move { execute_project(worker_app, started, cli, worker_run_id).await; });
    tauri::async_runtime::spawn(async move {
        if worker.await.is_err() {
            let rescue_id = active_run_id.lock().map(|guard| guard.clone()).unwrap_or_default();
            let state = app.state::<AppState>();
            if let (Ok(mut runtime), Ok(conn)) = (state.runtime_lock(), state.db_lock()) {
                if !rescue_id.is_empty() && runtime.current(&rescue_project, &rescue_id) {
                    let _ = runs::finish(&conn, &rescue_id, "interrupted", None, None, Some("运行任务异常退出，请人工检查残留进程"));
                    if let Ok(owners) = load_owners(&conn) {
                        if let Some(mut owner) = owners.into_iter().find(|o| o.run_id == rescue_id) {
                            owner.cleanup_required = true; let _ = save_owner(&conn, &owner);
                            runtime.remove(&rescue_project, &rescue_id); runtime.directories.insert(owner.folder_path.into(), rescue_id.clone());
                        }
                    }
                    let _ = conn.execute("UPDATE projects SET status='waiting_user' WHERE id=?1", [&rescue_project]);
                }
            }
        }
    });
    Ok(response)
}

pub(super) async fn execute_project(
    app: tauri::AppHandle,
    mut started: StartedMessage,
    cli: crate::cli_registry::ResolvedCli,
    active_run_id: std::sync::Arc<Mutex<String>>,
) {
    let mut retried = false;
    // 空闲点名在启动时读一次当前护栏，会话重建沿用同一份。
    let config = app.state::<AppState>().db_lock().map(|conn| crate::runtime_settings::effective_limits(&conn)).unwrap_or_default().runner_config();
    loop {
        if started.request.model.is_none() {
            if let Some(local) = crate::cli_config::local_default_model(&started.prepared.agent.cli) {
                super::runtime::record_requested_model(&app.state::<AppState>(), &started.run_id, Some(&local));
            }
        }
        let adapter = match app.state::<AppState>().make_member_runtime_adapter(&cli, started.request.mode, started.baseline.clone(), &started.prepared.agent, false) {
            Ok(adapter) => adapter,
            Err(error) => {
                let outcome = crate::runner::RunOutcome { status: "failed".into(), session_id: started.request.session_id.clone(),
                    final_text: String::new(), partial_text: String::new(), usage: None, exit_code: None,
                    error: Some(error.to_string()), tool_seen: false, cleanup_complete: true, denial: None };
                if let Ok(events) = app.state::<AppState>().finish_project(&started, outcome) { emit_events(&app, events); }
                return;
            }
        };
        let outcome = crate::runner::run_turn_managed(adapter, started.request.clone(), started.cancellation.clone(), |event| {
            let state = app.state::<AppState>();
            match state.apply_project_event(&started, event) {
                Ok(events) => emit_events(&app, events),
                Err(_) => if let Ok(mut runtime) = state.runtime_lock() { runtime.cancel(&started.prepared.agent.project_id); },
            }
        }, config.clone(), Some(app.state::<AppState>().data_dir.join("runs").join(format!("{}.log", started.run_id))),
        |pid| app.state::<AppState>().mark_started(&started.prepared.agent.project_id, &started.run_id, pid)).await;
        if crate::chat::should_rebuild_session(&outcome, started.request.session_id.is_some(), retried) {
            if let Ok(events) = app.state::<AppState>().rebuild_started(&mut started, &cli, &outcome) {
                if let Ok(mut guard) = active_run_id.lock() { *guard = started.run_id.clone(); }
                emit_events(&app, events); retried = true; continue;
            }
        }
        if let Ok(events) = app.state::<AppState>().finish_project(&started, outcome) { emit_events(&app, events); }
        break;
    }
    let project_id = started.prepared.agent.project_id.clone();
    let still_running = app.state::<AppState>().db_lock().ok().and_then(|conn| {
        crate::store::instructions::active_instruction(&conn, &project_id).ok().flatten()
            .filter(|item| item.status == "running").map(|_| ())
    }).is_some();
    if still_running {
        drive_team(app, project_id, Vec::new()).await;
    }
}

