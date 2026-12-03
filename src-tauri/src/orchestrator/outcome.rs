use rusqlite::{params, Connection, OptionalExtension};

use crate::error::{AppError, AppResult};
use crate::runner::RunOutcome;
use crate::store::agents::{self, Agent};
use crate::store::instructions::{self, Instruction, NewTask, TaskRecord, TaskVerification};
use crate::store::messages;
use crate::store::now_ms;
use super::intervention::{apply_intervention, arm_next_input, park_leader};
use super::protocol::{parse_final, rework_target_ids, ActionKind, LimitContext};
use super::remedy::protocol_failed;
use super::state::*;
use super::verifier::format_gap_feedback;

pub(super) const VERIFY_GAP_MARKER: &str = "__VERIFY_GAP__\n";

/// 记录一个已经预留的回合结果，并推进阶段。不在这里启动下一回合。
#[cfg(test)]
pub fn apply_outcome(conn: &Connection, run_id: &str, outcome: &RunOutcome) -> AppResult<()> {
    apply_outcome_with_verification(conn, run_id, outcome, None)
}

/// 记录一个已经预留的回合结果，并附带在数据库锁外已算出的客观产物核验报告。
pub fn apply_outcome_with_verification(
    conn: &Connection,
    run_id: &str,
    outcome: &RunOutcome,
    verification: Option<TaskVerification>,
) -> AppResult<()> {
    let run = load_run(conn, run_id)?;
    if run.status != "running" {
        return Err(invalid("运行已结束"));
    }
    let instruction = instructions::get(conn, &run.instruction_id)?;
    if !outcome.cleanup_complete {
        return pause_for_cleanup(conn, &run, &instruction, outcome);
    }
    if instruction.status != "running" {
        return Err(invalid("指令已暂停或结束"));
    }
    let agent = agents::get(conn, &run.agent_id)?;
    let is_leader = run.is_leader.unwrap_or(agent.is_leader);
    if instruction.phase == "direct" || (run.mode == "execute" && run.task_id.is_none()) {
        apply_mention(conn, &run, &instruction, &agent, outcome)
    } else if run.mode == "execute" {
        apply_execute(conn, &run, &instruction, &agent, outcome, verification)
    } else if is_leader {
        apply_leader(conn, &run, &instruction, &agent, outcome)
    } else {
        apply_member_discuss(conn, &instruction, &agent, run_id, outcome)
    }
}

pub(super) fn pause_for_cleanup(conn: &Connection, run: &RunRow, instruction: &Instruction, outcome: &RunOutcome) -> AppResult<()> {
    let tx = conn.unchecked_transaction()?;
    let reason = outcome.error.as_deref().unwrap_or("进程树清理未完成，请人工确认后再运行");
    finish_run_with(&tx, &run.id, outcome, "interrupted", reason)?;
    if let Some(task_id) = &run.task_id {
        let content = if outcome.partial_text.trim().is_empty() { reason } else { &outcome.partial_text };
        let report = messages::insert(&tx, &instruction.project_id, "agent", Some(&run.agent_id), "report", content)?;
        messages::set_run(&tx, report.id, &run.id)?;
        tx.execute(
            "UPDATE tasks SET status = 'failed', finished_at = ?1, report_message_id = ?2 WHERE id = ?3 AND status = 'running'",
            params![now_ms(), report.id, task_id],
        )?;
    }
    instructions::cancel_unstarted(&tx, &instruction.id)?;
    instructions::cancel_queued(&tx, &instruction.id)?;
    tx.execute(
        "UPDATE runs SET status = 'cancelled', ended_at = ?1, error = ?2 WHERE instruction_id = ?3 AND status = 'running'",
        params![now_ms(), "同一指令有待确认的进程清理，已停止本轮", instruction.id],
    )?;
    tx.execute(
        "UPDATE tasks SET status = 'failed', finished_at = ?1 WHERE instruction_id = ?2 AND status = 'running'",
        params![now_ms(), instruction.id],
    )?;
    if instruction.status == "running" {
        mark_waiting(&tx, instruction, reason)?;
    }
    messages::insert(&tx, &instruction.project_id, "system", None, "system", reason)?;
    tx.commit()?;
    Ok(())
}

