use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::{Emitter, State};
use tokio::sync::watch;

use crate::adapters::{AgentEvent, CliAdapter, RunMode, Usage};
use crate::chat::{ChatService, PreparedTurn};
use crate::error::{AppError, AppResult};
use crate::store::agents::{self, Agent};
use crate::store::messages::Message;
use crate::store::{projects, runs};

/// 应用全局状态：一条数据库连接，用互斥锁串行访问。
pub struct AppState {
    pub db: Mutex<Connection>,
    pub runtime: Mutex<ActiveRuns>,
    pub draft_sessions: Mutex<crate::assistant::DraftSessions>,
    pub data_dir: PathBuf,
    pub watch: crate::fs_watch::WatchHub,
    pub(super) rules_guard: Mutex<()>,
    pub(super) instance: String,
}

pub(super) fn lock<'a>(state: &'a State<'_, AppState>) -> AppResult<MutexGuard<'a, Connection>> {
    state
        .db
        .lock()
        .map_err(|_| AppError::Invalid("数据库连接不可用，请重启应用".into()))
}


const MAX_SNAPSHOT_ACTIVITIES: usize = 8;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RunActivityEntry {
    pub seq: u64,
    pub kind: String,
    pub text: String,
    pub at: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeSnapshot {
    pub project_id: String,
    pub run_id: String,
    pub agent_id: String,
    /// 直接点名预创建的占位消息 ID；团队回合不创建占位消息，恒为 None。
    pub message_id: Option<i64>,
    pub status: String,
    pub seq: u64,
    pub partial_text: String,
    pub stage: String,
    pub started_at: i64,
    pub activities: Vec<RunActivityEntry>,
}

impl RuntimeSnapshot {
    pub fn new(
        project_id: impl Into<String>,
        run_id: impl Into<String>,
        agent_id: impl Into<String>,
        message_id: Option<i64>,
        stage: impl Into<String>,
    ) -> Self {
        Self {
            project_id: project_id.into(),
            run_id: run_id.into(),
            agent_id: agent_id.into(),
            message_id,
            status: "thinking".into(),
            seq: 0,
            partial_text: String::new(),
            stage: stage.into(),
            started_at: crate::store::now_ms(),
            activities: Vec::new(),
        }
    }

    pub fn push_activity(&mut self, kind: &str, text: impl Into<String>) -> RunActivityEntry {
        let next_seq = self.activities.last().map(|item| item.seq + 1).unwrap_or(1);
        let entry = RunActivityEntry {
            seq: next_seq,
            kind: kind.to_string(),
            text: text.into(),
            at: crate::store::now_ms(),
        };
        // 连续的思考进度脉冲原地刷新最后一条，避免把有信息量的工具轨迹挤出 6 条上限。
        if kind == "thinking" && self.activities.last().is_some_and(|item| item.kind == "thinking") {
            if let Some(last) = self.activities.last_mut() {
                *last = entry.clone();
                return entry;
            }
        }
        self.activities.push(entry.clone());
        if self.activities.len() > MAX_SNAPSHOT_ACTIVITIES {
            let overflow = self.activities.len() - MAX_SNAPSHOT_ACTIVITIES;
            self.activities.drain(0..overflow);
        }
        entry
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CleanupNotice {
    pub run_id: String,
    pub project_id: Option<String>,
    pub folder_path: String,
}
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectRuntime {
    pub active: Option<RuntimeSnapshot>,
    pub active_runs: Vec<RuntimeSnapshot>,
    pub cleanup_required: Vec<CleanupNotice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeOwner {
    pub run_id: String,
    pub project_id: Option<String>,
    pub draft_id: Option<String>,
    pub folder_path: String,
    pub pid: Option<u32>,
    pub process_group: Option<u32>,
    pub nonce: String,
    pub instance: String,
    pub started_at: i64,
    pub cleanup_required: bool,
}
const OWNER_PREFIX: &str = "runtime:";
pub fn save_owner(conn: &Connection, owner: &RuntimeOwner) -> AppResult<()> {
    let value = serde_json::to_string(owner).map_err(|e| AppError::Invalid(format!("运行所有权序列化失败：{e}")))?;
    conn.execute("INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        rusqlite::params![format!("{OWNER_PREFIX}{}", owner.run_id), value])?;
    Ok(())
}
pub fn load_owners(conn: &Connection) -> AppResult<Vec<RuntimeOwner>> {
    let mut statement = conn.prepare("SELECT value FROM settings WHERE key LIKE 'runtime:%'")?;
    let mut owners = Vec::new();
    for row in statement.query_map([], |row| row.get::<_, String>(0))? {
        owners.push(serde_json::from_str(&row?).map_err(|e| AppError::Invalid(format!("运行清理记录损坏，请检查应用数据库：{e}")))?);
    }
    Ok(owners)
}
pub fn remove_owner(conn: &Connection, run_id: &str) -> AppResult<()> {
    conn.execute("DELETE FROM settings WHERE key=?1", [format!("{OWNER_PREFIX}{run_id}")])?;
    Ok(())
}
pub(super) const RULES_DIGEST_PREFIX: &str = "rules_digest:";
pub(super) fn load_rule_digest(conn: &Connection, project_id: &str) -> AppResult<Option<std::collections::BTreeMap<String, String>>> {
    use rusqlite::OptionalExtension;
    let value: Option<String> = conn
        .query_row("SELECT value FROM settings WHERE key=?1", [format!("{RULES_DIGEST_PREFIX}{project_id}")], |row| row.get(0))
        .optional()?;
    // 记录损坏时当作没有基线，下一次只重新记录，不误报。
    Ok(value.and_then(|text| serde_json::from_str(&text).ok()))
}
pub(super) fn save_rule_digest(conn: &Connection, project_id: &str, digest: &std::collections::BTreeMap<String, String>) -> AppResult<()> {
    let value = serde_json::to_string(digest).map_err(|e| AppError::Invalid(format!("规章摘要序列化失败：{e}")))?;
    conn.execute("INSERT INTO settings(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        rusqlite::params![format!("{RULES_DIGEST_PREFIX}{project_id}"), value])?;
    Ok(())
}

#[derive(Default)]
pub struct ActiveRuns {
    pub(super) runs: HashMap<String, (String, watch::Sender<bool>)>,
    pub(super) directories: HashMap<PathBuf, String>,
    pub(super) sessions: HashMap<String, String>,
    pub(super) snapshots: HashMap<String, RuntimeSnapshot>,
    /// 团队指令里正在运行的回合。并行讨论时不止一个。
    pub(super) team: HashMap<String, Vec<RuntimeSnapshot>>,
    pub(super) generations: HashMap<String, u64>,
    pub shutting_down: bool,
}
impl ActiveRuns {
    pub fn reserve(&mut self, key: &str, run_id: &str) -> AppResult<watch::Receiver<bool>> {
        if self.shutting_down { return Err(AppError::Invalid("应用正在退出，不能启动新回合".into())); }
        if self.runs.contains_key(key) { return Err(AppError::Invalid("项目或草稿正在运行，请先停止或等待完成".into())); }
        let (sender, receiver) = watch::channel(false);
        self.runs.insert(key.into(), (run_id.into(), sender));
        self.generations.insert(run_id.into(), 0);
        Ok(receiver)
    }
    pub fn cancel(&mut self, key: &str) {
        if let Some((run_id, sender)) = self.runs.get(key) {
            if !*sender.borrow() { *self.generations.entry(run_id.clone()).or_default() += 1; }
            ChatService::stop_project(sender);
        }
    }
    pub fn reserve_directory(&mut self, canonical: &Path, run_id: &str) -> AppResult<()> {
        if self.directories.contains_key(canonical) { return Err(AppError::Invalid("该工作目录正在运行其他回合，或有尚未确认的进程清理".into())); }
        self.directories.insert(canonical.into(), run_id.into()); Ok(())
    }
    pub fn reserve_session(&mut self, cli: &str, session: Option<&str>, run_id: &str) -> AppResult<()> {
        if let Some(session) = session {
            let key = format!("{cli}:{session}");
            if self.sessions.contains_key(&key) { return Err(AppError::Invalid("该 CLI 会话正在被其他回合续接".into())); }
            self.sessions.insert(key, run_id.into());
        }
        Ok(())
    }
    pub fn current(&self, key: &str, run_id: &str) -> bool {
        self.runs.get(key).is_some_and(|(id, _)| id == run_id)
    }
    pub fn accepts_events(&self, key: &str, run_id: &str) -> bool {
        self.current(key, run_id) && self.generations.get(run_id) == Some(&0)
    }
    pub(super) fn accepts_launch(&self, key: &str, holder: &str, folder: &Path) -> bool {
        self.accepts_events(key, holder)
            && self.directories.get(folder).is_some_and(|owner| owner == holder)
    }
    pub fn remove(&mut self, key: &str, run_id: &str) {
        if self.current(key, run_id) {
            self.runs.remove(key); self.directories.retain(|_, id| id != run_id);
            self.sessions.retain(|_, id| id != run_id); self.snapshots.remove(key); self.generations.remove(run_id);
            self.team.remove(key);
        }
    }
    pub fn ensure_project_idle(&self, project_id: &str) -> AppResult<()> {
        if self.runs.contains_key(project_id) { Err(AppError::Invalid("项目正在运行，请先停止或等待完成".into())) } else { Ok(()) }
    }
    pub fn cancel_all(&mut self) {
        self.shutting_down = true;
        let keys: Vec<_> = self.runs.keys().cloned().collect();
        for key in keys { self.cancel(&key); }
    }
    pub fn is_empty(&self) -> bool { self.runs.is_empty() }
    pub fn team_started(&mut self, project_id: &str, snapshot: RuntimeSnapshot) {
        self.team.entry(project_id.to_string()).or_default().push(snapshot);
    }
    pub fn team_status(&mut self, project_id: &str, run_id: &str, status: &str) {
        if let Some(snapshot) = self.team.get_mut(project_id).and_then(|list| list.iter_mut().find(|item| item.run_id == run_id)) {
            snapshot.status = status.to_string();
        }
    }
    pub fn team_activity(&mut self, project_id: &str, run_id: &str, kind: &str, text: impl Into<String>) -> Option<(String, i64, RunActivityEntry)> {
        let snapshot = self.team.get_mut(project_id)?.iter_mut().find(|item| item.run_id == run_id)?;
        let entry = snapshot.push_activity(kind, text);
        Some((snapshot.stage.clone(), snapshot.started_at, entry))
    }
    pub fn team_finished(&mut self, project_id: &str, run_id: &str) {
        if let Some(list) = self.team.get_mut(project_id) {
            list.retain(|item| item.run_id != run_id);
            if list.is_empty() { self.team.remove(project_id); }
        }
    }
    /// 给界面恢复用的运行快照：直接点名的回合优先，否则取团队里最近启动的一个。
    pub fn active_snapshot(&self, project_id: &str) -> Option<RuntimeSnapshot> {
        self.snapshots.get(project_id).cloned()
            .or_else(|| self.team.get(project_id).and_then(|list| list.last().cloned()))
    }
    /// 返回项目当前全部活动回合快照（含并行讨论与并行执行），用于刷新页面或切页后完整恢复实时活动卡。
    pub fn active_snapshots(&self, project_id: &str) -> Vec<RuntimeSnapshot> {
        let mut all = Vec::new();
        if let Some(direct) = self.snapshots.get(project_id) {
            all.push(direct.clone());
        }
        if let Some(team) = self.team.get(project_id) {
            all.extend(team.iter().cloned());
        }
        all
    }
    /// 进程树没清干净：目录改挂到这个 run 名下，直到用户确认。
    pub fn block_directory(&mut self, canonical: PathBuf, run_id: &str) {
        self.directories.insert(canonical, run_id.to_string());
    }
    pub fn run_for(&self, key: &str) -> Option<String> { self.runs.get(key).map(|(id, _)| id.clone()) }
    pub fn replace_reservation(&mut self, key: &str, old_id: &str, run_id: &str) {
        if let Some((id, _)) = self.runs.get_mut(key) { *id = run_id.to_string(); }
        for id in self.directories.values_mut() { if id == old_id { *id = run_id.to_string(); } }
        for id in self.sessions.values_mut() { if id == old_id { *id = run_id.to_string(); } }
        self.generations.remove(old_id); self.generations.insert(run_id.to_string(), 0);
    }
}

pub struct StartedMessage {
    pub prepared: PreparedTurn,
    pub request: crate::adapters::TurnRequest,
    pub run_id: String,
    pub user_message: Message,
    pub agent_message_id: i64,
    pub cancellation: watch::Receiver<bool>,
    pub baseline: Option<Usage>,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SendMessageResponse { pub run_id: String, pub user_message: Message, pub agent_message_id: i64 }


impl AppState {
    pub fn new(conn: Connection, data_dir: PathBuf) -> AppResult<Self> {
        let state = Self { db: Mutex::new(conn), runtime: Mutex::new(ActiveRuns::default()),
            draft_sessions: Mutex::new(crate::assistant::DraftSessions::default()), data_dir,
            watch: crate::fs_watch::WatchHub::default(), rules_guard: Mutex::new(()), instance: crate::store::new_id() };
        state.recover()?; Ok(state)
    }
    pub fn db_lock(&self) -> AppResult<MutexGuard<'_, Connection>> {
        self.db.lock().map_err(|_| AppError::Invalid("数据库连接不可用，请重启应用".into()))
    }
    pub fn runtime_lock(&self) -> AppResult<MutexGuard<'_, ActiveRuns>> {
        self.runtime.lock().map_err(|_| AppError::Invalid("运行状态不可用，请重启应用".into()))
    }
    pub(super) fn rules_lock(&self) -> AppResult<MutexGuard<'_, ()>> {
        self.rules_guard.lock().map_err(|_| AppError::Invalid("规章状态不可用，请重启应用".into()))
    }

    pub(super) fn recover(&self) -> AppResult<()> {
        let mut runtime = self.runtime_lock()?;
        let conn = self.db_lock()?;
        let tx = conn.unchecked_transaction()?;
        let interrupted = runs::interrupt_running_in_transaction(&tx)?;
        let mut owners = load_owners(&tx)?;
        // 兼容只有旧 running 记录的数据库，也必须阻塞对应目录。
        for run in interrupted {
            if owners.iter().any(|owner| owner.run_id == run.id) { continue; }
            if let Some(agent_id) = run.agent_id.as_deref() {
                if let Ok(agent) = agents::get(&tx, agent_id) {
                    let project = projects::get(&tx, &agent.project_id)?;
                    let folder = Path::new(&project.folder_path).canonicalize().unwrap_or_else(|_| project.folder_path.into());
                    owners.push(RuntimeOwner { run_id: run.id, project_id: Some(agent.project_id), draft_id: None,
                        folder_path: folder.to_string_lossy().into_owned(), pid: None, process_group: None,
                        nonce: crate::store::new_id(), instance: "未知旧进程".into(), started_at: run.started_at, cleanup_required: true });
                }
            }
        }
        for owner in &mut owners {
            owner.cleanup_required = true;
            tx.execute("UPDATE runs SET status='interrupted',ended_at=COALESCE(ended_at,?1) WHERE id=?2", rusqlite::params![crate::store::now_ms(), owner.run_id])?;
            save_owner(&tx, owner)?;
            if let Some(project_id) = &owner.project_id {
                tx.execute("UPDATE projects SET status='waiting_user' WHERE id=?1", [project_id])?;
            }
            runtime.directories.entry(PathBuf::from(&owner.folder_path)).or_insert_with(|| owner.run_id.clone());
        }
        // 不调用 runner，也不按 PID 杀进程。只解释中断前的任务和队列，不改写已发出的提示词。
        let now = crate::store::now_ms();
        let reason = "应用已重启，运行中断。执行中的任务记为失败，未自动重跑。部分文件可能已改动。";
        tx.execute(
            "UPDATE tasks SET status = 'failed', finished_at = ?1 WHERE status = 'running'",
            [now],
        )?;
        tx.execute(
            "UPDATE tasks SET status = 'cancelled', finished_at = ?1 \
             WHERE status = 'pending' AND instruction_id IN \
               (SELECT id FROM instructions WHERE status = 'running')",
            [now],
        )?;
        tx.execute(
            "UPDATE instruction_inputs SET status = 'cancelled', finished_at = ?1 \
             WHERE status = 'queued' AND instruction_id IN \
               (SELECT id FROM instructions WHERE status = 'running')",
            [now],
        )?;
        tx.execute(
            "UPDATE projects SET status = 'waiting_user', updated_at = ?1 \
             WHERE id IN (SELECT project_id FROM instructions WHERE status = 'running')",
            [now],
        )?;
        tx.execute(
            "UPDATE instructions SET status = 'waiting_user', wait_reason = ?1, updated_at = ?2 \
             WHERE status = 'running'",
            rusqlite::params![reason, now],
        )?;
        tx.commit()?; Ok(())
    }
    pub fn new_owner(&self, run_id: &str, project_id: Option<&str>, draft_id: Option<&str>, folder: &Path) -> RuntimeOwner {
        RuntimeOwner { run_id: run_id.into(), project_id: project_id.map(str::to_owned), draft_id: draft_id.map(str::to_owned),
            folder_path: folder.to_string_lossy().into_owned(), pid: None, process_group: None,
            nonce: crate::store::new_id(), instance: self.instance.clone(), started_at: crate::store::now_ms(), cleanup_required: false }
    }
    pub fn mark_started(&self, key: &str, run_id: &str, pid: u32) -> Result<(), String> {
        self.mark_started_under(key, run_id, run_id, pid)
    }
    /// 团队回合挂在项目的整段预留之下：`holder` 是预留号，`run_id` 是这次回合。
    pub fn mark_started_under(&self, key: &str, holder: &str, run_id: &str, pid: u32) -> Result<(), String> {
        let runtime = self.runtime_lock().map_err(|e| e.to_string())?;
        let conn = self.db_lock().map_err(|e| e.to_string())?;
        let mut owner = load_owners(&conn).map_err(|e| e.to_string())?.into_iter().find(|o| o.run_id == run_id)
            .ok_or("缺少进程启动前运行记录")?;
        if owner.instance != self.instance { return Err("运行所有权不属于当前应用".into()); }
        let accepted = runtime.accepts_launch(key, holder, Path::new(&owner.folder_path));
        // 子进程已经启动。即使停止抢先发生，清理失败时也需要留下其 PID。
        if accepted || owner.pid.is_none() {
            owner.pid = Some(pid);
            owner.process_group = Some(pid);
            save_owner(&conn, &owner).map_err(|e| e.to_string())?;
        }
        if accepted { Ok(()) } else { Err("运行预留已失效".into()) }
    }
    pub fn runtime_snapshot(&self, project_id: &str) -> AppResult<ProjectRuntime> {
        let runtime = self.runtime_lock()?; let conn = self.db_lock()?;
        let cleanup_required = pending_project_cleanup(&conn, project_id)?.into_iter()
            .map(|owner| CleanupNotice { run_id: owner.run_id, project_id: owner.project_id, folder_path: owner.folder_path }).collect();
        Ok(ProjectRuntime {
            active: runtime.active_snapshot(project_id),
            active_runs: runtime.active_snapshots(project_id),
            cleanup_required,
        })
    }
    pub fn confirm_cleanup(&self, run_id: &str) -> AppResult<()> {
        let mut runtime = self.runtime_lock()?; let conn = self.db_lock()?;
        if runtime.runs.values().any(|(id, _)| id == run_id) { return Err(AppError::Invalid("不能确认活动回合的清理".into())); }
        let owner = load_owners(&conn)?.into_iter().find(|owner| owner.run_id == run_id).ok_or_else(|| AppError::NotFound("待清理运行".into()))?;
        if owner.project_id.as_ref().is_some_and(|project_id| runtime.runs.contains_key(project_id)) {
            return Err(AppError::Invalid("请等项目停止后再确认进程清理".into()));
        }
        // 旧版本可能把清理未确认的团队回合记为 failed，或旧项目删除后已级联清除 runs 行，仍允许人工确认解锁目录。
        let run_finished = match runs::get(&conn, run_id) {
            Ok(run) => matches!(run.status.as_str(), "interrupted" | "cancelled" | "failed"),
            Err(AppError::NotFound(_)) => true,
            Err(error) => return Err(error),
        };
        if !owner.cleanup_required || !run_finished {
            return Err(AppError::Invalid("只能确认已结束运行的待清理进程".into()));
        }
        remove_owner(&conn, run_id)?;
        runtime.directories.retain(|_, id| id != run_id);
        // 同目录有多个残留时仍保持阻塞，直到逐一确认。
        for pending in load_owners(&conn)?.into_iter().filter(|o| o.cleanup_required) {
            runtime.directories.entry(PathBuf::from(pending.folder_path)).or_insert(pending.run_id);
        }
        Ok(())
    }
    pub fn make_runtime_adapter(&self, cli: &crate::cli_registry::ResolvedCli, mode: RunMode, baseline: Option<Usage>) -> AppResult<Box<dyn CliAdapter>> {
        let adapter = if cli.info.id == "dsh" {
            let settings = { let conn = self.db_lock()?; crate::dsh_config::load(&conn)? };
            Box::new(crate::adapters::dsh::DshAdapter::new(cli.program.clone(), mode).with_environment(cli).with_settings(settings)) as Box<dyn CliAdapter>
        } else { make_adapter(cli, mode, baseline)? };
        let settings = { let conn = self.db_lock()?; crate::proxy::load(&conn)? };
        let environment = crate::proxy::resolve(&settings)?.map(|proxy| crate::proxy::overrides(&proxy)).unwrap_or_default();
        Ok(Box::new(crate::proxy::ProxyAdapter::new(adapter, environment)))
    }
    pub(super) fn make_member_runtime_adapter(&self, cli: &crate::cli_registry::ResolvedCli, mode: RunMode, baseline: Option<Usage>, agent: &Agent, elevated: bool) -> AppResult<Box<dyn CliAdapter>> {
        self.make_member_runtime_adapter_for_stage(cli, mode, baseline, agent, elevated, false)
    }
    pub(super) fn make_member_runtime_adapter_for_stage(
        &self,
        cli: &crate::cli_registry::ResolvedCli,
        mode: RunMode,
        baseline: Option<Usage>,
        agent: &Agent,
        elevated: bool,
        lightweight_stage: bool,
    ) -> AppResult<Box<dyn CliAdapter>> {
        let mut adapter = self.make_runtime_adapter(cli, mode, baseline)?;
        configure_member_adapter_for_stage(adapter.as_mut(), agent, elevated, lightweight_stage)?;
        Ok(adapter)
    }
}

pub(super) fn pending_project_cleanup(conn: &Connection, project_id: &str) -> AppResult<Vec<RuntimeOwner>> {
    let project = projects::get(conn, project_id)?;
    let folder = Path::new(&project.folder_path).canonicalize().unwrap_or_else(|_| project.folder_path.into());
    Ok(load_owners(conn)?.into_iter().filter(|owner| owner.cleanup_required &&
        (owner.project_id.as_deref() == Some(project_id) || Path::new(&owner.folder_path) == folder)).collect())
}

pub(super) fn require_project_cleanup_confirmed(conn: &Connection, project_id: &str) -> AppResult<()> {
    if pending_project_cleanup(conn, project_id)?.is_empty() {
        Ok(())
    } else {
        Err(AppError::Invalid("该项目有尚未确认的进程清理，请处理后再运行".into()))
    }
}

pub fn make_adapter(cli: &crate::cli_registry::ResolvedCli, mode: RunMode, baseline: Option<Usage>) -> AppResult<Box<dyn CliAdapter>> {
    match cli.info.id.as_str() {
        "claude" => Ok(Box::new(crate::adapters::claude::ClaudeAdapter::new(cli.program.clone(), mode).with_environment(cli))),
        "codex" => Ok(Box::new(crate::adapters::codex::CodexAdapter::new(cli.program.clone(), mode, baseline).with_environment(cli))),
        "grok" => Ok(Box::new(crate::adapters::grok::GrokAdapter::new(cli.program.clone(), mode).with_environment(cli))),
        "dsh" => Ok(Box::new(crate::adapters::dsh::DshAdapter::new(cli.program.clone(), mode).with_environment(cli))),
        "pi" => Ok(Box::new(crate::adapters::pi::PiAdapter::new(cli.program.clone(), mode).with_environment(cli))),
        "antigravity" => Ok(Box::new(crate::adapters::antigravity::AntigravityAdapter::new(cli.program.clone(), mode).with_environment(cli))),
        id => Err(AppError::Invalid(format!("CLI {id} 尚未接入，请选择已接入的 CLI"))),
    }
}

pub(super) fn configure_member_adapter(adapter: &mut dyn CliAdapter, agent: &Agent, elevated: bool) -> AppResult<()> {
    configure_member_adapter_for_stage(adapter, agent, elevated, false)
}

pub(super) fn configure_member_adapter_for_stage(
    adapter: &mut dyn CliAdapter,
    agent: &Agent,
    elevated: bool,
    lightweight_stage: bool,
) -> AppResult<()> {
    let permission = crate::execution_permissions::normalize(adapter.id(), agent.execution_permission.as_deref())?;
    adapter.set_execution_permission(permission);
    let effort = crate::reasoning::for_stage(adapter.id(), agent.reasoning_effort.as_deref(), lightweight_stage);
    adapter.set_reasoning_effort(effort);
    adapter.set_elevated(elevated);
    Ok(())
}

/// 团队回合的展示状态。讨论有文本才算发言，执行一有输出就算干活，出错后不再改回。
pub fn live_status(mode: RunMode, event: &AgentEvent, current: &'static str) -> &'static str {
    if current == "error" || matches!(event, AgentEvent::Error { .. }) {
        return "error";
    }
    match (mode, event) {
        (RunMode::Execute, _) => "working",
        (RunMode::Discuss, AgentEvent::TextDelta { .. }) => "talking",
        (RunMode::Discuss, _) => current,
    }
}

/// 团队回合开始时记下请求的模型。运行记录由编排器先创建，所以这里只补写。写失败不影响回合。
pub(super) fn record_requested_model(state: &AppState, run_id: &str, model: Option<&str>) {
    if let Ok(conn) = state.db_lock() { let _ = runs::set_requested_model(&conn, run_id, model); }
}

/// 团队回合的事件处理：CLI 回报模型时写进运行记录（会话与用量仍在回合结束时由编排器落库）。
pub(super) fn record_reported_model(state: &AppState, run_id: &str, event: &AgentEvent) {
    let AgentEvent::ModelReported { model } = event else { return };
    if let Ok(conn) = state.db_lock() { let _ = runs::set_reported_model(&conn, run_id, model); }
}

/// 结果没能落库（已停止等）时，不能把回合报成成功。
pub fn finished_status(outcome_status: &str, applied: bool) -> &str {
    if !applied && outcome_status == "ok" { "failed" } else { outcome_status }
}

pub fn emit_events(app: &tauri::AppHandle, events: Vec<(&str, Value)>) {
    for (name, payload) in events { let _ = app.emit(name, payload); }
}


#[tauri::command]
pub fn get_project_runtime(state: State<'_, AppState>, project_id: String) -> AppResult<ProjectRuntime> {
    state.runtime_snapshot(&project_id)
}
#[tauri::command]
pub fn confirm_runtime_cleanup(state: State<'_, AppState>, run_id: String) -> AppResult<()> { state.confirm_cleanup(&run_id) }
/// 按成员与项目汇总已结束回合的用量；只接受项目 ID，不读 CLI 日志。
#[tauri::command]
pub fn get_project_usage(state: State<'_, AppState>, project_id: String) -> AppResult<crate::store::runs::ProjectUsage> {
    let conn = lock(&state)?;
    crate::store::runs::project_usage(&conn, &project_id)
}


#[cfg(test)]
mod runtime_tests {
    use super::{finished_status, live_status, ActiveRuns, RuntimeSnapshot};

    #[test]
    fn reservation_is_per_project_and_old_finish_cannot_remove_new_run() {
        let mut active = ActiveRuns::default();
        let first = active.reserve("项目甲", "运行一").unwrap();
        assert!(active.reserve("项目甲", "运行二").is_err());
        assert!(active.reserve("项目乙", "运行三").is_ok());
        active.cancel("项目甲");
        assert!(*first.borrow());
        active.remove("项目甲", "运行一");
        let second = active.reserve("项目甲", "运行二").unwrap();
        active.remove("项目甲", "运行一");
        assert!(active.reserve("项目甲", "运行四").is_err());
        assert!(!*second.borrow());
    }

    #[test]
    fn execution_directory_is_shared_between_projects() {
        let mut active = ActiveRuns::default();
        let dir = std::path::Path::new("/临时项目");
        active.reserve("项目甲", "运行一").unwrap();
        active.reserve_directory(dir, "运行一").unwrap();
        active.reserve("项目乙", "运行二").unwrap();
        assert!(active.reserve_directory(dir, "运行二").is_err());
        active.remove("项目乙", "运行二");
        assert!(active.reserve_directory(dir, "运行三").is_err());
        active.remove("项目甲", "运行一");
        active.reserve_directory(dir, "运行三").unwrap();
    }

    fn snapshot(project: &str, run: &str, agent: &str) -> RuntimeSnapshot {
        RuntimeSnapshot::new(project, run, agent, None, "团队讨论")
    }

    #[test]
    fn team_hold_blocks_edits_between_turns_and_one_cancel_reaches_every_member() {
        let mut active = ActiveRuns::default();
        let hold = "hold:项目甲";
        let first = active.reserve("项目甲", hold).unwrap();
        let second = first.clone();
        active.reserve_directory(std::path::Path::new("/临时项目"), hold).unwrap();
        // 回合之间没有任何成员在跑，项目仍然算运行中。
        assert!(active.ensure_project_idle("项目甲").is_err());
        assert!(active.reserve("项目甲", "另一次发送").is_err());
        assert!(active.active_snapshot("项目甲").is_none());

        active.team_started("项目甲", snapshot("项目甲", "run-1", "成员一"));
        active.team_started("项目甲", snapshot("项目甲", "run-2", "成员二"));
        active.team_status("项目甲", "run-1", "talking");
        assert_eq!(active.active_snapshot("项目甲").unwrap().run_id, "run-2", "返回最近启动的一个");
        active.team_finished("项目甲", "run-2");
        let left = active.active_snapshot("项目甲").unwrap();
        assert_eq!((left.run_id.as_str(), left.status.as_str()), ("run-1", "talking"));

        active.cancel("项目甲");
        assert!(*first.borrow() && *second.borrow(), "同一批成员共用一个取消信号");
        active.team_finished("项目甲", "run-1");
        active.remove("项目甲", hold);
        assert!(active.ensure_project_idle("项目甲").is_ok());
        assert!(active.active_snapshot("项目甲").is_none());
        active.reserve_directory(std::path::Path::new("/临时项目"), "下一次").unwrap();
        // 预留号可以重复使用，取消信号是新的。
        assert!(!*active.reserve("项目甲", hold).unwrap().borrow());
    }

    #[test]
    fn unclean_member_cleanup_keeps_the_directory_blocked_after_the_hold_ends() {
        let mut active = ActiveRuns::default();
        let dir = std::path::PathBuf::from("/临时项目");
        active.reserve("项目甲", "hold:项目甲").unwrap();
        active.reserve_directory(&dir, "hold:项目甲").unwrap();
        active.block_directory(dir.clone(), "run-残留");
        active.remove("项目甲", "hold:项目甲");
        assert!(active.reserve_directory(&dir, "下一次").is_err(), "残留未确认前目录仍然被占");
    }

    #[test]
    fn live_status_follows_mode_and_keeps_errors() {
        use crate::adapters::{AgentEvent, RunMode};
        let text = AgentEvent::TextDelta { text: "发言".into() };
        let tool = AgentEvent::ToolState { active: true };
        let session = AgentEvent::SessionStarted { session_id: "s".into() };
        let error = AgentEvent::Error { message: "失败".into() };
        // 讨论：有文本才算发言，工具和会话事件不改变状态。
        assert_eq!(live_status(RunMode::Discuss, &session, "thinking"), "thinking");
        assert_eq!(live_status(RunMode::Discuss, &tool, "thinking"), "thinking");
        assert_eq!(live_status(RunMode::Discuss, &text, "thinking"), "talking");
        assert_eq!(live_status(RunMode::Discuss, &tool, "talking"), "talking");
        // 执行：一有输出就是干活。
        assert_eq!(live_status(RunMode::Execute, &session, "thinking"), "working");
        assert_eq!(live_status(RunMode::Execute, &text, "working"), "working");
        // 出错后不被后续事件改回。
        assert_eq!(live_status(RunMode::Execute, &error, "working"), "error");
        assert_eq!(live_status(RunMode::Discuss, &text, "error"), "error");
    }

    #[test]
    fn finished_status_never_reports_ok_when_the_outcome_was_not_applied() {
        assert_eq!(finished_status("ok", true), "ok");
        assert_eq!(finished_status("ok", false), "failed");
        assert_eq!(finished_status("cancelled", false), "cancelled");
        assert_eq!(finished_status("timeout", false), "timeout");
        assert_eq!(finished_status("failed", true), "failed");
    }
}

