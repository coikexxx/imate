use rusqlite::{params, Connection};

use crate::error::AppResult;
use crate::runner::RunOutcome;
use crate::store::agents::{self, Agent};
use crate::store::instructions::{self, Instruction, NewTask};
use crate::store::messages::{self, Message};
use crate::store::{new_id, now_ms, projects};
use super::protocol::{self, parse_final, rework_target_ids, ActionKind, LimitContext};
use super::state::*;

/// 运行中的普通消息或 `@成员` 入队。不修改已有 run。
pub fn queue_user_text(conn: &Connection, project_id: &str, content: &str) -> AppResult<Message> {
    let active = instructions::active_instruction(conn, project_id)?.ok_or_else(|| invalid("没有正在运行的指令"))?;
    if active.status != "running" {
        return Err(invalid("只有进行中的指令可以接收插话"));
    }
    let roster = agents::list(conn, project_id)?;
    let (agent, _) = crate::chat::resolve_recipient(content, &roster)?;
    let text = content.trim();
    let message = messages::insert(conn, project_id, "user", None, "chat", text)?;
    if crate::chat::is_single_direct_mention(text, &roster) {
        instructions::enqueue_input(conn, &active.id, message.id, "direct", Some(&agent.id))?;
    } else {
        instructions::enqueue_input(conn, &active.id, message.id, "supplement", None)?;
    }
    Ok(message)
}

/// 等待用户时用一条新消息重新开始。放弃旧指令和创建新指令在同一事务里。
pub fn begin_user_instruction(conn: &Connection, project_id: &str, content: &str) -> AppResult<Instruction> {
    let text = content.trim();
    if text.is_empty() {
        return Err(invalid("消息不能为空"));
    }
    let tx = conn.unchecked_transaction()?;
    let roster = agents::list(&tx, project_id)?;
    let (agent, _) = crate::chat::resolve_recipient(text, &roster)?;
    if let Some(active) = instructions::active_instruction(&tx, project_id)? {
        if active.status == "running" {
            return Err(invalid("该项目已有进行中的指令"));
        }
    }
    let mentioned = crate::chat::is_single_direct_mention(text, &roster);
    let message = messages::insert(&tx, project_id, "user", None, if mentioned { "chat" } else { "instruction" }, text)?;
    if let Some(active) = instructions::active_instruction(&tx, project_id)? {
        if active.status == "running" {
            return Err(invalid("该项目已有进行中的指令"));
        }
        abandon_in(&tx, &active.id)?;
    }
    let id = new_id();
    let now = now_ms();
    let kind = if mentioned { "direct" } else { "team" };
    let phase = if mentioned { "direct" } else { "triage" };
    let target = if mentioned { Some(agent.id.as_str()) } else { None };
    // 项目开关在指令创建时快照：之后改设置不影响这条指令。
    let elevated_allowed = projects::elevation_allowed(&tx, project_id)?;
    let goal_mode = projects::goal_mode_enabled(&tx, project_id)?;
    let initial_snap = if goal_mode {
        let mut snap = StoredSnapshot::default();
        snap.goal_mode = true;
        Some(serde_json::to_string(&snap).map_err(|e| invalid(e.to_string()))?)
    } else {
        None
    };
    tx.execute(
        "INSERT INTO instructions (id, project_id, source_message_id, kind, target_agent_id, phase, status, \
         discuss_rounds, turn_count, elevated_allowed, context_snapshot_json, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', 0, 0, ?7, ?8, ?9, ?9)",
        params![id, project_id, message.id, kind, target, phase, elevated_allowed, initial_snap, now],
    )?;
    tx.commit()?;
    instructions::get(conn, &id)
}

/// 空闲 `@成员` 的直接指令。不经过组长。
#[cfg(test)]
pub fn open_direct_instruction(conn: &Connection, project_id: &str, source_message_id: i64, agent_id: &str) -> AppResult<Instruction> {
    instructions::insert_instruction(conn, project_id, source_message_id, "direct", Some(agent_id), "direct")
}