/// 结果处理失败后的兜底；由确认 run 原先仍在运行的调用方使用。
pub fn fail_outcome(conn: &Connection, run_id: &str, outcome: &RunOutcome, error: &str) -> AppResult<()> {
    let tx = conn.unchecked_transaction()?;
    let run = load_run(&tx, run_id)?;
    let instruction = instructions::get(&tx, &run.instruction_id)?;
    let reason = format!("回合结果处理失败：{error}");
    if run.status == "running" {
        finish_run_with(&tx, run_id, outcome, "failed", &reason)?;
    }
    // 护栏有时先暂停指令再收取结果，此时也必须结束仍在运行的任务。
    tx.execute(
        "UPDATE tasks SET status = 'failed', finished_at = ?1 WHERE id = ?2 AND status = 'running'",
        params![now_ms(), run.task_id],
    )?;
    if instruction.status == "running" {
        // 执行结果没有可靠落库时保留失败事实，不允许 retry 重放已经改过文件的任务。
        instructions::cancel_unstarted(&tx, &instruction.id)?;
        mark_waiting(&tx, &instruction, &reason)?;
        messages::insert(&tx, &instruction.project_id, "system", None, "system",
            &format!("{reason}\n指令已暂停，请检查已有产出后重试、补充说明或放弃；执行过的任务不会自动重做。"))?;
    }
    tx.commit()?;
    Ok(())
}

