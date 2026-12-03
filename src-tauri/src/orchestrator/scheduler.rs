use std::path::Path;

use rusqlite::Connection;

use crate::error::AppResult;
use crate::rules;
use crate::runtime_settings;
use crate::store::agents::{self, Agent};
use crate::store::instructions::{self, Instruction, TaskRecord};
use crate::store::messages;
use crate::store::projects;
use super::intervention::arm_next_input;
use super::prompts::{self, Stage, TaskBrief, TeamSnapshot};
use super::state::*;

/// 为当前指令准备下一批回合。已有运行中的 run 时不重复启动。
pub fn advance(conn: &Connection, project_id: &str) -> AppResult<Vec<TurnSpec>> {
    let Some(active) = instructions::active_instruction(conn, project_id)? else {
        return Ok(Vec::new());
    };
    if active.status != "running" {
        return Ok(Vec::new());
    }
    let tx = conn.unchecked_transaction()?;
    if running_count(&tx, &active.id)? > 0 {
        tx.commit()?;
        return Ok(Vec::new());
    }
    let mut instruction = instructions::get(&tx, &active.id)?;
    if instruction.status != "running" {
        tx.commit()?;
        return Ok(Vec::new());
    }
    // 首次启动把当前护栏冻结进指令快照；之后改设置只影响新指令。
    if instruction.turn_count == 0 {
        let mut snapshot = load_snapshot(&instruction.context_snapshot_json)?;
        if snapshot.limits.is_none() {
            snapshot.limits = Some(runtime_settings::effective_limits(&tx));
            save_snapshot(&tx, &instruction.id, &snapshot)?;
            instruction = instructions::get(&tx, &instruction.id)?;
        }
    }
    // 只有没有正在跑的回合时才消化队列，避免插话打断当前进程。
    if instruction.phase != "intervention" && has_queued(&tx, &instruction.id)? {
        arm_next_input(&tx, &instruction)?;
        instruction = instructions::get(&tx, &instruction.id)?;
    }
    let limits = instruction_limits(&instruction)?;
    let mut specs = dispatch(&tx, &instruction)?;
    for spec in &mut specs {
        spec.limits = limits.clone();
    }
    tx.commit()?;
    Ok(specs)
}


pub(super) fn dispatch(conn: &Connection, instruction: &Instruction) -> AppResult<Vec<TurnSpec>> {
    match instruction.phase.as_str() {
        "triage" => schedule_leader(conn, instruction, Stage::Triage),
        "decide" => schedule_leader(conn, instruction, Stage::Decide),
        "review" => schedule_leader(conn, instruction, Stage::Review),
        "intervention" => schedule_leader(conn, instruction, Stage::Intervention),
        "discuss" => schedule_discuss(conn, instruction),
        "execute" => schedule_execute(conn, instruction),
        "direct" => schedule_mention(conn, instruction),
        other => Err(invalid(format!("未知阶段 {other}"))),
    }
}

pub(super) fn schedule_leader(conn: &Connection, instruction: &Instruction, stage: Stage) -> AppResult<Vec<TurnSpec>> {
    let leader = leader(conn, &instruction.project_id)?;
    let mut snap = load_snapshot(&instruction.context_snapshot_json)?;
    // 协议纠错有独立额度：不占总回合，也不因回合上限被挡；额度在标记纠错时已核算。
    // 只消费与当前阶段匹配的协议纠错标记，避免跨阶段泄漏或与会话重建混淆。
    let protocol_reason = if snap.protocol_remedy_phase.as_deref() == Some(instruction.phase.as_str()) {
        snap.protocol_remedy_reason.take()
    } else {
        None
    };
    if snap.protocol_remedy_phase.is_some() || snap.protocol_remedy_reason.is_some() {
        snap.protocol_remedy_phase = None;
        snap.protocol_remedy_reason = None;
        save_snapshot(conn, &instruction.id, &snap)?;
    }
    let correcting = protocol_reason.is_some();
    if !correcting && !reserve(conn, instruction, 1)? {
        return Ok(Vec::new());
    }
    let (prompt, bound, rules_ver) = compose_prompt(conn, instruction, &leader, stage, None, "", protocol_reason.as_deref())?;
    let run_id = insert_run_with(conn, &leader, "discuss", &instruction.id, None, bound, false, correcting, &rules_ver)?;
    set_project_status(conn, &instruction.project_id, "discussing")?;
    let mut turn = spec(run_id, leader.id, &instruction.id, None, "discuss", prompt, bound, false);
    turn.stage_label = stage_label_for(stage, false, None);
    turn.lightweight_stage = true;
    Ok(vec![turn])
}

