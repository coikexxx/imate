pub mod prompts;
pub mod protocol;

use std::path::Path;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::rules::{self, RuleDoc};
use crate::runner::RunOutcome;
use crate::runtime_settings::{self, RuntimeLimits};
use crate::store::agents::{self, Agent};
use crate::store::instructions::{self, Instruction, NewTask, TaskRecord};
use crate::store::messages::{self, Message};
use crate::store::projects;
use crate::store::{new_id, now_ms};
use prompts::{Stage, TaskBrief, TeamSnapshot};
use protocol::{parse_final, rework_target_id, ActionKind, LimitContext, Phase, ReplacementLimit, TaskLimit};

/// 事务提交后才交给调用方启动的回合。启动失败不能退回已经预留的回合数。
#[derive(Debug, Clone, PartialEq)]
pub struct TurnSpec {
    pub run_id: String,
    pub agent_id: String,
    pub instruction_id: String,
    pub task_id: Option<String>,
    pub mode: String,
    pub prompt: String,
    pub message_bound: i64,
    /// 这次回合使用用户授权的高权限档。
    pub elevated: bool,
    /// 指令冻结的护栏；runner 的超时配置从这里取。
    pub limits: RuntimeLimits,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredSnapshot {
    #[serde(default)]
    message_bound: Option<i64>,
    #[serde(default)]
    rules_version: Option<String>,
    #[serde(default)]
    roster_version: Option<String>,
    #[serde(default)]
    pending: Option<StoredPending>,
    /// 边界上暂存的组长最终文本。继续时再执行，不重复调用这一回合。
    #[serde(default)]
    stashed_text: Option<String>,
    #[serde(default)]
    stashed_phase: Option<String>,
    /// 产生暂存文本的组长运行。继续时用它给决议消息补上模型信息；旧数据没有这一项。
    #[serde(default)]
    stashed_run_id: Option<String>,
    /// 运行中点名。不占用批次任务，做完后进入干预研判。
    #[serde(default)]
    mention: Option<StoredMention>,
    /// 下一次执行要提权重跑的任务，以及上次被拒的说明。只消费一次。
    #[serde(default)]
    elevated_task: Option<String>,
    #[serde(default)]
    elevated_reason: Option<String>,
    /// 组长打回返工时附带的修改意见，只在下一次执行该任务时消费一次。
    #[serde(default)]
    rework_task: Option<String>,
    #[serde(default)]
    rework_feedback: Option<String>,
    /// 组长最近一次待消费的协议纠错原因及所属阶段，防止跨阶段泄漏或与会话重建混淆。
    #[serde(default)]
    protocol_remedy_phase: Option<String>,
    #[serde(default)]
    protocol_remedy_reason: Option<String>,
    /// 首次启动时冻结的运行设置护栏。旧快照没有这一项，按原默认值处理。
    #[serde(default)]
    limits: Option<RuntimeLimits>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredMention {
    agent_id: String,
    content: String,
    launched: bool,
}

impl Default for StoredSnapshot {
    fn default() -> Self {
        Self {
            message_bound: None,
            rules_version: None,
            roster_version: None,
            pending: None,
            stashed_text: None,
            stashed_phase: None,
            stashed_run_id: None,
            mention: None,
            elevated_task: None,
            elevated_reason: None,
            rework_task: None,
            rework_feedback: None,
            protocol_remedy_phase: None,
            protocol_remedy_reason: None,
            limits: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum StoredPending {
    Discuss { agent_ids: Vec<String>, topic: String, launched: bool },
}

struct RunRow {
    id: String,
    agent_id: String,
    mode: String,
    status: String,
    instruction_id: String,
    task_id: Option<String>,
    elevated: bool,
    /// 构建提示词时的最大消息 ID。成功后游标推进到这里。
    message_bound: i64,
    /// 构建提示词时的人设标记，用来判断回合进行中人设有没有被改过。
    persona_mark: String,
    /// 启动该回合时的组长角色快照。旧记录没有该字段时回退查当前 agent.is_leader。
    is_leader: Option<bool>,
    /// 该回合本身是否为协议纠错重发回合。
    protocol_retry: bool,
}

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

/// 指令冻结的护栏。升级前的旧指令没有冻结记录，沿用原默认值。
fn instruction_limits(instruction: &Instruction) -> AppResult<RuntimeLimits> {
    Ok(load_snapshot(&instruction.context_snapshot_json)?.limits.unwrap_or_default())
}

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
    if text.starts_with('@') {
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
    let mentioned = text.starts_with('@');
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
    tx.execute(
        "INSERT INTO instructions (id, project_id, source_message_id, kind, target_agent_id, phase, status, \
         discuss_rounds, turn_count, elevated_allowed, created_at, updated_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'running', 0, 0, ?7, ?8, ?8)",
        params![id, project_id, message.id, kind, target, phase, elevated_allowed, now],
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
            "UPDATE instructions SET status = 'completed', finished_at = ?1, updated_at = ?1 WHERE id = ?2",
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
    let tx = conn.unchecked_transaction()?;
    let reason = latest_task_error(&tx, &task.id)?.unwrap_or_else(|| "权限不足".into());
    let reason = reason.strip_prefix("权限受阻：").unwrap_or(&reason).to_string();
    let mut snapshot = load_snapshot(&instruction.context_snapshot_json)?;
    snapshot.elevated_task = Some(task.id.clone());
    snapshot.elevated_reason = Some(reason);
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

/// 任务最近一次运行留下的错误说明，用来给提权重跑提示词提供被拒原因。
fn latest_task_error(conn: &Connection, task_id: &str) -> AppResult<Option<String>> {
    Ok(conn.query_row(
        "SELECT error FROM runs WHERE task_id = ?1 AND error IS NOT NULL ORDER BY rowid DESC LIMIT 1",
        [task_id], |row| row.get(0),
    ).optional()?.flatten())
}

/// 记录一个已经预留的回合结果，并推进阶段。不在这里启动下一回合。
pub fn apply_outcome(conn: &Connection, run_id: &str, outcome: &RunOutcome) -> AppResult<()> {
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
    if run.mode == "execute" && run.task_id.is_none() {
        apply_mention(conn, &run, &instruction, &agent, outcome)
    } else if run.mode == "execute" {
        apply_execute(conn, &run, &instruction, &agent, outcome)
    } else if is_leader {
        apply_leader(conn, &run, &instruction, &agent, outcome)
    } else {
        apply_member_discuss(conn, &instruction, &agent, run_id, outcome)
    }
}

fn pause_for_cleanup(conn: &Connection, run: &RunRow, instruction: &Instruction, outcome: &RunOutcome) -> AppResult<()> {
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
    // 到了回合上限时 reserve 会把指令置为等待用户；这时不重建，让调用方按普通失败记录。
    if !reserve(&tx, &instruction, 1)? {
        tx.commit()?;
        return Ok(None);
    }
    finish_run_with(&tx, run_id, outcome, "failed", SESSION_REMEDY)?;
    agents::set_session(&tx, &agent.id, None)?;
    let agent = agents::get(&tx, &agent.id)?;
    let (prompt, bound) = if run.mode == "execute" {
        match run.task_id.as_deref() {
            Some(task_id) => {
                let task = instructions::get_task(&tx, task_id)?;
                let (mut prompt, bound) = compose_prompt(&tx, &instruction, &agent, Stage::Execute, Some(&task), "", None)?;
                if run.elevated {
                    let reason = latest_task_error(&tx, &task.id)?
                        .map(|text| text.strip_prefix("权限受阻：").unwrap_or(&text).to_string());
                    prompt.push_str(&format!(
                        "\n\n# 权限提权\n上一个回合因权限被拒：{}。本回合已按用户授权使用最高权限，请继续完成原任务；\
                         不要重复已经完成的部分，也不要把被拒的步骤当成已完成。",
                        reason.as_deref().unwrap_or("权限不足")
                    ));
                }
                (prompt, bound)
            }
            None => {
                let content = load_snapshot(&instruction.context_snapshot_json)?.mention
                    .map(|mention| mention.content).ok_or_else(|| invalid("点名内容已经不在了"))?;
                compose_mention(&tx, &instruction, &agent, &content)?
            }
        }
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
    let new_run = insert_run_with(&tx, &agent, &run.mode, &instruction.id, run.task_id.as_deref(), bound, run.elevated, true)?;
    tx.commit()?;
    let mut rebuilt = spec(new_run, agent.id, &instruction.id, run.task_id, &run.mode, prompt, bound, run.elevated);
    rebuilt.limits = instruction_limits(&instruction)?;
    Ok(Some(rebuilt))
}

fn dispatch(conn: &Connection, instruction: &Instruction) -> AppResult<Vec<TurnSpec>> {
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

fn schedule_leader(conn: &Connection, instruction: &Instruction, stage: Stage) -> AppResult<Vec<TurnSpec>> {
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
    let (prompt, bound) = compose_prompt(conn, instruction, &leader, stage, None, "", protocol_reason.as_deref())?;
    let run_id = insert_run_with(conn, &leader, "discuss", &instruction.id, None, bound, false, correcting)?;
    set_project_status(conn, &instruction.project_id, "discussing")?;
    Ok(vec![spec(run_id, leader.id, &instruction.id, None, "discuss", prompt, bound, false)])
}

fn schedule_discuss(conn: &Connection, instruction: &Instruction) -> AppResult<Vec<TurnSpec>> {
    let mut stored = load_snapshot(&instruction.context_snapshot_json)?;
    let Some(StoredPending::Discuss { agent_ids, topic, launched }) = stored.pending.clone() else {
        return Err(invalid("讨论阶段缺少成员和议题"));
    };
    if launched {
        set_phase(conn, &instruction.id, "decide")?;
        let refreshed = instructions::get(conn, &instruction.id)?;
        return schedule_leader(conn, &refreshed, Stage::Decide);
    }
    if !reserve(conn, instruction, agent_ids.len() as i64)? {
        return Ok(Vec::new());
    }
    let roster = agents::list(conn, &instruction.project_id)?;
    let bound = message_bound(conn, &instruction.project_id)?;
    let mut specs = Vec::with_capacity(agent_ids.len());
    for agent_id in &agent_ids {
        let agent = roster.iter().find(|agent| agent.id == *agent_id).cloned()
            .ok_or_else(|| invalid(format!("成员 {agent_id} 不在花名册中")))?;
        let (prompt, prompt_bound) = compose_prompt(conn, instruction, &agent, Stage::Discuss, None, &topic, None)?;
        let run_id = insert_run(conn, &agent, "discuss", &instruction.id, None, prompt_bound, false)?;
        specs.push(spec(run_id, agent.id, &instruction.id, None, "discuss", prompt, prompt_bound, false));
    }
    stored.pending = Some(StoredPending::Discuss { agent_ids, topic, launched: true });
    stored.message_bound = Some(bound);
    save_snapshot(conn, &instruction.id, &stored)?;
    set_project_status(conn, &instruction.project_id, "discussing")?;
    Ok(specs)
}

fn schedule_execute(conn: &Connection, instruction: &Instruction) -> AppResult<Vec<TurnSpec>> {
    let Some(batch_id) = instruction.current_batch.clone() else {
        set_phase(conn, &instruction.id, "review")?;
        let refreshed = instructions::get(conn, &instruction.id)?;
        return schedule_leader(conn, &refreshed, Stage::Review);
    };
    let pending = next_pending(conn, &instruction.id, &batch_id)?;
    let Some(task) = pending else {
        set_phase(conn, &instruction.id, "review")?;
        let refreshed = instructions::get(conn, &instruction.id)?;
        return schedule_leader(conn, &refreshed, Stage::Review);
    };
    if !reserve(conn, instruction, 1)? {
        return Ok(Vec::new());
    }
    conn.execute("UPDATE tasks SET status = 'running' WHERE id = ?1", [&task.id])?;
    let assignee = agents::get(conn, task.assignee_agent_id.as_deref().unwrap_or(""))?;
    let mut stored = load_snapshot(&instruction.context_snapshot_json)?;
    let elevated = stored.elevated_task.as_deref() == Some(task.id.as_str());
    let elevated_reason = if elevated { stored.elevated_reason.clone() } else { None };
    let rework_feedback = if stored.rework_task.as_deref() == Some(task.id.as_str()) {
        stored.rework_feedback.clone()
    } else {
        None
    };
    let mut snapshot_changed = false;
    if elevated {
        // 只消费一次：这一回合无论成败，下次都不再自动提权。
        stored.elevated_task = None;
        stored.elevated_reason = None;
        snapshot_changed = true;
    }
    if rework_feedback.is_some() {
        stored.rework_task = None;
        stored.rework_feedback = None;
        snapshot_changed = true;
    }
    if snapshot_changed {
        save_snapshot(conn, &instruction.id, &stored)?;
    }
    let mut prompt_agent = assignee.clone();
    if crate::execution_permissions::isolated_elevation(&assignee.cli, assignee.execution_permission.as_deref(), "execute", elevated) {
        prompt_agent.session_id = None;
    }
    let (mut prompt, bound) = compose_prompt(conn, instruction, &prompt_agent, Stage::Execute, Some(&task), "", None)?;
    if let Some(feedback) = rework_feedback.as_deref().filter(|text| !text.trim().is_empty()) {
        prompt.push_str(&format!("\n\n# 返工意见\n组长验收打回了该任务，请按以下意见修改后再汇报：\n{}", feedback.trim()));
    }
    if elevated {
        prompt.push_str(&format!(
            "\n\n# 权限提权\n上一个回合因权限被拒：{}。本回合已按用户授权使用最高权限，请继续完成原任务；\
             不要重复已经完成的部分，也不要把被拒的步骤当成已完成。",
            elevated_reason.as_deref().unwrap_or("权限不足")
        ));
    }
    let run_id = insert_run(conn, &assignee, "execute", &instruction.id, Some(&task.id), bound, elevated)?;
    set_project_status(conn, &instruction.project_id, "executing")?;
    Ok(vec![spec(run_id, assignee.id, &instruction.id, Some(task.id), "execute", prompt, bound, elevated)])
}

/// 运行中点名的提示词。会话重建时复用。
fn mention_prompt(content: &str) -> String {
    format!(
        "# 直接执行\n用户点名你处理下面这件事。做完给出简短汇报，不要继续其他任务。\n\
本次调用只是你的一次发言。说完就结束，不要等其他成员。\n\
不得修改 .imates/。\n\n{}",
        content.trim()
    )
}

fn compose_mention(conn: &Connection, instruction: &Instruction, agent: &Agent, content: &str) -> AppResult<(String, i64)> {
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

fn schedule_mention(conn: &Connection, instruction: &Instruction) -> AppResult<Vec<TurnSpec>> {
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
    let (prompt, bound) = compose_mention(conn, instruction, &agent, &mention.content)?;
    let run_id = insert_run(conn, &agent, "execute", &instruction.id, None, bound, false)?;
    stored.mention = Some(StoredMention { launched: true, ..mention });
    save_snapshot(conn, &instruction.id, &stored)?;
    set_project_status(conn, &instruction.project_id, "executing")?;
    Ok(vec![spec(run_id, agent.id, &instruction.id, None, "execute", prompt, bound, false)])
}

fn apply_leader(conn: &Connection, run: &RunRow, instruction: &Instruction, agent: &Agent, outcome: &RunOutcome) -> AppResult<()> {
    if outcome.status != "ok" {
        finish_run(conn, &run.id, outcome, &outcome.status)?;
        return mark_waiting(conn, instruction, outcome.error.as_deref().unwrap_or("组长回合失败"));
    }
    let roster = agents::list(conn, &instruction.project_id)?;
    let target = rework_target_id(&outcome.final_text);
    let task = rework_limit(conn, instruction, target.as_deref())?;
    let guard = instruction_limits(instruction)?;
    let limits = LimitContext {
        discuss_rounds: instruction.discuss_rounds.max(0) as u32,
        discuss_round_limit: guard.discuss_rounds, rework_limit: guard.reworks_per_task, task,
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
            }).collect();
            let inserted = instructions::insert_batch(conn, &instruction.id, Some(&agent.id), &decision, &batch)?;
            messages::set_run(conn, inserted.decision_message_id, &run.id)?;
            let tx = conn.unchecked_transaction()?;
            save_speech(&tx, instruction, agent, &run.id, &parsed.speech)?;
            tx.execute("UPDATE instructions SET phase = 'execute', updated_at = ?1 WHERE id = ?2", params![now_ms(), instruction.id])?;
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
                "UPDATE instructions SET status = 'completed', finished_at = ?1, updated_at = ?1 WHERE id = ?2",
                params![now, instruction.id],
            )?;
            set_project_status(&tx, &instruction.project_id, "idle")?;
            finish_run(&tx, &run.id, outcome, "ok")?;
            remember_agent(&tx, run, agent, outcome)?;
            tx.commit()?;
        }
        ActionKind::Discuss { to, topic } => {
            let tx = conn.unchecked_transaction()?;
            save_speech(&tx, instruction, agent, &run.id, &parsed.speech)?;
            let stored = StoredSnapshot {
                pending: Some(StoredPending::Discuss { agent_ids: to, topic, launched: false }),
                limits: load_snapshot(&instruction.context_snapshot_json)?.limits,
                ..StoredSnapshot::default()
            };
            tx.execute(
                "UPDATE instructions SET phase = 'discuss', discuss_rounds = discuss_rounds + 1, context_snapshot_json = ?1, updated_at = ?2 WHERE id = ?3",
                params![serde_json::to_string(&stored).map_err(|error| invalid(error.to_string()))?, now_ms(), instruction.id],
            )?;
            set_project_status(&tx, &instruction.project_id, "discussing")?;
            finish_run(&tx, &run.id, outcome, "ok")?;
            remember_agent(&tx, run, agent, outcome)?;
            tx.commit()?;
        }
        ActionKind::Rework { task_id, feedback } => {
            let tx = conn.unchecked_transaction()?;
            save_speech(&tx, instruction, agent, &run.id, &parsed.speech)?;
            queue_rework(&tx, instruction, &task_id, &feedback)?;
            finish_run(&tx, &run.id, outcome, "ok")?;
            remember_agent(&tx, run, agent, outcome)?;
            tx.commit()?;
        }
    }
    Ok(())
}

/// 组长的回复不符合指令协议。第一次把具体错误发回去重发；补救额度用过之后展示原文并等待用户。
fn protocol_failed(conn: &Connection, run: &RunRow, instruction: &Instruction, agent: &Agent, outcome: &RunOutcome, reason: &str) -> AppResult<()> {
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

fn apply_execute(conn: &Connection, run: &RunRow, instruction: &Instruction, agent: &Agent, outcome: &RunOutcome) -> AppResult<()> {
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
    if outcome.status == "ok" {
        instructions::finish_task(conn, &task_id, "done", Some(report.id))?;
    } else {
        instructions::finish_task(conn, &task_id, "failed", Some(report.id))?;
    }
    finish_run(conn, &run.id, outcome, &outcome.status)?;
    remember_agent(conn, run, agent, outcome)?;
    let pending: i64 = conn.query_row(
        "SELECT COUNT(*) FROM tasks WHERE instruction_id = ?1 AND batch_id = ?2 \
         AND superseded_by_task_id IS NULL AND status IN ('pending', 'running')",
        params![instruction.id, instruction.current_batch],
        |row| row.get(0),
    )?;
    let next_phase = if pending == 0 || outcome.status != "ok" { "review" } else { "execute" };
    if has_queued(conn, &instruction.id)? {
        ensure_resume_phase(conn, &instruction.id, next_phase)?;
        let fresh = instructions::get(conn, &instruction.id)?;
        arm_next_input(conn, &fresh)?;
        return Ok(());
    }
    if next_phase == "review" {
        set_phase(conn, &instruction.id, "review")?;
        set_project_status(conn, &instruction.project_id, "discussing")?;
    }
    Ok(())
}

/// 执行回合遇到权限拒绝：有项目预授权就自动提权重跑一次，否则把任务标成受阻并等用户授权。
/// 两种情况都不把任务记成完成。
fn handle_denial(
    conn: &Connection, run: &RunRow, instruction: &Instruction, agent: &Agent, outcome: &RunOutcome,
    task: &TaskRecord, report_id: i64, denial: crate::adapters::Denial,
) -> AppResult<()> {
    let mut ended = outcome.clone();
    ended.status = "failed".into();
    // 只有适配器从 CLI 事件里认出的拒绝才能触发自动提权；成员自己写的「受阻」不能被当成提权理由。
    if instruction.elevated_allowed
        && denial.source == crate::adapters::DenialSource::Adapter
        && !task_elevated_before(conn, &task.id)?
    {
        finish_run_with(conn, &run.id, outcome, "failed", &format!("权限受阻，已自动提权重跑：{}", denial.detail))?;
        // 任务回到待执行，由下一轮调度用高权限档重跑；同批其余任务保持待执行。
        conn.execute("UPDATE tasks SET status = 'pending' WHERE id = ?1", [&task.id])?;
        let mut snapshot = load_snapshot(&instruction.context_snapshot_json)?;
        snapshot.elevated_task = Some(task.id.clone());
        snapshot.elevated_reason = Some(denial.detail.clone());
        save_snapshot(conn, &instruction.id, &snapshot)?;
        remember_agent(conn, run, agent, &ended)?;
        messages::insert(conn, &instruction.project_id, "system", None, "system", &format!(
            "任务「{}」因权限受阻，未完成：{}。已按项目的高权限设置，用最高权限自动重跑一次。",
            task.title, denial.detail
        ))?;
        set_project_status(conn, &instruction.project_id, "executing")?;
        return Ok(());
    }
    instructions::finish_task(conn, &task.id, "blocked", Some(report_id))?;
    finish_run_with(conn, &run.id, outcome, "failed", &format!("权限受阻：{}", denial.detail))?;
    remember_agent(conn, run, agent, &ended)?;
    let reason = format!("任务「{}」因权限受阻，等待授权后重试：{}", task.title, denial.detail);
    messages::insert(conn, &instruction.project_id, "system", None, "system", &format!(
        "{reason}\n授权只对这一次重试有效：以最高权限重跑这个任务，完成后继续剩余任务。\
         也可以补充说明或放弃；已经改过的文件不会被自动撤销。"
    ))?;
    mark_waiting(conn, instruction, &reason)
}

/// 这条任务是否已经用过自动提权。用过再被拒就转人工，不无限重试。
fn task_elevated_before(conn: &Connection, task_id: &str) -> AppResult<bool> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM runs WHERE task_id = ?1 AND elevated = 1", [task_id], |row| row.get::<_, i64>(0),
    )? > 0)
}

/// 成员按固定格式报告的受阻：`受阻：<操作>｜<原文摘要>`。识别不到就返回 None。
fn report_denial(text: &str) -> Option<crate::adapters::Denial> {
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

fn apply_member_discuss(conn: &Connection, instruction: &Instruction, agent: &Agent, run_id: &str, outcome: &RunOutcome) -> AppResult<()> {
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
    remember_agent(conn, &run, agent, outcome)?;
    if running_count(conn, &instruction.id)? == 0 {
        if has_queued(conn, &instruction.id)? {
            ensure_resume_phase(conn, &instruction.id, "decide")?;
            let fresh = instructions::get(conn, &instruction.id)?;
            arm_next_input(conn, &fresh)?;
        } else {
            set_phase(conn, &instruction.id, "decide")?;
        }
    }
    Ok(())
}

fn reserve(conn: &Connection, instruction: &Instruction, needed: i64) -> AppResult<bool> {
    if needed <= 0 {
        return Err(invalid("预留回合数无效"));
    }
    let limit = i64::from(instruction_limits(instruction)?.turns_per_instruction);
    if instruction.turn_count + needed > limit {
        let now = now_ms();
        let reason = format!("单条指令已达到 {limit} 回合上限");
        // 只在运行态转为等待时写一次系统消息，避免调度边界重复刷屏。
        let paused = conn.execute(
            "UPDATE instructions SET status = 'waiting_user', wait_reason = ?1, updated_at = ?2 WHERE id = ?3 AND status = 'running'",
            params![&reason, now, instruction.id],
        )?;
        if paused > 0 {
            messages::insert(conn, &instruction.project_id, "system", None, "system", &format!(
                "{reason}，团队已暂停。已完成的任务与文件保留；检查后放弃本条指令并发送新指令即可继续，新指令会读取系统设置 → 运行设置里的当前上限。"
            ))?;
        }
        set_project_status(conn, &instruction.project_id, "waiting_user")?;
        return Ok(false);
    }
    conn.execute(
        "UPDATE instructions SET turn_count = turn_count + ?1, updated_at = ?2 WHERE id = ?3",
        params![needed, now_ms(), instruction.id],
    )?;
    Ok(true)
}

fn compose_prompt(
    conn: &Connection,
    instruction: &Instruction,
    agent: &Agent,
    stage: Stage,
    current: Option<&TaskRecord>,
    topic: &str,
    protocol_error: Option<&str>,
) -> AppResult<(String, i64)> {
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
            id: &task.id, title: &task.title, assignee, status: &task.status, detail: &task.detail,
            report, in_effective_batch: in_effective_batch(instruction, task),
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
    let mode = if stage == Stage::Execute { "execute" } else { "discuss" };
    let fresh = crate::store::runs::resumable_session(conn, agent, mode)?.is_none();
    let rounds = instruction.discuss_rounds.max(0) as u32;
    let guard = instruction_limits(instruction)?;
    let snapshot = TeamSnapshot {
        message_bound: bound,
        rules_version: &rules_version,
        roster_version: &roster_version,
        unread: &unread,
        recent: &recent,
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
        decision: decision.as_deref(),
        tasks: &briefs,
        current_task: current_brief,
        intervention_note: instruction.wait_reason.as_deref().unwrap_or(""),
        recovery: fresh,
        fresh_session: fresh,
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
    Ok((prompt, bound))
}

fn leftover_notice(tasks: &[TaskRecord]) -> Option<String> {
    let lines: Vec<String> = tasks.iter().filter(|task| task.superseded_by_task_id.is_none())
        .filter(|task| matches!(task.status.as_str(), "failed" | "cancelled" | "pending" | "blocked"))
        .map(|task| format!("- {}｜状态 {}", task.title, task.status))
        .collect();
    if lines.is_empty() {
        None
    } else {
        Some(format!("以下任务尚未完成：\n{}", lines.join("\n")))
    }
}

fn in_effective_batch(instruction: &Instruction, task: &TaskRecord) -> bool {
    instruction.current_batch.is_some()
        && task.instruction_id.as_deref() == Some(instruction.id.as_str())
        && task.batch_id == instruction.current_batch
        && task.superseded_by_task_id.is_none()
}

fn rework_limit(conn: &Connection, instruction: &Instruction, task_id: Option<&str>) -> AppResult<Option<TaskLimit>> {
    let Some(task_id) = task_id else { return Ok(None); };
    match instructions::get_task(conn, task_id) {
        Ok(task) if in_effective_batch(instruction, &task) => Ok(Some(TaskLimit {
            id: task.id, status: task.status,
            rework_count: u32::try_from(task.rework_count.max(0)).unwrap_or(u32::MAX),
        })),
        Ok(_) | Err(AppError::NotFound(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

/// 普通验收和暂存动作共用同一个写入条件，避免让调度器拿不到已重排的任务。
fn queue_rework(conn: &Connection, instruction: &Instruction, task_id: &str, feedback: &str) -> AppResult<()> {
    let changed = conn.execute(
        "UPDATE tasks SET status = 'pending', rework_count = rework_count + 1, finished_at = NULL \
         WHERE id = ?1 AND instruction_id = ?2 \
         AND batch_id = (SELECT current_batch FROM instructions WHERE id = ?2) \
         AND superseded_by_task_id IS NULL AND status IN ('done', 'failed') AND MAX(rework_count, 0) < ?3",
        params![task_id, instruction.id, instruction_limits(instruction)?.reworks_per_task],
    )?;
    if changed != 1 {
        return Err(invalid("返工任务已不可执行，请按当前批次重新验收"));
    }
    let trimmed = feedback.trim();
    if !trimmed.is_empty() {
        let fresh = instructions::get(conn, &instruction.id)?;
        let mut snap = load_snapshot(&fresh.context_snapshot_json)?;
        snap.rework_task = Some(task_id.to_string());
        snap.rework_feedback = Some(trimmed.to_string());
        save_snapshot(conn, &instruction.id, &snap)?;
    }
    set_phase(conn, &instruction.id, "execute")?;
    set_project_status(conn, &instruction.project_id, "executing")
}

fn reply_speech<'a>(speech: &'a str, message: &'a str) -> &'a str {
    if speech.trim().is_empty() { message } else { speech }
}

fn replacement_limits(conn: &Connection, instruction_id: &str) -> AppResult<Vec<ReplacementLimit>> {
    Ok(instructions::list_tasks(conn, instruction_id)?.into_iter().map(|task| ReplacementLimit {
        id: task.id, status: task.status, superseded: task.superseded_by_task_id.is_some(),
    }).collect())
}

/// 保存组长的发言，并把消息链接到产生它的运行（用于显示该次运行使用的模型）。
fn save_speech(conn: &Connection, instruction: &Instruction, agent: &Agent, run_id: &str, speech: &str) -> AppResult<()> {
    if speech.trim().is_empty() {
        return Ok(());
    }
    let message = messages::insert(conn, &instruction.project_id, "agent", Some(&agent.id), "discussion", speech.trim())?;
    messages::set_run(conn, message.id, run_id)?;
    Ok(())
}

fn remember_agent(conn: &Connection, run: &RunRow, agent: &Agent, outcome: &RunOutcome) -> AppResult<()> {
    if crate::execution_permissions::isolated_elevation(&agent.cli, agent.execution_permission.as_deref(), &run.mode, run.elevated) {
        // 普通会话没收到本次上下文，下次从原会话和原游标继续。
        return Ok(());
    }
    // 会话一旦建立就要记住，哪怕这个回合后来失败了。
    if let Some(session_id) = outcome.session_id.as_deref() {
        agents::set_session(conn, &agent.id, Some(session_id))?;
    }
    // 失败回合不推进游标，下一回合会重新带上这些消息。
    if outcome.status != "ok" {
        return Ok(());
    }
    // 人设在回合进行中被改过时传一个不可能相等的值：游标照常推进，待更新标记保留。
    let applied = if persona_mark(&agent.persona) == run.persona_mark { agent.persona.as_str() } else { "\u{0}" };
    agents::finish_context(conn, &agent.id, applied, run.message_bound)
}

fn mark_waiting(conn: &Connection, instruction: &Instruction, reason: &str) -> AppResult<()> {
    conn.execute(
        "UPDATE instructions SET status = 'waiting_user', wait_reason = ?1, updated_at = ?2 WHERE id = ?3",
        params![reason, now_ms(), instruction.id],
    )?;
    set_project_status(conn, &instruction.project_id, "waiting_user")
}

fn protocol_phase(phase: &str) -> Phase {
    match phase {
        "discuss" => Phase::Discuss,
        "decide" => Phase::Decide,
        "execute" => Phase::Execute,
        "review" => Phase::Review,
        "intervention" => Phase::Intervention,
        "direct" => Phase::Direct,
        _ => Phase::Triage,
    }
}

fn leader(conn: &Connection, project_id: &str) -> AppResult<Agent> {
    agents::list(conn, project_id)?.into_iter().find(|agent| agent.is_leader).ok_or_else(|| invalid("项目没有组长"))
}

fn next_pending(conn: &Connection, instruction_id: &str, batch_id: &str) -> AppResult<Option<TaskRecord>> {
    let id: Option<String> = conn.query_row(
        "SELECT id FROM tasks WHERE instruction_id = ?1 AND batch_id = ?2 \
         AND superseded_by_task_id IS NULL AND status = 'pending' ORDER BY order_index LIMIT 1",
        params![instruction_id, batch_id],
        |row| row.get(0),
    ).optional()?;
    match id {
        Some(id) => Ok(Some(instructions::get_task(conn, &id)?)),
        None => Ok(None),
    }
}

/// 人设的长度加 64 位 FNV-1a。只用来比较「是不是同一版人设」。
fn persona_mark(persona: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in persona.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{}:{hash:016x}", persona.len())
}

fn insert_run(conn: &Connection, agent: &Agent, mode: &str, instruction_id: &str, task_id: Option<&str>, bound: i64, elevated: bool) -> AppResult<String> {
    insert_run_with(conn, agent, mode, instruction_id, task_id, bound, elevated, false)
}

fn insert_run_with(
    conn: &Connection,
    agent: &Agent,
    mode: &str,
    instruction_id: &str,
    task_id: Option<&str>,
    bound: i64,
    elevated: bool,
    protocol_retry: bool,
) -> AppResult<String> {
    let id = new_id();
    // 不记录提示词本身，只记录回合结束时要用的事实快照。
    let command = serde_json::json!({
        "source": "orchestrator",
        "mode": mode,
        "messageBound": bound,
        "personaMark": persona_mark(&agent.persona),
        "isLeader": agent.is_leader,
        "protocolRetry": protocol_retry,
    }).to_string();
    conn.execute(
        "INSERT INTO runs (id, agent_id, mode, command, started_at, status, instruction_id, task_id, elevated) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'running', ?6, ?7, ?8)",
        params![id, agent.id, mode, command, now_ms(), instruction_id, task_id, elevated],
    )?;
    Ok(id)
}

fn finish_run(conn: &Connection, run_id: &str, outcome: &RunOutcome, status: &str) -> AppResult<()> {
    let usage = outcome.usage.as_ref().map(serde_json::to_string).transpose()
        .map_err(|error| invalid(format!("用量序列化失败：{error}")))?;
    let changed = conn.execute(
        "UPDATE runs SET status = ?1, ended_at = ?2, exit_code = ?3, error = ?4, session_id = COALESCE(?5, session_id), \
         usage_json = ?6 WHERE id = ?7 AND status = 'running'",
        params![status, now_ms(), outcome.exit_code, outcome.error, outcome.session_id, usage, run_id],
    )?;
    if changed == 0 {
        return Err(invalid("运行已结束"));
    }
    Ok(())
}

/// 自动补救过的 run 用这个前缀标在 error 里。会话重建和协议纠错按各自前缀区分。
const REMEDY_PREFIX: &str = "自动补救：";
const SESSION_REMEDY: &str = "自动补救：会话不可用，已清空并重开一次";
const PROTOCOL_REMEDY: &str = "自动补救：协议错误：";
/// 每条指令的免费协议纠错次数。超出后不再重发，避免格式问题吃掉工作额度。
const PROTOCOL_CORRECTIONS_PER_INSTRUCTION: i64 = 3;

/// 这条指令已经用掉的免费纠错次数，直接数带标记的运行记录。
fn protocol_corrections_used(conn: &Connection, instruction_id: &str) -> AppResult<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM runs WHERE instruction_id = ?1 AND error LIKE ?2",
        params![instruction_id, format!("{PROTOCOL_REMEDY}%")],
        |row| row.get(0),
    )?)
}

/// 用指定的说明结束一个 run，其余字段取自回合结果。
fn finish_run_with(conn: &Connection, run_id: &str, outcome: &RunOutcome, status: &str, error: &str) -> AppResult<()> {
    let mut noted = outcome.clone();
    noted.error = Some(error.to_string());
    finish_run(conn, run_id, &noted, status)
}

/// 这个成员在这条指令里最近一条已结束的 run 是否是会话重建补救。
/// 只看会话重建前缀，避免与协议纠错互相剥夺额度。
fn previous_session_remedy(conn: &Connection, instruction_id: &str, agent_id: &str, except_run: Option<&str>) -> AppResult<Option<String>> {
    let error: Option<Option<String>> = conn.query_row(
        "SELECT error FROM runs WHERE instruction_id = ?1 AND agent_id = ?2 AND status <> 'running' \
         AND (?3 IS NULL OR id <> ?3) ORDER BY rowid DESC LIMIT 1",
        params![instruction_id, agent_id, except_run],
        |row| row.get(0),
    ).optional()?;
    Ok(error.flatten().filter(|text| text == SESSION_REMEDY || (text.starts_with(REMEDY_PREFIX) && !text.starts_with(PROTOCOL_REMEDY))))
}

fn load_run(conn: &Connection, run_id: &str) -> AppResult<RunRow> {
    conn.query_row(
        "SELECT id, agent_id, mode, status, instruction_id, task_id, command, elevated FROM runs WHERE id = ?1",
        [run_id],
        |row| {
            let command: Option<String> = row.get(6)?;
            let facts: serde_json::Value = command.as_deref().and_then(|text| serde_json::from_str(text).ok()).unwrap_or_default();
            Ok(RunRow {
                id: row.get(0)?,
                agent_id: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                mode: row.get(2)?,
                status: row.get(3)?,
                instruction_id: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                task_id: row.get(5)?,
                elevated: row.get(7)?,
                // 旧记录没有这两项：上界按 0 处理（游标只增不减），人设标记留空（不会清除待更新标记）。
                message_bound: facts["messageBound"].as_i64().unwrap_or(0),
                persona_mark: facts["personaMark"].as_str().unwrap_or_default().to_string(),
                is_leader: facts["isLeader"].as_bool(),
                protocol_retry: facts["protocolRetry"].as_bool().unwrap_or(false),
            })
        },
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound(format!("运行 {run_id}")))
}

fn running_count(conn: &Connection, instruction_id: &str) -> AppResult<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM runs WHERE instruction_id = ?1 AND status = 'running'",
        [instruction_id],
        |row| row.get(0),
    )?)
}

fn message_bound(conn: &Connection, project_id: &str) -> AppResult<i64> {
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(id), 0) FROM messages WHERE project_id = ?1",
        [project_id],
        |row| row.get(0),
    )?)
}

/// 一次带入提示词的未读消息上限。超过时只带最新的这些。
const UNREAD_LIMIT: i64 = 200;

/// 这个成员还没读过的消息：游标之后、上界以内、不是本人发的。按 ID 升序。
fn unread_for(conn: &Connection, project_id: &str, agent: &Agent, bound: i64) -> AppResult<Vec<Message>> {
    let cursor = agent.last_seen_message_id.unwrap_or(0);
    let mut statement = conn.prepare(
        "SELECT id FROM messages WHERE project_id = ?1 AND id > ?2 AND id <= ?3 \
         AND (sender_agent_id IS NULL OR sender_agent_id <> ?4) ORDER BY id DESC LIMIT ?5",
    )?;
    let mut ids = statement
        .query_map(params![project_id, cursor, bound, agent.id, UNREAD_LIMIT], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    ids.reverse();
    ids.into_iter().map(|id| messages::get(conn, id)).collect()
}

fn latest_decision(conn: &Connection, project_id: &str) -> AppResult<Option<String>> {
    Ok(conn.query_row(
        "SELECT content FROM messages WHERE project_id = ?1 AND kind = 'decision' ORDER BY id DESC LIMIT 1",
        [project_id],
        |row| row.get(0),
    ).optional()?)
}

fn task_reports(conn: &Connection, tasks: &[TaskRecord]) -> AppResult<Vec<(i64, String)>> {
    let mut reports = Vec::new();
    for task in tasks {
        if let Some(message_id) = task.report_message_id {
            if let Ok(message) = messages::get(conn, message_id) {
                reports.push((message_id, message.content));
            }
        }
    }
    Ok(reports)
}

fn rules_version(rules: &[RuleDoc]) -> String {
    if rules.is_empty() {
        return "none".to_string();
    }
    rules.iter().map(|rule| format!("{}:{}", rule.filename, rule.content.len())).collect::<Vec<_>>().join("|")
}

fn roster_version(roster: &[Agent]) -> String {
    roster.iter().map(|agent| format!("{}:{}:{}", agent.id, agent.name, agent.persona.len())).collect::<Vec<_>>().join("|")
}

fn load_snapshot(json: &Option<String>) -> AppResult<StoredSnapshot> {
    let Some(json) = json.as_deref() else {
        return Ok(StoredSnapshot::default());
    };
    serde_json::from_str(json).map_err(|error| invalid(format!("上下文快照损坏：{error}")))
}

fn save_snapshot(conn: &Connection, instruction_id: &str, snapshot: &StoredSnapshot) -> AppResult<()> {
    let json = serde_json::to_string(snapshot).map_err(|error| invalid(error.to_string()))?;
    conn.execute(
        "UPDATE instructions SET context_snapshot_json = ?1, updated_at = ?2 WHERE id = ?3",
        params![json, now_ms(), instruction_id],
    )?;
    Ok(())
}

fn set_phase(conn: &Connection, instruction_id: &str, phase: &str) -> AppResult<()> {
    conn.execute("UPDATE instructions SET phase = ?1, updated_at = ?2 WHERE id = ?3", params![phase, now_ms(), instruction_id])?;
    Ok(())
}

fn set_project_status(conn: &Connection, project_id: &str, status: &str) -> AppResult<()> {
    conn.execute("UPDATE projects SET status = ?1, updated_at = ?2 WHERE id = ?3", params![status, now_ms(), project_id])?;
    Ok(())
}

fn spec(run_id: String, agent_id: String, instruction_id: &str, task_id: Option<String>, mode: &str, prompt: String, message_bound: i64, elevated: bool) -> TurnSpec {
    TurnSpec { run_id, agent_id, instruction_id: instruction_id.to_string(), task_id, mode: mode.to_string(), prompt, message_bound, elevated,
        limits: RuntimeLimits::default() }
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::Invalid(message.into())
}

fn has_queued(conn: &Connection, instruction_id: &str) -> AppResult<bool> {
    Ok(instructions::list_inputs(conn, instruction_id)?.iter().any(|input| input.status == "queued"))
}

fn ensure_resume_phase(conn: &Connection, instruction_id: &str, phase: &str) -> AppResult<()> {
    let fresh = instructions::get(conn, instruction_id)?;
    if fresh.resume_phase.is_some() {
        return Ok(());
    }
    conn.execute(
        "UPDATE instructions SET resume_phase = ?1, updated_at = ?2 WHERE id = ?3",
        params![phase, now_ms(), instruction_id],
    )?;
    Ok(())
}

fn arm_next_input(conn: &Connection, instruction: &Instruction) -> AppResult<()> {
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
    let cleared_remedy = snap.protocol_remedy_phase.take().is_some() | snap.protocol_remedy_reason.take().is_some();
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
        save_snapshot(conn, &instruction.id, &snap)?;
        set_phase(conn, &instruction.id, "direct")?;
        return Ok(());
    }
    if cleared_remedy {
        save_snapshot(conn, &instruction.id, &snap)?;
    }
    conn.execute(
        "UPDATE instructions SET wait_reason = ?1, updated_at = ?2 WHERE id = ?3",
        params![message.content, now, instruction.id],
    )?;
    set_phase(conn, &instruction.id, "intervention")?;
    set_project_status(conn, &instruction.project_id, "discussing")
}

fn park_leader(conn: &Connection, run: &RunRow, instruction: &Instruction, agent: &Agent, outcome: &RunOutcome) -> AppResult<()> {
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

fn speech_of(text: &str) -> &str {
    text.split("```imates").next().unwrap_or(text).trim()
}

fn apply_mention(conn: &Connection, run: &RunRow, instruction: &Instruction, agent: &Agent, outcome: &RunOutcome) -> AppResult<()> {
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
    snap.mention = None;
    save_snapshot(conn, &instruction.id, &snap)?;
    conn.execute(
        "UPDATE instructions SET phase = 'intervention', wait_reason = ?1, updated_at = ?2 WHERE id = ?3",
        params![format!("点名结果：{content}"), now_ms(), instruction.id],
    )?;
    set_project_status(conn, &instruction.project_id, "discussing")
}

fn apply_intervention(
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

fn continue_instruction_in(tx: &Connection, instruction: &Instruction) -> AppResult<()> {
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
        let target = rework_target_id(&text);
        let task = rework_limit(tx, &fresh, target.as_deref())?;
        let guard = instruction_limits(&fresh)?;
        let limits = LimitContext {
            discuss_rounds: fresh.discuss_rounds.max(0) as u32,
            discuss_round_limit: guard.discuss_rounds, rework_limit: guard.reworks_per_task, task,
            replacement_tasks: replacement_limits(tx, &fresh.id)?,
        };
        let parsed = parse_final(&text, protocol_phase(&phase), &roster, &limits);
        match parsed {
            Ok(protocol::ParsedLeaderTurn { action: protocol::ProtocolAction { kind: ActionKind::Rework { task_id, feedback }, .. }, .. }) => {
                clear_stash(tx, &fresh.id)?;
                tx.execute("UPDATE instructions SET resume_phase = NULL, updated_at = ?1 WHERE id = ?2", params![now_ms(), fresh.id])?;
                return queue_rework(tx, &fresh, &task_id, &feedback);
            }
            Err(error) if phase == "review" && target.is_some() => {
                // 暂存期间验收目标可能失效，重新验收当前批次并保留旧任务事实。
                clear_stash(tx, &fresh.id)?;
                tx.execute("UPDATE instructions SET resume_phase = NULL, updated_at = ?1 WHERE id = ?2", params![now_ms(), fresh.id])?;
                set_phase(tx, &fresh.id, "review")?;
                set_project_status(tx, &fresh.project_id, "discussing")?;
                messages::insert(tx, &fresh.project_id, "system", None, "system",
                    &format!("暂存返工未执行，组长将重新验收。{error}"))?;
                return Ok(());
            }
            Ok(valid) => {
                clear_stash(tx, &fresh.id)?;
                tx.execute("UPDATE instructions SET resume_phase = NULL, updated_at = ?1 WHERE id = ?2", params![now_ms(), fresh.id])?;
                return replay_action(tx, &fresh, valid, stashed_run_id.as_deref());
            }
            Err(error) => return Err(error),
        }
    }
    restore_phase(tx, &fresh)
}

fn end_instruction(conn: &Connection, instruction: &Instruction) -> AppResult<()> {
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
        "UPDATE instructions SET status = 'completed', finished_at = ?1, updated_at = ?1 WHERE id = ?2",
        params![now, instruction.id],
    )?;
    set_project_status(conn, &instruction.project_id, "idle")
}

fn replace_batch(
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
    }).collect();
    let inserted = instructions::insert_batch_in(conn, &instruction.id, Some(&agent.id), decision, &batch)?;
    messages::set_run(conn, inserted.decision_message_id, run_id)?;
    // 替换已消费旧干预目标；之后的插话或点名从新批次的实际阶段重新保存。
    conn.execute(
        "UPDATE instructions SET phase = 'execute', resume_phase = NULL, updated_at = ?1 WHERE id = ?2",
        params![now_ms(), instruction.id],
    )?;
    set_project_status(conn, &instruction.project_id, "executing")
}