/// 在调用方已开启的事务内创建空闲 `@成员` 的直接指令，保证与消息/运行预留原子提交。
pub fn open_direct_instruction_in(tx: &Connection, project_id: &str, source_message_id: i64, agent_id: &str) -> AppResult<Instruction> {
    instructions::insert_instruction_in(tx, project_id, source_message_id, "direct", Some(agent_id), "direct")
}

/// 直接指令的单回合结束。成功则完成，失败则等待用户。
pub fn finish_direct_instruction(conn: &Connection, instruction_id: &str, succeeded: bool) -> AppResult<()> {
    let instruction = instructions::get(conn, instruction_id)?;
    if instruction.kind != "direct" || !matches!(instruction.status.as_str(), "running" | "waiting_user") {
        return Ok(());
    }
    if succeeded {
        // 回合结束前插进来的话留到下一边界，不把直接指令提前标完成。
        if has_queued(conn, &instruction.id)? {
            return Ok(());
        }
        let now = now_ms();
        conn.execute(
            "UPDATE instructions SET status = 'completed', wait_reason = NULL, finished_at = ?1, updated_at = ?1 WHERE id = ?2",
            params![now, instruction.id],
        )?;
        set_project_status(conn, &instruction.project_id, "idle")?;
    } else {
        mark_waiting(conn, &instruction, "直接指令没有完成")?;
    }
    Ok(())
}

/// 停止当前代次：运行和未开始的任务、队列都取消，指令等待用户。
pub fn stop_instruction(conn: &Connection, project_id: &str) -> AppResult<Option<Instruction>> {
    let Some(active) = instructions::active_instruction(conn, project_id)? else {
        return Ok(None);
    };
    if active.status != "running" {
        return Ok(Some(active));
    }
    let tx = conn.unchecked_transaction()?;
    let now = now_ms();
    let reason = "已停止。部分文件可能已改动，不会自动撤销。";
    tx.execute(
        "UPDATE tasks SET status = 'cancelled', finished_at = ?1 WHERE instruction_id = ?2 AND status IN ('pending', 'running')",
        params![now, active.id],
    )?;
    tx.execute(
        "UPDATE instruction_inputs SET status = 'cancelled', finished_at = ?1 WHERE instruction_id = ?2 AND status = 'queued'",
        params![now, active.id],
    )?;
    tx.execute(
        "UPDATE runs SET status = 'cancelled', ended_at = ?1, error = ?2 WHERE instruction_id = ?3 AND status = 'running'",
        params![now, "回合已停止，文件修改不会自动撤销", active.id],
    )?;
    let mut snap = load_snapshot(&active.context_snapshot_json)?;
    if snap.protocol_remedy_phase.is_some() || snap.protocol_remedy_reason.is_some() {
        snap.protocol_remedy_phase = None;
        snap.protocol_remedy_reason = None;
        save_snapshot(&tx, &active.id, &snap)?;
    }
    tx.execute(
        "UPDATE instructions SET status = 'waiting_user', wait_reason = ?1, updated_at = ?2 WHERE id = ?3",
        params![reason, now, active.id],
    )?;
    set_project_status(&tx, project_id, "waiting_user")?;
    messages::insert(&tx, project_id, "system", None, "system", reason)?;
    tx.commit()?;
    Ok(Some(instructions::get(conn, &active.id)?))
}

/// `action` 为 `retry`、`supplement` 或 `abandon`。补充内容放在 `note`。
pub fn resume_instruction(conn: &Connection, instruction_id: &str, action: &str, note: Option<&str>) -> AppResult<Instruction> {
    let instruction = instructions::get(conn, instruction_id)?;
    if instruction.status != "waiting_user" {
        return Err(invalid("只有等待用户的指令可以继续"));
    }
    match action {
        "retry" => retry_instruction(conn, &instruction),
        "supplement" => supplement_instruction(conn, &instruction, note.unwrap_or("")),
        "abandon" => abandon_instruction(conn, &instruction),
        _ => Err(invalid("未知的恢复操作")),
    }
}

