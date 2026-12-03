use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::error::{AppError, AppResult};
use crate::rules::RuleDoc;
use crate::runner::RunOutcome;
use crate::runtime_settings::RuntimeLimits;
use crate::store::agents::{self, Agent};
use crate::store::instructions::{self, Instruction, TaskRecord};
use crate::store::messages::{self, Message};
use crate::store::{new_id, now_ms};
use super::protocol::{Phase, ReplacementLimit, TaskLimit};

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
    /// 面向界面活动卡展示的中文阶段标签（如「组长研判」「只读交叉审校」「执行任务：…」）。
    pub stage_label: String,
    /// 是否属于轻量协调/只读讨论阶段；成员未显式指定推理强度时可自动降档至 low 提速。
    pub lightweight_stage: bool,
    /// 指令冻结的护栏；runner 的超时配置从这里取。
    pub limits: RuntimeLimits,
    /// 为 true 时强制使用无历史盲隔离新会话（不读取、不覆盖成员主会话）。
    pub isolated_session: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoredSnapshot {
    #[serde(default)]
    pub(super) message_bound: Option<i64>,
    #[serde(default)]
    pub(super) rules_version: Option<String>,
    #[serde(default)]
    pub(super) roster_version: Option<String>,
    #[serde(default)]
    pub(super) pending: Option<StoredPending>,
    /// 边界上暂存的组长最终文本。继续时再执行，不重复调用这一回合。
    #[serde(default)]
    pub(super) stashed_text: Option<String>,
    #[serde(default)]
    pub(super) stashed_phase: Option<String>,
    /// 产生暂存文本的组长运行。继续时用它给决议消息补上模型信息；旧数据没有这一项。
    #[serde(default)]
    pub(super) stashed_run_id: Option<String>,
    /// 运行中点名。不占用批次任务，做完后进入干预研判。
    #[serde(default)]
    pub(super) mention: Option<StoredMention>,
    /// 下一次执行要提权重跑的任务，以及上次被拒的说明。只消费一次（兼容旧快照）。
    #[serde(default)]
    pub(super) elevated_task: Option<String>,
    #[serde(default)]
    pub(super) elevated_reason: Option<String>,
    /// 按任务 ID 隔离的一次性提权待重跑表（任务 ID -> 被拒说明），支持并行波次多任务同时自动提权不互相覆盖。
    #[serde(default)]
    pub(super) elevated_tasks: std::collections::BTreeMap<String, String>,
    /// 当前指令开启自动提权时，已在执行回合因权限受阻而提权过的成员 ID；
    /// 同指令内的后续任务或返工直接沿用最高权限，避免反复撞墙，指令结束后自动恢复原档位。手动授权不写入此集合。
    #[serde(default)]
    pub(super) elevated_agents: std::collections::BTreeSet<String>,
    /// 当前执行波次内是否出现真实失败（不含历史批次遗留失败），避免旧失败任务劫持后续串行返工或核验自修。
    #[serde(default)]
    pub(super) wave_failed: bool,
    /// 当前执行波次内因客观核验未通过或自动提权而显式重新入队的任务 ID；同波次其他任务失败时不得将它们误取消。
    #[serde(default)]
    pub(super) requeued_in_wave: std::collections::BTreeSet<String>,
    /// 并行执行波次中有任务受阻但同波次尚有其他运行中任务时，暂存等待原因，待波次全部落库后再转入 waiting_user。
    #[serde(default)]
    pub(super) pending_block_reason: Option<String>,
    /// 组长打回返工时附带的修改意见，只在下一次执行该任务时消费一次。
    #[serde(default)]
    pub(super) rework_task: Option<String>,
    #[serde(default)]
    pub(super) rework_feedback: Option<String>,
    /// 按任务 ID 隔离的返工/核验缺口反馈，支持并行执行多任务同时打回而不互相覆盖。
    #[serde(default)]
    pub(super) rework_feedbacks: std::collections::BTreeMap<String, String>,
    /// 当前正在执行中的任务所携带的返工/核验反馈，供死会话 rebuild_turn 完整重注，任务结束后清理。
    #[serde(default)]
    pub(super) active_rework_feedbacks: std::collections::BTreeMap<String, String>,
    /// 干预阶段的用户补充或点名汇报内容，独立于 instructions.wait_reason 保存，防止失败/重试时丢失。
    #[serde(default)]
    pub(super) intervention_note: Option<String>,
    /// 组长最近一次待消费的协议纠错原因及所属阶段，防止跨阶段泄漏或与会话重建混淆。
    #[serde(default)]
    pub(super) protocol_remedy_phase: Option<String>,
    #[serde(default)]
    pub(super) protocol_remedy_reason: Option<String>,
    /// 首次启动时冻结的运行设置护栏。旧快照没有这一项，按原默认值处理。
    #[serde(default)]
    pub(super) limits: Option<RuntimeLimits>,
    /// 创建指令时冻结的「长任务免确认推进」（Goal 锁定）开关。
    #[serde(default)]
    pub(super) goal_mode: bool,
    /// 组长发出 `ask` 动作后等待用户点选的问题与候选项。
    #[serde(default)]
    pub(super) pending_question: Option<super::protocol::PendingQuestion>,
    /// 用户点选或 Goal 模式自动拍板的选项结论，供组长在原阶段下一回合直接推进后清空。
    #[serde(default)]
    pub(super) ask_resolution: Option<String>,
    /// 本条指令内已触发的成员互 `@` 协助跳数（上限 3 跳，防止无限乒乓）。
    #[serde(default)]
    pub(super) peer_hops: u32,
    /// 当前波次成员完成后暂存的同级协助请求 `(from_agent_id, target_agent_ids, question)`（兼容旧单字段）。
    #[serde(default)]
    pub(super) pending_peer_assist: Option<(String, Vec<String>, String)>,
    /// 支持并行波次多名成员同时发起同级协助请求的 FIFO 队列。
    #[serde(default)]
    pub(super) pending_peer_assists: std::collections::VecDeque<(String, Vec<String>, String)>,
    /// 本批次内已发起过一次执行期同级协助的任务 ID（防止同一任务无限重复挂起求助）。
    #[serde(default)]
    pub(super) peer_assisted_tasks: std::collections::BTreeSet<String>,
    /// 等待同级协助完成后回流继续收尾的任务 ID（在重新进入执行回合时注入协助回流说明）。
    #[serde(default)]
    pub(super) pending_peer_return_tasks: std::collections::BTreeSet<String>,
}

