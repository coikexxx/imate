use rusqlite::{params, Connection, OptionalExtension};

use crate::error::AppResult;
use crate::runner::RunOutcome;
use crate::store::agents::{self, Agent};
use crate::store::instructions::{self, Instruction};
use crate::store::messages;
use super::prompts::Stage;
use super::scheduler::{append_execute_suffix, compose_mention, compose_prompt};
use super::state::*;

/// 自动补救过的 run 用这个前缀标在 error 里。会话重建和协议纠错按各自前缀区分。
pub(super) const REMEDY_PREFIX: &str = "自动补救：";
pub(super) const SESSION_REMEDY: &str = "自动补救：会话不可用，已清空并重开一次";
pub(super) const PROTOCOL_REMEDY: &str = "自动补救：协议错误：";
/// 每条指令的免费协议纠错次数。超出后不再重发，避免格式问题吃掉工作额度。
pub(super) const PROTOCOL_CORRECTIONS_PER_INSTRUCTION: i64 = 3;

/// 这条指令已经用掉的免费纠错次数，直接数带标记的运行记录。
pub(super) fn protocol_corrections_used(conn: &Connection, instruction_id: &str) -> AppResult<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM runs WHERE instruction_id = ?1 AND error LIKE ?2",
        params![instruction_id, format!("{PROTOCOL_REMEDY}%")],
        |row| row.get(0),
    )?)
}

/// 只看会话重建前缀，避免与协议纠错互相剥夺额度。
pub(super) fn previous_session_remedy(conn: &Connection, instruction_id: &str, agent_id: &str, except_run: Option<&str>) -> AppResult<Option<String>> {
    let error: Option<Option<String>> = conn.query_row(
        "SELECT error FROM runs WHERE instruction_id = ?1 AND agent_id = ?2 AND status <> 'running' \
         AND (?3 IS NULL OR id <> ?3) ORDER BY rowid DESC LIMIT 1",
        params![instruction_id, agent_id, except_run],
        |row| row.get(0),
    ).optional()?;
    Ok(error.flatten().filter(|text| text == SESSION_REMEDY || (text.starts_with(REMEDY_PREFIX) && !text.starts_with(PROTOCOL_REMEDY))))
}