/// 用户从受阻任务上授权：只对这一次重试有效，把任务放回队列并用最高权限重跑。
/// 这是唯一能打开高权限的入口，组长和成员协议里没有对应字段。
pub fn authorize_blocked_task(conn: &Connection, task_id: &str) -> AppResult<Instruction> {
    let task = instructions::get_task(conn, task_id)?;
    if task.status != "blocked" {
        return Err(invalid("只有受阻的任务可以授权重试"));
    }
    let instruction_id = task.instruction_id.clone().ok_or_else(|| invalid("任务没有关联指令"))?;
    let instruction = instructions::get(conn, &instruction_id)?;
    if instruction.status != "waiting_user" {
        return Err(invalid("指令不在等待用户状态"));
    }
    if running_count(conn, &instruction.id)? > 0 {
        return Err(invalid("仍有运行中的回合，请稍后再试"));
    }
    let limit = i64::from(instruction_limits(&instruction)?.turns_per_instruction);
    if instruction.turn_count >= limit {
        return Err(invalid(format!("已达到 {limit} 回合上限，授权重跑也不会开始；请放弃后发送新指令")));
    }
    if let Some((spent_usd, limit_usd)) = instruction_cost_exceeded(conn, &instruction)? {
        return Err(invalid(format!(
            "单条指令已报告费用已达 ${limit_usd:.2} 上限（累计 ${spent_usd:.2}），授权重跑不会增加预算；请放弃后发送新指令"
        )));
    }
    let tx = conn.unchecked_transaction()?;
    let reason = latest_task_error(&tx, &task.id)?.unwrap_or_else(|| "权限不足".into());
    let reason = reason
        .strip_prefix("权限受阻，已自动提权重跑：")
        .or_else(|| reason.strip_prefix("权限受阻："))
        .unwrap_or(&reason)
        .to_string();
    let mut snapshot = load_snapshot(&instruction.context_snapshot_json)?;
    snapshot.elevated_tasks.insert(task.id.clone(), reason);
    snapshot.pending_block_reason = None;
    save_snapshot(&tx, &instruction.id, &snapshot)?;
    tx.execute(
        "UPDATE instructions SET status = 'running', phase = 'execute', wait_reason = NULL, finished_at = NULL, \
         updated_at = ?1 WHERE id = ?2",
        params![now_ms(), instruction.id],
    )?;
    tx.execute("UPDATE tasks SET status = 'pending', finished_at = NULL WHERE id = ?1 AND status = 'blocked'", [&task.id])?;
    set_project_status(&tx, &instruction.project_id, "executing")?;
    messages::insert(&tx, &instruction.project_id, "system", None, "system", &format!(
        "已授权以最高权限重跑任务「{}」。授权只对这一次重试有效，用完后恢复原档位。", task.title
    ))?;
    tx.commit()?;
    instructions::get(conn, &instruction.id)
}