pub(super) fn schedule_discuss(conn: &Connection, instruction: &Instruction) -> AppResult<Vec<TurnSpec>> {
    let mut stored = load_snapshot(&instruction.context_snapshot_json)?;
    let Some(StoredPending::Discuss {
        agent_ids,
        topic,
        launched,
        return_phase,
        collab_mode,
        peer_from_agent_id,
    }) = stored.pending.clone()
    else {
        return Err(invalid("讨论阶段缺少成员和议题"));
    };
    if launched {
        let target_phase = if return_phase == "review" { "review" } else { "decide" };
        let target_stage = if target_phase == "review" { Stage::Review } else { Stage::Decide };
        set_phase(conn, &instruction.id, target_phase)?;
        let refreshed = instructions::get(conn, &instruction.id)?;
        return schedule_leader(conn, &refreshed, target_stage);
    }
    if !reserve(conn, instruction, agent_ids.len() as i64)? {
        return Ok(Vec::new());
    }
    let roster = agents::list(conn, &instruction.project_id)?;
    let bound = message_bound(conn, &instruction.project_id)?;
    let mut specs = Vec::with_capacity(agent_ids.len());
    let peer_review = return_phase == "review" && peer_from_agent_id.is_none();
    let is_independent = collab_mode == Some(super::protocol::CollabMode::Independent) && peer_from_agent_id.is_none();
    for agent_id in &agent_ids {
        let agent = roster.iter().find(|agent| agent.id == *agent_id).cloned()
            .ok_or_else(|| invalid(format!("成员 {agent_id} 不在花名册中")))?;
        let (prompt, prompt_bound, rules_ver) = compose_prompt(conn, instruction, &agent, Stage::Discuss, None, &topic, None)?;
        let run_id = super::state::insert_run_full(
            conn,
            &agent,
            "discuss",
            &instruction.id,
            None,
            prompt_bound,
            false,
            false,
            is_independent,
            &rules_ver,
        )?;
        let mut turn = spec(run_id, agent.id, &instruction.id, None, "discuss", prompt, prompt_bound, false);
        turn.isolated_session = is_independent;
        turn.stage_label = if peer_from_agent_id.is_some() {
            "同事点名协助".into()
        } else if is_independent {
            "独立出方案".into()
        } else if collab_mode == Some(super::protocol::CollabMode::Review) || peer_review {
            stage_label_for(Stage::Discuss, true, None)
        } else {
            stage_label_for(Stage::Discuss, peer_review, None)
        };
        turn.lightweight_stage = !is_independent;
        specs.push(turn);
    }
    stored.pending = Some(StoredPending::Discuss {
        agent_ids,
        topic,
        launched: true,
        return_phase,
        collab_mode,
        peer_from_agent_id,
    });
    stored.message_bound = Some(bound);
    save_snapshot(conn, &instruction.id, &stored)?;
    set_project_status(conn, &instruction.project_id, "discussing")?;
    Ok(specs)
}

const MAX_PARALLEL_EXECUTE: usize = 3;

fn normalize_deliverable_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_ascii_lowercase()
}

fn paths_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.starts_with(&format!("{b}/"))
        || b.starts_with(&format!("{a}/"))
}

/// 仅当任务指定了不同执行人、显式声明了非空交付文件、未携带可能竞争工作区的核验命令、
/// 且不是单次提权任务时，才允许进入并行执行波次。
fn parallel_file_set(task: &TaskRecord, snap: &StoredSnapshot) -> Option<Vec<String>> {
    if task.assignee_agent_id.as_deref().map(str::trim).unwrap_or("").is_empty() {
        return None;
    }
    if snap.is_task_elevated(&task.id)
        || task.assignee_agent_id.as_deref().is_some_and(|id| snap.elevated_agents.contains(id))
    {
        return None;
    }
    let deliverables = task.deliverables.as_ref()?;
    if deliverables.files.is_empty() || deliverables.check_command.as_deref().is_some_and(|c| !c.trim().is_empty()) {
        return None;
    }
    let files: Vec<String> = deliverables
        .files
        .iter()
        .map(|f| normalize_deliverable_path(f))
        .filter(|f| !f.is_empty())
        .collect();
    if files.is_empty() { None } else { Some(files) }
}