/// 会话在启动阶段被 CLI 明确拒绝时，清空会话并用开场加恢复包重开同一个回合，最多一次。
/// 返回 None 表示不满足条件，旧 run 原样保留，调用方照常记录结果。
pub fn rebuild_turn(conn: &Connection, run_id: &str, outcome: &RunOutcome) -> AppResult<Option<TurnSpec>> {
    let run = load_run(conn, run_id)?;
    if run.status != "running" {
        return Ok(None);
    }
    let instruction = instructions::get(conn, &run.instruction_id)?;
    if instruction.status != "running" {
        return Ok(None);
    }
    let agent = agents::get(conn, &run.agent_id)?;
    if crate::execution_permissions::isolated_elevation(&agent.cli, agent.execution_permission.as_deref(), &run.mode, run.elevated) {
        return Ok(None);
    }
    let had_session = crate::store::runs::resumable_session(conn, &agent, &run.mode)?.is_some();
    if !crate::chat::should_rebuild_session(outcome, had_session, false)
        || previous_session_remedy(conn, &instruction.id, &agent.id, Some(run_id))?.is_some()
    {
        return Ok(None);
    }
    let tx = conn.unchecked_transaction()?;
    let instruction = instructions::get(&tx, &run.instruction_id)?;
    let limit = i64::from(instruction_limits(&instruction)?.turns_per_instruction);
    // 已到回合上限时直接放弃重建且不修改 instructions.status，交由调用方按原失败正常落库，避免污染同波次并行任务。
    if instruction.turn_count + 1 > limit {
        return Ok(None);
    }
    if !reserve(&tx, &instruction, 1)? {
        tx.commit()?;
        return Ok(None);
    }
    // 必须在写入 SESSION_REMEDY 之前读取真实被拒原因，避免把自动补救文案误当成权限受阻原因。
    let pre_remedy_denial = if run.mode == "execute" && run.elevated {
        if let Some(task_id) = run.task_id.as_deref() {
            latest_task_error(&tx, task_id)?.map(|text| {
                text.strip_prefix("权限受阻，已自动提权重跑：")
                    .or_else(|| text.strip_prefix("权限受阻："))
                    .unwrap_or(&text)
                    .to_string()
            })
        } else {
            None
        }
    } else {
        None
    };
    finish_run_with(&tx, run_id, outcome, "failed", SESSION_REMEDY)?;
    agents::set_session(&tx, &agent.id, None)?;
    let agent = agents::get(&tx, &agent.id)?;
    let (prompt, bound, rules_ver) = if run.mode == "execute" {
        match run.task_id.as_deref() {
            Some(task_id) => {
                let task = instructions::get_task(&tx, task_id)?;
                let snap = load_snapshot(&instruction.context_snapshot_json)?;
                let rework_feedback = snap.active_rework_feedbacks.get(&task.id).map(String::as_str);
                let (mut prompt, bound, rules_ver) = compose_prompt(&tx, &instruction, &agent, Stage::Execute, Some(&task), "", None)?;
                append_execute_suffix(
                    &mut prompt,
                    &task,
                    rework_feedback,
                    if run.elevated { Some(pre_remedy_denial.as_deref().unwrap_or("权限不足")) } else { None },
                    false,
                );
                (prompt, bound, rules_ver)
            }
            None => {
                let content = load_snapshot(&instruction.context_snapshot_json)?.mention
                    .map(|mention| mention.content).ok_or_else(|| invalid("点名内容已经不在了"))?;
                let (prompt, bound) = compose_mention(&tx, &instruction, &agent, &content)?;
                (prompt, bound, String::new())
            }
        }
    } else if instruction.phase == "direct" {
        let content = load_snapshot(&instruction.context_snapshot_json)?.mention
            .map(|mention| mention.content).ok_or_else(|| invalid("点名内容已经不在了"))?;
        let (prompt, bound) = compose_mention(&tx, &instruction, &agent, &content)?;
        (prompt, bound, String::new())
    } else if run.is_leader.unwrap_or(agent.is_leader) {
        let stage = match instruction.phase.as_str() {
            "decide" => Stage::Decide,
            "review" => Stage::Review,
            "intervention" => Stage::Intervention,
            _ => Stage::Triage,
        };
        compose_prompt(&tx, &instruction, &agent, stage, None, "", None)?
    } else {
        let topic = match load_snapshot(&instruction.context_snapshot_json)?.pending {
            Some(StoredPending::Discuss { topic, .. }) => topic,
            None => return Err(invalid("讨论阶段缺少议题")),
        };
        compose_prompt(&tx, &instruction, &agent, Stage::Discuss, None, &topic, None)?
    };
    // 同一逻辑回合只补救一次：会话重建后的回合不再触发协议重发。
    let new_run = super::state::insert_run_full(
        &tx,
        &agent,
        &run.mode,
        &instruction.id,
        run.task_id.as_deref(),
        bound,
        run.elevated,
        true,
        run.isolated_session,
        &rules_ver,
    )?;
    tx.commit()?;
    let mut rebuilt = spec(new_run, agent.id, &instruction.id, run.task_id.clone(), &run.mode, prompt, bound, run.elevated);
    rebuilt.isolated_session = run.isolated_session;
    rebuilt.stage_label = if run.mode == "execute" {
        if let Some(task_id) = run.task_id.as_deref() {
            let title = instructions::get_task(conn, task_id).ok().map(|t| t.title);
            stage_label_for(Stage::Execute, false, title.as_deref())
        } else {
            "点名执行".into()
        }
    } else if run.is_leader.unwrap_or(agent.is_leader) {
        let stage = match instruction.phase.as_str() {
            "decide" => Stage::Decide,
            "review" => Stage::Review,
            "intervention" => Stage::Intervention,
            _ => Stage::Triage,
        };
        stage_label_for(stage, false, None)
    } else {
        let peer_review = matches!(
            load_snapshot(&instruction.context_snapshot_json).ok().and_then(|s| s.pending),
            Some(StoredPending::Discuss { return_phase, .. }) if return_phase == "review"
        );
        stage_label_for(Stage::Discuss, peer_review, None)
    };
    rebuilt.lightweight_stage = run.mode == "discuss";
    rebuilt.limits = instruction_limits(&instruction)?;
    Ok(Some(rebuilt))
}

/// 组长的回复不符合指令协议。第一次把具体错误发回去重发；补救额度用过之后展示原文并等待用户。
pub(super) fn protocol_failed(conn: &Connection, run: &RunRow, instruction: &Instruction, agent: &Agent, outcome: &RunOutcome, reason: &str) -> AppResult<()> {
    let tx = conn.unchecked_transaction()?;
    let used = run.protocol_retry;
    let corrections = protocol_corrections_used(&tx, &instruction.id)?;
    // CLI 回合本身是成功的，组长已经在会话里看过这些消息，游标照常推进。
    remember_agent(&tx, run, agent, outcome)?;
    if !used && corrections < PROTOCOL_CORRECTIONS_PER_INSTRUCTION {
        let mut snap = load_snapshot(&instruction.context_snapshot_json)?;
        snap.protocol_remedy_phase = Some(instruction.phase.clone());
        snap.protocol_remedy_reason = Some(reason.to_string());
        save_snapshot(&tx, &instruction.id, &snap)?;
        finish_run_with(&tx, &run.id, outcome, "failed", &format!("{PROTOCOL_REMEDY}{reason}"))?;
        tx.commit()?;
        return Ok(());
    }
    finish_run_with(&tx, &run.id, outcome, "failed", &format!("协议错误：{reason}"))?;
    save_speech(&tx, instruction, agent, &run.id, &outcome.final_text)?;
    let notice = if used {
        format!("组长的回复在重发后仍然不符合指令协议：{reason}\n原文已作为普通发言保留。可以重试、补充说明或放弃。")
    } else {
        format!("组长的回复不符合指令协议：{reason}\n本指令的协议纠错额度已用完（{PROTOCOL_CORRECTIONS_PER_INSTRUCTION} 次），原文已作为普通发言保留。可以重试、补充说明或放弃。")
    };
    messages::insert(&tx, &instruction.project_id, "system", None, "system", &notice)?;
    mark_waiting(&tx, instruction, &format!("指令协议错误：{reason}"))?;
    tx.commit()?;
    Ok(())
}