pub(super) fn arm_next_input(conn: &Connection, instruction: &Instruction) -> AppResult<()> {
    let inputs = instructions::list_inputs(conn, &instruction.id)?;
    let Some(input) = inputs.into_iter().find(|item| item.status == "queued") else {
        return Ok(());
    };
    let now = now_ms();
    conn.execute(
        "UPDATE instruction_inputs SET status = 'done', finished_at = ?1 WHERE id = ?2",
        params![now, input.id],
    )?;
    let message = messages::get(conn, input.message_id)?;
    let fresh = instructions::get(conn, &instruction.id)?;
    let mut snap = load_snapshot(&fresh.context_snapshot_json)?;
    let _ = snap.protocol_remedy_phase.take();
    let _ = snap.protocol_remedy_reason.take();
    let answered_question = snap.pending_question.take();
    // 若用户正在回答组长的 ask 待确认选项，直接留在原组长阶段（triage / decide / review），
    // 不绕道 intervention 白消耗一轮 reply+continue，让组长立即发起 discuss / assign / reply。
    if let Some(pq) = answered_question {
        if input.kind == "supplement"
            && snap.stashed_text.is_none()
            && matches!(fresh.phase.as_str(), "triage" | "decide" | "review")
        {
            snap.ask_resolution = Some(format!("{}（原问题：{}）", message.content, pq.question));
            snap.intervention_note = None;
            save_snapshot(conn, &instruction.id, &snap)?;
            conn.execute(
                "UPDATE instructions SET resume_phase = NULL, wait_reason = NULL, updated_at = ?1 WHERE id = ?2",
                params![now, instruction.id],
            )?;
            return set_project_status(conn, &instruction.project_id, "discussing");
        }
    }
    // 点名与普通补充都要记住当前阶段；暂存的组长动作仍由自身阶段负责恢复。
    if snap.stashed_text.is_none() && fresh.resume_phase.is_none() && !matches!(fresh.phase.as_str(), "intervention" | "direct") {
        conn.execute(
            "UPDATE instructions SET resume_phase = ?1, updated_at = ?2 WHERE id = ?3",
            params![fresh.phase, now, instruction.id],
        )?;
    }
    if input.kind == "direct" {
        let agent_id = input.target_agent_id.clone().ok_or_else(|| invalid("点名必须指定成员"))?;
        snap.mention = Some(StoredMention { agent_id, content: message.content, launched: false });
        snap.intervention_note = None;
        save_snapshot(conn, &instruction.id, &snap)?;
        conn.execute(
            "UPDATE instructions SET phase = 'direct', wait_reason = NULL, updated_at = ?1 WHERE id = ?2",
            params![now, instruction.id],
        )?;
        return Ok(());
    }
    snap.intervention_note = Some(message.content.clone());
    save_snapshot(conn, &instruction.id, &snap)?;
    conn.execute(
        "UPDATE instructions SET wait_reason = ?1, updated_at = ?2 WHERE id = ?3",
        params![message.content, now, instruction.id],
    )?;
    set_phase(conn, &instruction.id, "intervention")?;
    set_project_status(conn, &instruction.project_id, "discussing")
}

pub(super) fn park_leader(conn: &Connection, run: &RunRow, instruction: &Instruction, agent: &Agent, outcome: &RunOutcome) -> AppResult<()> {
    let tx = conn.unchecked_transaction()?;
    save_speech(&tx, instruction, agent, &run.id, speech_of(&outcome.final_text))?;
    finish_run(&tx, &run.id, outcome, "ok")?;
    remember_agent(&tx, run, agent, outcome)?;
    let mut snap = load_snapshot(&instructions::get(&tx, &instruction.id)?.context_snapshot_json)?;
    snap.stashed_text = Some(outcome.final_text.clone());
    snap.stashed_phase = Some(instruction.phase.clone());
    snap.stashed_run_id = Some(run.id.clone());
    save_snapshot(&tx, &instruction.id, &snap)?;
    arm_next_input(&tx, instruction)?;
    tx.commit()?;
    Ok(())
}

pub(super) fn speech_of(text: &str) -> &str {
    text.split("```imates").next().unwrap_or(text).trim()
}