fn select_execute_wave(pending: Vec<TaskRecord>, snap: &StoredSnapshot, max_count: usize) -> Vec<TaskRecord> {
    let mut iter = pending.into_iter();
    let Some(first) = iter.next() else { return Vec::new(); };
    let cap = max_count.clamp(1, MAX_PARALLEL_EXECUTE);
    let Some(first_files) = parallel_file_set(&first, snap) else {
        return vec![first];
    };
    let mut used_agents = std::collections::BTreeSet::new();
    if let Some(assignee) = first.assignee_agent_id.clone() {
        used_agents.insert(assignee);
    }
    let mut used_files = first_files;
    let mut selected = vec![first];
    for candidate in iter {
        if selected.len() >= cap {
            break;
        }
        let Some(cand_files) = parallel_file_set(&candidate, snap) else {
            continue;
        };
        let Some(assignee) = candidate.assignee_agent_id.clone() else {
            continue;
        };
        if used_agents.contains(&assignee) {
            continue;
        }
        let overlaps = cand_files
            .iter()
            .any(|c| used_files.iter().any(|u| paths_overlap(c, u)));
        if overlaps {
            continue;
        }
        used_agents.insert(assignee);
        used_files.extend(cand_files);
        selected.push(candidate);
    }
    selected
}

/// 为执行回合提示词追加交付契约、返工/核验缺口反馈与一次性提权说明；
/// 正常调度与死会话 `rebuild_turn` 共用，避免重建后丢失约束或反馈。
pub(super) fn append_execute_suffix(
    prompt: &mut String,
    task: &TaskRecord,
    rework_feedback: Option<&str>,
    elevated_reason: Option<&str>,
    peer_assist_returned: bool,
) {
    if let Some(deliverables) = task.deliverables.as_ref().filter(|d| !d.is_empty()) {
        let mut lines = vec!["\n\n# 交付契约（提交后将自动核验）".to_string()];
        if !deliverables.files.is_empty() {
            lines.push(format!("- 必出非空文件：{}", deliverables.files.join("、")));
        }
        if !deliverables.required_headings.is_empty() {
            lines.push(format!("- 必含章节/要点：{}", deliverables.required_headings.join("、")));
        }
        if !deliverables.criteria.is_empty() {
            lines.push(format!("- 验收标准：{}", deliverables.criteria.join("；")));
        }
        if let Some(cmd) = deliverables.check_command.as_deref() {
            lines.push(format!("- 核验命令：{cmd}"));
        }
        prompt.push_str(&lines.join("\n"));
    }
    if let Some(feedback) = rework_feedback.filter(|text| !text.trim().is_empty()) {
        if let Some(gaps) = feedback.strip_prefix(super::outcome::VERIFY_GAP_MARKER) {
            prompt.push_str(&format!(
                "\n\n# 产物核验未通过\n上一回合提交未通过系统客观核验，请直接补齐以下缺口后再汇报：\n{}",
                gaps.trim()
            ));
        } else {
            prompt.push_str(&format!(
                "\n\n# 返工意见\n组长验收打回了该任务，请按以下意见修改后再汇报：\n{}",
                feedback.trim()
            ));
        }
    }
    if let Some(reason) = elevated_reason {
        let reason = if reason.trim().is_empty() { "权限不足" } else { reason.trim() };
        prompt.push_str(&format!(
            "\n\n# 权限提权\n上一个回合因权限被拒：{reason}。本回合已按用户授权使用最高权限，请继续完成原任务；\
             不要重复已经完成的部分，也不要把被拒的步骤当成已完成。"
        ));
    }
    if peer_assist_returned {
        prompt.push_str(
            "\n\n# 同事协助已回复\n你上一回合发起的同事点名协助已在上方项目消息中得到答复，请结合同事解答继续完成本任务的最终交付与汇报（请勿重复发起协助请求）。",
        );
    }
}