/// 进程没能启动。终结这次 run，并把尚未真正启动的关联任务退回 pending（避免成为永久 running 幽灵任务），不退回预留的回合数。
pub fn fail_launch(conn: &Connection, run_id: &str, error: &str) -> AppResult<()> {
    let tx = conn.unchecked_transaction()?;
    let task_id: Option<String> = tx.query_row(
        "SELECT task_id FROM runs WHERE id = ?1 AND status = 'running'",
        [run_id],
        |row| row.get(0),
    ).optional()?.flatten();
    let changed = tx.execute(
        "UPDATE runs SET status = 'failed', ended_at = ?1, error = ?2 WHERE id = ?3 AND status = 'running'",
        params![now_ms(), error, run_id],
    )?;
    if changed == 0 {
        return Err(AppError::NotFound(format!("运行 {run_id}")));
    }
    if let Some(task_id) = task_id {
        tx.execute("UPDATE tasks SET status = 'pending' WHERE id = ?1 AND status = 'running'", [task_id])?;
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn apply_leader(conn: &Connection, run: &RunRow, instruction: &Instruction, agent: &Agent, outcome: &RunOutcome) -> AppResult<()> {
    if outcome.status != "ok" {
        finish_run(conn, &run.id, outcome, &outcome.status)?;
        return mark_waiting(conn, instruction, outcome.error.as_deref().unwrap_or("组长回合失败"));
    }
    let roster = agents::list(conn, &instruction.project_id)?;
    let targets = rework_target_ids(&outcome.final_text);
    let rework_tasks = rework_limits(conn, instruction, &targets)?;
    let guard = instruction_limits(instruction)?;
    let limits = LimitContext {
        discuss_rounds: instruction.discuss_rounds.max(0) as u32,
        discuss_round_limit: guard.discuss_rounds, rework_limit: guard.reworks_per_task, rework_tasks,
        replacement_tasks: replacement_limits(conn, &instruction.id)?,
    };
    let parsed = match parse_final(&outcome.final_text, protocol_phase(&instruction.phase), &roster, &limits) {
        Ok(parsed) => parsed,
        Err(error) => return protocol_failed(conn, run, instruction, agent, outcome, &error.to_string()),
    };
    if instruction.phase != "intervention" && has_queued(conn, &instruction.id)? {
        return park_leader(conn, run, instruction, agent, outcome);
    }
    if instruction.phase == "intervention" {
        return apply_intervention(conn, run, instruction, agent, outcome, &parsed);
    }
    match parsed.action.kind {
        ActionKind::Assign { decision, tasks } => {
            let batch: Vec<NewTask> = tasks.into_iter().map(|task| NewTask {
                assignee_agent_id: task.to,
                title: task.title,
                detail: task.detail,
                replaces_task_id: task.replaces_task_id,
                deliverables: task.deliverables,
            }).collect();
            let inserted = instructions::insert_batch(conn, &instruction.id, Some(&agent.id), &decision, &batch)?;
            messages::set_run(conn, inserted.decision_message_id, &run.id)?;
            let tx = conn.unchecked_transaction()?;
            save_speech(&tx, instruction, agent, &run.id, &parsed.speech)?;
            let mut snap = load_snapshot(&instructions::get(&tx, &instruction.id)?.context_snapshot_json)?;
            if snap.ask_resolution.take().is_some()
                || !snap.peer_assisted_tasks.is_empty()
                || !snap.pending_peer_return_tasks.is_empty()
            {
                snap.peer_assisted_tasks.clear();
                snap.pending_peer_return_tasks.clear();
                save_snapshot(&tx, &instruction.id, &snap)?;
            }
            tx.execute("UPDATE instructions SET phase = 'execute', wait_reason = NULL, updated_at = ?1 WHERE id = ?2", params![now_ms(), instruction.id])?;
            set_project_status(&tx, &instruction.project_id, "executing")?;
            finish_run(&tx, &run.id, outcome, "ok")?;
            remember_agent(&tx, run, agent, outcome)?;
            tx.commit()?;
        }
        ActionKind::Reply { message } => {
            let tx = conn.unchecked_transaction()?;
            save_speech(&tx, instruction, agent, &run.id, reply_speech(&parsed.speech, &message))?;
            if let Some(notice) = leftover_notice(&instructions::list_tasks(&tx, &instruction.id)?) {
                messages::insert(&tx, &instruction.project_id, "system", None, "system", &notice)?;
            }
            let now = now_ms();
            tx.execute(
                "UPDATE instructions SET status = 'completed', wait_reason = NULL, finished_at = ?1, updated_at = ?1 WHERE id = ?2",
                params![now, instruction.id],
            )?;
            set_project_status(&tx, &instruction.project_id, "idle")?;
            finish_run(&tx, &run.id, outcome, "ok")?;
            remember_agent(&tx, run, agent, outcome)?;
            tx.commit()?;
        }
        ActionKind::Discuss { to, topic, mode } => {
            let tx = conn.unchecked_transaction()?;
            save_speech(&tx, instruction, agent, &run.id, &parsed.speech)?;
            let effective_mode = mode.unwrap_or(if instruction.phase == "review" {
                super::protocol::CollabMode::Review
            } else {
                super::protocol::CollabMode::Advisor
            });
            let names = to
                .iter()
                .filter_map(|id| roster.iter().find(|m| m.id == *id).map(|m| format!("@{}", m.name.trim())))
                .collect::<Vec<_>>()
                .join(" ");
            messages::insert(
                &tx,
                &instruction.project_id,
                "system",
                None,
                "system",
                &format!("组长点名【{}】：{} —— {}", effective_mode.label(), names, topic.trim()),
            )?;
            let return_phase = if instruction.phase == "review" { "review" } else { "decide" }.to_string();
            let prev = load_snapshot(&instruction.context_snapshot_json)?;
            let stored = StoredSnapshot {
                pending: Some(StoredPending::Discuss {
                    agent_ids: to,
                    topic,
                    launched: false,
                    return_phase,
                    collab_mode: Some(effective_mode),
                    peer_from_agent_id: None,
                }),
                limits: prev.limits,
                elevated_agents: prev.elevated_agents,
                goal_mode: prev.goal_mode,
                peer_hops: prev.peer_hops,
                peer_assisted_tasks: prev.peer_assisted_tasks,
                pending_peer_return_tasks: prev.pending_peer_return_tasks,
                ..StoredSnapshot::default()
            };
            tx.execute(
                "UPDATE instructions SET phase = 'discuss', discuss_rounds = discuss_rounds + 1, wait_reason = NULL, context_snapshot_json = ?1, updated_at = ?2 WHERE id = ?3",
                params![serde_json::to_string(&stored).map_err(|error| invalid(error.to_string()))?, now_ms(), instruction.id],
            )?;
            set_project_status(&tx, &instruction.project_id, "discussing")?;
            finish_run(&tx, &run.id, outcome, "ok")?;
            remember_agent(&tx, run, agent, outcome)?;
            tx.commit()?;
        }
        ActionKind::Ask { question, options } => {
            let mut snap = load_snapshot(&instruction.context_snapshot_json)?;
            if snap.goal_mode {
                let chosen = options
                    .iter()
                    .find(|o| o.recommended)
                    .or_else(|| options.first())
                    .cloned()
                    .ok_or_else(|| invalid("ask 缺少候选项"))?;
                let tx = conn.unchecked_transaction()?;
                save_speech(&tx, instruction, agent, &run.id, &parsed.speech)?;
                let auto_note = format!("已按【长任务免确认推进】自动选定：{}", chosen.label);
                messages::insert(&tx, &instruction.project_id, "system", None, "system", &auto_note)?;
                snap.pending_question = None;
                snap.ask_resolution = Some(format!("{auto_note}（原问题：{question}）"));
                save_snapshot(&tx, &instruction.id, &snap)?;
                tx.execute(
                    "UPDATE instructions SET wait_reason = NULL, updated_at = ?1 WHERE id = ?2",
                    params![now_ms(), instruction.id],
                )?;
                set_project_status(&tx, &instruction.project_id, "discussing")?;
                finish_run(&tx, &run.id, outcome, "ok")?;
                remember_agent(&tx, run, agent, outcome)?;
                tx.commit()?;
            } else {
                let tx = conn.unchecked_transaction()?;
                save_speech(&tx, instruction, agent, &run.id, &parsed.speech)?;
                snap.pending_question = Some(super::protocol::PendingQuestion {
                    question: question.clone(),
                    options,
                });
                save_snapshot(&tx, &instruction.id, &snap)?;
                let wait_reason = format!("待确认选项：{question}");
                tx.execute(
                    "UPDATE instructions SET status = 'waiting_user', wait_reason = ?1, updated_at = ?2 WHERE id = ?3",
                    params![wait_reason, now_ms(), instruction.id],
                )?;
                set_project_status(&tx, &instruction.project_id, "waiting_user")?;
                finish_run(&tx, &run.id, outcome, "ok")?;
                remember_agent(&tx, run, agent, outcome)?;
                tx.commit()?;
            }
        }
        ActionKind::Rework { items } => {
            let tx = conn.unchecked_transaction()?;
            save_speech(&tx, instruction, agent, &run.id, &parsed.speech)?;
            queue_reworks(&tx, instruction, &items)?;
            let mut snap = load_snapshot(&instructions::get(&tx, &instruction.id)?.context_snapshot_json)?;
            if snap.ask_resolution.take().is_some() {
                save_snapshot(&tx, &instruction.id, &snap)?;
            }
            finish_run(&tx, &run.id, outcome, "ok")?;
            remember_agent(&tx, run, agent, outcome)?;
            tx.commit()?;
        }
    }
    Ok(())
}

pub(super) fn apply_execute(
    conn: &Connection,
    run: &RunRow,
    instruction: &Instruction,
    agent: &Agent,
    outcome: &RunOutcome,
    verification: Option<TaskVerification>,
) -> AppResult<()> {
    let task_id = run.task_id.clone().ok_or_else(|| invalid("执行回合缺少任务"))?;
    let task = instructions::get_task(conn, &task_id)?;
    let content = if outcome.final_text.trim().is_empty() {
        outcome.error.clone().unwrap_or_else(|| "执行失败".to_string())
    } else {
        outcome.final_text.clone()
    };
    let report = messages::insert(conn, &instruction.project_id, "agent", Some(&agent.id), "report", &content)?;
    messages::set_run(conn, report.id, &run.id)?;
    // 正常退出不等于做完了：权限拒绝优先，任务转为受阻或按授权重跑。
    let denial = match outcome.status.as_str() {
        "ok" => outcome.denial.clone().or_else(|| report_denial(&content)),
        "failed" => outcome.denial.clone(),
        _ => None,
    };
    if let Some(denial) = denial {
        return handle_denial(conn, run, instruction, agent, outcome, &task, report.id, denial);
    }
    let mut failed_this_task = false;
    let mut snap = load_snapshot(&instructions::get(conn, &instruction.id)?.context_snapshot_json)?;
    let mut snap_dirty = snap.active_rework_feedbacks.remove(&task_id).is_some();

    // 若执行成员在正常输出末尾发起了同级协助请求（且本任务尚未挂起求助过、总跳数未满），
    // 保持本任务为 pending 待续（不提前标 done、不跑交付门禁、不消耗返工额度），等波次收口触发只读协助后再回流原成员完成收尾。
    let queued_count = snap.pending_peer_assists.len() + usize::from(snap.pending_peer_assist.is_some());
    if outcome.status == "ok"
        && !snap.requeued_in_wave.contains(&task_id)
        && !snap.peer_assisted_tasks.contains(&task_id)
        && (snap.peer_hops as usize + queued_count) < MAX_PEER_HOPS as usize
    {
        let roster = agents::list(conn, &instruction.project_id)?;
        if let Some(assist) = crate::chat::parse_peer_assist(&content, &agent.id, &roster) {
            conn.execute(
                "UPDATE tasks SET status = 'pending', report_message_id = ?1, finished_at = NULL WHERE id = ?2",
                params![report.id, task_id],
            )?;
            snap.peer_assisted_tasks.insert(task_id.clone());
            snap.pending_peer_return_tasks.insert(task_id.clone());
            snap.requeued_in_wave.insert(task_id);
            snap.pending_peer_assists
                .push_back((agent.id.clone(), assist.target_agent_ids, assist.question));
            save_snapshot(conn, &instruction.id, &snap)?;
            finish_run(conn, &run.id, outcome, &outcome.status)?;
            remember_agent(conn, run, agent, outcome)?;
            return finish_execute_wave(conn, instruction);
        }
    }

    if outcome.status == "ok" {
        if let Some(check_report) = verification {
            instructions::set_task_verification(conn, &task_id, &check_report)?;
            if check_report.passed {
                instructions::finish_task(conn, &task_id, "done", Some(report.id))?;
            } else {
                let limit = i64::from(instruction_limits(instruction)?.reworks_per_task);
                if task.rework_count < limit {
                    // 客观产物核验未通过且未达返工上限：直接退回原执行成员自修，不消耗组长回合。
                    conn.execute(
                        "UPDATE tasks SET status = 'pending', rework_count = rework_count + 1, \
                         report_message_id = ?1, finished_at = NULL WHERE id = ?2",
                        params![report.id, task_id],
                    )?;
                    let feedback = format!("{VERIFY_GAP_MARKER}{}", format_gap_feedback(&check_report));
                    snap.rework_task = Some(task_id.clone());
                    snap.rework_feedback = Some(feedback.clone());
                    snap.rework_feedbacks.insert(task_id.clone(), feedback);
                    snap.requeued_in_wave.insert(task_id.clone());
                    snap_dirty = true;
                    messages::insert(
                        conn,
                        &instruction.project_id,
                        "system",
                        None,
                        "system",
                        &format!("任务「{}」客观产物核验未通过（{}），已自动退回成员补齐。", task.title, check_report.summary),
                    )?;
                } else {
                    instructions::finish_task_excluding(conn, &task_id, "failed", Some(report.id), &snap.requeued_in_wave)?;
                    messages::insert(
                        conn,
                        &instruction.project_id,
                        "system",
                        None,
                        "system",
                        &format!("任务「{}」客观产物核验仍未通过且已达返工上限（{}），移交组长裁决。", task.title, check_report.summary),
                    )?;
                    failed_this_task = true;
                }
            }
        } else {
            instructions::finish_task(conn, &task_id, "done", Some(report.id))?;
        }
    } else {
        instructions::finish_task_excluding(conn, &task_id, "failed", Some(report.id), &snap.requeued_in_wave)?;
        failed_this_task = true;
    }
    if failed_this_task && !snap.wave_failed {
        snap.wave_failed = true;
        snap_dirty = true;
    }
    if snap_dirty {
        save_snapshot(conn, &instruction.id, &snap)?;
    }
    finish_run(conn, &run.id, outcome, &outcome.status)?;
    remember_agent(conn, run, agent, outcome)?;
    finish_execute_wave(conn, instruction)
}

const MAX_PEER_HOPS: u32 = 3;

fn launch_peer_assist(
    conn: &Connection,
    instruction_id: &str,
    project_id: &str,
    snap: &mut StoredSnapshot,
    from_id: String,
    targets: Vec<String>,
    question: String,
    return_phase: &str,
) -> AppResult<()> {
    let roster = agents::list(conn, project_id)?;
    let from_name = roster
        .iter()
        .find(|m| m.id == from_id)
        .map(|m| m.name.trim())
        .unwrap_or("成员");
    let to_names = targets
        .iter()
        .filter_map(|id| roster.iter().find(|m| m.id == *id).map(|m| format!("@{}", m.name.trim())))
        .collect::<Vec<_>>()
        .join(" ");
    messages::insert(
        conn,
        project_id,
        "system",
        None,
        "system",
        &format!("@{from_name} 呼叫 {to_names} 协助：{question}"),
    )?;
    snap.peer_hops += 1;
    snap.pending = Some(StoredPending::Discuss {
        agent_ids: targets,
        topic: question,
        launched: false,
        return_phase: return_phase.to_string(),
        collab_mode: Some(super::protocol::CollabMode::Advisor),
        peer_from_agent_id: Some(from_id),
    });
    save_snapshot(conn, instruction_id, snap)?;
    set_phase(conn, instruction_id, "discuss")?;
    set_project_status(conn, project_id, "discussing")
}

/// 并行/串行执行波次的统一收口：只要同波次还有其他任务在跑，先等待全部落库，
/// 再统一处理暂存受阻等待、波次内失败切 review、排队干预或继续下一波 execute。
fn finish_execute_wave(conn: &Connection, instruction: &Instruction) -> AppResult<()> {
    if running_count(conn, &instruction.id)? > 0 {
        return Ok(());
    }
    let fresh = instructions::get(conn, &instruction.id)?;
    let mut snap = load_snapshot(&fresh.context_snapshot_json)?;
    if let Some(block_reason) = snap.pending_block_reason.take() {
        snap.wave_failed = false;
        save_snapshot(conn, &fresh.id, &snap)?;
        return mark_waiting(conn, &fresh, &block_reason);
    }
    let wave_failed = snap.wave_failed;
    let pending: i64 = conn.query_row(
        "SELECT COUNT(*) FROM tasks WHERE instruction_id = ?1 AND batch_id = ?2 \
         AND superseded_by_task_id IS NULL AND status IN ('pending', 'running')",
        params![fresh.id, fresh.current_batch],
        |row| row.get(0),
    )?;
    let next_phase = if wave_failed || pending == 0 {
        "review"
    } else {
        "execute"
    };
    if next_phase == "review" && (snap.wave_failed || !snap.requeued_in_wave.is_empty()) {
        snap.wave_failed = false;
        snap.requeued_in_wave.clear();
        save_snapshot(conn, &fresh.id, &snap)?;
    }
    if has_queued(conn, &fresh.id)? {
        ensure_resume_phase(conn, &fresh.id, next_phase)?;
        let fresh = instructions::get(conn, &fresh.id)?;
        arm_next_input(conn, &fresh)?;
        return Ok(());
    }
    if !wave_failed && snap.peer_hops < MAX_PEER_HOPS {
        if let Some((from_id, targets, question)) = snap
            .pending_peer_assist
            .take()
            .or_else(|| snap.pending_peer_assists.pop_front())
        {
            return launch_peer_assist(
                conn,
                &fresh.id,
                &fresh.project_id,
                &mut snap,
                from_id,
                targets,
                question,
                next_phase,
            );
        }
    }
    if snap.pending_peer_assist.take().is_some() || !snap.pending_peer_assists.is_empty() {
        snap.pending_peer_assists.clear();
        save_snapshot(conn, &fresh.id, &snap)?;
    }
    if next_phase == "review" {
        set_phase(conn, &fresh.id, "review")?;
        set_project_status(conn, &fresh.project_id, "discussing")?;
    } else {
        set_project_status(conn, &fresh.project_id, "executing")?;
    }
    Ok(())
}

/// 执行回合遇到权限拒绝：有项目预授权就自动提权重跑一次，否则把任务标成受阻并等用户授权。
/// 两种情况都不把任务记成完成。
pub(super) fn handle_denial(
    conn: &Connection, run: &RunRow, instruction: &Instruction, agent: &Agent, outcome: &RunOutcome,
    task: &TaskRecord, report_id: i64, denial: crate::adapters::Denial,
) -> AppResult<()> {
    let mut ended = outcome.clone();
    ended.status = "failed".into();
    // 只有适配器从 CLI 事件里认出的拒绝才能触发自动提权；成员自己写的「受阻」不能被当成提权理由。
    // 以本回合是否已经处于提权态（!run.elevated）为守卫：已提权仍被拒时绝不死循环，
    // 但同一任务后续返工若以普通权限运行、仍允许重新触发自动提权，不再被旧历史锁死。
    if instruction.elevated_allowed
        && denial.source == crate::adapters::DenialSource::Adapter
        && !run.elevated
    {
        finish_run_with(conn, &run.id, outcome, "failed", &format!("权限受阻，已自动提权重跑：{}", denial.detail))?;
        // 任务回到待执行，由下一轮调度用高权限档重跑；同批其余任务保持待执行。
        conn.execute("UPDATE tasks SET status = 'pending' WHERE id = ?1", [&task.id])?;
        let fresh = instructions::get(conn, &instruction.id)?;
        let mut snapshot = load_snapshot(&fresh.context_snapshot_json)?;
        snapshot.active_rework_feedbacks.remove(&task.id);
        snapshot.elevated_tasks.insert(task.id.clone(), denial.detail.clone());
        snapshot.elevated_agents.insert(agent.id.clone());
        snapshot.requeued_in_wave.insert(task.id.clone());
        save_snapshot(conn, &instruction.id, &snapshot)?;
        remember_agent(conn, run, agent, &ended)?;
        messages::insert(conn, &instruction.project_id, "system", None, "system", &format!(
            "任务「{}」因权限受阻，未完成：{}。已按项目的高权限设置，用最高权限自动重跑一次（本指令内该成员后续任务将沿用最高权限，结束后恢复原档位）。",
            task.title, denial.detail
        ))?;
        return finish_execute_wave(conn, instruction);
    }
    instructions::finish_task(conn, &task.id, "blocked", Some(report_id))?;
    finish_run_with(conn, &run.id, outcome, "failed", &format!("权限受阻：{}", denial.detail))?;
    remember_agent(conn, run, agent, &ended)?;
    let reason = format!("任务「{}」因权限受阻，等待授权后重试：{}", task.title, denial.detail);
    messages::insert(conn, &instruction.project_id, "system", None, "system", &format!(
        "{reason}\n授权只对这一次重试有效：以最高权限重跑这个任务，完成后继续剩余任务。\
         也可以补充说明或放弃；已经改过的文件不会被自动撤销。"
    ))?;
    let fresh = instructions::get(conn, &instruction.id)?;
    let mut snapshot = load_snapshot(&fresh.context_snapshot_json)?;
    snapshot.active_rework_feedbacks.remove(&task.id);
    if run.elevated {
        // 最高权限仍被拒绝时撤销同指令自动续用，避免后续任务继续盲目提权。
        snapshot.elevated_agents.remove(&agent.id);
    }
    if running_count(conn, &instruction.id)? > 0 {
        // 同波次还有其他并行任务在跑：先暂存受阻原因，待最后一个并行任务落库后再转 waiting_user。
        snapshot.pending_block_reason.get_or_insert(reason);
        save_snapshot(conn, &instruction.id, &snapshot)?;
        return Ok(());
    }
    let final_reason = snapshot.pending_block_reason.take().unwrap_or(reason);
    snapshot.wave_failed = false;
    save_snapshot(conn, &instruction.id, &snapshot)?;
    mark_waiting(conn, &fresh, &final_reason)
}

/// 成员按固定格式报告的受阻：`受阻：<操作>｜<原文摘要>`。识别不到就返回 None。
pub(super) fn report_denial(text: &str) -> Option<crate::adapters::Denial> {
    text.lines().find_map(|line| {
        let line = line.trim();
        let rest = line.strip_prefix("受阻：").or_else(|| line.strip_prefix("受阻:"))?.trim();
        if rest.is_empty() { return None; }
        Some(crate::adapters::Denial {
            tool: "成员报告".into(), detail: rest.chars().take(300).collect(),
            source: crate::adapters::DenialSource::MemberReport,
        })
    })
}

pub(super) fn apply_member_discuss(conn: &Connection, instruction: &Instruction, agent: &Agent, run_id: &str, outcome: &RunOutcome) -> AppResult<()> {
    let run = load_run(conn, run_id)?;
    if outcome.status == "ok" {
        let content = if outcome.final_text.trim().is_empty() { "（没有输出）" } else { outcome.final_text.trim() };
        let speech = messages::insert(conn, &instruction.project_id, "agent", Some(&agent.id), "discussion", content)?;
        messages::set_run(conn, speech.id, &run.id)?;
        finish_run(conn, &run.id, outcome, "ok")?;
    } else {
        // 记为未发言，本轮照常继续。半截输出不当成发言。
        let reason = outcome.error.as_deref().unwrap_or("回合没有完成");
        messages::insert(conn, &instruction.project_id, "system", None, "system", &format!("{} 本轮未发言：{reason}", agent.name))?;
        finish_run(conn, &run.id, outcome, &outcome.status)?;
    }
    if !run.isolated_session {
        remember_agent(conn, &run, agent, outcome)?;
    }
    if outcome.status == "ok" && !run.isolated_session {
        let mut snap = load_snapshot(&instructions::get(conn, &instruction.id)?.context_snapshot_json)?;
        let queued_count = snap.pending_peer_assists.len() + usize::from(snap.pending_peer_assist.is_some());
        if (snap.peer_hops as usize + queued_count) < MAX_PEER_HOPS as usize {
            let roster = agents::list(conn, &instruction.project_id)?;
            if let Some(assist) = crate::chat::parse_peer_assist(&outcome.final_text, &agent.id, &roster) {
                snap.pending_peer_assists
                    .push_back((agent.id.clone(), assist.target_agent_ids, assist.question));
                save_snapshot(conn, &instruction.id, &snap)?;
            }
        }
    }
    if running_count(conn, &instruction.id)? == 0 {
        let fresh = instructions::get(conn, &instruction.id)?;
        let mut snap = load_snapshot(&fresh.context_snapshot_json)?;
        let return_phase = match &snap.pending {
            Some(StoredPending::Discuss { return_phase, .. })
                if matches!(return_phase.as_str(), "review" | "execute") =>
            {
                return_phase.clone()
            }
            _ => "decide".to_string(),
        };
        if has_queued(conn, &instruction.id)? {
            snap.pending_peer_assist = None;
            snap.pending_peer_assists.clear();
            save_snapshot(conn, &instruction.id, &snap)?;
            ensure_resume_phase(conn, &instruction.id, &return_phase)?;
            let fresh = instructions::get(conn, &instruction.id)?;
            arm_next_input(conn, &fresh)?;
        } else if snap.peer_hops < MAX_PEER_HOPS {
            if let Some((from_id, targets, question)) = snap
                .pending_peer_assist
                .take()
                .or_else(|| snap.pending_peer_assists.pop_front())
            {
                launch_peer_assist(
                    conn,
                    &instruction.id,
                    &instruction.project_id,
                    &mut snap,
                    from_id,
                    targets,
                    question,
                    &return_phase,
                )?;
            } else {
                set_phase(conn, &instruction.id, &return_phase)?;
                set_project_status(
                    conn,
                    &instruction.project_id,
                    if return_phase == "execute" { "executing" } else { "discussing" },
                )?;
            }
        } else {
            if snap.pending_peer_assist.take().is_some() || !snap.pending_peer_assists.is_empty() {
                snap.pending_peer_assists.clear();
                save_snapshot(conn, &instruction.id, &snap)?;
            }
            set_phase(conn, &instruction.id, &return_phase)?;
            set_project_status(
                conn,
                &instruction.project_id,
                if return_phase == "execute" { "executing" } else { "discussing" },
            )?;
        }
    }
    Ok(())
}

pub(super) fn apply_mention(conn: &Connection, run: &RunRow, instruction: &Instruction, agent: &Agent, outcome: &RunOutcome) -> AppResult<()> {
    let content = if outcome.final_text.trim().is_empty() {
        outcome.error.clone().unwrap_or_else(|| "点名没有完成".to_string())
    } else {
        outcome.final_text.clone()
    };
    let report = messages::insert(conn, &instruction.project_id, "agent", Some(&agent.id), "report", &content)?;
    messages::set_run(conn, report.id, &run.id)?;
    finish_run(conn, &run.id, outcome, &outcome.status)?;
    remember_agent(conn, run, agent, outcome)?;
    let fresh = instructions::get(conn, &instruction.id)?;
    let mut snap = load_snapshot(&fresh.context_snapshot_json)?;
    let note = format!("点名结果：{content}");
    snap.mention = None;
    snap.intervention_note = Some(note.clone());
    save_snapshot(conn, &instruction.id, &snap)?;
    conn.execute(
        "UPDATE instructions SET phase = 'intervention', wait_reason = ?1, updated_at = ?2 WHERE id = ?3",
        params![note, now_ms(), instruction.id],
    )?;
    set_project_status(conn, &instruction.project_id, "discussing")
}