impl StoredSnapshot {
    pub(super) fn is_task_elevated(&self, task_id: &str) -> bool {
        self.elevated_tasks.contains_key(task_id) || self.elevated_task.as_deref() == Some(task_id)
    }

    pub(super) fn take_task_elevation(&mut self, task_id: &str) -> (bool, Option<String>) {
        if let Some(reason) = self.elevated_tasks.remove(task_id) {
            if self.elevated_task.as_deref() == Some(task_id) {
                self.elevated_task = None;
                self.elevated_reason = None;
            }
            let normalized = if reason.trim().is_empty() { None } else { Some(reason) };
            return (true, normalized);
        }
        if self.elevated_task.as_deref() == Some(task_id) {
            self.elevated_task = None;
            return (true, self.elevated_reason.take());
        }
        (false, None)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct StoredMention {
    pub(super) agent_id: String,
    pub(super) content: String,
    pub(super) launched: bool,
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
            elevated_tasks: std::collections::BTreeMap::new(),
            elevated_agents: std::collections::BTreeSet::new(),
            wave_failed: false,
            requeued_in_wave: std::collections::BTreeSet::new(),
            pending_block_reason: None,
            rework_task: None,
            rework_feedback: None,
            rework_feedbacks: std::collections::BTreeMap::new(),
            active_rework_feedbacks: std::collections::BTreeMap::new(),
            intervention_note: None,
            protocol_remedy_phase: None,
            protocol_remedy_reason: None,
            limits: None,
            goal_mode: false,
            pending_question: None,
            ask_resolution: None,
            peer_hops: 0,
            pending_peer_assist: None,
            pending_peer_assists: std::collections::VecDeque::new(),
            peer_assisted_tasks: std::collections::BTreeSet::new(),
            pending_peer_return_tasks: std::collections::BTreeSet::new(),
        }
    }
}