pub(super) fn apply_intervention(
    conn: &Connection,
    run: &RunRow,
    instruction: &Instruction,
    agent: &Agent,
    outcome: &RunOutcome,
    parsed: &protocol::ParsedLeaderTurn,
) -> AppResult<()> {
    let tx = conn.unchecked_transaction()?;
    let speech = match &parsed.action.kind {
        ActionKind::Reply { message } => reply_speech(&parsed.speech, message),
        _ => &parsed.speech,
    };
    save_speech(&tx, instruction, agent, &run.id, speech)?;
    finish_run(&tx, &run.id, outcome, "ok")?;
    remember_agent(&tx, run, agent, outcome)?;
    match (&parsed.action.kind, parsed.action.disposition) {
        (ActionKind::Reply { .. }, Some(protocol::Disposition::Continue)) => continue_instruction_in(&tx, instruction)?,
        (ActionKind::Reply { .. }, Some(protocol::Disposition::End)) => end_instruction(&tx, instruction)?,
        (ActionKind::Assign { decision, tasks }, Some(protocol::Disposition::Replace)) => {
            replace_batch(&tx, instruction, agent, &run.id, decision, tasks)?;
        }
        _ => {
            // 事务回滚避免在非法干预响应时误把 run 标成 ok；随后交由调用方或此处等待用户。
            drop(tx);
            mark_waiting(conn, instruction, "干预阶段只接受 reply+continue、reply+end 或 assign+replace")?;
            return Err(invalid("干预阶段只接受 reply+continue、reply+end 或 assign+replace"));
        }
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn continue_instruction_in(tx: &Connection, instruction: &Instruction) -> AppResult<()> {
    if has_queued(tx, &instruction.id)? {
        let fresh = instructions::get(tx, &instruction.id)?;
        return arm_next_input(tx, &fresh);
    }
    let fresh = instructions::get(tx, &instruction.id)?;
    let snap = load_snapshot(&fresh.context_snapshot_json)?;
    if let Some(text) = snap.stashed_text.clone() {
        let phase = snap.stashed_phase.clone().unwrap_or_else(|| fresh.phase.clone());
        let stashed_run_id = snap.stashed_run_id.clone();
        let roster = agents::list(tx, &fresh.project_id)?;
        let targets = rework_target_ids(&text);
        let rework_tasks = rework_limits(tx, &fresh, &targets)?;
        let guard = instruction_limits(&fresh)?;
        let limits = LimitContext {
            discuss_rounds: fresh.discuss_rounds.max(0) as u32,
            discuss_round_limit: guard.discuss_rounds, rework_limit: guard.reworks_per_task, rework_tasks,
            replacement_tasks: replacement_limits(tx, &fresh.id)?,
        };
        let parsed = parse_final(&text, protocol_phase(&phase), &roster, &limits);
        match parsed {
            Ok(protocol::ParsedLeaderTurn { action: protocol::ProtocolAction { kind: ActionKind::Rework { items }, .. }, .. }) => {
                clear_stash(tx, &fresh.id)?;
                tx.execute("UPDATE instructions SET resume_phase = NULL, wait_reason = NULL, updated_at = ?1 WHERE id = ?2", params![now_ms(), fresh.id])?;
                return queue_reworks(tx, &fresh, &items);
            }
            Err(error) if phase == "review" && !targets.is_empty() => {
                // 暂存期间验收目标可能失效，重新验收当前批次并保留旧任务事实。
                clear_stash(tx, &fresh.id)?;
                tx.execute("UPDATE instructions SET resume_phase = NULL, wait_reason = NULL, updated_at = ?1 WHERE id = ?2", params![now_ms(), fresh.id])?;
                set_phase(tx, &fresh.id, "review")?;
                set_project_status(tx, &fresh.project_id, "discussing")?;
                messages::insert(tx, &fresh.project_id, "system", None, "system",
                    &format!("暂存返工未执行，组长将重新验收。{error}"))?;
                return Ok(());
            }
            Ok(valid) => {
                clear_stash(tx, &fresh.id)?;
                tx.execute("UPDATE instructions SET resume_phase = NULL, wait_reason = NULL, updated_at = ?1 WHERE id = ?2", params![now_ms(), fresh.id])?;
                return replay_action(tx, &fresh, valid, stashed_run_id.as_deref(), &phase);
            }
            Err(error) => return Err(error),
        }
    }
    restore_phase(tx, &fresh)
}

pub(super) fn end_instruction(conn: &Connection, instruction: &Instruction) -> AppResult<()> {
    clear_stash(conn, &instruction.id)?;
    let now = now_ms();
    conn.execute(
        "UPDATE tasks SET status = 'cancelled', finished_at = ?1 WHERE instruction_id = ?2 AND status IN ('pending', 'running')",
        params![now, instruction.id],
    )?;
    instructions::cancel_queued(conn, &instruction.id)?;
    if let Some(notice) = leftover_notice(&instructions::list_tasks(conn, &instruction.id)?) {
        messages::insert(conn, &instruction.project_id, "system", None, "system", &notice)?;
    }
    conn.execute(
        "UPDATE instructions SET status = 'completed', wait_reason = NULL, finished_at = ?1, updated_at = ?1 WHERE id = ?2",
        params![now, instruction.id],
    )?;
    set_project_status(conn, &instruction.project_id, "idle")
}

pub(super) fn replace_batch(
    conn: &Connection,
    instruction: &Instruction,
    agent: &Agent,
    run_id: &str,
    decision: &str,
    tasks: &[protocol::AssignedTask],
) -> AppResult<()> {
    clear_stash(conn, &instruction.id)?;
    conn.execute(
        "UPDATE tasks SET status = 'cancelled', finished_at = ?1 WHERE instruction_id = ?2 AND status = 'pending'",
        params![now_ms(), instruction.id],
    )?;
    let batch: Vec<NewTask> = tasks.iter().map(|task| NewTask {
        assignee_agent_id: task.to.clone(),
        title: task.title.clone(),
        detail: task.detail.clone(),
        replaces_task_id: task.replaces_task_id.clone(),
        deliverables: task.deliverables.clone(),
    }).collect();
    let inserted = instructions::insert_batch_in(conn, &instruction.id, Some(&agent.id), decision, &batch)?;
    messages::set_run(conn, inserted.decision_message_id, run_id)?;
    // 替换已消费旧干预目标；之后的插话或点名从新批次的实际阶段重新保存。
    conn.execute(
        "UPDATE instructions SET phase = 'execute', resume_phase = NULL, wait_reason = NULL, updated_at = ?1 WHERE id = ?2",
        params![now_ms(), instruction.id],
    )?;
    set_project_status(conn, &instruction.project_id, "executing")
}

/// 重放暂存的组长动作。`run_id` 是产生该动作的组长运行；旧数据没有记录时为 None，决议消息不链接。
pub(super) fn replay_action(
    conn: &Connection,
    instruction: &Instruction,
    parsed: protocol::ParsedLeaderTurn,
    run_id: Option<&str>,
    origin_phase: &str,
) -> AppResult<()> {
    let leader = leader(conn, &instruction.project_id)?;
    match parsed.action.kind {
        ActionKind::Assign { decision, tasks } => {
            let batch: Vec<NewTask> = tasks.into_iter().map(|task| NewTask {
                assignee_agent_id: task.to,
                title: task.title,
                detail: task.detail,
                replaces_task_id: task.replaces_task_id,
                deliverables: task.deliverables,
            }).collect();
            let inserted = instructions::insert_batch_in(conn, &instruction.id, Some(&leader.id), &decision, &batch)?;
            if let Some(run_id) = run_id {
                messages::set_run(conn, inserted.decision_message_id, run_id)?;
            }
            set_phase(conn, &instruction.id, "execute")?;
            set_project_status(conn, &instruction.project_id, "executing")
        }
        ActionKind::Reply { message } => {
            if parsed.speech.trim().is_empty() && !message.trim().is_empty() {
                if let Some(run_id) = run_id {
                    save_speech(conn, instruction, &leader, run_id, &message)?;
                } else {
                    messages::insert(conn, &instruction.project_id, "agent", Some(&leader.id), "discussion", message.trim())?;
                }
            }
            if let Some(notice) = leftover_notice(&instructions::list_tasks(conn, &instruction.id)?) {
                messages::insert(conn, &instruction.project_id, "system", None, "system", &notice)?;
            }
            let now = now_ms();
            conn.execute(
                "UPDATE instructions SET status = 'completed', wait_reason = NULL, finished_at = ?1, updated_at = ?1 WHERE id = ?2",
                params![now, instruction.id],
            )?;
            set_project_status(conn, &instruction.project_id, "idle")
        }
        ActionKind::Discuss { to, topic, mode } => {
            let effective_mode = mode.unwrap_or(if origin_phase == "review" {
                protocol::CollabMode::Review
            } else {
                protocol::CollabMode::Advisor
            });
            let return_phase = if origin_phase == "review" { "review" } else { "decide" }.to_string();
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
                ..StoredSnapshot::default()
            };
            conn.execute(
                "UPDATE instructions SET phase = 'discuss', discuss_rounds = discuss_rounds + 1, wait_reason = NULL, context_snapshot_json = ?1, updated_at = ?2 WHERE id = ?3",
                params![serde_json::to_string(&stored).map_err(|error| invalid(error.to_string()))?, now_ms(), instruction.id],
            )?;
            set_project_status(conn, &instruction.project_id, "discussing")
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
                let auto_note = format!("已按【长任务免确认推进】自动选定：{}", chosen.label);
                messages::insert(conn, &instruction.project_id, "system", None, "system", &auto_note)?;
                snap.pending_question = None;
                snap.ask_resolution = Some(format!("{auto_note}（原问题：{question}）"));
                save_snapshot(conn, &instruction.id, &snap)?;
                conn.execute(
                    "UPDATE instructions SET phase = ?1, resume_phase = NULL, wait_reason = NULL, updated_at = ?2 WHERE id = ?3",
                    params![origin_phase, now_ms(), instruction.id],
                )?;
                set_project_status(conn, &instruction.project_id, "discussing")
            } else {
                snap.pending_question = Some(protocol::PendingQuestion {
                    question: question.clone(),
                    options,
                });
                save_snapshot(conn, &instruction.id, &snap)?;
                let wait_reason = format!("待确认选项：{question}");
                conn.execute(
                    "UPDATE instructions SET status = 'waiting_user', wait_reason = ?1, updated_at = ?2 WHERE id = ?3",
                    params![wait_reason, now_ms(), instruction.id],
                )?;
                set_project_status(conn, &instruction.project_id, "waiting_user")
            }
        }
        ActionKind::Rework { .. } => Err(invalid("暂存返工须在清除暂存的事务中执行")),
    }
}

