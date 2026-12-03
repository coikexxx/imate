use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::Connection;
use serde_json::json;
use tauri::{Manager, State};
use tokio::sync::watch;

use crate::adapters::RunMode;
use crate::cli_registry;
use crate::error::{AppError, AppResult};
use crate::store::agents::{self, Agent};
use crate::store::messages;
use crate::store::{projects, runs};
use super::runtime::{
    emit_events, finished_status, live_status, load_owners, lock, record_reported_model,
    record_requested_model, remove_owner, require_project_cleanup_confirmed, save_owner, AppState,
    RuntimeSnapshot, SendMessageResponse,
};

pub(super) enum AcceptedMessage {
    Queued(SendMessageResponse),
    Instruction(crate::store::instructions::Instruction),
    Direct,
}

pub(super) enum StepResult { Outcome(crate::runner::RunOutcome), NotStarted(String) }

/// 并发启动同一波次的全部回合，按实际完成先后顺序即时回调（消除慢成员造成的队头阻塞），
/// 同时由内层 `JoinHandle` 捕获单任务的 panic 并归属回对应的原始规格。
pub(super) async fn collect_wave_as_completed<Spec, Out, RunFn, Fut, ApplyFn>(
    batch: Vec<Spec>,
    mut run_item: RunFn,
    mut on_completed: ApplyFn,
) where
    Spec: Clone + Send + 'static,
    Out: Send + 'static,
    RunFn: FnMut(Spec) -> Fut,
    Fut: std::future::Future<Output = Out> + Send + 'static,
    ApplyFn: FnMut(Spec, Result<Out, String>),
{
    if batch.is_empty() {
        return;
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Spec, Result<Out, String>)>();
    for spec in batch {
        let tx = tx.clone();
        let original = spec.clone();
        let fut = run_item(spec);
        tauri::async_runtime::spawn(async move {
            let res = tauri::async_runtime::spawn(fut).await.map_err(|err| err.to_string());
            let _ = tx.send((original, res));
        });
    }
    drop(tx);
    while let Some((original, res)) = rx.recv().await {
        on_completed(original, res);
    }
}

pub(super) fn unstarted_team_terminal(conn: &Connection, run_id: &str, reason: String) -> (String, Option<String>) {
    match runs::get(conn, run_id) {
        Ok(run) if run.status != "running" => (run.status, run.error.or(Some(reason))),
        _ => ("failed".into(), Some(reason)),
    }
}

pub(super) fn emit_run_finished(app: &tauri::AppHandle, project_id: &str, spec: &crate::orchestrator::TurnSpec, status: &str, error: Option<String>) {
    // 中断是持久化终态，实时事件沿用失败契约，界面另查待清理记录。
    let status = if status == "interrupted" { "failed" } else { status };
    emit_events(app, vec![("run:finished", json!({"projectId": project_id, "runId": spec.run_id,
        "agentId": spec.agent_id, "seq": 1, "status": status, "error": error}))]);
}

/// 占住项目和工作目录，直到这条指令的调度结束。回合之间也不放开。
pub(super) fn begin_team_hold(app: &tauri::AppHandle, project_id: &str, hold: &str) -> Result<watch::Receiver<bool>, String> {
    let state = app.state::<AppState>();
    let mut runtime = state.runtime_lock().map_err(|e| e.to_string())?;
    let folder = {
        let conn = state.db_lock().map_err(|e| e.to_string())?;
        require_project_cleanup_confirmed(&conn, project_id).map_err(|e| e.to_string())?;
        let project = projects::get(&conn, project_id).map_err(|e| e.to_string())?;
        Path::new(&project.folder_path).canonicalize().map_err(|_| "项目目录不存在或无法读取".to_string())?
    };
    let receiver = runtime.reserve(project_id, hold).map_err(|e| e.to_string())?;
    if let Err(error) = runtime.reserve_directory(&folder, hold) {
        runtime.remove(project_id, hold);
        return Err(error.to_string());
    }
    Ok(receiver)
}

pub(super) fn end_team_hold(app: &tauri::AppHandle, project_id: &str, hold: &str) {
    if let Ok(mut runtime) = app.state::<AppState>().runtime_lock() { runtime.remove(project_id, hold); }
}

/// 调度没能开始：已经预留的回合全部记为没有启动，指令等待用户。
pub(super) fn park_team(app: &tauri::AppHandle, project_id: &str, pending: &[crate::orchestrator::TurnSpec], reason: &str) {
    if let Ok(conn) = app.state::<AppState>().db_lock() {
        let mut launch_failed = false;
        for spec in pending {
            launch_failed |= crate::orchestrator::fail_launch(&conn, &spec.run_id, reason).is_ok();
        }
        if launch_failed { let _ = wait_instruction(&conn, project_id, reason); }
    }
    for spec in pending { emit_unstarted_team_terminal(app, project_id, spec, reason.to_string()); }
}