pub(super) fn default_return_phase() -> String {
    "decide".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(super) enum StoredPending {
    Discuss {
        agent_ids: Vec<String>,
        topic: String,
        launched: bool,
        /// 讨论结束后的返回阶段："decide"（常规讨论）或 "review"（验收期只读交叉审校）。
        #[serde(default = "default_return_phase")]
        return_phase: String,
        /// 显式协作语义：`independent` / `advisor` / `review`。
        #[serde(default)]
        collab_mode: Option<super::protocol::CollabMode>,
        /// 若由成员互 `@` 触发同级协助，记录发起成员 ID。
        #[serde(default)]
        peer_from_agent_id: Option<String>,
    },
}

pub(super) struct RunRow {
    pub(super) id: String,
    pub(super) agent_id: String,
    pub(super) mode: String,
    pub(super) status: String,
    pub(super) instruction_id: String,
    pub(super) task_id: Option<String>,
    pub(super) elevated: bool,
    /// 构建提示词时的最大消息 ID。成功后游标推进到这里。
    pub(super) message_bound: i64,
    /// 构建提示词时的人设标记，用来判断回合进行中人设有没有被改过。
    pub(super) persona_mark: String,
    /// 启动该回合时的组长角色快照。旧记录没有该字段时回退查当前 agent.is_leader。
    pub(super) is_leader: Option<bool>,
    /// 该回合本身是否为协议纠错重发回合。
    pub(super) protocol_retry: bool,
    /// 是否属于 `independent` 盲隔离会话（结束时不覆盖成员主会话）。
    pub(super) isolated_session: bool,
}


/// 指令冻结的护栏。升级前的旧指令没有冻结记录，沿用原默认值。
pub(super) fn instruction_limits(instruction: &Instruction) -> AppResult<RuntimeLimits> {
    Ok(load_snapshot(&instruction.context_snapshot_json)?.limits.unwrap_or_default())
}


/// 任务最近一次非自动补救运行留下的错误说明，用来给提权重跑提示词提供被拒原因。
pub(super) fn latest_task_error(conn: &Connection, task_id: &str) -> AppResult<Option<String>> {
    Ok(conn.query_row(
        "SELECT error FROM runs WHERE task_id = ?1 AND error IS NOT NULL \
         AND error NOT LIKE ?2 ORDER BY rowid DESC LIMIT 1",
        params![task_id, format!("{}%", super::remedy::REMEDY_PREFIX)],
        |row| row.get(0),
    ).optional()?.flatten())
}



pub(super) fn instruction_cost_exceeded(conn: &Connection, instruction: &Instruction) -> AppResult<Option<(f64, f64)>> {
    let Some(limit_cents) = instruction_limits(instruction)?.max_cost_cents else {
        return Ok(None);
    };
    let limit_usd = f64::from(limit_cents) / 100.0;
    let mut stmt = conn.prepare("SELECT usage_json FROM runs WHERE instruction_id = ?1 AND usage_json IS NOT NULL")?;
    let rows = stmt.query_map([&instruction.id], |row| row.get::<_, String>(0))?;
    let mut spent_usd = 0.0f64;
    for row in rows {
        let raw = row?;
        if let Ok(usage) = serde_json::from_str::<crate::adapters::Usage>(&raw) {
            if let Some(cost) = usage.cost_usd.filter(|c| c.is_finite() && *c > 0.0) {
                spent_usd += cost;
            }
        }
    }
    if spent_usd + 1e-9 >= limit_usd {
        Ok(Some((spent_usd, limit_usd)))
    } else {
        Ok(None)
    }
}

pub(super) fn reserve(conn: &Connection, instruction: &Instruction, needed: i64) -> AppResult<bool> {
    if needed <= 0 {
        return Err(invalid("预留回合数无效"));
    }
    if let Some((spent_usd, limit_usd)) = instruction_cost_exceeded(conn, instruction)? {
        let now = now_ms();
        let reason = format!("单条指令已报告费用已达 ${limit_usd:.2} 上限（累计 ${spent_usd:.2}）");
        let paused = conn.execute(
            "UPDATE instructions SET status = 'waiting_user', wait_reason = ?1, updated_at = ?2 WHERE id = ?3 AND status = 'running'",
            params![&reason, now, instruction.id],
        )?;
        if paused > 0 {
            messages::insert(
                conn,
                &instruction.project_id,
                "system",
                None,
                "system",
                &format!(
                    "{reason}，团队已自动熔断暂停。已完成的任务与文件保留；检查后放弃本条指令并发送新指令即可继续，新指令会读取系统设置 → 运行设置里的当前费用上限。"
                ),
            )?;
        }
        set_project_status(conn, &instruction.project_id, "waiting_user")?;
        return Ok(false);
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

pub(super) fn leftover_notice(tasks: &[TaskRecord]) -> Option<String> {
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

pub(super) fn in_effective_batch(instruction: &Instruction, task: &TaskRecord) -> bool {
    instruction.current_batch.is_some()
        && task.instruction_id.as_deref() == Some(instruction.id.as_str())
        && task.batch_id == instruction.current_batch
        && task.superseded_by_task_id.is_none()
}

pub(super) fn rework_limits(conn: &Connection, instruction: &Instruction, task_ids: &[String]) -> AppResult<Vec<TaskLimit>> {
    let mut found = Vec::with_capacity(task_ids.len());
    for task_id in task_ids {
        match instructions::get_task(conn, task_id) {
            Ok(task) if in_effective_batch(instruction, &task) => found.push(TaskLimit {
                id: task.id, status: task.status,
                rework_count: u32::try_from(task.rework_count.max(0)).unwrap_or(u32::MAX),
            }),
            Ok(_) | Err(AppError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
    }
    Ok(found)
}

/// 普通验收和暂存动作共用同一个写入条件，支持单任务与多任务并行批量打回。
pub(super) fn queue_reworks(conn: &Connection, instruction: &Instruction, items: &[super::protocol::ReworkItem]) -> AppResult<()> {
    if items.is_empty() {
        return Err(invalid("返工清单不能为空"));
    }
    let rework_limit = instruction_limits(instruction)?.reworks_per_task;
    let fresh = instructions::get(conn, &instruction.id)?;
    let mut snap = load_snapshot(&fresh.context_snapshot_json)?;
    let mut snapshot_changed = false;
    for item in items {
        let changed = conn.execute(
            "UPDATE tasks SET status = 'pending', rework_count = rework_count + 1, finished_at = NULL \
             WHERE id = ?1 AND instruction_id = ?2 \
             AND batch_id = (SELECT current_batch FROM instructions WHERE id = ?2) \
             AND superseded_by_task_id IS NULL AND status IN ('done', 'failed') AND MAX(rework_count, 0) < ?3",
            params![item.task_id, instruction.id, rework_limit],
        )?;
        if changed != 1 {
            return Err(invalid("返工任务已不可执行，请按当前批次重新验收"));
        }
        let trimmed = item.feedback.trim();
        if !trimmed.is_empty() {
            snap.rework_feedbacks.insert(item.task_id.clone(), trimmed.to_string());
            snapshot_changed = true;
        }
    }
    if items.len() == 1 {
        let trimmed = items[0].feedback.trim();
        if !trimmed.is_empty() {
            snap.rework_task = Some(items[0].task_id.clone());
            snap.rework_feedback = Some(trimmed.to_string());
        }
    } else if snap.rework_task.is_some() || snap.rework_feedback.is_some() {
        snap.rework_task = None;
        snap.rework_feedback = None;
        snapshot_changed = true;
    }
    if snap.wave_failed || !snap.requeued_in_wave.is_empty() || snap.pending_block_reason.is_some() {
        snap.wave_failed = false;
        snap.requeued_in_wave.clear();
        snap.pending_block_reason = None;
        snapshot_changed = true;
    }
    if snapshot_changed {
        save_snapshot(conn, &instruction.id, &snap)?;
    }
    conn.execute(
        "UPDATE instructions SET phase = 'execute', wait_reason = NULL, updated_at = ?1 WHERE id = ?2",
        params![now_ms(), instruction.id],
    )?;
    set_project_status(conn, &instruction.project_id, "executing")
}

pub(super) fn reply_speech<'a>(speech: &'a str, message: &'a str) -> &'a str {
    if speech.trim().is_empty() { message } else { speech }
}

pub(super) fn replacement_limits(conn: &Connection, instruction_id: &str) -> AppResult<Vec<ReplacementLimit>> {
    Ok(instructions::list_tasks(conn, instruction_id)?.into_iter().map(|task| ReplacementLimit {
        id: task.id, status: task.status, superseded: task.superseded_by_task_id.is_some(),
    }).collect())
}

/// 保存组长的发言，并把消息链接到产生它的运行（用于显示该次运行使用的模型）。
pub(super) fn save_speech(conn: &Connection, instruction: &Instruction, agent: &Agent, run_id: &str, speech: &str) -> AppResult<()> {
    if speech.trim().is_empty() {
        return Ok(());
    }
    let message = messages::insert(conn, &instruction.project_id, "agent", Some(&agent.id), "discussion", speech.trim())?;
    messages::set_run(conn, message.id, run_id)?;
    Ok(())
}

pub(super) fn remember_agent(conn: &Connection, run: &RunRow, agent: &Agent, outcome: &RunOutcome) -> AppResult<()> {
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

pub(super) fn mark_waiting(conn: &Connection, instruction: &Instruction, reason: &str) -> AppResult<()> {
    conn.execute(
        "UPDATE instructions SET status = 'waiting_user', wait_reason = ?1, updated_at = ?2 WHERE id = ?3",
        params![reason, now_ms(), instruction.id],
    )?;
    set_project_status(conn, &instruction.project_id, "waiting_user")
}

pub(super) fn protocol_phase(phase: &str) -> Phase {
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

pub(super) fn leader(conn: &Connection, project_id: &str) -> AppResult<Agent> {
    agents::list(conn, project_id)?.into_iter().find(|agent| agent.is_leader).ok_or_else(|| invalid("项目没有组长"))
}

pub(super) fn pending_tasks(conn: &Connection, instruction_id: &str, batch_id: &str) -> AppResult<Vec<TaskRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id FROM tasks WHERE instruction_id = ?1 AND batch_id = ?2 \
         AND superseded_by_task_id IS NULL AND status = 'pending' ORDER BY order_index, created_at",
    )?;
    let ids: Vec<String> = stmt.query_map(params![instruction_id, batch_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    ids.into_iter().map(|id| instructions::get_task(conn, &id)).collect()
}

/// 人设的长度加 64 位 FNV-1a。只用来比较「是不是同一版人设」。
pub(super) fn persona_mark(persona: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in persona.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{}:{hash:016x}", persona.len())
}

pub(super) fn insert_run(
    conn: &Connection,
    agent: &Agent,
    mode: &str,
    instruction_id: &str,
    task_id: Option<&str>,
    bound: i64,
    elevated: bool,
    rules_version: &str,
) -> AppResult<String> {
    insert_run_full(conn, agent, mode, instruction_id, task_id, bound, elevated, false, false, rules_version)
}

pub(super) fn insert_run_with(
    conn: &Connection,
    agent: &Agent,
    mode: &str,
    instruction_id: &str,
    task_id: Option<&str>,
    bound: i64,
    elevated: bool,
    protocol_retry: bool,
    rules_version: &str,
) -> AppResult<String> {
    insert_run_full(conn, agent, mode, instruction_id, task_id, bound, elevated, protocol_retry, false, rules_version)
}

pub(super) fn insert_run_full(
    conn: &Connection,
    agent: &Agent,
    mode: &str,
    instruction_id: &str,
    task_id: Option<&str>,
    bound: i64,
    elevated: bool,
    protocol_retry: bool,
    isolated_session: bool,
    rules_version: &str,
) -> AppResult<String> {
    let id = new_id();
    let resumed_session = if isolated_session
        || crate::execution_permissions::isolated_elevation(
            &agent.cli,
            agent.execution_permission.as_deref(),
            mode,
            elevated,
        )
    {
        None
    } else {
        crate::store::runs::resumable_session(conn, agent, mode)?
    };
    let current_roster_ver = agents::list(conn, &agent.project_id)
        .map(|list| roster_version(&list))
        .unwrap_or_default();
    // 不记录提示词本身，只记录回合结束时要用的事实快照。
    let command = serde_json::json!({
        "source": "orchestrator",
        "mode": mode,
        "messageBound": bound,
        "personaMark": persona_mark(&agent.persona),
        "isLeader": agent.is_leader,
        "protocolRetry": protocol_retry,
        "isolatedSession": isolated_session,
        "rulesVersion": rules_version,
        "rosterVersion": current_roster_ver,
    }).to_string();
    conn.execute(
        "INSERT INTO runs (id, agent_id, project_id, agent_name, agent_cli, mode, command, session_id, started_at, status, instruction_id, task_id, elevated) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'running', ?10, ?11, ?12)",
        params![
            id,
            agent.id,
            agent.project_id,
            agent.name,
            agent.cli,
            mode,
            command,
            resumable_or_none(resumed_session),
            now_ms(),
            instruction_id,
            task_id,
            elevated
        ],
    )?;
    Ok(id)
}

fn resumable_or_none(resumed: Option<&str>) -> Option<&str> {
    resumed
}

pub(super) fn delivered_session_versions(
    conn: &Connection,
    agent_id: &str,
    session_id: &str,
) -> AppResult<(Option<String>, Option<String>)> {
    let mut stmt = conn.prepare(
        "SELECT command FROM runs \
         WHERE agent_id = ?1 AND session_id = ?2 AND status = 'ok' \
         ORDER BY started_at DESC, rowid DESC",
    )?;
    let rows = stmt.query_map(params![agent_id, session_id], |row| row.get::<_, Option<String>>(0))?;
    let mut rules_ver = None;
    let mut roster_ver = None;
    for row in rows {
        let Some(raw) = row? else { continue };
        let Ok(facts) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
        if rules_ver.is_none() {
            rules_ver = facts["rulesVersion"].as_str().filter(|v| !v.is_empty()).map(str::to_string);
        }
        if roster_ver.is_none() {
            roster_ver = facts["rosterVersion"].as_str().filter(|v| !v.is_empty()).map(str::to_string);
        }
        if rules_ver.is_some() && roster_ver.is_some() {
            break;
        }
    }
    Ok((rules_ver, roster_ver))
}

pub(super) fn finish_run(conn: &Connection, run_id: &str, outcome: &RunOutcome, status: &str) -> AppResult<()> {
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

/// 用指定的说明结束一个 run，其余字段取自回合结果。
pub(super) fn finish_run_with(conn: &Connection, run_id: &str, outcome: &RunOutcome, status: &str, error: &str) -> AppResult<()> {
    let mut noted = outcome.clone();
    noted.error = Some(error.to_string());
    finish_run(conn, run_id, &noted, status)
}


pub(super) fn load_run(conn: &Connection, run_id: &str) -> AppResult<RunRow> {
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
                isolated_session: facts["isolatedSession"].as_bool().unwrap_or(false),
            })
        },
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound(format!("运行 {run_id}")))
}

pub(super) fn running_count(conn: &Connection, instruction_id: &str) -> AppResult<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM runs WHERE instruction_id = ?1 AND status = 'running'",
        [instruction_id],
        |row| row.get(0),
    )?)
}

pub(super) fn message_bound(conn: &Connection, project_id: &str) -> AppResult<i64> {
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(id), 0) FROM messages WHERE project_id = ?1",
        [project_id],
        |row| row.get(0),
    )?)
}