pub(super) fn restore_phase(conn: &Connection, instruction: &Instruction) -> AppResult<()> {
    let fresh = instructions::get(conn, &instruction.id)?;
    let mut snap = load_snapshot(&fresh.context_snapshot_json)?;
    if snap.intervention_note.take().is_some() {
        save_snapshot(conn, &instruction.id, &snap)?;
    }
    let resumed = fresh.resume_phase.clone().filter(|phase| phase != "intervention" && phase != "direct");
    if fresh.kind == "direct" && resumed.is_none() {
        let now = now_ms();
        conn.execute(
            "UPDATE instructions SET status = 'completed', resume_phase = NULL, wait_reason = NULL, finished_at = ?1, updated_at = ?1 WHERE id = ?2",
            params![now, instruction.id],
        )?;
        return set_project_status(conn, &instruction.project_id, "idle");
    }
    let phase = resumed.unwrap_or_else(|| {
        if matches!(fresh.phase.as_str(), "intervention" | "direct") { "triage".to_string() } else { fresh.phase.clone() }
    });
    conn.execute(
        "UPDATE instructions SET phase = ?1, resume_phase = NULL, wait_reason = NULL, updated_at = ?2 WHERE id = ?3",
        params![phase, now_ms(), instruction.id],
    )?;
    let status = if phase == "execute" { "executing" } else { "discussing" };
    set_project_status(conn, &instruction.project_id, status)
}