pub(super) fn schedule_execute(conn: &Connection, instruction: &Instruction) -> AppResult<Vec<TurnSpec>> {
    let Some(batch_id) = instruction.current_batch.clone() else {
        set_phase(conn, &instruction.id, "review")?;
        let refreshed = instructions::get(conn, &instruction.id)?;
        return schedule_leader(conn, &refreshed, Stage::Review);
    };
    let pending = pending_tasks(conn, &instruction.id, &batch_id)?;
    if pending.is_empty() {
        set_phase(conn, &instruction.id, "review")?;
        let refreshed = instructions::get(conn, &instruction.id)?;
        return schedule_leader(conn, &refreshed, Stage::Review);
    }
    let mut stored = load_snapshot(&instruction.context_snapshot_json)?;
    let turn_limit = i64::from(instruction_limits(instruction)?.turns_per_instruction);
    let remaining_turns = (turn_limit - instruction.turn_count).max(1) as usize;
    let selected = select_execute_wave(pending, &stored, remaining_turns);
    if !reserve(conn, instruction, selected.len() as i64)? {
        return Ok(Vec::new());
    }

    let mut snapshot_changed = false;
    if stored.wave_failed || !stored.requeued_in_wave.is_empty() || stored.pending_block_reason.is_some() {
        stored.wave_failed = false;
        stored.requeued_in_wave.clear();
        stored.pending_block_reason = None;
        snapshot_changed = true;
    }
    let mut specs = Vec::with_capacity(selected.len());
    for task in selected {
        conn.execute("UPDATE tasks SET status = 'running' WHERE id = ?1", [&task.id])?;
        let assignee = agents::get(conn, task.assignee_agent_id.as_deref().unwrap_or(""))?;
        // 优先消费任务级一次性提权；若本指令开启自动提权且该成员此前已因权限受阻提权过，
        // 同指令后续任务或返工直接沿用最高权限，避免每个子任务都先撞墙重跑。
        let (mut elevated, mut elevated_reason) = stored.take_task_elevation(&task.id);
        let consumed_task_elevation = elevated;
        if !elevated && instruction.elevated_allowed && stored.elevated_agents.contains(&assignee.id) {
            elevated = true;
            elevated_reason = Some("同指令内该成员此前因权限受阻已自动提权，本次沿用最高权限（指令结束后恢复原档位）".into());
        }
        let rework_feedback = stored.rework_feedbacks.remove(&task.id).or_else(|| {
            if stored.rework_task.as_deref() == Some(task.id.as_str()) {
                stored.rework_feedback.clone()
            } else {
                None
            }
        });
        if consumed_task_elevation {
            snapshot_changed = true;
        }
        if let Some(ref feedback) = rework_feedback {
            if stored.rework_task.as_deref() == Some(task.id.as_str()) {
                stored.rework_task = None;
                stored.rework_feedback = None;
            }
            if !feedback.trim().is_empty() {
                stored.active_rework_feedbacks.insert(task.id.clone(), feedback.clone());
            } else {
                stored.active_rework_feedbacks.remove(&task.id);
            }
            snapshot_changed = true;
        } else if stored.active_rework_feedbacks.remove(&task.id).is_some() {
            snapshot_changed = true;
        }
        let peer_assist_returned = stored.pending_peer_return_tasks.remove(&task.id);
        if peer_assist_returned {
            snapshot_changed = true;
        }
        let mut prompt_agent = assignee.clone();
        if crate::execution_permissions::isolated_elevation(&assignee.cli, assignee.execution_permission.as_deref(), "execute", elevated) {
            prompt_agent.session_id = None;
        }
        let (mut prompt, bound, rules_ver) = compose_prompt(conn, instruction, &prompt_agent, Stage::Execute, Some(&task), "", None)?;
        append_execute_suffix(
            &mut prompt,
            &task,
            rework_feedback.as_deref(),
            if elevated { Some(elevated_reason.as_deref().unwrap_or("权限不足")) } else { None },
            peer_assist_returned,
        );
        let run_id = insert_run(conn, &assignee, "execute", &instruction.id, Some(&task.id), bound, elevated, &rules_ver)?;
        let mut turn = spec(run_id, assignee.id, &instruction.id, Some(task.id), "execute", prompt, bound, elevated);
        turn.stage_label = stage_label_for(Stage::Execute, false, Some(&task.title));
        turn.lightweight_stage = false;
        specs.push(turn);
    }
    if snapshot_changed {
        save_snapshot(conn, &instruction.id, &stored)?;
    }
    set_project_status(conn, &instruction.project_id, "executing")?;
    Ok(specs)
}