/// 一次带入提示词的未读消息上限。超过时只带最新的这些。
pub(super) const UNREAD_LIMIT: i64 = 200;

/// 这个成员还没读过的消息：游标之后、上界以内、不是本人发的。按 ID 升序。
pub(super) fn unread_for(conn: &Connection, project_id: &str, agent: &Agent, bound: i64) -> AppResult<Vec<Message>> {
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

pub(super) fn latest_decision(conn: &Connection, project_id: &str) -> AppResult<Option<String>> {
    Ok(conn.query_row(
        "SELECT content FROM messages WHERE project_id = ?1 AND kind = 'decision' ORDER BY id DESC LIMIT 1",
        [project_id],
        |row| row.get(0),
    ).optional()?)
}

pub(super) fn task_reports(conn: &Connection, tasks: &[TaskRecord]) -> AppResult<Vec<(i64, String)>> {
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

pub(super) fn rules_version(rules: &[RuleDoc]) -> String {
    if rules.is_empty() {
        return "none".to_string();
    }
    rules.iter().map(|rule| format!("{}:{}", rule.filename, rule.content.len())).collect::<Vec<_>>().join("|")
}

pub(super) fn roster_version(roster: &[Agent]) -> String {
    roster.iter().map(|agent| format!("{}:{}:{}", agent.id, agent.name, agent.persona.len())).collect::<Vec<_>>().join("|")
}

pub(super) fn load_snapshot(json: &Option<String>) -> AppResult<StoredSnapshot> {
    let Some(json) = json.as_deref() else {
        return Ok(StoredSnapshot::default());
    };
    serde_json::from_str(json).map_err(|error| invalid(format!("上下文快照损坏：{error}")))
}

pub(super) fn save_snapshot(conn: &Connection, instruction_id: &str, snapshot: &StoredSnapshot) -> AppResult<()> {
    let json = serde_json::to_string(snapshot).map_err(|error| invalid(error.to_string()))?;
    conn.execute(
        "UPDATE instructions SET context_snapshot_json = ?1, updated_at = ?2 WHERE id = ?3",
        params![json, now_ms(), instruction_id],
    )?;
    Ok(())
}

pub(super) fn set_phase(conn: &Connection, instruction_id: &str, phase: &str) -> AppResult<()> {
    conn.execute("UPDATE instructions SET phase = ?1, updated_at = ?2 WHERE id = ?3", params![phase, now_ms(), instruction_id])?;
    Ok(())
}

pub(super) fn set_project_status(conn: &Connection, project_id: &str, status: &str) -> AppResult<()> {
    conn.execute("UPDATE projects SET status = ?1, updated_at = ?2 WHERE id = ?3", params![status, now_ms(), project_id])?;
    Ok(())
}

pub(super) fn spec(run_id: String, agent_id: String, instruction_id: &str, task_id: Option<String>, mode: &str, prompt: String, message_bound: i64, elevated: bool) -> TurnSpec {
    let lightweight_stage = mode == "discuss";
    let stage_label = if mode == "discuss" { "团队讨论".to_string() } else { "执行任务".to_string() };
    TurnSpec {
        run_id,
        agent_id,
        instruction_id: instruction_id.to_string(),
        task_id,
        mode: mode.to_string(),
        prompt,
        message_bound,
        elevated,
        stage_label,
        lightweight_stage,
        limits: RuntimeLimits::default(),
        isolated_session: false,
    }
}

pub(super) fn stage_label_for(stage: super::prompts::Stage, peer_review: bool, task_title: Option<&str>) -> String {
    match stage {
        super::prompts::Stage::Triage => "组长研判".into(),
        super::prompts::Stage::Decide => "组长裁定".into(),
        super::prompts::Stage::Review => "验收核查".into(),
        super::prompts::Stage::Intervention => "响应补充".into(),
        super::prompts::Stage::Discuss if peer_review => "只读交叉审校".into(),
        super::prompts::Stage::Discuss => "团队讨论".into(),
        super::prompts::Stage::Execute => match task_title.map(str::trim).filter(|t| !t.is_empty()) {
            Some(title) => {
                let short = if title.chars().count() > 24 {
                    format!("{}…", title.chars().take(24).collect::<String>())
                } else {
                    title.to_string()
                };
                format!("执行：{short}")
            }
            None => "执行任务".into(),
        },
    }
}

pub(super) fn invalid(message: impl Into<String>) -> AppError {
    AppError::Invalid(message.into())
}

pub(super) fn has_queued(conn: &Connection, instruction_id: &str) -> AppResult<bool> {
    Ok(instructions::list_inputs(conn, instruction_id)?.iter().any(|input| input.status == "queued"))
}

pub(super) fn ensure_resume_phase(conn: &Connection, instruction_id: &str, phase: &str) -> AppResult<()> {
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

pub(super) fn clear_stash(conn: &Connection, instruction_id: &str) -> AppResult<()> {
    let fresh = instructions::get(conn, instruction_id)?;
    let mut snap = load_snapshot(&fresh.context_snapshot_json)?;
    snap.stashed_text = None;
    snap.stashed_phase = None;
    snap.stashed_run_id = None;
    snap.intervention_note = None;
    save_snapshot(conn, instruction_id, &snap)
}

pub(super) fn abandon_in(conn: &Connection, instruction_id: &str) -> AppResult<()> {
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