pub(super) fn retry_instruction(conn: &Connection, instruction: &Instruction) -> AppResult<Instruction> {
    let limit = i64::from(instruction_limits(instruction)?.turns_per_instruction);
    if instruction.turn_count >= limit {
        return Err(invalid(format!("已达到 {limit} 回合上限，不能靠重试清零")));
    }
    if let Some((spent_usd, limit_usd)) = instruction_cost_exceeded(conn, instruction)? {
        return Err(invalid(format!(
            "单条指令已报告费用已达 ${limit_usd:.2} 上限（累计 ${spent_usd:.2}），不能靠重试清零"
        )));
    }
    if matches!(instruction.phase.as_str(), "execute" | "direct") {
        return Err(invalid("执行阶段不能重试，请补充或放弃"));
    }
    if instructions::list_tasks(conn, &instruction.id)?.iter().any(|task| task.status == "failed") {
        return Err(invalid("已有失败任务，请补充说明后续，不能重试已执行的任务"));
    }
    conn.execute(
        "UPDATE instructions SET status = 'running', wait_reason = NULL, finished_at = NULL, updated_at = ?1 WHERE id = ?2",
        params![now_ms(), instruction.id],
    )?;
    set_project_status(conn, &instruction.project_id, "discussing")?;
    instructions::get(conn, &instruction.id)
}