/// 运行中点名的提示词。会话重建时复用。
pub(super) fn mention_prompt(content: &str) -> String {
    format!(
        "# 直接执行\n用户点名你处理下面这件事。做完给出简短汇报，不要继续其他任务。\n\
本次调用只是你的一次发言。说完就结束，不要等其他成员。\n\
不得修改 .imates/。\n\n{}",
        content.trim()
    )
}

pub(super) fn compose_mention(conn: &Connection, instruction: &Instruction, agent: &Agent, content: &str) -> AppResult<(String, i64)> {
    let bound = message_bound(conn, &instruction.project_id)?;
    let prompt = mention_prompt(content);
    if !crate::execution_permissions::separate_mode_sessions(&agent.cli, agent.execution_permission.as_deref())
        || crate::store::runs::resumable_session(conn, agent, "execute")?.is_some()
    {
        return Ok((prompt, bound));
    }
    let project = projects::get(conn, &instruction.project_id)?;
    let roster = agents::list(conn, &instruction.project_id)?;
    let rules = rules::list(Path::new(&project.folder_path))?;
    let opening = crate::prompts::build_opening(&project, &rules, agent, &roster);
    let goal = messages::get(conn, instruction.source_message_id)?;
    let decision = latest_decision(conn, &instruction.project_id)?;
    let tasks = instructions::list_tasks(conn, &instruction.id)?;
    let task_statuses = tasks.iter().map(|task| format!("- {}：{}", task.title, task.status)).collect::<Vec<_>>().join("\n");
    Ok((format!("{opening}\n\n# 恢复包\n原指令：{}\n有效决议：{}\n任务状态：\n{task_statuses}\n\n{prompt}",
        goal.content, decision.as_deref().unwrap_or("尚无有效决议")), bound))
}

pub(super) fn schedule_mention(conn: &Connection, instruction: &Instruction) -> AppResult<Vec<TurnSpec>> {
    let mut stored = load_snapshot(&instruction.context_snapshot_json)?;
    let Some(mention) = stored.mention.clone() else {
        return Ok(Vec::new());
    };
    if mention.launched {
        return Ok(Vec::new());
    }
    if !reserve(conn, instruction, 1)? {
        return Ok(Vec::new());
    }
    let agent = agents::get(conn, &mention.agent_id)?;
    let readonly = crate::execution_permissions::is_readonly_member(&agent.cli, agent.execution_permission.as_deref());
    let mode = if readonly { "discuss" } else { "execute" };
    let (prompt, bound) = compose_mention(conn, instruction, &agent, &mention.content)?;
    let run_id = insert_run(conn, &agent, mode, &instruction.id, None, bound, false, "")?;
    stored.mention = Some(StoredMention { launched: true, ..mention });
    save_snapshot(conn, &instruction.id, &stored)?;
    set_project_status(conn, &instruction.project_id, if readonly { "discussing" } else { "executing" })?;
    let mut turn = spec(run_id, agent.id, &instruction.id, None, mode, prompt, bound, false);
    turn.stage_label = if readonly { "只读点名咨询".into() } else { "点名执行".into() };
    turn.lightweight_stage = readonly;
    Ok(vec![turn])
}