pub(super) async fn drive_team(app: tauri::AppHandle, project_id: String, mut pending: Vec<crate::orchestrator::TurnSpec>) {
    let hold = format!("hold:{project_id}");
    let cancellation = match begin_team_hold(&app, &project_id, &hold) {
        Ok(receiver) => receiver,
        Err(reason) => { park_team(&app, &project_id, &pending, &reason); return; }
    };
    loop {
        if pending.is_empty() {
            let outcome = {
                let state = app.state::<AppState>();
                let Ok(conn) = state.db_lock() else { break };
                let Ok(active) = crate::store::instructions::active_instruction(&conn, &project_id) else { break };
                if active.as_ref().map(|item| item.status.as_str()) != Some("running") { break; }
                let floor = max_message_id(&conn, &project_id).unwrap_or(0);
                match crate::orchestrator::advance(&conn, &project_id) {
                    Ok(specs) if !specs.is_empty() => Ok(specs),
                    Ok(_) => {
                        // 回合触顶等场景下 advance 已落库系统提示并切为 waiting_user，须推送新增消息并通知前端刷新。
                        emit_messages_after_run(&app, &conn, &project_id, "", floor);
                        Err(None)
                    }
                    Err(error) => {
                        let reason = error.to_string();
                        let _ = wait_instruction(&conn, &project_id, &reason);
                        let _ = messages::insert(&conn, &project_id, "system", None, "system", &format!("团队调度出错：{reason}"));
                        emit_messages_after_run(&app, &conn, &project_id, "", floor);
                        Err(Some(reason))
                    }
                }
            };
            match outcome {
                Ok(specs) => pending = specs,
                Err(error) => {
                    let status = if error.is_some() { "failed" } else { "ok" };
                    emit_events(&app, vec![("run:finished", json!({"projectId": &project_id, "runId": "",
                        "agentId": "", "seq": 1, "status": status, "error": error}))]);
                    break;
                }
            }
        }
        let batch = std::mem::take(&mut pending);
        if batch.iter().any(|spec| !instruction_running(&app, &spec.instruction_id)) {
            for spec in &batch { emit_unstarted_team_terminal(&app, &project_id, spec, "指令已停止".into()); }
            break;
        }
        // 同一批（并行讨论/审校/执行）同时启动；谁先完成谁先做产物核验、落库并推送界面事件，消除慢任务队头阻塞。
        // 波次收口由 orchestrator 在 running_count == 0 时统一推进；有回合出问题仍等完同批其余在跑进程再退出。
        let mut halted = false;
        let mut unstarted = Vec::new();
        collect_wave_as_completed(
            batch,
            |spec| {
                let (app, project_id, hold, cancellation) = (app.clone(), project_id.clone(), hold.clone(), cancellation.clone());
                async move {
                    let (spec, step) = run_with_rebuild(&app, &project_id, spec, &hold, cancellation.clone()).await;
                    let verification = match &step {
                        StepResult::Outcome(outcome)
                            if spec.mode == "execute"
                                && outcome.status == "ok"
                                && outcome.cleanup_complete
                                && !*cancellation.borrow() =>
                        {
                            let state = app.state::<AppState>();
                            let target = spec.task_id.as_deref().and_then(|task_id| {
                                let conn = state.db_lock().ok()?;
                                let roster = agents::list(&conn, &project_id).ok()?;
                                if crate::chat::parse_peer_assist(&outcome.final_text, &spec.agent_id, &roster).is_some() {
                                    // 若本轮发起首次同级协助，orchestrator 会暂挂任务等待同事答复，跳过中间态门禁执行。
                                    if let Ok(inst) = crate::store::instructions::get(&conn, &spec.instruction_id) {
                                        let already_assisted = inst
                                            .context_snapshot_json
                                            .as_deref()
                                            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                                            .and_then(|v| v.get("peerAssistedTasks")?.as_array().cloned())
                                            .is_some_and(|arr| arr.iter().any(|x| x.as_str() == Some(task_id)));
                                        if !already_assisted {
                                            return None;
                                        }
                                    }
                                }
                                let task = crate::store::instructions::get_task(&conn, task_id).ok()?;
                                let project = projects::get(&conn, &project_id).ok()?;
                                let allow_command = agents::get(&conn, &spec.agent_id)
                                    .map(|agent| {
                                        crate::execution_permissions::allows_host_check_command(
                                            &agent.cli,
                                            agent.execution_permission.as_deref(),
                                            spec.elevated,
                                        )
                                    })
                                    .unwrap_or(false);
                                Some((PathBuf::from(project.folder_path), task, allow_command))
                            });
                            if let Some((folder, task, allow_command)) = target {
                                let cancel_rx = cancellation.clone();
                                tauri::async_runtime::spawn_blocking(move || {
                                    use crate::orchestrator::verifier::{DeliverableVerifier, TaskVerifier};
                                    let verifier = DeliverableVerifier {
                                        allow_command,
                                        path_env: crate::cli_registry::effective_shell_path(),
                                        ..DeliverableVerifier::default()
                                    };
                                    verifier.verify_cancellable(&folder, &task, Some(&cancel_rx)).ok().flatten()
                                })
                                .await
                                .ok()
                                .flatten()
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    (spec, step, verification)
                }
            },
            |original, join_result| {
                match join_result {
                    Ok((spec, StepResult::Outcome(outcome), verification)) => {
                        let state = app.state::<AppState>();
                        let Ok(conn) = state.db_lock() else {
                            halted = true;
                            return;
                        };
                        let floor = max_message_id(&conn, &project_id).unwrap_or(0);
                        let applied = apply_team_outcome_with_verification(&conn, &spec.run_id, &outcome, verification);
                        let saved = runs::get(&conn, &spec.run_id).ok();
                        emit_messages_after(&app, &conn, &project_id, &spec, floor);
                        drop(conn);
                        let error = saved.as_ref().and_then(|run| run.error.clone()).or_else(|| match &applied {
                            Ok(()) => outcome.error.clone(),
                            Err(failure) => Some(failure.to_string()),
                        });
                        let status = saved
                            .as_ref()
                            .filter(|run| run.status != "running")
                            .map(|run| run.status.as_str())
                            .unwrap_or_else(|| finished_status(&outcome.status, applied.is_ok()));
                        emit_run_finished(&app, &project_id, &spec, status, error);
                        if applied.is_err() {
                            halted = true;
                        }
                    }
                    Ok((spec, StepResult::NotStarted(reason), _)) => {
                        unstarted.push((spec, reason));
                        halted = true;
                    }
                    Err(_) => {
                        let reason = "运行任务异常退出，请人工检查残留进程";
                        if let Ok(conn) = app.state::<AppState>().db_lock() {
                            let _ = crate::orchestrator::fail_launch(&conn, &original.run_id, reason);
                            let _ = wait_instruction(&conn, &project_id, reason);
                        }
                        emit_unstarted_team_terminal(&app, &project_id, &original, reason.into());
                        halted = true;
                    }
                }
            },
        )
        .await;
        // 同批清理失败会在结果落库时一并取消其余回合，等这些终态确定后再发送。
        for (spec, reason) in unstarted {
            emit_unstarted_team_terminal(&app, &project_id, &spec, reason);
        }
        if halted { break; }
    }
    end_team_hold(&app, &project_id, &hold);
}

pub(super) fn emit_unstarted_team_terminal(app: &tauri::AppHandle, project_id: &str, spec: &crate::orchestrator::TurnSpec, reason: String) {
    let state = app.state::<AppState>();
    let (status, error) = match state.db_lock() {
        Ok(conn) => unstarted_team_terminal(&conn, &spec.run_id, reason),
        Err(_) => ("failed".into(), Some(reason)),
    };
    emit_run_finished(app, project_id, spec, &status, error);
}

/// 跑一个回合。会话在启动阶段被拒绝时重建一次；命中无副作用的瞬时上游/网络故障时有界退避重试。
pub(super) async fn run_with_rebuild(
    app: &tauri::AppHandle, project_id: &str, mut spec: crate::orchestrator::TurnSpec, hold: &str, mut cancellation: watch::Receiver<bool>,
) -> (crate::orchestrator::TurnSpec, StepResult) {
    let mut transient_attempt: u8 = 0;
    let mut last_started_at: i64 = 0;
    let mut last_seq: u64 = 0;
    loop {
        let step = run_orchestrated(app, project_id, &spec, hold, cancellation.clone(), &mut last_started_at, &mut last_seq).await;
        let rebuilt = match &step {
            StepResult::Outcome(outcome) => app.state::<AppState>().db_lock().ok()
                .and_then(|conn| crate::orchestrator::rebuild_turn(&conn, &spec.run_id, outcome).ok().flatten()),
            StepResult::NotStarted(_) => None,
        };
        if let Some(next) = rebuilt {
            // rebuild_turn 第二次一定返回 None，这个循环最多多跑一圈。
            emit_run_finished(app, project_id, &spec, "failed", Some("旧会话不可用，已清空并重开一次".into()));
            spec = next;
            transient_attempt = 0;
            last_started_at = 0;
            last_seq = 0;
            continue;
        }
        if let StepResult::Outcome(outcome) = &step {
            if let crate::orchestrator::retry::FailureClass::Transient { reason, delay_secs } =
                crate::orchestrator::retry::classify_failure(outcome, transient_attempt)
            {
                transient_attempt += 1;
                let notice = format!("检测到{reason}，{delay_secs} 秒后自动第 {transient_attempt} 次重试…");
                let mut retry_events = Vec::new();
                if let Ok(conn) = app.state::<AppState>().db_lock() {
                    if let Ok(message) = messages::insert(&conn, project_id, "system", None, "system", &notice) {
                        retry_events.push(("message:new", json!({
                            "projectId": project_id, "runId": spec.run_id, "message": message
                        })));
                    }
                }
                let retry_at = crate::store::now_ms().max(last_started_at);
                let retry_started_at = if last_started_at > 0 { last_started_at } else { retry_at };
                last_seq = last_seq.saturating_add(1);
                last_started_at = retry_started_at;
                retry_events.push(("run:activity", json!({
                    "projectId": project_id,
                    "runId": spec.run_id,
                    "agentId": spec.agent_id,
                    "stage": spec.stage_label,
                    "startedAt": retry_started_at,
                    "entry": {
                        "seq": last_seq,
                        "kind": "retry",
                        "text": notice,
                        "at": retry_at,
                    }
                })));
                emit_events(app, retry_events);
                if crate::orchestrator::retry::wait_with_cancellation(Duration::from_secs(delay_secs), &mut cancellation).await {
                    continue;
                }
                let mut cancelled = outcome.clone();
                cancelled.status = "cancelled".into();
                cancelled.error = Some("回合已停止，文件修改不会自动撤销".into());
                return (spec, StepResult::Outcome(cancelled));
            }
        }
        return (spec, step);
    }
}

pub(super) async fn run_orchestrated(
    app: &tauri::AppHandle,
    project_id: &str,
    spec: &crate::orchestrator::TurnSpec,
    hold: &str,
    cancellation: watch::Receiver<bool>,
    last_started_at: &mut i64,
    last_seq: &mut u64,
) -> StepResult {
    let state = app.state::<AppState>();
    // 回合没能启动：结束这次 run，指令等待用户，并让同批已经在跑的成员停下。
    // 调用它之前必须已经放开数据库锁。
    let refuse = |reason: &str| -> StepResult {
        if let Ok(mut runtime) = state.runtime_lock() {
            if runtime.accepts_events(project_id, hold) {
                if let Ok(conn) = state.db_lock() {
                    if crate::orchestrator::fail_launch(&conn, &spec.run_id, reason).is_ok() {
                        let _ = wait_instruction(&conn, project_id, reason);
                    }
                }
                runtime.cancel(project_id);
            }
        }
        StepResult::NotStarted(reason.to_string())
    };
    let prepared: Result<(Agent, PathBuf, Option<String>), &'static str> = (|| {
        let conn = state.db_lock().map_err(|_| "数据库连接不可用")?;
        let mut agent = agents::get(&conn, &spec.agent_id).map_err(|_| "成员不存在")?;
        agent.model = crate::cli_config::effective_model(&conn, &agent.cli, agent.model.as_deref())
            .map_err(|_| "无法读取应用配置")?;
        let project = projects::get(&conn, project_id).map_err(|_| "项目不存在")?;
        let folder = Path::new(&project.folder_path).canonicalize().map_err(|_| "项目目录不存在或无法读取")?;
        let session = if spec.isolated_session || crate::execution_permissions::isolated_elevation(&agent.cli, agent.execution_permission.as_deref(), &spec.mode, spec.elevated) {
            None
        } else {
            runs::resumable_session(&conn, &agent, &spec.mode)
                .map_err(|_| "无法读取会话的运行模式")?.map(str::to_owned)
        };
        Ok((agent, folder, session))
    })();
    let (agent, folder, session) = match prepared {
        Ok(value) => value,
        Err(reason) => return refuse(reason),
    };
    let resolved = tauri::async_runtime::spawn_blocking({
        let cli_id = agent.cli.clone();
        move || cli_registry::resolve_cli(&cli_id)
    }).await;
    let cli = match resolved {
        Ok(Ok(cli)) => cli,
        Ok(Err(error)) => return refuse(&format!("CLI 不可用：{error}")),
        Err(_) => return refuse("CLI 不可用"),
    };
    let mode = if spec.mode == "discuss" { RunMode::Discuss } else { RunMode::Execute };
    let baseline = state.db_lock().ok()
        .and_then(|conn| session.as_deref().and_then(|id| runs::latest_usage(&conn, &agent.id, id).ok().flatten()))
        .and_then(|value| serde_json::from_value(value).ok());
    // 与直接点名路径一致：带上代理环境和 Dsh 设置。它自己会拿数据库锁，调用时不能持有锁。
    let adapter = match state.make_member_runtime_adapter_for_stage(&cli, mode, baseline, &agent, spec.elevated, spec.lightweight_stage) {
        Ok(adapter) => adapter,
        Err(error) => return refuse(&error.to_string()),
    };
    let request = crate::adapters::TurnRequest { prompt: spec.prompt.clone(), session_id: session,
        cwd: folder.clone(), mode, model: agent.model.clone() };
    let recorded_model = crate::cli_config::audit_requested_model(&agent.cli, request.model.as_deref());
    record_requested_model(&state, &spec.run_id, recorded_model.as_deref());
    let run_id = spec.run_id.clone();
    let agent_id = spec.agent_id.clone();
    let stage_label = spec.stage_label.clone();
    let (started_at, initial_entry) = {
        let Ok(mut runtime) = state.runtime_lock() else { return refuse("运行预留已失效"); };
        if !runtime.accepts_launch(project_id, hold, &folder) {
            // 停止或待清理分支负责结束指令，不能在这里覆盖其终态。
            let still_active = runtime.accepts_events(project_id, hold);
            drop(runtime);
            let reason = "运行预留已失效";
            return if still_active { refuse(reason) } else { StepResult::NotStarted(reason.into()) };
        }
        let owned = state.db_lock().and_then(|conn| save_owner(&conn, &state.new_owner(&run_id, Some(project_id), None, &folder)));
        if let Err(error) = owned {
            drop(runtime);
            return refuse(&error.to_string());
        }
        let mut snap = RuntimeSnapshot::new(project_id, &run_id, &agent_id, None, &stage_label);
        if snap.started_at <= *last_started_at {
            snap.started_at = *last_started_at + 1;
        }
        let initial_entry = snap.push_activity("stage", "正在启动并思考…");
        let started_at = snap.started_at;
        *last_started_at = started_at;
        *last_seq = initial_entry.seq;
        runtime.team_started(project_id, snap);
        (started_at, initial_entry)
    };
    emit_events(app, vec![
        ("agent:status", json!({"projectId": project_id, "runId": run_id, "agentId": agent_id, "status": "thinking"})),
        ("run:activity", json!({
            "projectId": project_id,
            "runId": run_id,
            "agentId": agent_id,
            "stage": stage_label,
            "startedAt": started_at,
            "entry": initial_entry,
        })),
    ]);
    let mut shown: &'static str = "thinking";
    let mut last_activity_kind: &'static str = "stage";
    let seq_tracker = std::sync::atomic::AtomicU64::new(*last_seq);
    let outcome = crate::runner::run_turn_managed(adapter, request, cancellation, |event| {
        record_reported_model(&app.state::<AppState>(), &run_id, &event);
        let mut outgoing = Vec::new();
        let next = live_status(mode, &event, shown);
        if next != shown {
            shown = next;
            if let Ok(mut runtime) = app.state::<AppState>().runtime_lock() { runtime.team_status(project_id, &run_id, next); }
            outgoing.push(("agent:status", json!({"projectId": project_id, "runId": run_id, "agentId": agent_id, "status": next})));
        }
        let activity = match &event {
            crate::adapters::AgentEvent::ToolUse { summary, .. } => {
                last_activity_kind = "tool";
                Some(("tool", summary.clone()))
            }
            crate::adapters::AgentEvent::ToolState { active: false } if last_activity_kind == "tool" => {
                last_activity_kind = "thinking";
                Some(("thinking", "正在整理工具结果…".to_string()))
            }
            crate::adapters::AgentEvent::Thinking { summary } => {
                last_activity_kind = "thinking";
                Some(("thinking", summary.clone()))
            }
            crate::adapters::AgentEvent::TextDelta { .. } if last_activity_kind != "writing" => {
                last_activity_kind = "writing";
                Some(("writing", "正在生成回复…".to_string()))
            }
            _ => None,
        };
        if let Some((kind, text)) = activity {
            if let Ok(mut runtime) = app.state::<AppState>().runtime_lock() {
                if let Some((stage, started_at, entry)) = runtime.team_activity(project_id, &run_id, kind, text) {
                    seq_tracker.store(entry.seq, std::sync::atomic::Ordering::Relaxed);
                    outgoing.push(("run:activity", json!({
                        "projectId": project_id,
                        "runId": run_id,
                        "agentId": agent_id,
                        "stage": stage,
                        "startedAt": started_at,
                        "entry": entry,
                    })));
                }
            }
        }
        if !outgoing.is_empty() {
            emit_events(app, outgoing);
        }
    }, spec.limits.runner_config(),
        Some(state.data_dir.join("runs").join(format!("{run_id}.log"))),
        |pid| app.state::<AppState>().mark_started_under(project_id, hold, &run_id, pid)).await;
    *last_seq = seq_tracker.load(std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut runtime) = state.runtime_lock() {
        runtime.team_finished(project_id, &run_id);
        if outcome.cleanup_complete {
            if let Ok(conn) = state.db_lock() { let _ = remove_owner(&conn, &run_id); }
        } else {
            runtime.block_directory(folder, &run_id);
            runtime.cancel(project_id);
            if let Ok(conn) = state.db_lock() {
                if let Ok(owners) = load_owners(&conn) {
                    if let Some(mut owner) = owners.into_iter().find(|owner| owner.run_id == run_id) {
                        owner.cleanup_required = true;
                        let _ = save_owner(&conn, &owner);
                    }
                }
            }
        }
    }
    StepResult::Outcome(outcome)
}

pub(super) fn instruction_running(app: &tauri::AppHandle, instruction_id: &str) -> bool {
    app.state::<AppState>().db_lock().ok().and_then(|conn| {
        crate::store::instructions::get(&conn, instruction_id).ok()
    }).is_some_and(|item| item.status == "running")
}

pub(super) fn max_message_id(conn: &Connection, project_id: &str) -> AppResult<i64> {
    Ok(conn.query_row("SELECT COALESCE(MAX(id), 0) FROM messages WHERE project_id = ?1", [project_id], |row| row.get(0))?)
}

pub(super) fn emit_messages_after(app: &tauri::AppHandle, conn: &Connection, project_id: &str, spec: &crate::orchestrator::TurnSpec, floor: i64) {
    emit_messages_after_run(app, conn, project_id, &spec.run_id, floor);
}

pub(super) fn emit_messages_after_run(app: &tauri::AppHandle, conn: &Connection, project_id: &str, run_id: &str, floor: i64) {
    let ids = conn.prepare("SELECT id FROM messages WHERE project_id = ?1 AND id > ?2 ORDER BY id")
        .and_then(|mut statement| {
            let rows = statement.query_map(rusqlite::params![project_id, floor], |row| row.get::<_, i64>(0))?;
            rows.collect::<Result<Vec<_>, _>>()
        });
    let Ok(ids) = ids else { return };
    for id in ids {
        if let Ok(message) = messages::get(conn, id) {
            emit_events(app, vec![("message:new", json!({"projectId": project_id, "runId": run_id, "message": message}))]);
        }
    }
}

pub(super) fn wait_instruction(conn: &Connection, project_id: &str, reason: &str) -> AppResult<()> {
    let now = crate::store::now_ms();
    conn.execute(
        "UPDATE instructions SET status = 'waiting_user', wait_reason = ?1, updated_at = ?2 \
         WHERE project_id = ?3 AND status = 'running'",
        rusqlite::params![reason, now, project_id],
    )?;
    conn.execute("UPDATE runs SET status = 'cancelled', ended_at = ?1, error = ?2 WHERE instruction_id IN \
        (SELECT id FROM instructions WHERE project_id = ?3) AND status = 'running'",
        rusqlite::params![now, reason, project_id])?;
    conn.execute("UPDATE tasks SET status = 'failed', finished_at = ?1 WHERE instruction_id IN \
        (SELECT id FROM instructions WHERE project_id = ?2) AND status = 'running'",
        rusqlite::params![now, project_id])?;
    conn.execute("UPDATE projects SET status = 'waiting_user', updated_at = ?1 WHERE id = ?2", rusqlite::params![now, project_id])?;
    Ok(())
}

#[cfg(test)]
pub(super) fn apply_team_outcome(conn: &Connection, run_id: &str, outcome: &crate::runner::RunOutcome) -> AppResult<()> {
    apply_team_outcome_with_verification(conn, run_id, outcome, None)
}

pub(super) fn apply_team_outcome_with_verification(
    conn: &Connection,
    run_id: &str,
    outcome: &crate::runner::RunOutcome,
    verification: Option<crate::store::instructions::TaskVerification>,
) -> AppResult<()> {
    // 迟到或重复的结果不进入兜底，避免把已恢复的指令再次置为等待。
    if runs::get(conn, run_id)?.status != "running" {
        return Err(AppError::Invalid("运行已结束".into()));
    }
    match crate::orchestrator::apply_outcome_with_verification(conn, run_id, outcome, verification) {
        Ok(()) => Ok(()),
        Err(error) => {
            if let Err(cleanup) = crate::orchestrator::fail_outcome(conn, run_id, outcome, &error.to_string()) {
                return Err(AppError::Invalid(format!("回合结果处理失败：{error}；保存失败状态时出错：{cleanup}")));
            }
            Err(error)
        }
    }
}

#[tauri::command]
pub fn list_instructions(state: State<'_, AppState>, project_id: String) -> AppResult<Vec<crate::store::instructions::Instruction>> {
    let conn = state.db_lock()?;
    Ok(crate::store::instructions::latest_display_instruction(&conn, &project_id)?.into_iter().collect())
}

#[tauri::command]
pub fn list_tasks(state: State<'_, AppState>, instruction_id: String) -> AppResult<Vec<crate::store::instructions::TaskRecord>> {
    let conn = state.db_lock()?;
    crate::store::instructions::list_tasks(&conn, &instruction_id)
}

#[tauri::command]
pub fn get_project_elevation(state: State<'_, AppState>, project_id: String) -> AppResult<bool> {
    let conn = lock(&state)?;
    projects::elevation_allowed(&conn, &project_id)
}

#[tauri::command]
pub fn save_project_elevation(state: State<'_, AppState>, project_id: String, allowed: bool) -> AppResult<bool> {
    let conn = lock(&state)?;
    projects::set_elevation_allowed(&conn, &project_id, allowed)?;
    Ok(allowed)
}

#[tauri::command]
pub fn get_project_goal_mode(state: State<'_, AppState>, project_id: String) -> AppResult<bool> {
    let conn = lock(&state)?;
    projects::goal_mode_enabled(&conn, &project_id)
}

#[tauri::command]
pub fn save_project_goal_mode(state: State<'_, AppState>, project_id: String, enabled: bool) -> AppResult<bool> {
    let conn = lock(&state)?;
    projects::set_goal_mode_enabled(&conn, &project_id, enabled)?;
    Ok(enabled)
}

impl AppState {
    pub(super) fn accept_team_message(&self, project_id: &str, text: &str) -> AppResult<AcceptedMessage> {
        let runtime = self.runtime_lock()?;
        let conn = self.db_lock()?;
        require_project_cleanup_confirmed(&conn, project_id)?;
        let active = crate::store::instructions::active_instruction(&conn, project_id)?;
        if active.as_ref().is_some_and(|item| item.status == "running") {
            let user_message = crate::orchestrator::queue_user_text(&conn, project_id, text)?;
            let run_id = conn.query_row(
                "SELECT runs.id FROM runs JOIN instructions ON instructions.id = runs.instruction_id \
                 WHERE instructions.project_id = ?1 AND runs.status = 'running' ORDER BY runs.started_at DESC LIMIT 1",
                [project_id], |row| row.get(0),
            ).unwrap_or_default();
            return Ok(AcceptedMessage::Queued(SendMessageResponse { run_id, user_message, agent_message_id: 0 }));
        }
        runtime.ensure_project_idle(project_id)?;
        let roster = agents::list(&conn, project_id)?;
        if crate::chat::is_single_direct_mention(text, &roster) && active.is_none() {
            return Ok(AcceptedMessage::Direct);
        }
        let instruction = crate::orchestrator::begin_user_instruction(&conn, project_id, text)?;
        Ok(AcceptedMessage::Instruction(instruction))
    }

    pub(super) fn resume_team(&self, instruction_id: &str, action: &str, note: Option<&str>) -> AppResult<crate::store::instructions::Instruction> {
        let runtime = self.runtime_lock()?;
        let conn = self.db_lock()?;
        if matches!(action, "retry" | "supplement") {
            let instruction = crate::store::instructions::get(&conn, instruction_id)?;
            require_project_cleanup_confirmed(&conn, &instruction.project_id)?;
            runtime.ensure_project_idle(&instruction.project_id)?;
        }
        crate::orchestrator::resume_instruction(&conn, instruction_id, action, note)
    }

    pub(super) fn authorize_blocked_team_task(&self, task_id: &str) -> AppResult<crate::store::instructions::Instruction> {
        let runtime = self.runtime_lock()?;
        let conn = self.db_lock()?;
        let task = crate::store::instructions::get_task(&conn, task_id)?;
        require_project_cleanup_confirmed(&conn, &task.project_id)?;
        runtime.ensure_project_idle(&task.project_id)?;
        crate::orchestrator::authorize_blocked_task(&conn, task_id)
    }
}

/// 用户在受阻任务上点「授权并继续」：只对这一次重试有效，随后自动用最高权限重跑。
#[tauri::command]
pub async fn retry_blocked_task(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    task_id: String,
) -> AppResult<crate::store::instructions::Instruction> {
    let instruction = state.authorize_blocked_team_task(&task_id)?;
    let project_id = instruction.project_id.clone();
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
    let worker_app = app.clone();
    tauri::async_runtime::spawn(async move { drive_team(worker_app, project_id, specs).await; });
    Ok(instruction)
}

#[tauri::command]
pub async fn resume_instruction(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    instruction_id: String,
    action: String,
    note: Option<String>,
) -> AppResult<crate::store::instructions::Instruction> {
    let instruction = state.resume_team(&instruction_id, &action, note.as_deref())?;
    if instruction.status != "running" {
        return Ok(instruction);
    }
    let project_id = instruction.project_id.clone();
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
    let worker_app = app.clone();
    tauri::async_runtime::spawn(async move { drive_team(worker_app, project_id, specs).await; });
    Ok(instruction)
}

#[tauri::command]
pub async fn stop_project(state: State<'_, AppState>, project_id: String) -> AppResult<()> {
    let run_id = {
        let mut runtime = state.runtime_lock()?;
        let id = runtime.runs.get(&project_id).map(|(id, _)| id.clone());
        // 先保存停止终态。回合看到取消信号时，指令和运行记录已经更新。
        let stopped = state.db_lock().and_then(|conn| crate::orchestrator::stop_instruction(&conn, &project_id));
        runtime.cancel(&project_id);
        stopped?;
        id
    };
    if let Some(run_id) = run_id {
        let start = tokio::time::Instant::now();
        while state.runtime_lock()?.current(&project_id, &run_id) {
            if start.elapsed() > Duration::from_secs(8) { return Err(AppError::Invalid("停止仍在清理中，请检查运行状态".into())); }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{agents, instructions, messages, open_in_memory, projects, runs};

    #[test]
    fn wait_instruction_cancels_running_runs_and_fails_running_sibling_tasks() {
        let conn = open_in_memory().unwrap();
        let project = projects::create(&conn, "并行测试", "", "/tmp/parallel-wait").unwrap();
        let make = |name: &str, leader: bool| {
            agents::create(&conn, &project.id, &agents::NewAgent {
                name: name.into(),
                role: name.into(),
                persona: "## 定位\n角色\n## 职责\n执行\n## 边界\n不越界\n## 工作风格\n简洁".into(),
                cli: "codex".into(),
                model: None,
                is_leader: leader,
                reasoning_effort: None,
                execution_permission: None,
            })
            .unwrap()
        };
        let leader = make("组长", true);
        let fe = make("前端", false);
        let be = make("后端", false);
        let src = messages::insert(&conn, &project.id, "user", None, "instruction", "双线开发").unwrap();
        let inst = instructions::insert_instruction(&conn, &project.id, src.id, "team", None, "execute").unwrap();
        let batch = instructions::insert_batch(
            &conn,
            &inst.id,
            Some(&leader.id),
            "并行派工",
            &[
                instructions::NewTask {
                    assignee_agent_id: fe.id.clone(),
                    title: "前端任务".into(),
                    detail: "写 fe.md".into(),
                    replaces_task_id: None,
                    deliverables: None,
                },
                instructions::NewTask {
                    assignee_agent_id: be.id.clone(),
                    title: "后端任务".into(),
                    detail: "写 be.md".into(),
                    replaces_task_id: None,
                    deliverables: None,
                },
            ],
        )
        .unwrap();
        let now = crate::store::now_ms();
        for (task, agent) in [(&batch.tasks[0], &fe), (&batch.tasks[1], &be)] {
            conn.execute("UPDATE tasks SET status = 'running' WHERE id = ?1", [&task.id]).unwrap();
            conn.execute(
                "INSERT INTO runs (id, agent_id, mode, command, status, instruction_id, task_id, started_at) VALUES (?1, ?2, 'execute', 'codex', 'running', ?3, ?4, ?5)",
                rusqlite::params![crate::store::new_id(), agent.id, inst.id, task.id, now],
            )
            .unwrap();
        }

        wait_instruction(&conn, &project.id, "同波次启动失败").unwrap();

        let after_inst = instructions::get(&conn, &inst.id).unwrap();
        assert_eq!(after_inst.status, "waiting_user");
        assert_eq!(after_inst.wait_reason.as_deref(), Some("同波次启动失败"));
        let tasks = instructions::list_tasks(&conn, &inst.id).unwrap();
        assert!(tasks.iter().all(|t| t.status == "failed" && t.finished_at.is_some()), "{tasks:?}");
        let running_runs: i64 = conn
            .query_row("SELECT COUNT(*) FROM runs WHERE instruction_id = ?1 AND status = 'running'", [&inst.id], |r| r.get(0))
            .unwrap();
        assert_eq!(running_runs, 0);
        let cancelled_runs: i64 = conn
            .query_row("SELECT COUNT(*) FROM runs WHERE instruction_id = ?1 AND status = 'cancelled'", [&inst.id], |r| r.get(0))
            .unwrap();
        assert_eq!(cancelled_runs, 2);
        assert_eq!(runs::resumable_session(&conn, &fe, "execute").unwrap(), None);
    }

    #[tokio::test]
    async fn wave_persists_fast_sibling_outcome_before_slow_sibling_finishes() {
        use std::sync::{Arc, Mutex};
        use tokio::sync::{oneshot, Notify};

        let conn = Arc::new(Mutex::new(open_in_memory().unwrap()));
        let (inst_id, slow_run_id, fast_run_id, slow_task_id, fast_task_id) = {
            let guard = conn.lock().unwrap();
            let project = projects::create(&guard, "无队头阻塞", "", "/tmp/no-hol").unwrap();
            let make = |name: &str, leader: bool| {
                agents::create(&guard, &project.id, &agents::NewAgent {
                    name: name.into(),
                    role: name.into(),
                    persona: "## 定位\n角色\n## 职责\n执行\n## 边界\n不越界\n## 工作风格\n简洁".into(),
                    cli: "codex".into(),
                    model: None,
                    is_leader: leader,
                    reasoning_effort: None,
                    execution_permission: None,
                })
                .unwrap()
            };
            let leader = make("组长", true);
            let slow_agent = make("慢成员", false);
            let fast_agent = make("快成员", false);
            let src = messages::insert(&guard, &project.id, "user", None, "instruction", "并行不阻塞").unwrap();
            let inst = instructions::insert_instruction(&guard, &project.id, src.id, "team", None, "execute").unwrap();
            let batch = instructions::insert_batch(
                &guard,
                &inst.id,
                Some(&leader.id),
                "并行两项",
                &[
                    instructions::NewTask {
                        assignee_agent_id: slow_agent.id.clone(),
                        title: "慢任务".into(),
                        detail: "写 slow.md".into(),
                        replaces_task_id: None,
                        deliverables: Some(instructions::TaskDeliverables {
                            files: vec!["slow.md".into()],
                            ..Default::default()
                        }),
                    },
                    instructions::NewTask {
                        assignee_agent_id: fast_agent.id.clone(),
                        title: "快任务".into(),
                        detail: "写 fast.md".into(),
                        replaces_task_id: None,
                        deliverables: Some(instructions::TaskDeliverables {
                            files: vec!["fast.md".into()],
                            ..Default::default()
                        }),
                    },
                ],
            )
            .unwrap();
            let specs = crate::orchestrator::advance(&guard, &project.id).unwrap();
            assert_eq!(specs.len(), 2);
            (
                inst.id,
                specs[0].run_id.clone(),
                specs[1].run_id.clone(),
                batch.tasks[0].id.clone(),
                batch.tasks[1].id.clone(),
            )
        };

        let release_slow = Arc::new(Notify::new());
        let release_slow_worker = release_slow.clone();
        let (fast_done_tx, fast_done_rx) = oneshot::channel::<()>();
        let fast_done_tx = Arc::new(Mutex::new(Some(fast_done_tx)));

        let batch = vec![
            (slow_run_id.clone(), true),
            (fast_run_id.clone(), false),
        ];
        let conn_apply = conn.clone();
        let fast_run_check = fast_run_id.clone();

        let driver = tokio::spawn(async move {
            collect_wave_as_completed(
                batch,
                move |(run_id, is_slow)| {
                    let notify = release_slow_worker.clone();
                    async move {
                        if is_slow {
                            notify.notified().await;
                        }
                        let outcome = crate::runner::RunOutcome {
                            status: "ok".into(),
                            final_text: if is_slow { "慢任务完成".into() } else { "快任务完成".into() },
                            partial_text: String::new(),
                            session_id: Some(format!("sess-{run_id}")),
                            exit_code: Some(0),
                            error: None,
                            denial: None,
                            usage: Default::default(),
                            cleanup_complete: true,
                            tool_seen: true,
                        };
                        (run_id, outcome)
                    }
                },
                move |(_orig_run_id, _), result| {
                    let (run_id, outcome) = result.unwrap();
                    {
                        let guard = conn_apply.lock().unwrap();
                        apply_team_outcome(&guard, &run_id, &outcome).unwrap();
                    }
                    if run_id == fast_run_check {
                        if let Some(tx) = fast_done_tx.lock().unwrap().take() {
                            let _ = tx.send(());
                        }
                    }
                },
            )
            .await;
        });

        // 慢任务 batch[0] 仍未结束时，快任务 batch[1] 必须在 300ms 内先行落库完成！
        tokio::time::timeout(Duration::from_millis(300), fast_done_rx)
            .await
            .expect("快任务被排在前面的慢任务队头阻塞，未能先行落库")
            .unwrap();

        {
            let guard = conn.lock().unwrap();
            let fast_task = instructions::get_task(&guard, &fast_task_id).unwrap();
            let slow_task = instructions::get_task(&guard, &slow_task_id).unwrap();
            let inst = instructions::get(&guard, &inst_id).unwrap();
            assert_eq!(fast_task.status, "done");
            assert_eq!(slow_task.status, "running");
            assert_eq!(inst.phase, "execute");
        }

        release_slow.notify_one();
        driver.await.unwrap();

        let guard = conn.lock().unwrap();
        let slow_task = instructions::get_task(&guard, &slow_task_id).unwrap();
        let inst = instructions::get(&guard, &inst_id).unwrap();
        assert_eq!(slow_task.status, "done");
        assert_eq!(inst.phase, "review");
    }
}