pub(super) fn supplement_instruction(conn: &Connection, instruction: &Instruction, note: &str) -> AppResult<Instruction> {
    // 额度用尽时补充也起不了新回合，直接说明，避免“提交后立刻回到等待用户”的循环。
    let limit = i64::from(instruction_limits(instruction)?.turns_per_instruction);
    if instruction.turn_count >= limit {
        return Err(invalid(format!("已达到 {limit} 回合上限，补充也不会增加额度；请放弃后发送新指令")));
    }
    if let Some((spent_usd, limit_usd)) = instruction_cost_exceeded(conn, instruction)? {
        return Err(invalid(format!(
            "单条指令已报告费用已达 ${limit_usd:.2} 上限（累计 ${spent_usd:.2}），补充不会增加预算；请放弃后发送新指令"
        )));
    }
    let note = note.trim();
    if note.is_empty() {
        return Err(invalid("补充内容不能为空"));
    }
    let tx = conn.unchecked_transaction()?;
    if instruction.resume_phase.is_none() {
        tx.execute(
            "UPDATE instructions SET resume_phase = ?1, updated_at = ?2 WHERE id = ?3",
            params![instruction.phase, now_ms(), instruction.id],
        )?;
    }
    tx.execute(
        "UPDATE instructions SET status = 'running', wait_reason = NULL, finished_at = NULL, updated_at = ?1 WHERE id = ?2",
        params![now_ms(), instruction.id],
    )?;
    let message = messages::insert(&tx, &instruction.project_id, "user", None, "instruction", note)?;
    tx.execute(
        "INSERT INTO instruction_inputs (id, instruction_id, message_id, kind, target_agent_id, status, created_at) \
         VALUES (?1, ?2, ?3, 'supplement', NULL, 'queued', ?4)",
        params![new_id(), instruction.id, message.id, now_ms()],
    )?;
    tx.commit()?;
    let fresh = instructions::get(conn, &instruction.id)?;
    arm_next_input(conn, &fresh)?;
    instructions::get(conn, &instruction.id)
}

pub(super) fn abandon_instruction(conn: &Connection, instruction: &Instruction) -> AppResult<Instruction> {
    let tx = conn.unchecked_transaction()?;
    abandon_in(&tx, &instruction.id)?;
    set_project_status(&tx, &instruction.project_id, "idle")?;
    tx.commit()?;
    instructions::get(conn, &instruction.id)
}