pub(super) fn compose_prompt(
    conn: &Connection,
    instruction: &Instruction,
    agent: &Agent,
    stage: Stage,
    current: Option<&TaskRecord>,
    topic: &str,
    protocol_error: Option<&str>,
) -> AppResult<(String, i64, String)> {
    let project = projects::get(conn, &instruction.project_id)?;
    let rules = rules::list(Path::new(&project.folder_path))?;
    let roster = agents::list(conn, &instruction.project_id)?;
    let goal_message = messages::get(conn, instruction.source_message_id)?;
    let tasks = instructions::list_tasks(conn, &instruction.id)?;
    let reports = task_reports(conn, &tasks)?;
    let briefs: Vec<TaskBrief<'_>> = tasks.iter().map(|task| {
        let assignee = task.assignee_agent_id.as_deref()
            .and_then(|id| roster.iter().find(|member| member.id == id))
            .map(|member| member.name.as_str()).unwrap_or("未知成员");
        let report = task.report_message_id.and_then(|id| {
            reports.iter().find(|(message_id, _)| *message_id == id).map(|(_, content)| content.as_str())
        });
        TaskBrief {
            id: &task.id,
            title: &task.title,
            assignee,
            status: &task.status,
            detail: &task.detail,
            report,
            verification: task.verification.as_ref().map(|v| v.summary.as_str()),
            in_effective_batch: in_effective_batch(instruction, task),
        }
    }).collect();
    let current_brief = current.and_then(|task| briefs.iter().find(|brief| brief.id == task.id));
    let decision = latest_decision(conn, &instruction.project_id)?;
    let bound = message_bound(conn, &instruction.project_id)?;
    let unread = unread_for(conn, &instruction.project_id, agent, bound)?;
    // 只在新会话里作为恢复包之后的补充展示。
    let recent = messages::list(conn, &instruction.project_id, Some(bound + 1), 20)?;
    let rules_version = rules_version(&rules);
    let roster_version = roster_version(&roster);
    let stored_snap = load_snapshot(&instruction.context_snapshot_json)?;
    let (collab_mode, peer_from_id, peer_review) = match &stored_snap.pending {
        Some(StoredPending::Discuss {
            return_phase,
            collab_mode,
            peer_from_agent_id,
            ..
        }) if stage == Stage::Discuss => (
            *collab_mode,
            peer_from_agent_id.as_deref(),
            return_phase == "review" && peer_from_agent_id.is_none(),
        ),
        _ => (None, None, false),
    };
    let peer_from_name = peer_from_id.and_then(|id| roster.iter().find(|m| m.id == id).map(|m| m.name.as_str()));
    let is_independent = stage == Stage::Discuss && collab_mode == Some(super::protocol::CollabMode::Independent) && peer_from_id.is_none();

    let mode = if stage == Stage::Execute { "execute" } else { "discuss" };
    let resumable = if is_independent {
        None
    } else {
        crate::store::runs::resumable_session(conn, agent, mode)?
    };
    let fresh = is_independent || resumable.is_none();
    let (delivered_rules, delivered_roster) = match resumable {
        Some(session_id) => super::state::delivered_session_versions(conn, &agent.id, session_id)?,
        None => (None, None),
    };
    let rounds = instruction.discuss_rounds.max(0) as u32;
    let guard = instruction_limits(instruction)?;
    let intervention_note = stored_snap
        .intervention_note
        .as_deref()
        .or(instruction.wait_reason.as_deref())
        .unwrap_or("");
    let effective_unread: &[crate::store::messages::Message] = if is_independent { &[] } else { &unread };
    let effective_recent: &[crate::store::messages::Message] = if is_independent { &[] } else { &recent };
    let effective_decision = if is_independent { None } else { decision.as_deref() };
    let snapshot = TeamSnapshot {
        message_bound: bound,
        rules_version: &rules_version,
        roster_version: &roster_version,
        unread: effective_unread,
        recent: effective_recent,
        project: &project,
        rules: &rules,
        agent,
        roster: &roster,
        goal: goal_message.content.trim(),
        topic,
        round_index: rounds,
        discuss_rounds: rounds,
        discuss_round_limit: guard.discuss_rounds,
        rework_limit: guard.reworks_per_task,
        decision: effective_decision,
        tasks: &briefs,
        current_task: current_brief,
        intervention_note,
        recovery: fresh && !is_independent,
        fresh_session: fresh,
        delivered_rules_version: delivered_rules.as_deref(),
        delivered_roster_version: delivered_roster.as_deref(),
        force_full_protocol: protocol_error.is_some(),
        peer_review,
        collab_mode,
        peer_from_name,
        goal_mode: stored_snap.goal_mode,
        ask_resolution: stored_snap.ask_resolution.as_deref(),
    };
    let prompt = match stage {
        Stage::Discuss | Stage::Execute => prompts::build_member_prompt(stage, &snapshot)?,
        _ => prompts::build_leader_prompt(stage, &snapshot)?,
    };
    let mut prompt = prompt;
    // 只有组长回合会带入当前阶段待消费的协议纠错原因。
    if let Some(reason) = protocol_error {
        prompt.push_str(&format!(
            "\n\n# 协议纠错\n你上一条回复没有被执行，原因：{reason}\n\
请重新给出完整的回复：先写发言，末尾带且只带一个闭合的 imates 代码块，内容是当前阶段允许的一个 JSON 指令。\n\
这是唯一一次重发机会。"
        ));
    }
    Ok((prompt, bound, rules_version))
}