/// 重放暂存的组长动作。`run_id` 是产生该动作的组长运行；旧数据没有记录时为 None，决议消息不链接。
fn replay_action(conn: &Connection, instruction: &Instruction, parsed: protocol::ParsedLeaderTurn, run_id: Option<&str>) -> AppResult<()> {
    let leader = leader(conn, &instruction.project_id)?;
    match parsed.action.kind {
        ActionKind::Assign { decision, tasks } => {
            let batch: Vec<NewTask> = tasks.into_iter().map(|task| NewTask {
                assignee_agent_id: task.to,
                title: task.title,
                detail: task.detail,
                replaces_task_id: task.replaces_task_id,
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
                "UPDATE instructions SET status = 'completed', finished_at = ?1, updated_at = ?1 WHERE id = ?2",
                params![now, instruction.id],
            )?;
            set_project_status(conn, &instruction.project_id, "idle")
        }
        ActionKind::Discuss { to, topic } => {
            let stored = StoredSnapshot {
                pending: Some(StoredPending::Discuss { agent_ids: to, topic, launched: false }),
                limits: load_snapshot(&instruction.context_snapshot_json)?.limits,
                ..StoredSnapshot::default()
            };
            conn.execute(
                "UPDATE instructions SET phase = 'discuss', discuss_rounds = discuss_rounds + 1, context_snapshot_json = ?1, updated_at = ?2 WHERE id = ?3",
                params![serde_json::to_string(&stored).map_err(|error| invalid(error.to_string()))?, now_ms(), instruction.id],
            )?;
            set_project_status(conn, &instruction.project_id, "discussing")
        }
        ActionKind::Rework { .. } => Err(invalid("暂存返工须在清除暂存的事务中执行")),
    }
}

fn restore_phase(conn: &Connection, instruction: &Instruction) -> AppResult<()> {
    let fresh = instructions::get(conn, &instruction.id)?;
    let resumed = fresh.resume_phase.clone().filter(|phase| phase != "intervention" && phase != "direct");
    if fresh.kind == "direct" && resumed.is_none() {
        let now = now_ms();
        conn.execute(
            "UPDATE instructions SET status = 'completed', resume_phase = NULL, finished_at = ?1, updated_at = ?1 WHERE id = ?2",
            params![now, instruction.id],
        )?;
        return set_project_status(conn, &instruction.project_id, "idle");
    }
    let phase = resumed.unwrap_or_else(|| {
        if matches!(fresh.phase.as_str(), "intervention" | "direct") { "triage".to_string() } else { fresh.phase.clone() }
    });
    conn.execute(
        "UPDATE instructions SET phase = ?1, resume_phase = NULL, updated_at = ?2 WHERE id = ?3",
        params![phase, now_ms(), instruction.id],
    )?;
    let status = if phase == "execute" { "executing" } else { "discussing" };
    set_project_status(conn, &instruction.project_id, status)
}

fn clear_stash(conn: &Connection, instruction_id: &str) -> AppResult<()> {
    let fresh = instructions::get(conn, instruction_id)?;
    let mut snap = load_snapshot(&fresh.context_snapshot_json)?;
    snap.stashed_text = None;
    snap.stashed_phase = None;
    snap.stashed_run_id = None;
    save_snapshot(conn, instruction_id, &snap)
}

fn abandon_in(conn: &Connection, instruction_id: &str) -> AppResult<()> {
    let now = now_ms();
    conn.execute(
        "UPDATE instructions SET status = 'abandoned', updated_at = ?1, finished_at = ?1 WHERE id = ?2",
        params![now, instruction_id],
    )?;
    conn.execute(
        "UPDATE instruction_inputs SET status = 'cancelled', finished_at = ?1 WHERE instruction_id = ?2 AND status = 'queued'",
        params![now, instruction_id],
    )?;
    conn.execute(
        "UPDATE tasks SET status = 'cancelled', finished_at = ?1 WHERE instruction_id = ?2 AND status IN ('pending', 'running')",
        params![now, instruction_id],
    )?;
    Ok(())
}

fn retry_instruction(conn: &Connection, instruction: &Instruction) -> AppResult<Instruction> {
    let limit = i64::from(instruction_limits(instruction)?.turns_per_instruction);
    if instruction.turn_count >= limit {
        return Err(invalid(format!("已达到 {limit} 回合上限，不能靠重试清零")));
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

fn supplement_instruction(conn: &Connection, instruction: &Instruction, note: &str) -> AppResult<Instruction> {
    // 额度用尽时补充也起不了新回合，直接说明，避免“提交后立刻回到等待用户”的循环。
    let limit = i64::from(instruction_limits(instruction)?.turns_per_instruction);
    if instruction.turn_count >= limit {
        return Err(invalid(format!("已达到 {limit} 回合上限，补充也不会增加额度；请放弃后发送新指令")));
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

fn abandon_instruction(conn: &Connection, instruction: &Instruction) -> AppResult<Instruction> {
    let tx = conn.unchecked_transaction()?;
    abandon_in(&tx, &instruction.id)?;
    set_project_status(&tx, &instruction.project_id, "idle")?;
    tx.commit()?;
    instructions::get(conn, &instruction.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::RunOutcome;
    use crate::store::agents::{self, Agent, NewAgent};
    use crate::store::instructions::{self, NewTask};
    use crate::store::{messages, open_in_memory, projects};

    const PERSONA: &str = "## 定位\n\n本人定位\n\n## 职责\n\n本人职责\n\n## 边界\n\n本人边界\n\n## 工作风格\n\n本人风格\n";

    fn setup(member_names: &[&str]) -> (rusqlite::Connection, String, Vec<Agent>) {
        let conn = open_in_memory().unwrap();
        let project = projects::create(&conn, "网站", "登录", "/tmp/site").unwrap();
        let mut agents = Vec::new();
        let leader = agents::create(&conn, &project.id, &NewAgent {
            name: "组长".into(), role: "管理".into(), persona: PERSONA.into(),
            cli: "claude".into(), model: None, is_leader: true, reasoning_effort: None, execution_permission: None,
        }).unwrap();
        agents.push(leader);
        for (index, name) in member_names.iter().enumerate() {
            agents.push(agents::create(&conn, &project.id, &NewAgent {
                name: (*name).into(), role: "开发".into(), persona: PERSONA.into(),
                cli: if index == 0 { "claude" } else { "codex" }.into(), model: None, is_leader: false,
                reasoning_effort: None, execution_permission: None,
            }).unwrap());
        }
        (conn, project.id, agents)
    }

    fn start_team(conn: &rusqlite::Connection, project_id: &str) {
        let message = messages::insert(conn, project_id, "user", None, "instruction", "给登录加上校验").unwrap();
        let instruction = instructions::insert_instruction(conn, project_id, message.id, "team", None, "triage").unwrap();
        // 与 begin_user_instruction 一致：项目开关在指令创建时快照。
        let allowed = projects::elevation_allowed(conn, project_id).unwrap();
        conn.execute("UPDATE instructions SET elevated_allowed = ?1 WHERE id = ?2", rusqlite::params![allowed, instruction.id]).unwrap();
    }

    #[test]
    fn grok_team_discuss_uses_recovery_when_last_session_was_execute() {
        let (conn, project_id, members) = setup(&["开发"]);
        let leader_id = &members[0].id;
        conn.execute("UPDATE agents SET cli='grok',session_id='旧执行会话' WHERE id=?1", [leader_id]).unwrap();
        let old = crate::store::runs::insert_running(&conn, Some(leader_id), "execute", "{}", Some("旧执行会话")).unwrap();
        crate::store::runs::finish(&conn, &old.id, "ok", Some(0), None, None).unwrap();
        start_team(&conn, &project_id);
        let turns = advance(&conn, &project_id).unwrap();
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].mode, "discuss");
        assert!(turns[0].prompt.contains("# 恢复包"));
        assert!(turns[0].prompt.contains("给登录加上校验"));
        let leader = agents::get(&conn, leader_id).unwrap();
        assert_eq!(crate::store::runs::resumable_session(&conn, &leader, "discuss").unwrap(), None);
        assert_eq!(crate::store::runs::resumable_session(&conn, &leader, "execute").unwrap(), Some("旧执行会话"));
        let mixed = crate::store::runs::insert_running(&conn, Some(leader_id), "discuss", "{}", Some("旧执行会话")).unwrap();
        crate::store::runs::finish(&conn, &mixed.id, "ok", Some(0), None, None).unwrap();
        assert_eq!(crate::store::runs::resumable_session(&conn, &leader, "execute").unwrap(), None);
        agents::set_session(&conn, leader_id, Some("没有运行记录的会话")).unwrap();
        let leader = agents::get(&conn, leader_id).unwrap();
        assert_eq!(crate::store::runs::resumable_session(&conn, &leader, "execute").unwrap(), None);
    }

    fn ok_text(text: &str) -> RunOutcome {
        RunOutcome {
            status: "ok".into(), session_id: Some("session".into()), final_text: text.into(),
            partial_text: String::new(), usage: None, exit_code: Some(0), error: None,
            tool_seen: false, cleanup_complete: true, denial: None,
        }
    }

    fn failed_text(text: &str) -> RunOutcome {
        RunOutcome { status: "failed".into(), error: Some("执行失败".into()), ..ok_text(text) }
    }

    fn timed_out_text(text: &str) -> RunOutcome {
        RunOutcome {
            status: "timeout".into(), error: Some("回合超过总时长，已停止".into()),
            exit_code: None, ..ok_text(text)
        }
    }

    fn denied_text(text: &str, detail: &str) -> RunOutcome {
        RunOutcome {
            denial: Some(crate::adapters::Denial {
                tool: "命令".into(), detail: detail.into(), source: crate::adapters::DenialSource::Adapter,
            }),
            ..ok_text(text)
        }
    }

    fn fence(speech: &str, json: &str) -> String {
        format!("{speech}\n```imates\n{json}\n```")
    }

    fn turn_count(conn: &rusqlite::Connection, project_id: &str) -> i64 {
        instructions::active_instruction(conn, project_id).unwrap().unwrap().turn_count
    }
    #[test]
    fn cross_instruction_replacement_gets_one_correction_and_new_assignment_succeeds() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let old = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let batch = instructions::insert_batch(&conn, &old.id, Some(&agents[0].id), "旧决议", &[
            NewTask { assignee_agent_id: agents[1].id.clone(), title: "旧任务".into(), detail: "旧内容".into(), replaces_task_id: None },
        ]).unwrap();
        conn.execute("UPDATE tasks SET status='failed' WHERE id=?1", [&batch.tasks[0].id]).unwrap();
        conn.execute("UPDATE instructions SET status='completed' WHERE id=?1", [&old.id]).unwrap();
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap().remove(0);
        let bad = serde_json::json!({"action":"assign","decision":"重试","tasks":[{
            "to":"前端","title":"重试任务","detail":"检查已有产出后完成","replaces_task_id":batch.tasks[0].id
        }]}).to_string();
        apply_outcome(&conn, &first.run_id, &ok_text(&fence("重新派工。", &bad))).unwrap();
        assert_eq!(crate::store::runs::get(&conn, &first.run_id).unwrap().status, "failed");
        let current = instructions::get(&conn, &first.instruction_id).unwrap();
        assert_eq!(current.status, "running");
        assert!(instructions::list_tasks(&conn, &current.id).unwrap().is_empty());
        let correction = advance(&conn, &project_id).unwrap().remove(0);
        assert!(correction.prompt.contains("replaces_task_id"));
        assert!(correction.prompt.contains("新建任务"));
        let good = r#"{"action":"assign","decision":"在新指令里重试","tasks":[{"to":"前端","title":"重试任务","detail":"检查已有产出后完成"}]}"#;
        apply_outcome(&conn, &correction.run_id, &ok_text(&fence("新建任务。", good))).unwrap();
        let tasks = instructions::list_tasks(&conn, &current.id).unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, "pending");
        let old_task = instructions::get_task(&conn, &batch.tasks[0].id).unwrap();
        assert_eq!(old_task.status, "failed");
        assert_eq!(old_task.superseded_by_task_id, None);
        assert_eq!(instructions::get(&conn, &current.id).unwrap().phase, "execute");
    }
    #[test]
    fn rework_rejects_other_instruction_old_batch_and_superseded_targets() {
        for case in ["其他指令", "旧批次", "已被替代"] {
            let (conn, project_id, roster) = setup(&["前端"]);
            let new_task = |title: &str| NewTask {
                assignee_agent_id: roster[1].id.clone(), title: title.into(),
                detail: "检查已有产出后修复".into(), replaces_task_id: None,
            };
            start_team(&conn, &project_id);
            let old = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
            let first = instructions::insert_batch(&conn, &old.id, Some(&roster[0].id), "旧决议", &[
                new_task("旧任务"),
            ]).unwrap();
            if case == "其他指令" {
                conn.execute("UPDATE instructions SET status = 'completed' WHERE id = ?1", [&old.id]).unwrap();
                start_team(&conn, &project_id);
            }
            let current = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
            let batch = instructions::insert_batch(&conn, &current.id, Some(&roster[0].id), "现行决议", &[
                new_task("本批任务"), new_task("本批另一任务"),
            ]).unwrap();
            let target = if case == "已被替代" {
                instructions::supersede_task(&conn, &batch.tasks[0].id, &batch.tasks[1].id).unwrap();
                &batch.tasks[0].id
            } else {
                &first.tasks[0].id
            };
            let report = messages::insert(&conn, &project_id, "agent", Some(&roster[1].id), "report", "原任务报告").unwrap();
            conn.execute(
                "UPDATE tasks SET status = 'failed', finished_at = 123, report_message_id = ?2 WHERE id = ?1",
                params![target, report.id],
            ).unwrap();
            conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&batch.tasks[1].id]).unwrap();
            set_phase(&conn, &current.id, "review").unwrap();
            let before = instructions::get_task(&conn, target).unwrap();
            let review = advance(&conn, &project_id).unwrap().remove(0);
            assert!(review.prompt.lines().any(|line| line.contains(&batch.tasks[1].id) && line.contains("当前有效批次")), "{case}");
            assert!(!review.prompt.lines().any(|line| line.contains(target) && line.contains("当前有效批次")), "{case}");
            let invalid_rework = serde_json::json!({"action":"rework","task_id":target,"feedback":"修复后复验"});
            apply_outcome(&conn, &review.run_id, &ok_text(&fence("已安排修复。", &invalid_rework.to_string()))).unwrap();
            assert_eq!(crate::store::runs::get(&conn, &review.run_id).unwrap().status, "failed", "{case}");
            assert_eq!(instructions::get(&conn, &current.id).unwrap().phase, "review", "{case}");
            assert_eq!(instructions::get_task(&conn, target).unwrap(), before, "{case}");

            let correction = advance(&conn, &project_id).unwrap().remove(0);
            assert!(correction.prompt.contains("协议纠错") && correction.prompt.contains("task_id"), "{case}");
            assert!(correction.prompt.contains("当前批次") && correction.prompt.contains("未被替代"), "{case}");
            let assign = r#"{"action":"assign","decision":"修复后复验","tasks":[{"to":"前端","title":"安排新修复","detail":"检查旧证据后做必要修正"}]}"#;
            apply_outcome(&conn, &correction.run_id, &ok_text(&fence("新建任务。", assign))).unwrap();
            let execution = advance(&conn, &project_id).unwrap().remove(0);
            let task_id = execution.task_id.as_deref().expect("重新派工必须启动实际执行回合");
            assert_ne!(task_id, target);
            assert_eq!(instructions::get_task(&conn, task_id).unwrap().title, "安排新修复");
            assert_eq!(instructions::get_task(&conn, target).unwrap(), before, "{case}");
        }
    }

    #[test]
    fn rework_revalidates_a_stashed_target_before_continuing_from_intervention() {
        let (conn, project_id, roster) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let execution = assign_one(&conn, &project_id);
        apply_outcome(&conn, &execution.run_id, &failed_text("首次执行失败")).unwrap();
        let task_id = execution.task_id.as_deref().unwrap();
        let review = advance(&conn, &project_id).unwrap().remove(0);
        queue_user_text(&conn, &project_id, "确认后继续").unwrap();
        let rework = serde_json::json!({"action":"rework","task_id":task_id,"feedback":"重做"});
        apply_outcome(&conn, &review.run_id, &ok_text(&fence("准备返工。", &rework.to_string()))).unwrap();
        let intervention = advance(&conn, &project_id).unwrap().remove(0);
        let waiting = instructions::get(&conn, &review.instruction_id).unwrap();
        assert_eq!(waiting.phase, "intervention");
        assert!(load_snapshot(&waiting.context_snapshot_json).unwrap().stashed_text.is_some());
        // 模拟重新载入旧快照时，暂存动作的目标已被新批次替代。
        let inserted = instructions::insert_batch(&conn, &waiting.id, Some(&roster[0].id), "替代原任务", &[
            NewTask { assignee_agent_id: roster[1].id.clone(), title: "新任务".into(), detail: "已执行".into(),
                replaces_task_id: Some(task_id.into()) },
        ]).unwrap();
        conn.execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&inserted.tasks[0].id]).unwrap();
        let before = instructions::get_task(&conn, task_id).unwrap();
        let reply = fence("继续。", r#"{"action":"reply","message":"继续","disposition":"continue"}"#);
        apply_outcome(&conn, &intervention.run_id, &ok_text(&reply)).unwrap();
        assert_eq!(instructions::get_task(&conn, task_id).unwrap(), before);
        let restored = instructions::get(&conn, &review.instruction_id).unwrap();
        assert_eq!(restored.phase, "review");
        assert!(load_snapshot(&restored.context_snapshot_json).unwrap().stashed_text.is_none());
        let reconsider = advance(&conn, &project_id).unwrap().remove(0);
        assert!(reconsider.task_id.is_none());
        assert!(reconsider.prompt.contains("暂存返工") && reconsider.prompt.contains("未被替代"));
    }

    #[test]
    fn invalid_replacement_still_invalid_after_correction_waits_for_user() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let bad = r#"{"action":"assign","decision":"替代","tasks":[{"to":"前端","title":"任务","detail":"执行","replaces_task_id":"不存在"}]}"#;
        for _ in 0..2 {
            let turn = advance(&conn, &project_id).unwrap().remove(0);
            apply_outcome(&conn, &turn.run_id, &ok_text(&fence("重新派工。", bad))).unwrap();
            assert_eq!(crate::store::runs::get(&conn, &turn.run_id).unwrap().status, "failed");
        }
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user");
        assert_eq!(instruction.turn_count, 1, "纠错不占额度，两次都是同一逻辑回合");
        assert!(instruction.wait_reason.unwrap().contains("replaces_task_id"));
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        assert!(instructions::list_tasks(&conn, &instruction.id).unwrap().is_empty());
        assert!(messages::list(&conn, &project_id, None, 200).unwrap().iter()
            .any(|message| message.sender_type == "system" && message.content.contains("replaces_task_id")));
    }

    #[test]
    fn reply_completes_the_instruction_and_lists_unresolved_tasks() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let specs = advance(&conn, &project_id).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(turn_count(&conn, &project_id), 1);
        apply_outcome(&conn, &specs[0].run_id, &ok_text(&fence("先直接答。", r#"{"action":"reply","message":"可以手写校验"}"#))).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap();
        assert!(instruction.is_none());
        let project = projects::get(&conn, &project_id).unwrap();
        assert_eq!(project.status, "idle");
        let stored = messages::list(&conn, &project_id, None, 20).unwrap();
        assert!(stored.iter().any(|message| message.content.contains("先直接答。")));
        assert!(stored.iter().filter(|message| message.kind == "system").all(|message| !message.content.contains("未完成")));

        let message = messages::insert(&conn, &project_id, "user", None, "instruction", "再做一轮").unwrap();
        let again = instructions::insert_instruction(&conn, &project_id, message.id, "team", None, "review").unwrap();
        instructions::insert_batch(&conn, &again.id, Some(&agents[0].id), "旧决议", &[
            NewTask { assignee_agent_id: agents[1].id.clone(), title: "已失败".into(), detail: "细节".into(), replaces_task_id: None },
            NewTask { assignee_agent_id: agents[1].id.clone(), title: "未执行".into(), detail: "细节".into(), replaces_task_id: None },
        ]).unwrap();
        let tasks = instructions::list_tasks(&conn, &again.id).unwrap();
        conn.execute("UPDATE tasks SET status = 'failed' WHERE id = ?1", [&tasks[0].id]).unwrap();
        conn.execute("UPDATE tasks SET status = 'cancelled' WHERE id = ?1", [&tasks[1].id]).unwrap();
        conn.execute("UPDATE projects SET status = 'discussing' WHERE id = ?1", [&project_id]).unwrap();
        let review = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &review[0].run_id, &ok_text(&fence("交付。", r#"{"action":"reply","message":"先到这里"}"#))).unwrap();
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "idle");
        let systems: Vec<_> = messages::list(&conn, &project_id, None, 20).unwrap().into_iter().filter(|message| message.kind == "system").collect();
        assert!(systems.iter().any(|message| message.content.contains("已失败") && message.content.contains("未执行")));
    }

    #[test]
    fn limits_freeze_at_first_launch_and_new_instructions_read_new_settings() {
        use crate::runtime_settings::{self, RuntimeLimits, RuntimeSettings};
        let (conn, project_id, _) = setup(&["前端"]);
        let tight = RuntimeSettings { assistant_cli: None, limits: RuntimeLimits {
            turns_per_instruction: 3, discuss_rounds: 1, execute_total_seconds: 120, ..RuntimeLimits::default() } };
        runtime_settings::save(&conn, &tight).unwrap();
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        assert_eq!(leader.len(), 1);
        assert_eq!(leader[0].limits, tight.limits);
        assert_eq!(leader[0].limits.runner_config().execute_timeout, std::time::Duration::from_secs(120));
        // 运行中放宽设置：进行中的指令继续用冻结的值。
        let loose = RuntimeSettings { assistant_cli: None, limits: RuntimeLimits { turns_per_instruction: 30, discuss_rounds: 3, ..RuntimeLimits::default() } };
        runtime_settings::save(&conn, &loose).unwrap();
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&fence("讨论。", r#"{"action":"discuss","to":["前端"],"topic":"登录校验"}"#))).unwrap();
        let members = advance(&conn, &project_id).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].limits, tight.limits);
        apply_outcome(&conn, &members[0].run_id, &ok_text("成员发言")).unwrap();
        let decide = advance(&conn, &project_id).unwrap();
        assert_eq!(decide.len(), 1);
        assert_eq!(turn_count(&conn, &project_id), 3);
        assert!(decide[0].prompt.contains("讨论已达 1 轮"), "{}", decide[0].prompt);
        // 冻结的 1 轮上限：再讨论是协议错误。协议纠错不占回合额度，冻结上限下照样发出。
        apply_outcome(&conn, &decide[0].run_id, &ok_text(&fence("再议。", r#"{"action":"discuss","to":["前端"],"topic":"登录校验"}"#))).unwrap();
        let run = crate::store::runs::get(&conn, &decide[0].run_id).unwrap();
        assert_eq!(run.status, "failed");
        assert!(run.error.as_deref().unwrap().contains("讨论已达 1 轮"), "{:?}", run.error);
        let correction = advance(&conn, &project_id).unwrap();
        assert_eq!(correction.len(), 1, "纠错回合不受 3 回合上限阻挡");
        assert_eq!(turn_count(&conn, &project_id), 3, "纠错不增加回合数");
        assert!(correction[0].prompt.contains("# 协议纠错"));
        apply_outcome(&conn, &correction[0].run_id, &ok_text(&fence("收尾。", r#"{"action":"reply","message":"先到这里"}"#))).unwrap();
        assert!(instructions::active_instruction(&conn, &project_id).unwrap().is_none());
        // 放弃后新指令读取新设置。
        begin_user_instruction(&conn, &project_id, "再来一次").unwrap();
        let fresh = advance(&conn, &project_id).unwrap();
        assert_eq!(fresh[0].limits, loose.limits);
    }

    #[test]
    fn instructions_started_before_limits_existed_keep_the_original_defaults() {
        use crate::runtime_settings::{self, RuntimeLimits, RuntimeSettings};
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        // 模拟升级前已经跑过的指令：有回合数，快照里没有护栏。
        conn.execute("UPDATE instructions SET turn_count = 29, context_snapshot_json = '{}' WHERE project_id = ?1", [&project_id]).unwrap();
        runtime_settings::save(&conn, &RuntimeSettings { assistant_cli: None,
            limits: RuntimeLimits { turns_per_instruction: 5, ..RuntimeLimits::default() } }).unwrap();
        let turn = advance(&conn, &project_id).unwrap();
        assert_eq!(turn.len(), 1, "29+1 没有超过原默认的 30 回合");
        assert_eq!(turn[0].limits, RuntimeLimits::default());
        apply_outcome(&conn, &turn[0].run_id, &ok_text(&fence("讨论。", r#"{"action":"discuss","to":["前端"],"topic":"登录校验"}"#))).unwrap();
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        let waiting = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert!(waiting.wait_reason.as_deref().unwrap().contains("30 回合上限"), "{:?}", waiting.wait_reason);
    }

    #[test]
    fn discuss_reserves_member_turns_and_round_three_must_assign_or_reply() {
        let (conn, project_id, _) = setup(&["前端", "测试"]);
        start_team(&conn, &project_id);
        let mut leader = advance(&conn, &project_id).unwrap();
        for round in 1..=3 {
            apply_outcome(&conn, &leader[0].run_id, &ok_text(&fence("继续讨论。", r#"{"action":"discuss","to":["前端","测试"],"topic":"登录校验"}"#))).unwrap();
            let members = advance(&conn, &project_id).unwrap();
            assert_eq!(members.len(), 2, "第 {round} 轮应同时启动两名成员");
            assert_eq!(members[0].message_bound, members[1].message_bound);
            assert!(members[0].prompt.contains(&format!("消息上界：{}", members[0].message_bound)));
            assert!(members[1].prompt.contains(&format!("消息上界：{}", members[0].message_bound)));
            assert!(members[0].prompt.contains("登录校验") && members[1].prompt.contains("登录校验"));
            assert_eq!(turn_count(&conn, &project_id), round * 3);
            let fresh = format!("第{round}轮成员甲刚写完");
            apply_outcome(&conn, &members[0].run_id, &ok_text(&fresh)).unwrap();
            assert!(!members[1].prompt.contains(&fresh), "后启动的成员不应看到本轮另一位刚写的发言");
            apply_outcome(&conn, &members[1].run_id, &ok_text("成员乙的发言")).unwrap();
            leader = advance(&conn, &project_id).unwrap();
            assert_eq!(leader.len(), 1);
            if round == 3 {
                assert!(leader[0].prompt.contains("必须") && leader[0].prompt.contains("assign") && leader[0].prompt.contains("reply"));
            }
        }
    }

    #[test]
    fn assign_executes_in_order_and_rework_does_not_revive_cancelled_tasks() {
        let (conn, project_id, _) = setup(&["前端", "测试"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("分三步。", r#"{"action":"assign","decision":"分三步做","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"},{"to":"前端","title":"第二步","detail":"做第二步"},{"to":"测试","title":"第三步","detail":"做第三步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();

        let first = advance(&conn, &project_id).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].mode, "execute");
        assert!(first[0].prompt.contains("第一步"));
        apply_outcome(&conn, &first[0].run_id, &ok_text("第一步完成")).unwrap();

        let second = advance(&conn, &project_id).unwrap();
        assert!(second[0].prompt.contains("第二步"));
        apply_outcome(&conn, &second[0].run_id, &failed_text("第二步失败")).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[0].status, "done");
        assert_eq!(tasks[1].status, "failed");
        assert_eq!(tasks[2].status, "cancelled");

        let review = advance(&conn, &project_id).unwrap();
        assert!(review[0].prompt.contains(&tasks[1].id) && review[0].prompt.contains("第二步"));
        let rework = format!(r#"{{"action":"rework","task_id":"{}","feedback":"重做第二步"}}"#, tasks[1].id);
        apply_outcome(&conn, &review[0].run_id, &ok_text(&fence("打回。", &rework))).unwrap();
        let retried = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(retried[1].rework_count, 1);
        assert_eq!(retried[2].status, "cancelled");
        let again = advance(&conn, &project_id).unwrap();
        assert_eq!(again.len(), 1);
        assert_ne!(again[0].run_id, second[0].run_id);
        assert!(again[0].prompt.contains("第二步"));
        apply_outcome(&conn, &again[0].run_id, &ok_text("第二步改完")).unwrap();

        let review_again = advance(&conn, &project_id).unwrap();
        let replacement = format!(
            r#"{{"action":"assign","decision":"补上第三步","tasks":[{{"to":"测试","title":"替代第三步","detail":"重新做第三步","replaces_task_id":"{}"}}]}}"#,
            tasks[2].id
        );
        apply_outcome(&conn, &review_again[0].run_id, &ok_text(&fence("换一个任务。", &replacement))).unwrap();
        let replaced = instructions::get_task(&conn, &tasks[2].id).unwrap();
        assert_eq!(replaced.status, "cancelled");
        assert!(replaced.superseded_by_task_id.is_some());
        let follow = advance(&conn, &project_id).unwrap();
        assert!(follow[0].prompt.contains("替代第三步"));
        apply_outcome(&conn, &follow[0].run_id, &ok_text("替代完成")).unwrap();
        let closing = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &closing[0].run_id, &ok_text(&fence("可以交付。", r#"{"action":"reply","message":"交付"}"#))).unwrap();
        let systems: Vec<_> = messages::list(&conn, &project_id, None, 50).unwrap().into_iter().filter(|message| message.kind == "system").collect();
        assert!(systems.iter().all(|message| !message.content.contains("第三步")));
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "idle");
    }

    /// 走到执行阶段并返回第一个执行回合。
    fn assign_one(conn: &rusqlite::Connection, project_id: &str) -> TurnSpec {
        let leader = advance(conn, project_id).unwrap().remove(0);
        let assign = fence("开工。", r#"{"action":"assign","decision":"做校验","tasks":[{"to":"前端","title":"校验","detail":"做校验"}]}"#);
        apply_outcome(conn, &leader.run_id, &ok_text(&assign)).unwrap();
        advance(conn, project_id).unwrap().remove(0)
    }

    #[test]
    fn elevated_claude_session_does_not_replace_the_members_normal_session() {
        let (conn, project_id, roster) = setup(&["前端"]);
        let member_id = &roster[1].id;
        conn.execute("UPDATE agents SET execution_permission='acceptEdits' WHERE id=?1", [member_id]).unwrap();
        start_team(&conn, &project_id);
        let normal = assign_one(&conn, &project_id);
        let denied = RunOutcome { session_id: Some("普通会话".into()), ..denied_text("受阻", "Access is denied") };
        apply_outcome(&conn, &normal.run_id, &denied).unwrap();
        let before = agents::get(&conn, member_id).unwrap();
        assert_eq!(before.session_id.as_deref(), Some("普通会话"));
        authorize_blocked_task(&conn, normal.task_id.as_deref().unwrap()).unwrap();
        let retry = advance(&conn, &project_id).unwrap().remove(0);
        assert!(retry.elevated);
        assert!(retry.prompt.contains("# 恢复包"));
        let elevated = RunOutcome { session_id: Some("授权会话".into()), ..ok_text("授权后成功") };
        apply_outcome(&conn, &retry.run_id, &elevated).unwrap();
        assert_eq!(crate::store::runs::get(&conn, &retry.run_id).unwrap().session_id.as_deref(), Some("授权会话"));
        assert_eq!(agents::get(&conn, member_id).unwrap(), before);
    }

    #[test]
    fn denial_without_preauthorization_blocks_the_task_and_waits_for_the_user() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &denied_text("已经改完文件", "git commit：Permission denied")).unwrap();

        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user");
        assert!(instruction.wait_reason.as_deref().unwrap().contains("权限受阻"));
        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[0].status, "blocked");
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        let system_messages: Vec<_> = messages::list(&conn, &project_id, None, 100).unwrap()
            .into_iter().filter(|message| message.kind == "system").collect();
        assert!(system_messages.iter().any(|message| message.content.contains("权限受阻") && message.content.contains("授权")));
        // 受阻不是失败：同批未开始的任务不被取消，授权后还能继续。
    }

    #[test]
    fn preauthorized_denial_retries_once_with_elevation_then_completes() {
        let (conn, project_id, _) = setup(&["前端"]);
        projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        assert!(!exec.elevated);
        apply_outcome(&conn, &exec.run_id, &denied_text("改完文件但提交失败", "git commit：Permission denied")).unwrap();

        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "running");
        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[0].status, "pending");

        let retry = advance(&conn, &project_id).unwrap().remove(0);
        assert!(retry.elevated);
        assert!(retry.prompt.contains("# 权限提权") && retry.prompt.contains("Permission denied"));
        apply_outcome(&conn, &retry.run_id, &ok_text("这次提交成功")).unwrap();

        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[0].status, "done");
        let review = advance(&conn, &project_id).unwrap();
        assert!(review[0].prompt.contains("这次提交成功"));
    }

    #[test]
    fn second_denial_after_elevation_blocks_instead_of_looping() {
        let (conn, project_id, _) = setup(&["前端"]);
        projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &denied_text("第一次被拒", "git commit：Permission denied")).unwrap();
        let retry = advance(&conn, &project_id).unwrap().remove(0);
        assert!(retry.elevated);
        apply_outcome(&conn, &retry.run_id, &denied_text("提权后仍被拒", "git commit：Access is denied")).unwrap();

        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user");
        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[0].status, "blocked");
        assert!(advance(&conn, &project_id).unwrap().is_empty());
    }

    #[test]
    fn user_authorization_on_blocked_task_schedules_one_elevated_retry() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &denied_text("提交失败", "git commit：Permission denied")).unwrap();
        let task = instructions::list_tasks(&conn, &instructions::active_instruction(&conn, &project_id).unwrap().unwrap().id)
            .unwrap().remove(0);
        assert_eq!(task.status, "blocked");

        let instruction = authorize_blocked_task(&conn, &task.id).unwrap();
        assert_eq!(instruction.status, "running");
        assert!(!instruction.elevated_allowed, "手动授权只对这次重试有效，不能打开常驻开关");
        assert_eq!(instructions::get_task(&conn, &task.id).unwrap().status, "pending");
        let retry = advance(&conn, &project_id).unwrap().remove(0);
        assert!(retry.elevated);
        apply_outcome(&conn, &retry.run_id, &ok_text("授权后提交成功")).unwrap();
        assert_eq!(instructions::get_task(&conn, &task.id).unwrap().status, "done");
    }

    #[test]
    fn blocked_task_authorization_is_refused_when_the_turn_budget_is_spent() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &denied_text("提交失败", "git commit：Permission denied")).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let task = instructions::list_tasks(&conn, &instruction.id).unwrap().remove(0);
        assert_eq!(task.status, "blocked");

        conn.execute("UPDATE instructions SET turn_count = 30 WHERE id = ?1", [&instruction.id]).unwrap();
        let capped = authorize_blocked_task(&conn, &task.id).unwrap_err();
        assert!(capped.to_string().contains("回合上限"), "{capped}");
        assert_eq!(instructions::get_task(&conn, &task.id).unwrap().status, "blocked");

        // 额度没用完时授权照常可用，守卫不能写死。
        conn.execute("UPDATE instructions SET turn_count = 1 WHERE id = ?1", [&instruction.id]).unwrap();
        authorize_blocked_task(&conn, &task.id).unwrap();
    }

    #[test]
    fn manual_authorization_does_not_cover_later_tasks() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap().remove(0);
        let assign = fence("分两步。", r#"{"action":"assign","decision":"分两步","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"},{"to":"前端","title":"第二步","detail":"做第二步"}]}"#);
        apply_outcome(&conn, &leader.run_id, &ok_text(&assign)).unwrap();

        let first = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &first.run_id, &denied_text("第一步被拒", "git commit：Permission denied")).unwrap();
        let tasks = instructions::list_tasks(&conn, &instructions::active_instruction(&conn, &project_id).unwrap().unwrap().id).unwrap();
        assert_eq!(tasks[0].status, "blocked");
        assert_eq!(tasks[1].status, "pending");
        authorize_blocked_task(&conn, &tasks[0].id).unwrap();
        let retry = advance(&conn, &project_id).unwrap().remove(0);
        assert!(retry.elevated);
        apply_outcome(&conn, &retry.run_id, &ok_text("第一步完成")).unwrap();

        // 第二步仍按标准档位运行；再次被拒时只能等用户授权，不继承第一次的手动授权。
        let second = advance(&conn, &project_id).unwrap().remove(0);
        assert!(!second.elevated);
        apply_outcome(&conn, &second.run_id, &denied_text("第二步被拒", "git commit：Permission denied")).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user");
        let tasks = instructions::list_tasks(&conn, &instruction.id).unwrap();
        assert_eq!(tasks[1].status, "blocked");
    }

    #[test]
    fn member_reported_denial_is_treated_as_blocked() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &ok_text("改了文件。\n受阻：git commit｜Permission denied")).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user");
        assert_eq!(instructions::list_tasks(&conn, &instruction.id).unwrap()[0].status, "blocked");
    }

    #[test]
    fn member_reported_denial_never_triggers_automatic_elevation() {
        let (conn, project_id, _) = setup(&["前端"]);
        projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        start_team(&conn, &project_id);
        let exec = assign_one(&conn, &project_id);
        apply_outcome(&conn, &exec.run_id, &ok_text("改了文件。\n受阻：git commit｜Permission denied")).unwrap();
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(instruction.status, "waiting_user", "成员报告的受阻不能自己换来高权限");
        assert_eq!(instructions::list_tasks(&conn, &instruction.id).unwrap()[0].status, "blocked");
        assert!(advance(&conn, &project_id).unwrap().is_empty());
    }

    /// 给运行写入可区分的模型值，返回期望的 model_info。
    fn tag_run(conn: &rusqlite::Connection, run_id: &str, tag: &str) -> Option<messages::ModelInfo> {
        let (requested, reported) = (format!("请求-{tag}"), format!("报告-{tag}"));
        conn.execute("UPDATE runs SET requested_model = ?1, reported_model = ?2 WHERE id = ?3", rusqlite::params![requested, reported, run_id]).unwrap();
        Some(messages::ModelInfo { requested_model: Some(requested), reported_model: Some(reported), run_status: Some("ok".into()) })
    }

    fn infos_of(conn: &rusqlite::Connection, project_id: &str, kind: &str) -> Vec<Option<messages::ModelInfo>> {
        messages::list(conn, project_id, None, 100).unwrap().into_iter().filter(|message| message.kind == kind).map(|message| message.model_info).collect()
    }

    #[test]
    fn member_messages_link_to_the_run_that_produced_them_and_others_do_not() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        // 讨论：组长发言与成员发言各链接到自己的运行。
        let leader = advance(&conn, &project_id).unwrap();
        let leader_info = tag_run(&conn, &leader[0].run_id, "组长讨论");
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&fence("先讨论。", r#"{"action":"discuss","to":["前端"],"topic":"校验"}"#))).unwrap();
        let members = advance(&conn, &project_id).unwrap();
        let member_info = tag_run(&conn, &members[0].run_id, "成员讨论");
        apply_outcome(&conn, &members[0].run_id, &ok_text("成员的看法")).unwrap();
        assert_eq!(infos_of(&conn, &project_id, "discussion"), vec![leader_info, member_info]);

        // 派工：决议消息与组长发言链接到本次组长运行；执行报告链接到执行运行。
        let leader = advance(&conn, &project_id).unwrap();
        let decide_info = tag_run(&conn, &leader[0].run_id, "组长派工");
        let assign = fence("开工。", r#"{"action":"assign","decision":"先做校验","tasks":[{"to":"前端","title":"校验","detail":"做校验"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        assert_eq!(infos_of(&conn, &project_id, "decision"), vec![decide_info.clone()]);
        let exec = advance(&conn, &project_id).unwrap();
        let exec_info = tag_run(&conn, &exec[0].run_id, "成员执行");
        apply_outcome(&conn, &exec[0].run_id, &ok_text("校验做完了")).unwrap();
        assert_eq!(infos_of(&conn, &project_id, "report"), vec![exec_info]);

        // 用户消息与系统消息不链接。
        for message in messages::list(&conn, &project_id, None, 100).unwrap() {
            if message.sender_type != "agent" {
                assert_eq!(message.model_info, None, "{} 消息不应链接运行", message.sender_type);
            }
        }
    }

    #[test]
    fn replayed_decision_links_to_the_leader_run_that_was_parked() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let parked_info = tag_run(&conn, &leader[0].run_id, "被暂存的组长回合");
        queue_user_text(&conn, &project_id, "不要派工").unwrap();
        let assign = fence("先派工。", r#"{"action":"assign","decision":"先做接口","tasks":[{"to":"前端","title":"接口","detail":"做接口"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        assert_eq!(infos_of(&conn, &project_id, "discussion"), vec![parked_info.clone()]);
        let review = advance(&conn, &project_id).unwrap();
        let review_info = tag_run(&conn, &review[0].run_id, "干预回合");
        apply_outcome(&conn, &review[0].run_id, &ok_text(&fence(
            "按原计划。",
            r#"{"action":"reply","disposition":"continue","message":"继续"}"#,
        ))).unwrap();
        // 重放出来的决议是被暂存那一回合的产物，不是干预回合的。
        assert_eq!(infos_of(&conn, &project_id, "decision"), vec![parked_info.clone()]);
        assert_eq!(infos_of(&conn, &project_id, "discussion"), vec![parked_info, review_info]);
    }

    #[test]
    fn the_31st_attempt_waits_and_a_failed_launch_keeps_the_reserved_count() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let specs = advance(&conn, &project_id).unwrap();
        fail_launch(&conn, &specs[0].run_id, "进程没有启动").unwrap();
        assert_eq!(turn_count(&conn, &project_id), 1);
        let status: String = conn.query_row("SELECT status FROM runs WHERE id = ?1", [&specs[0].run_id], |row| row.get(0)).unwrap();
        assert_eq!(status, "failed");
        let next = advance(&conn, &project_id).unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(turn_count(&conn, &project_id), 2);
        fail_launch(&conn, &next[0].run_id, "第二次也没有启动").unwrap();

        conn.execute("UPDATE instructions SET turn_count = 30 WHERE project_id = ?1", [&project_id]).unwrap();
        let stopped = advance(&conn, &project_id).unwrap();
        assert!(stopped.is_empty());
        let waiting = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(waiting.status, "waiting_user");
        assert_eq!(waiting.turn_count, 30);
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "waiting_user");

        let capped_notices = || -> Vec<String> {
            messages::list(&conn, &project_id, None, 50).unwrap().into_iter()
                .filter(|message| message.kind == "system" && message.content.contains("回合上限"))
                .map(|message| message.content).collect()
        };
        let notices = capped_notices();
        assert_eq!(notices.len(), 1, "到达上限只写一条系统消息：{notices:?}");
        assert!(notices[0].contains("放弃本条指令并发送新指令"), "{}", notices[0]);
        assert!(notices[0].contains("运行设置"), "{}", notices[0]);
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        assert_eq!(capped_notices().len(), 1, "重复调度不能重复写系统消息");

        let supplement = resume_instruction(&conn, &waiting.id, "supplement", Some("再补一句")).unwrap_err();
        assert!(supplement.to_string().contains("补充也不会增加额度"), "{supplement}");
        assert!(instructions::list_inputs(&conn, &waiting.id).unwrap().is_empty(), "被拒的补充不能留在队列里");
        assert_eq!(instructions::get(&conn, &waiting.id).unwrap().status, "waiting_user");
    }

    #[test]
    fn running_messages_queue_without_cancelling_the_current_run() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let specs = advance(&conn, &project_id).unwrap();
        queue_user_text(&conn, &project_id, "补充一句：先看错误文案").unwrap();
        queue_user_text(&conn, &project_id, "@前端 先把按钮文案改掉").unwrap();
        let status: String = conn.query_row("SELECT status FROM runs WHERE id = ?1", [&specs[0].run_id], |row| row.get(0)).unwrap();
        assert_eq!(status, "running");
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        let inputs = instructions::list_inputs(&conn, &specs[0].instruction_id).unwrap();
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0].kind, "supplement");
        assert_eq!(inputs[0].status, "queued");
        assert!(inputs[0].target_agent_id.is_none());
        assert_eq!(inputs[1].kind, "direct");
        assert_eq!(inputs[1].target_agent_id.as_deref(), Some(agents[1].id.as_str()));
    }

    #[test]
    fn boundary_handles_supplement_then_mention_before_resuming_the_batch() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("分两步。", r#"{"action":"assign","decision":"分两步做","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"},{"to":"前端","title":"第二步","detail":"做第二步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let first = advance(&conn, &project_id).unwrap();
        queue_user_text(&conn, &project_id, "补充：标题要短").unwrap();
        queue_user_text(&conn, &project_id, "@前端 先改按钮").unwrap();
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        apply_outcome(&conn, &first[0].run_id, &ok_text("第一步完成")).unwrap();

        let intervention = advance(&conn, &project_id).unwrap();
        assert_eq!(intervention.len(), 1);
        assert!(intervention[0].prompt.contains("标题要短"));
        let tasks = instructions::list_tasks(&conn, &first[0].instruction_id).unwrap();
        assert_eq!(tasks[1].status, "pending");
        assert_ne!(intervention[0].task_id.as_deref(), Some(tasks[1].id.as_str()));
        apply_outcome(&conn, &intervention[0].run_id, &ok_text(&fence(
            "先处理插话。",
            r#"{"action":"reply","disposition":"continue","message":"继续原任务"}"#,
        ))).unwrap();

        let mention = advance(&conn, &project_id).unwrap();
        assert_eq!(mention.len(), 1);
        assert_eq!(mention[0].agent_id, agents[1].id);
        assert_eq!(mention[0].mode, "execute");
        assert!(mention[0].task_id.is_none());
        assert!(mention[0].prompt.contains("先改按钮"));
        assert_eq!(instructions::get_task(&conn, &tasks[1].id).unwrap().status, "pending");
        apply_outcome(&conn, &mention[0].run_id, &ok_text("按钮已改")).unwrap();

        let after_mention = advance(&conn, &project_id).unwrap();
        assert!(after_mention[0].prompt.contains("按钮已改"));
        apply_outcome(&conn, &after_mention[0].run_id, &ok_text(&fence(
            "点名已经做完。",
            r#"{"action":"reply","disposition":"continue","message":"回到原批次"}"#,
        ))).unwrap();
        let second = advance(&conn, &project_id).unwrap();
        assert_eq!(second[0].task_id.as_deref(), Some(tasks[1].id.as_str()));
        assert!(second[0].prompt.contains("第二步"));
    }

    #[test]
    fn queued_input_stashes_the_leader_action_until_continue() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        queue_user_text(&conn, &project_id, "不要派工").unwrap();
        let assign = fence("先派工。", r#"{"action":"assign","decision":"先做接口","tasks":[{"to":"前端","title":"接口","detail":"做接口"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let parked = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(parked.phase, "intervention");
        assert!(instructions::list_tasks(&conn, &parked.id).unwrap().is_empty());
        let review = advance(&conn, &project_id).unwrap();
        assert!(review[0].prompt.contains("不要派工"));
        apply_outcome(&conn, &review[0].run_id, &ok_text(&fence(
            "按原计划。",
            r#"{"action":"reply","disposition":"continue","message":"继续"}"#,
        ))).unwrap();
        let restored = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(restored.phase, "execute");
        assert_eq!(instructions::list_tasks(&conn, &restored.id).unwrap().len(), 1);
    }

    fn discussion_with_queued_supplement(conn: &Connection, project_id: &str, mention: bool) -> TurnSpec {
        start_team(conn, project_id);
        let leader = advance(conn, project_id).unwrap().remove(0);
        apply_outcome(conn, &leader.run_id, &ok_text(&fence(
            "先讨论。", r#"{"action":"discuss","to":["前端"],"topic":"确认文件交付边界"}"#,
        ))).unwrap();
        let discussion = advance(conn, project_id).unwrap().remove(0);
        queue_user_text(conn, project_id, "补充：只写指定一行").unwrap();
        if mention {
            queue_user_text(conn, project_id, "@前端 只确认会核对字节，不要修改文件").unwrap();
        }
        apply_outcome(conn, &discussion.run_id, &ok_text("边界已确认")).unwrap();
        let intervention = advance(conn, project_id).unwrap().remove(0);
        assert_eq!(instructions::get(conn, &intervention.instruction_id).unwrap().resume_phase.as_deref(), Some("decide"));
        intervention
    }

    #[test]
    fn consecutive_interventions_replace_then_mention_executes_the_original_task() {
        let (conn, project_id, agents) = setup(&["前端"]);
        let intervention = discussion_with_queued_supplement(&conn, &project_id, true);
        apply_outcome(&conn, &intervention.run_id, &ok_text(&fence(
            "按补充条件派工。",
            r#"{"action":"assign","disposition":"replace","decision":"创建文件并自检","tasks":[{"to":"前端","title":"唯一交付任务","detail":"创建文件并核对字节"}]}"#,
        ))).unwrap();
        let tasks = instructions::list_tasks(&conn, &intervention.instruction_id).unwrap();
        assert_eq!(tasks.len(), 1);
        let task_id = tasks[0].id.clone();

        let mention = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(mention.agent_id, agents[1].id);
        assert!(mention.task_id.is_none());
        apply_outcome(&conn, &mention.run_id, &ok_text("会按字节核对，未修改文件")).unwrap();
        let after_mention = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &after_mention.run_id, &ok_text(&fence(
            "点名已处理，执行刚才的派工。",
            r#"{"action":"reply","disposition":"continue","message":"继续原任务"}"#,
        ))).unwrap();

        let execution = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(execution.task_id.as_deref(), Some(task_id.as_str()), "点名后必须执行已派工任务，不能回到裁定再次派工");
        assert_eq!(execution.mode, "execute");
        apply_outcome(&conn, &execution.run_id, &ok_text("文件已创建并核对")).unwrap();
        let review = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &review.run_id, &ok_text(&fence(
            "验收完成。", r#"{"action":"reply","message":"交付完成"}"#,
        ))).unwrap();
        let tasks = instructions::list_tasks(&conn, &intervention.instruction_id).unwrap();
        assert_eq!(tasks.len(), 1, "连续干预不能产生重复批次");
        assert_eq!(tasks[0].id, task_id);
        assert_eq!(tasks[0].status, "done");
        assert_eq!(instructions::get(&conn, &intervention.instruction_id).unwrap().status, "completed");
    }

    #[test]
    fn consecutive_interventions_replacement_does_not_pollute_later_review() {
        let (conn, project_id, _) = setup(&["前端"]);
        let intervention = discussion_with_queued_supplement(&conn, &project_id, false);
        apply_outcome(&conn, &intervention.run_id, &ok_text(&fence(
            "按补充条件派工。",
            r#"{"action":"assign","disposition":"replace","decision":"创建文件并自检","tasks":[{"to":"前端","title":"唯一交付任务","detail":"创建文件并核对字节"}]}"#,
        ))).unwrap();
        let execution = advance(&conn, &project_id).unwrap().remove(0);
        assert!(execution.task_id.is_some());
        queue_user_text(&conn, &project_id, "补充：验收时说明实际字节数").unwrap();
        apply_outcome(&conn, &execution.run_id, &ok_text("文件已创建并核对")).unwrap();
        let before_review = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &before_review.run_id, &ok_text(&fence(
            "补充已记录，接着验收。",
            r#"{"action":"reply","disposition":"continue","message":"继续验收"}"#,
        ))).unwrap();

        let restored = instructions::get(&conn, &intervention.instruction_id).unwrap();
        assert_eq!(restored.phase, "review", "替换批次的旧阶段不能污染任务完成后的验收边界");
        assert!(restored.resume_phase.is_none());
        let review = advance(&conn, &project_id).unwrap().remove(0);
        assert!(review.task_id.is_none());
        assert_eq!(instructions::list_tasks(&conn, &restored.id).unwrap().len(), 1);
    }

    #[test]
    fn consecutive_interventions_mention_keeps_a_stashed_assignment() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap().remove(0);
        queue_user_text(&conn, &project_id, "补充：只写指定文件").unwrap();
        queue_user_text(&conn, &project_id, "@前端 先确认边界").unwrap();
        apply_outcome(&conn, &leader.run_id, &ok_text(&fence(
            "创建指定文件。",
            r#"{"action":"assign","decision":"只写指定文件","tasks":[{"to":"前端","title":"创建文件","detail":"写入后自检"}]}"#,
        ))).unwrap();
        let intervention = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &intervention.run_id, &ok_text(&fence(
            "继续原派工。", r#"{"action":"reply","disposition":"continue","message":"继续"}"#,
        ))).unwrap();
        let mention = advance(&conn, &project_id).unwrap().remove(0);
        assert!(mention.task_id.is_none());
        assert!(instructions::list_tasks(&conn, &leader.instruction_id).unwrap().is_empty());
        let parked = instructions::get(&conn, &leader.instruction_id).unwrap();
        let snapshot = load_snapshot(&parked.context_snapshot_json).unwrap();
        assert_eq!(snapshot.stashed_run_id.as_deref(), Some(leader.run_id.as_str()));
        assert_eq!(snapshot.stashed_phase.as_deref(), Some("triage"));
        apply_outcome(&conn, &mention.run_id, &ok_text("边界已确认")).unwrap();
        let after_mention = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &after_mention.run_id, &ok_text(&fence(
            "点名完成，应用暂存派工。", r#"{"action":"reply","disposition":"continue","message":"继续"}"#,
        ))).unwrap();

        let restored = instructions::get(&conn, &leader.instruction_id).unwrap();
        assert_eq!(restored.phase, "execute");
        assert!(restored.resume_phase.is_none());
        let tasks = instructions::list_tasks(&conn, &restored.id).unwrap();
        assert_eq!(tasks.len(), 1, "暂存派工只应用一次");
        let decision_run_id: Option<String> = conn.query_row(
            "SELECT run_id FROM messages WHERE id = ?1", [tasks[0].instruction_message_id.unwrap()], |row| row.get(0),
        ).unwrap();
        assert_eq!(decision_run_id.as_deref(), Some(leader.run_id.as_str()));
        let execution = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(execution.task_id.as_deref(), Some(tasks[0].id.as_str()));
    }

    #[test]
    fn consecutive_interventions_mention_keeps_a_stashed_review_reply() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let execution = assign_one(&conn, &project_id);
        apply_outcome(&conn, &execution.run_id, &ok_text("任务完成")).unwrap();
        let review = advance(&conn, &project_id).unwrap().remove(0);
        queue_user_text(&conn, &project_id, "@前端 只确认没有遗留文件").unwrap();
        apply_outcome(&conn, &review.run_id, &ok_text(&fence(
            "文件已核验，交付完成。", r#"{"action":"reply","message":"交付完成"}"#,
        ))).unwrap();
        let mention = advance(&conn, &project_id).unwrap().remove(0);
        assert!(mention.task_id.is_none());
        let parked = instructions::get(&conn, &review.instruction_id).unwrap();
        assert_eq!(load_snapshot(&parked.context_snapshot_json).unwrap().stashed_phase.as_deref(), Some("review"));
        apply_outcome(&conn, &mention.run_id, &ok_text("没有遗留文件")).unwrap();
        let intervention = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &intervention.run_id, &ok_text(&fence(
            "确认无遗留，继续交付。", r#"{"action":"reply","disposition":"continue","message":"继续"}"#,
        ))).unwrap();

        let completed = instructions::get(&conn, &review.instruction_id).unwrap();
        assert_eq!(completed.status, "completed");
        assert!(completed.resume_phase.is_none());
        assert_eq!(instructions::list_tasks(&conn, &completed.id).unwrap().len(), 1);
        assert!(advance(&conn, &project_id).unwrap().is_empty(), "暂存验收答复应直接收尾，不再执行或另起组长回合");
    }

    #[test]
    fn stop_cancels_generation_tasks_and_queue() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("分两步。", r#"{"action":"assign","decision":"分两步做","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"},{"to":"前端","title":"第二步","detail":"做第二步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let first = advance(&conn, &project_id).unwrap();
        queue_user_text(&conn, &project_id, "先别继续").unwrap();
        let stopped = stop_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(stopped.status, "waiting_user");
        assert!(stopped.wait_reason.unwrap_or_default().contains("部分文件"));
        let tasks = instructions::list_tasks(&conn, &stopped.id).unwrap();
        assert_eq!(tasks[0].status, "cancelled");
        assert_eq!(tasks[1].status, "cancelled");
        assert!(instructions::list_inputs(&conn, &stopped.id).unwrap().iter().all(|input| input.status == "cancelled"));
        let run_status: String = conn.query_row("SELECT status FROM runs WHERE id = ?1", [&first[0].run_id], |row| row.get(0)).unwrap();
        assert_eq!(run_status, "cancelled");
        assert!(apply_outcome(&conn, &first[0].run_id, &ok_text("迟到的完成")).is_err());
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "waiting_user");
        let systems = messages::list(&conn, &project_id, None, 20).unwrap();
        assert!(systems.iter().any(|message| message.kind == "system" && message.content.contains("部分文件")));
        let _ = agents;
    }

    #[test]
    fn waiting_message_abandons_the_old_instruction_with_the_new_one() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let old = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        conn.execute("UPDATE instructions SET status = 'waiting_user' WHERE id = ?1", [&old.id]).unwrap();
        conn.execute(
            "INSERT INTO instruction_inputs (id, instruction_id, message_id, kind, status, created_at) VALUES ('queued-old', ?1, ?2, 'supplement', 'queued', 1)",
            rusqlite::params![old.id, old.source_message_id],
        ).unwrap();
        let new = begin_user_instruction(&conn, &project_id, "重新做登录校验").unwrap();
        assert_eq!(instructions::get(&conn, &old.id).unwrap().status, "abandoned");
        assert_eq!(new.status, "running");
        assert_eq!(new.kind, "team");
        assert_eq!(new.phase, "triage");
        assert_ne!(new.id, old.id);
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().id, new.id);
        let queued: String = conn.query_row("SELECT status FROM instruction_inputs WHERE id = 'queued-old'", [], |row| row.get(0)).unwrap();
        assert_eq!(queued, "cancelled");
        assert!(begin_user_instruction(&conn, &project_id, "不该再开一条").is_err());
        assert_eq!(instructions::get(&conn, &new.id).unwrap().status, "running");
    }

    #[test]
    fn resume_retries_replayable_phase_and_supplement_or_abandon() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        fail_launch(&conn, &first[0].run_id, "进程没有启动").unwrap();
        stop_instruction(&conn, &project_id).unwrap();
        let waiting = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        let turns = waiting.turn_count;
        assert_eq!(waiting.phase, "triage");
        let retried = resume_instruction(&conn, &waiting.id, "retry", None).unwrap();
        assert_eq!(retried.status, "running");
        assert_eq!(retried.turn_count, turns);
        assert_eq!(retried.discuss_rounds, waiting.discuss_rounds);
        conn.execute("UPDATE instructions SET status = 'waiting_user', turn_count = 30 WHERE id = ?1", [&waiting.id]).unwrap();
        let capped = resume_instruction(&conn, &waiting.id, "retry", None).unwrap_err();
        assert!(capped.to_string().contains("30") || capped.to_string().contains("重试"));
        let capped_supplement = resume_instruction(&conn, &waiting.id, "supplement", Some("继续")).unwrap_err();
        assert!(capped_supplement.to_string().contains("回合上限"), "{capped_supplement}");
        assert_eq!(instructions::get(&conn, &waiting.id).unwrap().turn_count, 30);
        assert_eq!(instructions::get(&conn, &waiting.id).unwrap().status, "waiting_user");

        conn.execute("UPDATE instructions SET phase = 'execute', status = 'waiting_user', turn_count = 4 WHERE id = ?1", [&waiting.id]).unwrap();
        instructions::insert_batch(&conn, &waiting.id, Some(&agents[0].id), "旧决议", &[
            NewTask { assignee_agent_id: agents[1].id.clone(), title: "已失败".into(), detail: "细节".into(), replaces_task_id: None },
            NewTask { assignee_agent_id: agents[1].id.clone(), title: "被取消".into(), detail: "细节".into(), replaces_task_id: None },
        ]).unwrap();
        let tasks = instructions::list_tasks(&conn, &waiting.id).unwrap();
        conn.execute("UPDATE tasks SET status = 'failed' WHERE id = ?1", [&tasks[0].id]).unwrap();
        conn.execute("UPDATE tasks SET status = 'cancelled' WHERE id = ?1", [&tasks[1].id]).unwrap();
        assert!(resume_instruction(&conn, &waiting.id, "retry", None).is_err());
        assert!(resume_instruction(&conn, &waiting.id, "supplement", Some("   ")).is_err());
        let supplemented = resume_instruction(&conn, &waiting.id, "supplement", Some("改用别的方案")).unwrap();
        assert_eq!(supplemented.status, "running");
        assert_eq!(supplemented.phase, "intervention");
        assert_eq!(supplemented.turn_count, 4);
        assert_eq!(instructions::get_task(&conn, &tasks[0].id).unwrap().status, "failed");
        assert_eq!(instructions::get_task(&conn, &tasks[1].id).unwrap().status, "cancelled");
        let prompt = advance(&conn, &project_id).unwrap();
        assert!(prompt[0].prompt.contains("改用别的方案"));

        conn.execute("UPDATE instructions SET status = 'waiting_user' WHERE id = ?1", [&waiting.id]).unwrap();
        let abandoned = resume_instruction(&conn, &waiting.id, "abandon", None).unwrap();
        assert_eq!(abandoned.status, "abandoned");
        assert!(instructions::active_instruction(&conn, &project_id).unwrap().is_none());
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "idle");
        assert_eq!(instructions::get_task(&conn, &tasks[1].id).unwrap().status, "cancelled");
    }

    #[test]
    fn idle_direct_completes_without_the_leader() {
        let (conn, project_id, agents) = setup(&["前端"]);
        let message = messages::insert(&conn, &project_id, "user", None, "chat", "@前端 改按钮文案").unwrap();
        let instruction = open_direct_instruction(&conn, &project_id, message.id, &agents[1].id).unwrap();
        assert_eq!(instruction.kind, "direct");
        assert_eq!(instruction.phase, "direct");
        assert_eq!(instruction.target_agent_id.as_deref(), Some(agents[1].id.as_str()));
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        let runs: i64 = conn.query_row("SELECT COUNT(*) FROM runs", [], |row| row.get(0)).unwrap();
        assert_eq!(runs, 0);
        finish_direct_instruction(&conn, &instruction.id, true).unwrap();
        assert_eq!(instructions::get(&conn, &instruction.id).unwrap().status, "completed");
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "idle");
        assert!(instructions::active_instruction(&conn, &project_id).unwrap().is_none());
    }
    #[test]
    fn team_turn_usage_is_stored_and_serves_as_the_next_baseline() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let specs = advance(&conn, &project_id).unwrap();
        let mut outcome = ok_text(&fence("直接答复。", r#"{"action":"reply","message":"可以"}"#));
        outcome.usage = Some(crate::adapters::Usage {
            input_tokens: Some(12), output_tokens: Some(3),
            raw_usage: Some(serde_json::json!({"input_tokens": 12, "output_tokens": 3})),
            ..Default::default()
        });
        apply_outcome(&conn, &specs[0].run_id, &outcome).unwrap();
        let run = crate::store::runs::get(&conn, &specs[0].run_id).unwrap();
        let stored: serde_json::Value = serde_json::from_str(run.usage_json.as_deref().expect("团队回合应保存用量")).unwrap();
        assert_eq!(stored["inputTokens"], 12);
        assert_eq!(stored["outputTokens"], 3);
        assert!(stored["costUsd"].is_null());
        let baseline = crate::store::runs::latest_usage(&conn, &agents[0].id, "session").unwrap().unwrap();
        assert_eq!(baseline["rawUsage"]["output_tokens"], 3);
    }

    #[test]
    fn team_turn_without_usage_leaves_the_column_empty() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let specs = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &specs[0].run_id, &ok_text(&fence("直接答复。", r#"{"action":"reply","message":"可以"}"#))).unwrap();
        assert_eq!(crate::store::runs::get(&conn, &specs[0].run_id).unwrap().usage_json, None);
    }

    fn next_team(conn: &rusqlite::Connection, project_id: &str, text: &str) {
        let message = messages::insert(conn, project_id, "user", None, "instruction", text).unwrap();
        instructions::insert_instruction(conn, project_id, message.id, "team", None, "triage").unwrap();
    }

    #[test]
    fn failed_turn_keeps_the_cursor_and_success_uses_the_prompt_bound() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("派工。", r#"{"action":"assign","decision":"做一步","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let first = advance(&conn, &project_id).unwrap();
        let before = agents::get(&conn, &agents[1].id).unwrap().last_seen_message_id;
        apply_outcome(&conn, &first[0].run_id, &failed_text("做到一半")).unwrap();
        let member = agents::get(&conn, &agents[1].id).unwrap();
        assert_eq!(member.last_seen_message_id, before, "失败回合不推进游标");
        assert_eq!(member.session_id.as_deref(), Some("session"), "已经建立的会话仍要记住");

        let review = advance(&conn, &project_id).unwrap();
        let task_id = instructions::list_tasks(&conn, &first[0].instruction_id).unwrap()[0].id.clone();
        let rework = format!(r#"{{"action":"rework","task_id":"{task_id}","feedback":"重做"}}"#);
        apply_outcome(&conn, &review[0].run_id, &ok_text(&fence("打回。", &rework))).unwrap();
        let again = advance(&conn, &project_id).unwrap();
        let late = messages::insert(&conn, &project_id, "user", None, "chat", "回合进行中才到的消息").unwrap();
        apply_outcome(&conn, &again[0].run_id, &ok_text("做完了")).unwrap();
        let cursor = agents::get(&conn, &agents[1].id).unwrap().last_seen_message_id.unwrap();
        assert_eq!(cursor, again[0].message_bound, "游标取构建提示词时的上界");
        assert!(cursor < late.id, "回合进行中到达的消息留给下一回合");
    }

    #[test]
    fn edited_persona_reaches_an_existing_session_and_mid_run_edits_stay_pending() {
        let (conn, project_id, agents) = setup(&["前端"]);
        let reply = || ok_text(&fence("直接答复。", r#"{"action":"reply","message":"可以"}"#));
        let edit = |text: &str| agents::update(&conn, &agents[0].id, &NewAgent {
            name: "组长".into(), role: "管理".into(), persona: PERSONA.replace("本人风格", text),
            cli: "claude".into(), model: None, is_leader: true, reasoning_effort: None, execution_permission: None,
        }).unwrap();
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        assert!(first[0].prompt.contains("# 本人完整人设"), "首个回合用开场");
        apply_outcome(&conn, &first[0].run_id, &reply()).unwrap();
        assert!(!agents::get(&conn, &agents[0].id).unwrap().persona_dirty);

        edit("先问清楚再动手");
        next_team(&conn, &project_id, "第二条指令");
        let second = advance(&conn, &project_id).unwrap();
        assert!(second[0].prompt.contains("已更新的人设") && second[0].prompt.contains("先问清楚再动手"));
        assert!(!second[0].prompt.contains("# 本人完整人设"), "已有会话不重发开场");
        edit("回合进行中又改了一次");
        apply_outcome(&conn, &second[0].run_id, &reply()).unwrap();
        assert!(agents::get(&conn, &agents[0].id).unwrap().persona_dirty, "回合进行中的修改不能被这次回合确认掉");

        next_team(&conn, &project_id, "第三条指令");
        let third = advance(&conn, &project_id).unwrap();
        assert!(third[0].prompt.contains("回合进行中又改了一次"));
        apply_outcome(&conn, &third[0].run_id, &reply()).unwrap();
        assert!(!agents::get(&conn, &agents[0].id).unwrap().persona_dirty);
        next_team(&conn, &project_id, "第四条指令");
        assert!(!advance(&conn, &project_id).unwrap()[0].prompt.contains("已更新的人设"), "送达之后不再重复");
    }

    #[test]
    fn prompts_carry_only_messages_after_the_agents_cursor() {
        let (conn, project_id, agents) = setup(&["前端"]);
        messages::insert(&conn, &project_id, "user", None, "chat", "很早的旧消息").unwrap();
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        assert!(first[0].prompt.contains("很早的旧消息"), "游标为空的首个回合能看到历史");
        apply_outcome(&conn, &first[0].run_id, &ok_text(&fence("直接答复。", r#"{"action":"reply","message":"可以"}"#))).unwrap();

        messages::insert(&conn, &project_id, "user", None, "chat", "两条指令之间的新消息").unwrap();
        next_team(&conn, &project_id, "第二条指令");
        let second = advance(&conn, &project_id).unwrap();
        assert!(second[0].prompt.contains("第二条指令"));
        assert!(second[0].prompt.contains("两条指令之间的新消息"));
        assert!(!second[0].prompt.contains("很早的旧消息"), "读过的消息不重复灌入");
        assert!(!second[0].prompt.contains("给登录加上校验"), "上一条指令的原文也已经读过");
        assert!(!second[0].prompt.contains("直接答复。"), "本人发的消息不回灌");

        // 另一位成员还没有参与过，游标为空：第一次参与时看到全部未读，不受组长游标影响。
        let discuss = fence("讨论一下。", r#"{"action":"discuss","to":["前端"],"topic":"怎么做"}"#);
        apply_outcome(&conn, &second[0].run_id, &ok_text(&discuss)).unwrap();
        let member = advance(&conn, &project_id).unwrap();
        assert_eq!(member[0].agent_id, agents[1].id);
        assert!(member[0].prompt.contains("很早的旧消息") && member[0].prompt.contains("讨论一下。"));
    }

    #[test]
    fn unread_is_capped_to_the_newest_two_hundred() {
        let (conn, project_id, agents) = setup(&["前端"]);
        for index in 0..205 {
            messages::insert(&conn, &project_id, "user", None, "chat", &format!("消息{index:03}")).unwrap();
        }
        let bound: i64 = conn.query_row("SELECT MAX(id) FROM messages", [], |row| row.get(0)).unwrap();
        let unread = unread_for(&conn, &project_id, &agents[0], bound).unwrap();
        assert_eq!(unread.len(), 200);
        assert_eq!(unread[0].content, "消息005");
        assert_eq!(unread[199].content, "消息204");
        assert!(unread.windows(2).all(|pair| pair[0].id < pair[1].id));
        assert!(unread_for(&conn, &project_id, &agents[0], 0).unwrap().is_empty());
    }

    #[test]
    fn protocol_error_is_sent_back_once_and_a_corrected_reply_proceeds() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &first[0].run_id, &ok_text("我觉得可以直接做，但忘了写指令块")).unwrap();
        let active = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!((active.status.as_str(), active.phase.as_str(), active.turn_count), ("running", "triage", 1));
        let (status, error): (String, String) = conn.query_row("SELECT status, error FROM runs WHERE id = ?1", [&first[0].run_id], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(status, "failed");
        assert!(error.starts_with("自动补救：协议错误："), "{error}");
        assert!(messages::list(&conn, &project_id, None, 20).unwrap().iter().all(|m| !m.content.contains("忘了写指令块")), "第一次出错的原文不进群聊");

        let retry = advance(&conn, &project_id).unwrap();
        assert_eq!(retry.len(), 1);
        assert_eq!(turn_count(&conn, &project_id), 1, "协议纠错不占回合额度");
        assert!(retry[0].prompt.contains("# 协议纠错") && retry[0].prompt.contains(error.trim_start_matches("自动补救：协议错误：")));
        apply_outcome(&conn, &retry[0].run_id, &ok_text(&fence("补上了。", r#"{"action":"reply","message":"可以"}"#))).unwrap();
        assert!(instructions::active_instruction(&conn, &project_id).unwrap().is_none());

        // 下一条指令重新有一次纠错额度。
        next_team(&conn, &project_id, "第二条指令");
        let again = advance(&conn, &project_id).unwrap();
        assert!(!again[0].prompt.contains("# 协议纠错"));
        apply_outcome(&conn, &again[0].run_id, &ok_text("又忘了")).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().status, "running");
    }

    #[test]
    fn protocol_correction_budget_is_separate_and_capped_per_instruction() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let instruction = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        // 占满 3 次纠错额度，再补一条成功运行，让下一次调度按普通回合处理。
        for index in 0..PROTOCOL_CORRECTIONS_PER_INSTRUCTION {
            conn.execute(
                "INSERT INTO runs (id, agent_id, mode, command, started_at, ended_at, status, error, instruction_id) \
                 VALUES (?1, ?2, 'discuss', '{}', 1, 2, 'failed', ?3, ?4)",
                params![format!("remedy-{index}"), agents[0].id, format!("{PROTOCOL_REMEDY}额度"), instruction.id],
            ).unwrap();
        }
        conn.execute(
            "INSERT INTO runs (id, agent_id, mode, command, started_at, ended_at, status, instruction_id) \
             VALUES ('last-ok', ?1, 'discuss', '{}', 3, 4, 'ok', ?2)",
            params![agents[0].id, instruction.id],
        ).unwrap();
        let run = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &run.run_id, &ok_text("又忘了协议")).unwrap();
        let waiting = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(waiting.status, "waiting_user");
        assert!(waiting.wait_reason.as_deref().unwrap().contains("协议错误"), "{:?}", waiting.wait_reason);
        let stored = crate::store::runs::get(&conn, &run.run_id).unwrap();
        assert!(stored.error.unwrap().starts_with("协议错误："), "额度用完后不再标记为可纠错");
        assert!(messages::list(&conn, &project_id, None, 20).unwrap().iter()
            .any(|message| message.content.contains("协议纠错额度已用完")));
        assert!(advance(&conn, &project_id).unwrap().is_empty());
    }

    #[test]
    fn second_protocol_error_shows_the_raw_text_and_waits_for_the_user() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &first[0].run_id, &ok_text("第一次没有指令块")).unwrap();
        let retry = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &retry[0].run_id, &ok_text("第二次还是没有指令块")).unwrap();
        let waiting = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(waiting.status, "waiting_user");
        assert!(waiting.wait_reason.unwrap_or_default().contains("协议"));
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "waiting_user");
        let stored = messages::list(&conn, &project_id, None, 20).unwrap();
        assert!(stored.iter().any(|m| m.sender_agent_id.as_deref() == Some(agents[0].id.as_str()) && m.content == "第二次还是没有指令块"), "重发后仍错，原文作为普通发言展示");
        assert!(stored.iter().any(|m| m.kind == "system" && m.content.contains("重发后仍然不符合指令协议")));
        assert!(advance(&conn, &project_id).unwrap().is_empty());

        // 用户点重试是新的逻辑回合，重新有一次纠错额度。
        let retried = resume_instruction(&conn, &waiting.id, "retry", None).unwrap();
        assert_eq!(retried.status, "running");
        let manual = advance(&conn, &project_id).unwrap();
        assert!(!manual[0].prompt.contains("# 协议纠错"));
        apply_outcome(&conn, &manual[0].run_id, &ok_text("第三次没有指令块")).unwrap();
        assert_eq!(instructions::get(&conn, &waiting.id).unwrap().status, "running");
    }

    #[test]
    fn failed_discussion_member_is_recorded_as_silent_and_the_round_continues() {
        let (conn, project_id, agents) = setup(&["前端", "测试"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&fence("讨论一下。", r#"{"action":"discuss","to":["前端","测试"],"topic":"登录校验"}"#))).unwrap();
        let members = advance(&conn, &project_id).unwrap();
        assert_eq!(members.len(), 2);
        apply_outcome(&conn, &members[0].run_id, &failed_text("说到一半")).unwrap();
        let active = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!(active.status, "running", "一个成员失败不让整条指令停下");
        assert_eq!(active.phase, "discuss", "还有成员没说完");
        let stored = messages::list(&conn, &project_id, None, 20).unwrap();
        assert!(stored.iter().any(|m| m.kind == "system" && m.content.contains("前端 本轮未发言") && m.content.contains("执行失败")));
        assert!(stored.iter().all(|m| m.content != "说到一半"), "半截输出不当成发言");
        assert_eq!(agents::get(&conn, &agents[1].id).unwrap().last_seen_message_id.unwrap_or(0), 0, "失败不推进游标");

        apply_outcome(&conn, &members[1].run_id, &ok_text("我的看法")).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "decide");
        let decide = advance(&conn, &project_id).unwrap();
        assert_eq!(decide[0].agent_id, agents[0].id);
        assert!(decide[0].prompt.contains("前端 本轮未发言") && decide[0].prompt.contains("我的看法"));
    }

    #[test]
    fn a_round_where_everyone_fails_still_goes_to_the_leader() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&fence("讨论一下。", r#"{"action":"discuss","to":["前端"],"topic":"登录校验"}"#))).unwrap();
        let members = advance(&conn, &project_id).unwrap();
        let mut timeout = failed_text("");
        timeout.status = "timeout".into();
        timeout.error = Some("CLI 长时间没有输出，已停止".into());
        apply_outcome(&conn, &members[0].run_id, &timeout).unwrap();
        let active = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert_eq!((active.status.as_str(), active.phase.as_str()), ("running", "decide"));
        assert!(advance(&conn, &project_id).unwrap()[0].prompt.contains("前端 本轮未发言：CLI 长时间没有输出"));
    }

    #[test]
    fn timed_out_leader_keeps_timeout_and_waits_without_advancing_the_cursor() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap().remove(0);
        let cursor = agents::get(&conn, &agents[0].id).unwrap().last_seen_message_id;
        let outcome = timed_out_text("");

        apply_outcome(&conn, &leader.run_id, &outcome).unwrap();

        let run = crate::store::runs::get(&conn, &leader.run_id).unwrap();
        assert_eq!(run.status, "timeout", "组长的回合超时不能改写成普通失败");
        assert_eq!(run.error, outcome.error);
        assert_eq!(run.exit_code, None);
        let waiting = instructions::get(&conn, &leader.instruction_id).unwrap();
        assert_eq!(waiting.status, "waiting_user");
        assert_eq!(waiting.wait_reason, outcome.error);
        assert!(advance(&conn, &project_id).unwrap().is_empty());
        assert_eq!(agents::get(&conn, &agents[0].id).unwrap().last_seen_message_id, cursor);
    }

    #[test]
    fn timed_out_discussion_member_keeps_timeout_while_other_members_continue() {
        let (conn, project_id, agents) = setup(&["前端", "测试"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &leader.run_id, &ok_text(&fence(
            "先讨论。", r#"{"action":"discuss","to":["前端","测试"],"topic":"登录校验"}"#,
        ))).unwrap();
        let members = advance(&conn, &project_id).unwrap();
        let cursor = agents::get(&conn, &agents[1].id).unwrap().last_seen_message_id;
        let outcome = timed_out_text("未完成的讨论");

        apply_outcome(&conn, &members[0].run_id, &outcome).unwrap();

        let run = crate::store::runs::get(&conn, &members[0].run_id).unwrap();
        assert_eq!(run.status, "timeout", "讨论超时仍是超时，不能丢掉终态事实");
        assert_eq!(run.error, outcome.error);
        assert_eq!(crate::store::runs::get(&conn, &members[1].run_id).unwrap().status, "running");
        let current = instructions::get(&conn, &leader.instruction_id).unwrap();
        assert_eq!((current.status.as_str(), current.phase.as_str()), ("running", "discuss"));
        assert_eq!(agents::get(&conn, &agents[1].id).unwrap().last_seen_message_id, cursor);
        let stored = messages::list(&conn, &project_id, None, 50).unwrap();
        assert!(stored.iter().any(|message| message.kind == "system" && message.content.contains("前端 本轮未发言：回合超过总时长")));
        assert!(stored.iter().all(|message| message.content != "未完成的讨论"));

        apply_outcome(&conn, &members[1].run_id, &ok_text("测试的看法")).unwrap();
        assert_eq!(instructions::get(&conn, &leader.instruction_id).unwrap().phase, "decide");
    }

    #[test]
    fn timed_out_execution_keeps_timeout_and_fails_the_task_without_replaying_it() {
        let (conn, project_id, _) = setup(&["前端"]);
        projects::set_elevation_allowed(&conn, &project_id, true).unwrap();
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap().remove(0);
        apply_outcome(&conn, &leader.run_id, &ok_text(&fence(
            "分两步。", r#"{"action":"assign","decision":"分两步做","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"},{"to":"前端","title":"第二步","detail":"做第二步"}]}"#,
        ))).unwrap();
        let executing = advance(&conn, &project_id).unwrap().remove(0);
        let mut outcome = timed_out_text("第一步已有部分改动");
        outcome.denial = Some(crate::adapters::Denial {
            tool: "terminal".into(), detail: "权限不足".into(), source: crate::adapters::DenialSource::Adapter,
        });

        apply_outcome(&conn, &executing.run_id, &outcome).unwrap();

        let run = crate::store::runs::get(&conn, &executing.run_id).unwrap();
        assert_eq!(run.status, "timeout", "任务失败与回合超时必须分别记录");
        assert_eq!(run.error, outcome.error);
        let tasks = instructions::list_tasks(&conn, &executing.instruction_id).unwrap();
        assert_eq!(tasks[0].status, "failed");
        assert_eq!(tasks[1].status, "cancelled");
        let report = messages::get(&conn, tasks[0].report_message_id.unwrap()).unwrap();
        assert_eq!(report.content, "第一步已有部分改动");
        assert_eq!(report.model_info.unwrap().run_status.as_deref(), Some("timeout"));
        assert!(apply_outcome(&conn, &executing.run_id, &ok_text("迟到的完成")).is_err());
        assert_eq!(crate::store::runs::get(&conn, &executing.run_id).unwrap().status, "timeout");
        assert_eq!(instructions::get_task(&conn, &tasks[0].id).unwrap().status, "failed");
        let review = advance(&conn, &project_id).unwrap();
        assert_eq!(review.len(), 1);
        assert_eq!(review[0].mode, "discuss");
        assert!(review[0].task_id.is_none());
        assert!(review[0].prompt.contains("第一步已有部分改动"));
    }

    #[test]
    fn timed_out_queued_mention_keeps_timeout_and_returns_to_intervention() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let executing = assign_one(&conn, &project_id);
        queue_user_text(&conn, &project_id, "@前端 先检查按钮").unwrap();
        apply_outcome(&conn, &executing.run_id, &ok_text("原任务已完成")).unwrap();
        let mention = advance(&conn, &project_id).unwrap().remove(0);
        assert_eq!(mention.mode, "execute");
        assert_eq!(mention.agent_id, agents[1].id);
        assert!(mention.task_id.is_none());
        let outcome = timed_out_text("点名检查尚未完成");

        apply_outcome(&conn, &mention.run_id, &outcome).unwrap();

        let run = crate::store::runs::get(&conn, &mention.run_id).unwrap();
        assert_eq!(run.status, "timeout", "团队中的点名回合也必须保留超时状态");
        assert_eq!(run.error, outcome.error);
        let current = instructions::get(&conn, &mention.instruction_id).unwrap();
        assert_eq!((current.status.as_str(), current.phase.as_str()), ("running", "intervention"));
        let report = messages::list(&conn, &project_id, None, 50).unwrap().into_iter()
            .find(|message| message.content == "点名检查尚未完成").unwrap();
        assert_eq!(report.model_info.unwrap().run_status.as_deref(), Some("timeout"));
        let follow = advance(&conn, &project_id).unwrap();
        assert_eq!(follow.len(), 1);
        assert_eq!(follow[0].agent_id, agents[0].id);
        assert!(follow[0].prompt.contains("点名检查尚未完成"));
    }

    #[test]
    fn timed_out_result_cannot_overwrite_a_stopped_or_interrupted_run() {
        for status in ["cancelled", "interrupted"] {
            let (conn, project_id, _) = setup(&["前端"]);
            start_team(&conn, &project_id);
            let executing = assign_one(&conn, &project_id);
            if status == "cancelled" {
                stop_instruction(&conn, &project_id).unwrap();
            } else {
                crate::store::runs::finish(&conn, &executing.run_id, status, None, None, Some("应用被中断")).unwrap();
            }
            let before = crate::store::runs::get(&conn, &executing.run_id).unwrap();

            assert!(apply_outcome(&conn, &executing.run_id, &timed_out_text("迟到的超时结果")).is_err());

            assert_eq!(crate::store::runs::get(&conn, &executing.run_id).unwrap(), before);
            assert!(messages::list(&conn, &project_id, None, 50).unwrap().iter()
                .all(|message| message.content != "迟到的超时结果"));
        }
    }

    fn dead_session(session: &str) -> RunOutcome {
        RunOutcome {
            status: "failed".into(), session_id: Some(session.into()), final_text: String::new(),
            partial_text: String::new(), usage: None, exit_code: Some(1),
            error: Some(format!("No conversation found with session ID: {session}")),
            tool_seen: false, cleanup_complete: true, denial: None,
        }
    }

    #[test]
    fn dead_session_is_rebuilt_once_with_a_fresh_opening() {
        let (conn, project_id, agents) = setup(&["前端"]);
        agents::set_session(&conn, &agents[0].id, Some("old-session")).unwrap();
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        assert!(!first[0].prompt.contains("# 本人完整人设"), "已有会话的回合不带开场");

        let rebuilt = rebuild_turn(&conn, &first[0].run_id, &dead_session("old-session")).unwrap().expect("应当重建");
        assert_eq!(rebuilt.agent_id, agents[0].id);
        assert_eq!((rebuilt.mode.as_str(), rebuilt.task_id.as_deref()), ("discuss", None));
        assert_ne!(rebuilt.run_id, first[0].run_id);
        assert!(rebuilt.prompt.contains("# 本人完整人设") && rebuilt.prompt.contains("# 恢复包") && rebuilt.prompt.contains("组长研判"));
        assert_eq!(agents::get(&conn, &agents[0].id).unwrap().session_id, None);
        assert_eq!(turn_count(&conn, &project_id), 2, "重建的回合计入回合总数");
        let (status, error): (String, String) = conn.query_row("SELECT status, error FROM runs WHERE id = ?1", [&first[0].run_id], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        assert_eq!(status, "failed");
        assert!(error.starts_with("自动补救："), "{error}");

        // 同一逻辑回合只补救一次：再失败就按普通失败处理，协议出错也不再重发。
        assert!(rebuild_turn(&conn, &rebuilt.run_id, &dead_session("old-session")).unwrap().is_none());
        apply_outcome(&conn, &rebuilt.run_id, &ok_text("重建之后忘了指令块")).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().status, "waiting_user");
    }

    #[test]
    fn rebuild_keeps_the_running_task_and_refuses_ordinary_failures() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("派工。", r#"{"action":"assign","decision":"做一步","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        agents::set_session(&conn, &agents[1].id, Some("member-session")).unwrap();
        let first = advance(&conn, &project_id).unwrap();
        let task_id = first[0].task_id.clone().unwrap();

        let mut wrote = dead_session("member-session");
        wrote.tool_seen = true;
        assert!(rebuild_turn(&conn, &first[0].run_id, &wrote).unwrap().is_none(), "有过工具调用就不重建");
        let mut other = dead_session("member-session");
        other.error = Some("模型不存在".into());
        assert!(rebuild_turn(&conn, &first[0].run_id, &other).unwrap().is_none(), "不是会话错误就不重建");
        assert!(rebuild_turn(&conn, &first[0].run_id, &ok_text("成功")).unwrap().is_none());

        let rebuilt = rebuild_turn(&conn, &first[0].run_id, &dead_session("member-session")).unwrap().expect("应当重建");
        assert_eq!((rebuilt.mode.as_str(), rebuilt.task_id.as_deref()), ("execute", Some(task_id.as_str())));
        assert!(rebuilt.prompt.contains("第一步") && rebuilt.prompt.contains("# 恢复包"));
        assert_eq!(instructions::get_task(&conn, &task_id).unwrap().status, "running", "任务没有被重复创建或改状态");
        apply_outcome(&conn, &rebuilt.run_id, &ok_text("第一步完成")).unwrap();
        assert_eq!(instructions::get_task(&conn, &task_id).unwrap().status, "done");
        assert!(rebuild_turn(&conn, &rebuilt.run_id, &dead_session("member-session")).unwrap().is_none(), "已结束的 run 不重建");
    }

    #[test]
    fn fail_launch_reverts_running_task_to_pending() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("派工。", r#"{"action":"assign","decision":"做一步","tasks":[{"to":"前端","title":"第一步","detail":"做第一步"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let exec = advance(&conn, &project_id).unwrap();
        let task_id = exec[0].task_id.clone().unwrap();
        assert_eq!(instructions::get_task(&conn, &task_id).unwrap().status, "running");

        fail_launch(&conn, &exec[0].run_id, "CLI 不可用").unwrap();
        assert_eq!(crate::store::runs::get(&conn, &exec[0].run_id).unwrap().status, "failed");
        assert_eq!(instructions::get_task(&conn, &task_id).unwrap().status, "pending", "未真正启动的任务应退回 pending");
    }

    #[test]
    fn rebuild_turn_preserves_elevation_and_prompt_section() {
        let (conn, project_id, agents) = setup(&["前端"]);
        // 把成员改成 codex（isolated_elevation 为 false，会沿用旧会话，可触发死会话重建）
        conn.execute("UPDATE agents SET cli = 'codex', session_id = 'codex-thread-1' WHERE id = ?1", [&agents[1].id]).unwrap();
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("派工。", r#"{"action":"assign","decision":"写文件","tasks":[{"to":"前端","title":"写配置","detail":"写入配置"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let first = advance(&conn, &project_id).unwrap();
        let task_id = first[0].task_id.clone().unwrap();
        // 首次受阻并等待授权
        let mut denied = ok_text("写入被沙箱拒绝");
        denied.denial = Some(crate::adapters::Denial {
            tool: "命令".into(), detail: "Permission denied".into(), source: crate::adapters::DenialSource::Adapter,
        });
        apply_outcome(&conn, &first[0].run_id, &denied).unwrap();
        assert_eq!(instructions::get_task(&conn, &task_id).unwrap().status, "blocked");
        authorize_blocked_task(&conn, &task_id).unwrap();
        agents::set_session(&conn, &agents[1].id, Some("codex-thread-1")).unwrap();
        let elevated_turn = advance(&conn, &project_id).unwrap();
        assert!(elevated_turn[0].elevated, "授权后的回合应带 elevated=true");

        let rebuilt = rebuild_turn(&conn, &elevated_turn[0].run_id, &dead_session("codex-thread-1")).unwrap().expect("应重建提权回合");
        assert!(rebuilt.elevated, "重建后必须保留提权标志");
        assert!(rebuilt.prompt.contains("# 权限提权"), "重建提示词必须保留提权段落");
        let saved_elevated: bool = conn.query_row("SELECT elevated FROM runs WHERE id = ?1", [&rebuilt.run_id], |r| r.get(0)).unwrap();
        assert!(saved_elevated);
    }

    #[test]
    fn direct_instruction_intervention_continue_completes_instead_of_triage() {
        let (conn, project_id, agents) = setup(&["前端"]);
        let msg = messages::insert(&conn, &project_id, "user", None, "chat", "@前端 帮我检查日志").unwrap();
        let inst = open_direct_instruction(&conn, &project_id, msg.id, &agents[1].id).unwrap();
        queue_user_text(&conn, &project_id, "顺便确认一下端口").unwrap();
        finish_direct_instruction(&conn, &inst.id, true).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().status, "running");

        let intervention = advance(&conn, &project_id).unwrap();
        assert_eq!(instructions::get(&conn, &inst.id).unwrap().phase, "intervention");
        let cont = fence("端口正常。", r#"{"action":"reply","disposition":"continue","message":"端口正常"}"#);
        apply_outcome(&conn, &intervention[0].run_id, &ok_text(&cont)).unwrap();
        let done = instructions::get(&conn, &inst.id).unwrap();
        assert_eq!(done.status, "completed", "直接点名干预后选 continue 应直接完成，不切入 triage");
        assert_eq!(projects::get(&conn, &project_id).unwrap().status, "idle");
    }

    #[test]
    fn reply_uses_message_when_speech_empty_and_rework_injects_feedback() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        let assign = fence("派工。", r#"{"action":"assign","decision":"写代码","tasks":[{"to":"前端","title":"写模块","detail":"实现模块"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        let exec = advance(&conn, &project_id).unwrap();
        let task_id = exec[0].task_id.clone().unwrap();
        apply_outcome(&conn, &exec[0].run_id, &ok_text("已提交初版")).unwrap();
        let review = advance(&conn, &project_id).unwrap();
        let rework = fence("打回重做。", &format!(r#"{{"action":"rework","task_id":"{task_id}","feedback":"请补齐边界单测并修复空指针"}}"#));
        apply_outcome(&conn, &review[0].run_id, &ok_text(&rework)).unwrap();
        let second_exec = advance(&conn, &project_id).unwrap();
        assert!(second_exec[0].prompt.contains("# 返工意见"));
        assert!(second_exec[0].prompt.contains("请补齐边界单测并修复空指针"));

        apply_outcome(&conn, &second_exec[0].run_id, &ok_text("已补齐单测")).unwrap();
        let final_review = advance(&conn, &project_id).unwrap();
        // 围栏前无发言，仅在 JSON message 中给答复
        let reply_only = "```imates\n{\"action\":\"reply\",\"message\":\"全部交付验收通过\"}\n```";
        apply_outcome(&conn, &final_review[0].run_id, &ok_text(reply_only)).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap(), None);
        assert!(messages::list(&conn, &project_id, None, 30).unwrap().iter().any(|m| m.content == "全部交付验收通过"));
    }

    #[test]
    fn protocol_remedy_does_not_leak_across_phases() {
        let (conn, project_id, _) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let first = advance(&conn, &project_id).unwrap();
        apply_outcome(&conn, &first[0].run_id, &ok_text("triage 漏写指令块")).unwrap();
        // 在重发前用户插话，切到 intervention 阶段
        queue_user_text(&conn, &project_id, "改个方向").unwrap();
        let intervention = advance(&conn, &project_id).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().phase, "intervention");
        assert!(!intervention[0].prompt.contains("# 协议纠错"), "旧阶段的协议纠错不得泄漏到干预阶段");
        // 干预阶段首次协议错仍应有一次纠错机会，而不是直接被旧阶段剥夺
        apply_outcome(&conn, &intervention[0].run_id, &ok_text("干预阶段首次忘写指令块")).unwrap();
        assert_eq!(instructions::active_instruction(&conn, &project_id).unwrap().unwrap().status, "running");
    }

    #[test]
    fn failed_stashed_replay_preserves_stash_and_does_not_mark_run_ok() {
        let (conn, project_id, agents) = setup(&["前端"]);
        start_team(&conn, &project_id);
        let leader = advance(&conn, &project_id).unwrap();
        // 用户插话，导致组长包含 assign 的合法输出被暂存
        queue_user_text(&conn, &project_id, "等等，先确认一下").unwrap();
        let assign = fence("准备派工。", r#"{"action":"assign","decision":"派给前端","tasks":[{"to":"前端","title":"写页面","detail":"写页面"}]}"#);
        apply_outcome(&conn, &leader[0].run_id, &ok_text(&assign)).unwrap();
        // 模拟在干预前成员被删除，导致重放暂存 assign 时成员无效失败
        conn.execute("DELETE FROM agents WHERE id = ?1", [&agents[1].id]).unwrap();
        let intervention = advance(&conn, &project_id).unwrap();
        let cont = fence("继续原计划。", r#"{"action":"reply","disposition":"continue","message":"继续"}"#);
        assert!(apply_outcome(&conn, &intervention[0].run_id, &ok_text(&cont)).is_err());
        // 事务已整体回滚：run 仍为 running，暂存文本未被销毁
        assert_eq!(crate::store::runs::get(&conn, &intervention[0].run_id).unwrap().status, "running");
        let inst = instructions::active_instruction(&conn, &project_id).unwrap().unwrap();
        assert!(load_snapshot(&inst.context_snapshot_json).unwrap().stashed_text.is_some());
    }
}
