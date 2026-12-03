//! 组长回合最终文本末尾的 `imates` 指令块。
//! 只认唯一、闭合、位于末尾的围栏；围栏前的文字是发言，不参与调度。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{AppError, AppResult};
use crate::store::agents::Agent;
use crate::store::instructions::TaskDeliverables;

const TITLE_MAX: usize = 200;
const TOPIC_MAX: usize = 4_000;
const LONG_MAX: usize = 16_000;
const BLOCK_MAX_BYTES: usize = 128 * 1024;

/// 指令所处阶段。与 `instructions.phase` 的取值对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Triage,
    Discuss,
    Decide,
    Execute,
    Review,
    Intervention,
    Direct,
}

/// 返工校验所需的目标任务。调用方只传入本条指令当前批次中未被替代的任务。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLimit {
    pub id: String,
    pub status: String,
    pub rework_count: u32,
}

/// 调用方只传本条指令的任务，供派工前验证替代关系。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplacementLimit {
    pub id: String,
    pub status: String,
    pub superseded: bool,
}

/// 阶段、返工与任务替代护栏。讨论轮数按整条指令累计；上限来自指令冻结的运行设置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitContext {
    pub discuss_rounds: u32,
    /// 整条指令允许的讨论轮数上限。
    pub discuss_round_limit: u32,
    /// 单个任务允许的返工次数上限。
    pub rework_limit: u32,
    pub rework_tasks: Vec<TaskLimit>,
    pub replacement_tasks: Vec<ReplacementLimit>,
}

/// 干预研判才允许的处置。其他阶段出现该字段即拒绝。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Continue,
    End,
    Replace,
}

/// 返工清单中的一项。支持单任务简写与多任务并行批量打回。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReworkItem {
    pub task_id: String,
    pub feedback: String,
}

/// 三种协作语义：`independent`（盲出独立方案）、`advisor`（当顾问评议）、`review`（风险分级审查）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CollabMode {
    Independent,
    Advisor,
    Review,
}

impl CollabMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Independent => "独立出方案",
            Self::Advisor => "顾问评议",
            Self::Review => "风险审查",
        }
    }
}

/// 组长向用户发起选项确认时的单个候选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AskOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub recommended: bool,
}

/// 挂起等待用户点选的组长确认问题。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingQuestion {
    pub question: String,
    pub options: Vec<AskOption>,
}

/// 已绑定成员 ID 的动作。`to` 是 Agent ID，不再是显示名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionKind {
    Reply { message: String },
    Discuss { to: Vec<String>, topic: String, mode: Option<CollabMode> },
    Assign { decision: String, tasks: Vec<AssignedTask> },
    Rework { items: Vec<ReworkItem> },
    Ask { question: String, options: Vec<AskOption> },
}

/// 派工清单中的一项。`to` 是绑定后的 Agent ID。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignedTask {
    pub to: String,
    pub title: String,
    pub detail: String,
    pub replaces_task_id: Option<String>,
    pub deliverables: Option<TaskDeliverables>,
}

/// 解析后的动作，以及干预阶段的处置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolAction {
    pub kind: ActionKind,
    pub disposition: Option<Disposition>,
}

/// 围栏前的发言与围栏内的动作分开保存。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLeaderTurn {
    pub speech: String,
    pub action: ProtocolAction,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawTask {
    to: String,
    title: String,
    detail: String,
    #[serde(default, alias = "replaces_task_id")]
    replaces_task_id: Option<String>,
    #[serde(default)]
    deliverables: Option<TaskDeliverables>,
}

/// 解析组长最终文本。失败时错误信息点明字段或成员。
pub fn parse_final(
    final_text: &str,
    phase: Phase,
    agents: &[Agent],
    limits: &LimitContext,
) -> AppResult<ParsedLeaderTurn> {
    let (speech, json) = split_trailing_fence(final_text)?;
    if json.len() > BLOCK_MAX_BYTES {
        return Err(invalid("指令块超过 128 KiB"));
    }
    let action = parse_action(&json, agents)?;
    validate_phase(phase, &action, limits)?;
    validate_replacements(&action, limits)?;
    Ok(ParsedLeaderTurn { speech, action })
}

/// 查询返工目标前先按正式协议定位围栏，并按相同规则裁掉编号的首尾空白。
/// 兼容单个 `task_id` 与批量 `tasks` 数组。
pub(super) fn rework_target_ids(text: &str) -> Vec<String> {
    let Ok((_, json)) = split_trailing_fence(text) else { return Vec::new(); };
    if json.len() > BLOCK_MAX_BYTES { return Vec::new(); }
    let Ok(value) = serde_json::from_str::<Value>(&json) else { return Vec::new(); };
    if value["action"].as_str() != Some("rework") { return Vec::new(); }
    if let Some(items) = value.get("tasks").and_then(Value::as_array) {
        let mut ids = Vec::new();
        for item in items {
            let raw = item.get("task_id").or_else(|| item.get("taskId")).and_then(Value::as_str);
            if let Some(id) = raw.map(str::trim).filter(|id| !id.is_empty()) {
                if !ids.iter().any(|existing| existing == id) {
                    ids.push(id.to_string());
                }
            }
        }
        return ids;
    }
    value["task_id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(|id| vec![id.to_string()])
        .unwrap_or_default()
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::Invalid(message.into())
}

/// 末尾空白可以忽略。围栏语言必须正好是 `imates`，且全文只能有一个这样的围栏。
fn split_trailing_fence(text: &str) -> AppResult<(String, String)> {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return Err(invalid("缺少末尾 imates 指令块"));
    }

    let mut open_at = None;
    let mut open_count = 0;
    let mut offset = 0;
    for line in trimmed.split_inclusive('\n') {
        let content = line.trim_end_matches(['\n', '\r']).trim();
        if content == "```imates" {
            open_count += 1;
            if open_at.is_none() {
                open_at = Some(offset);
            }
        }
        offset += line.len();
    }
    if open_count != 1 {
        return Err(invalid(if open_count == 0 {
            "缺少末尾 imates 指令块"
        } else {
            "只能有一个 imates 指令块"
        }));
    }
    let open_at = open_at.expect("已确认存在唯一围栏");

    let last_line_start = trimmed.rfind('\n').map(|index| index + 1).unwrap_or(0);
    let last_line = trimmed[last_line_start..].trim_end_matches('\r').trim();
    if last_line != "```" {
        return Err(invalid("imates 指令块未闭合或未位于最终文本末尾"));
    }
    let Some(open_newline) = trimmed[open_at..].find('\n') else {
        return Err(invalid("imates 指令块未闭合"));
    };
    let open_line_end = open_at + open_newline;
    if open_line_end >= last_line_start {
        return Err(invalid("imates 指令块未闭合"));
    }

    let json = trimmed[open_line_end + 1..last_line_start].trim();
    if json.is_empty() {
        return Err(invalid("指令块为空"));
    }
    let speech = trimmed[..open_at].trim_end().to_string();
    Ok((speech, json.to_string()))
}

fn parse_action(json: &str, agents: &[Agent]) -> AppResult<ProtocolAction> {
    let value: Value = serde_json::from_str(json).map_err(|error| invalid(format!("指令 JSON 无法解析：{error}")))?;
    let obj = value.as_object().ok_or_else(|| invalid("指令必须是 JSON 对象"))?;
    let action = match obj.get("action") {
        Some(Value::String(action)) => action.as_str(),
        Some(_) => return Err(invalid("action 类型不符")),
        None => return Err(invalid("缺少 action")),
    };
    let disposition = parse_disposition(obj.get("disposition"))?;
    let kind = match action {
        "reply" => {
            expect_keys(obj, &["action", "message", "disposition"])?;
            ActionKind::Reply { message: require_text(obj.get("message"), "message", LONG_MAX)? }
        }
        "discuss" => {
            expect_keys(obj, &["action", "to", "topic", "mode", "disposition"])?;
            let mode = parse_collab_mode(obj.get("mode"))?;
            ActionKind::Discuss {
                to: bind_members(obj.get("to"), agents)?,
                topic: require_text(obj.get("topic"), "topic", TOPIC_MAX)?,
                mode,
            }
        }
        "ask" => {
            expect_keys(obj, &["action", "question", "options", "disposition"])?;
            let question = require_text(obj.get("question"), "question", 500)?;
            let options = parse_ask_options(obj.get("options"))?;
            ActionKind::Ask { question, options }
        }
        "assign" => {
            expect_keys(obj, &["action", "decision", "tasks", "disposition"])?;
            ActionKind::Assign {
                decision: require_text(obj.get("decision"), "decision", LONG_MAX)?,
                tasks: parse_tasks(obj.get("tasks"), agents)?,
            }
        }
        "rework" => {
            expect_keys(obj, &["action", "task_id", "feedback", "tasks", "disposition"])?;
            let items = if let Some(tasks_value) = obj.get("tasks") {
                if obj.contains_key("task_id") || obj.contains_key("feedback") {
                    return Err(invalid("rework 使用 tasks 批量返工时不能同时提供顶层 task_id 或 feedback"));
                }
                parse_rework_items(tasks_value)?
            } else {
                vec![ReworkItem {
                    task_id: require_text(obj.get("task_id"), "task_id", LONG_MAX)?,
                    feedback: require_text(obj.get("feedback"), "feedback", LONG_MAX)?,
                }]
            };
            ActionKind::Rework { items }
        }
        other => return Err(invalid(format!("未知 action：{other}"))),
    };
    Ok(ProtocolAction { kind, disposition })
}

fn expect_keys(obj: &serde_json::Map<String, Value>, allowed: &[&str]) -> AppResult<()> {
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(invalid(format!("未知字段 {key}")));
        }
    }
    Ok(())
}

fn parse_collab_mode(value: Option<&Value>) -> AppResult<Option<CollabMode>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => match raw.trim() {
            "independent" => Ok(Some(CollabMode::Independent)),
            "advisor" => Ok(Some(CollabMode::Advisor)),
            "review" => Ok(Some(CollabMode::Review)),
            other => Err(invalid(format!("未知 discuss.mode：{other}（仅允许 independent、advisor 或 review）"))),
        },
        Some(_) => Err(invalid("mode 类型不符")),
    }
}

fn parse_ask_options(value: Option<&Value>) -> AppResult<Vec<AskOption>> {
    let Some(Value::Array(items)) = value else {
        return Err(invalid("options 必须是包含 2 到 5 个候选项的数组"));
    };
    if !(2..=5).contains(&items.len()) {
        return Err(invalid("ask.options 须提供 2 到 5 个候选项"));
    }
    let mut parsed = Vec::with_capacity(items.len());
    let mut seen = std::collections::BTreeSet::new();
    for item in items {
        let mut opt: AskOption = serde_json::from_value(item.clone())
            .map_err(|err| invalid(format!("ask.options 项格式无效：{err}")))?;
        opt.label = opt.label.trim().to_string();
        opt.description = opt.description.trim().to_string();
        if opt.label.is_empty() || opt.label.chars().count() > 120 {
            return Err(invalid("ask.options.label 须为 1 到 120 个字符"));
        }
        if opt.description.chars().count() > 400 {
            return Err(invalid("ask.options.description 不能超过 400 个字符"));
        }
        if !seen.insert(opt.label.to_lowercase()) {
            return Err(invalid(format!("ask.options 存在重复选项：{}", opt.label)));
        }
        parsed.push(opt);
    }
    if !parsed.iter().any(|opt| opt.recommended) {
        parsed[0].recommended = true;
    }
    Ok(parsed)
}

fn parse_disposition(value: Option<&Value>) -> AppResult<Option<Disposition>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let text = value.as_str().ok_or_else(|| invalid("disposition 类型不符"))?;
    match text {
        "continue" => Ok(Some(Disposition::Continue)),
        "end" => Ok(Some(Disposition::End)),
        "replace" => Ok(Some(Disposition::Replace)),
        other => Err(invalid(format!("disposition「{other}」无效"))),
    }
}

fn require_text(value: Option<&Value>, field: &str, max_chars: usize) -> AppResult<String> {
    let Some(value) = value else {
        return Err(invalid(format!("缺少 {field}")));
    };
    let text = value.as_str().ok_or_else(|| invalid(format!("{field} 类型不符")))?;
    let text = text.trim();
    if text.is_empty() {
        return Err(invalid(format!("{field} 不能为空")));
    }
    if text.chars().count() > max_chars {
        return Err(invalid(format!("{field} 超过长度限制")));
    }
    Ok(text.to_string())
}

fn bind_members(value: Option<&Value>, agents: &[Agent]) -> AppResult<Vec<String>> {
    let Some(value) = value else {
        return Err(invalid("缺少 to"));
    };
    let list = value.as_array().ok_or_else(|| invalid("to 类型不符"))?;
    if list.is_empty() || list.len() > 8 {
        return Err(invalid("to 的成员数必须在 1 到 8 之间"));
    }
    let mut ids = Vec::with_capacity(list.len());
    for item in list {
        let name = item.as_str().ok_or_else(|| invalid("to 类型不符"))?;
        let id = bind_member(name, agents)?;
        if ids.iter().any(|existing| existing == &id) {
            return Err(invalid(format!("成员「{name}」重复")));
        }
        ids.push(id);
    }
    Ok(ids)
}

fn bind_member(raw: &str, agents: &[Agent]) -> AppResult<String> {
    let key = member_key(raw);
    if key.is_empty() {
        return Err(invalid(format!("成员「{raw}」无效")));
    }
    let mut found = None;
    for agent in agents {
        if agent.name.trim().to_lowercase() == key {
            if found.is_some() {
                return Err(invalid(format!("成员「{raw}」不唯一")));
            }
            found = Some(agent.id.clone());
        }
    }
    found.ok_or_else(|| invalid(format!("成员「{raw}」无效")))
}

/// 去掉开头一个 `@`，再按与创建判重相同的规则归一化。
fn member_key(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix('@').unwrap_or(trimmed);
    stripped.trim().to_lowercase()
}

fn parse_tasks(value: Option<&Value>, agents: &[Agent]) -> AppResult<Vec<AssignedTask>> {
    let Some(value) = value else {
        return Err(invalid("缺少 tasks"));
    };
    let list = value.as_array().ok_or_else(|| invalid("tasks 类型不符"))?;
    if list.is_empty() || list.len() > 8 {
        return Err(invalid("tasks 的数量必须在 1 到 8 之间"));
    }
    let mut tasks = Vec::with_capacity(list.len());
    for item in list {
        let raw: RawTask = serde_json::from_value(item.clone()).map_err(|error| invalid(format!("任务字段无效：{error}")))?;
        let replaces_task_id = match raw.replaces_task_id {
            Some(value) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return Err(invalid("replaces_task_id 不能为空"));
                }
                Some(trimmed.to_string())
            }
            None => None,
        };
        let assignee_id = bind_member(&raw.to, agents)?;
        let deliverables = normalize_deliverables(raw.deliverables)?;
        if deliverables.as_ref().and_then(|d| d.check_command.as_deref()).is_some_and(|c| !c.trim().is_empty()) {
            if let Some(member) = agents.iter().find(|a| a.id == assignee_id) {
                if !crate::execution_permissions::allows_host_check_command(
                    &member.cli,
                    member.execution_permission.as_deref(),
                    false,
                ) {
                    return Err(invalid(format!(
                        "成员「{}」当前执行权限档位禁止运行终端命令，不能为其声明 deliverables.checkCommand",
                        member.name
                    )));
                }
            }
        }
        tasks.push(AssignedTask {
            to: assignee_id,
            title: require_text(Some(&Value::String(raw.title)), "title", TITLE_MAX)?,
            detail: require_text(Some(&Value::String(raw.detail)), "detail", LONG_MAX)?,
            replaces_task_id,
            deliverables,
        });
    }
    Ok(tasks)
}

fn normalize_deliverables(raw: Option<TaskDeliverables>) -> AppResult<Option<TaskDeliverables>> {
    let Some(raw) = raw else { return Ok(None); };
    if raw.files.len() > 12 {
        return Err(invalid("deliverables.files 最多 12 项"));
    }
    if raw.required_headings.len() > 12 {
        return Err(invalid("deliverables.requiredHeadings 最多 12 项"));
    }
    if raw.criteria.len() > 10 {
        return Err(invalid("deliverables.criteria 最多 10 项"));
    }
    if raw.forbidden_terms.len() > 32 {
        return Err(invalid("deliverables.forbiddenTerms 最多 32 项"));
    }
    if raw.required_terms.len() > 16 {
        return Err(invalid("deliverables.requiredTerms 最多 16 项"));
    }
    let mut files = Vec::with_capacity(raw.files.len());
    for file in raw.files {
        let trimmed = file.trim().replace('\\', "/");
        if trimmed.is_empty() || trimmed.chars().count() > 240 || trimmed.chars().any(char::is_control) {
            return Err(invalid("deliverables.files 路径无效"));
        }
        if trimmed.starts_with('/') || trimmed.contains(':') {
            return Err(invalid("deliverables.files 必须使用项目内相对路径"));
        }
        let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
        if segments.is_empty()
            || segments.iter().any(|s| *s == ".." || *s == ".")
            || segments[0].eq_ignore_ascii_case(".imates")
        {
            return Err(invalid("deliverables.files 禁止越出项目目录或指向 .imates/"));
        }
        files.push(segments.join("/"));
    }
    let mut required_headings = Vec::with_capacity(raw.required_headings.len());
    for heading in raw.required_headings {
        let trimmed = heading.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 160 || trimmed.chars().any(char::is_control) {
            return Err(invalid("deliverables.requiredHeadings 条目无效"));
        }
        required_headings.push(trimmed.to_string());
    }
    let mut criteria = Vec::with_capacity(raw.criteria.len());
    for item in raw.criteria {
        let trimmed = item.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 300 || trimmed.chars().any(char::is_control) {
            return Err(invalid("deliverables.criteria 条目无效"));
        }
        criteria.push(trimmed.to_string());
    }
    let check_command = match raw.check_command {
        Some(cmd) => {
            let trimmed = cmd.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.chars().count() > 300 || trimmed.chars().any(char::is_control) {
                return Err(invalid("deliverables.checkCommand 无效或过长"));
            } else {
                Some(trimmed.to_string())
            }
        }
        None => None,
    };
    let mut forbidden_terms = Vec::with_capacity(raw.forbidden_terms.len());
    for term in raw.forbidden_terms {
        let trimmed = term.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 120 || trimmed.chars().any(char::is_control) {
            return Err(invalid("deliverables.forbiddenTerms 条目无效"));
        }
        if !forbidden_terms.iter().any(|existing: &String| existing.eq_ignore_ascii_case(trimmed)) {
            forbidden_terms.push(trimmed.to_string());
        }
    }
    let mut required_terms = Vec::with_capacity(raw.required_terms.len());
    for term in raw.required_terms {
        let trimmed = term.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 240 || trimmed.chars().any(char::is_control) {
            return Err(invalid("deliverables.requiredTerms 条目无效"));
        }
        if !required_terms.iter().any(|existing: &String| existing.eq_ignore_ascii_case(trimmed)) {
            required_terms.push(trimmed.to_string());
        }
    }
    let normalized = TaskDeliverables { files, required_headings, criteria, check_command, forbidden_terms, required_terms };
    Ok((!normalized.is_empty()).then_some(normalized))
}

fn parse_rework_items(value: &Value) -> AppResult<Vec<ReworkItem>> {
    let list = value.as_array().ok_or_else(|| invalid("rework.tasks 必须是数组"))?;
    if list.is_empty() {
        return Err(invalid("rework.tasks 不能为空"));
    }
    let mut items = Vec::with_capacity(list.len());
    let mut seen = std::collections::HashSet::new();
    for raw in list {
        let obj = raw.as_object().ok_or_else(|| invalid("rework.tasks 的每一项必须是对象"))?;
        expect_keys(obj, &["task_id", "taskId", "feedback"])?;
        if obj.contains_key("task_id") && obj.contains_key("taskId") {
            return Err(invalid("rework.tasks 项不能同时提供 task_id 和 taskId"));
        }
        let task_id = require_text(obj.get("task_id").or_else(|| obj.get("taskId")), "task_id", LONG_MAX)?;
        if !seen.insert(task_id.clone()) {
            return Err(invalid(format!("rework.tasks 包含重复的 task_id「{task_id}」")));
        }
        let feedback = require_text(obj.get("feedback"), "feedback", LONG_MAX)?;
        items.push(ReworkItem { task_id, feedback });
    }
    Ok(items)
}

fn validate_phase(phase: Phase, action: &ProtocolAction, limits: &LimitContext) -> AppResult<()> {
    if phase != Phase::Intervention && action.disposition.is_some() {
        return Err(invalid("当前阶段不能使用 disposition"));
    }
    match phase {
        Phase::Triage => match &action.kind {
            ActionKind::Reply { .. }
            | ActionKind::Discuss { .. }
            | ActionKind::Assign { .. }
            | ActionKind::Ask { .. } => Ok(()),
            ActionKind::Rework { .. } => Err(invalid("研判阶段不能使用 rework")),
        },
        Phase::Decide => match &action.kind {
            ActionKind::Reply { .. } | ActionKind::Assign { .. } | ActionKind::Ask { .. } => Ok(()),
            ActionKind::Discuss { .. } if limits.discuss_rounds < limits.discuss_round_limit => Ok(()),
            ActionKind::Discuss { .. } => Err(invalid(format!("讨论已达 {} 轮，裁定必须使用 assign 或 reply", limits.discuss_round_limit))),
            ActionKind::Rework { .. } => Err(invalid("裁定阶段不能使用 rework")),
        },
        Phase::Review => match &action.kind {
            ActionKind::Reply { .. } | ActionKind::Assign { .. } | ActionKind::Ask { .. } => Ok(()),
            ActionKind::Rework { items } => validate_rework(items, limits),
            ActionKind::Discuss { .. } if limits.discuss_rounds < limits.discuss_round_limit => Ok(()),
            ActionKind::Discuss { .. } => Err(invalid(format!(
                "审校或讨论已达 {} 轮，验收必须使用 reply、rework 或 assign",
                limits.discuss_round_limit
            ))),
        },
        Phase::Intervention => match (&action.kind, action.disposition) {
            (ActionKind::Reply { .. }, Some(Disposition::Continue | Disposition::End)) => Ok(()),
            (ActionKind::Assign { .. }, Some(Disposition::Replace)) => Ok(()),
            _ => Err(invalid("干预阶段只接受 reply+continue、reply+end 或 assign+replace")),
        },
        Phase::Discuss | Phase::Execute | Phase::Direct => Err(invalid("当前阶段不接受组长指令")),
    }
}

fn validate_rework(items: &[ReworkItem], limits: &LimitContext) -> AppResult<()> {
    if items.is_empty() {
        return Err(invalid("rework 至少需要一个目标任务"));
    }
    for item in items {
        let Some(task) = limits.rework_tasks.iter().find(|task| task.id == item.task_id) else {
            return Err(invalid("rework 的 task_id 必须指向本条指令当前批次中未被替代的任务，需要继续处理时请用 assign 派工"));
        };
        if task.status != "done" && task.status != "failed" {
            return Err(invalid(format!("任务状态 {} 不能返工", task.status)));
        }
        if task.rework_count >= limits.rework_limit {
            return Err(invalid(format!("任务已达返工上限（{} 次）", limits.rework_limit)));
        }
    }
    Ok(())
}

fn validate_replacements(action: &ProtocolAction, limits: &LimitContext) -> AppResult<()> {
    let ActionKind::Assign { tasks, .. } = &action.kind else { return Ok(()) };
    let mut seen = std::collections::HashSet::new();
    for id in tasks.iter().filter_map(|task| task.replaces_task_id.as_deref()) {
        let Some(old) = limits.replacement_tasks.iter().find(|task| task.id == id) else {
            return Err(invalid(format!("replaces_task_id「{id}」不属于本条指令或不存在；跨指令重试请新建任务，不要填写 replaces_task_id")));
        };
        if old.superseded {
            return Err(invalid(format!("replaces_task_id「{id}」已经被替代")));
        }
        if !matches!(old.status.as_str(), "failed" | "cancelled") {
            return Err(invalid(format!("replaces_task_id「{id}」的状态 {} 不能替代，只允许 failed/cancelled", old.status)));
        }
        if !seen.insert(id) {
            return Err(invalid(format!("replaces_task_id「{id}」不能在同一批派工中重复替代")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::agents::Agent;

    fn agent(id: &str, name: &str) -> Agent {
        Agent {
            id: id.into(), project_id: "p".into(), name: name.into(), role: "开发".into(),
            persona: "x".into(), persona_dirty: false, cli: "claude".into(), model: None,
            is_leader: id == "a", session_id: None, last_seen_message_id: None, seat_index: 0, created_at: 1,
            reasoning_effort: None, execution_permission: None, session_context_tokens: None,
        }
    }
    fn limits(rounds: u32, task: Option<TaskLimit>) -> LimitContext {
        LimitContext {
            discuss_rounds: rounds,
            discuss_round_limit: 3,
            rework_limit: 2,
            rework_tasks: task.into_iter().collect(),
            replacement_tasks: Vec::new(),
        }
    }

    #[test]
    fn batch_rework_parses_multiple_tasks_and_rejects_duplicates_or_mixed_fields() {
        let agents = vec![agent("a", "组长"), agent("b", "前端")];
        let batch = "```imates\n{\"action\":\"rework\",\"tasks\":[{\"task_id\":\"t1\",\"feedback\":\"统一满减口径\"},{\"taskId\":\"t2\",\"feedback\":\"修正毛利率尾数\"}]}\n```";
        assert_eq!(rework_target_ids(batch), vec!["t1", "t2"]);
        let ctx = LimitContext {
            discuss_rounds: 0,
            discuss_round_limit: 3,
            rework_limit: 2,
            rework_tasks: vec![task("t1", "done", 0), task("t2", "done", 1)],
            replacement_tasks: Vec::new(),
        };
        let parsed = parse_final(batch, Phase::Review, &agents, &ctx).unwrap();
        assert_eq!(
            parsed.action.kind,
            ActionKind::Rework {
                items: vec![
                    ReworkItem { task_id: "t1".into(), feedback: "统一满减口径".into() },
                    ReworkItem { task_id: "t2".into(), feedback: "修正毛利率尾数".into() },
                ]
            }
        );

        let dup = "```imates\n{\"action\":\"rework\",\"tasks\":[{\"task_id\":\"t1\",\"feedback\":\"a\"},{\"task_id\":\"t1\",\"feedback\":\"b\"}]}\n```";
        assert!(parse_final(dup, Phase::Review, &agents, &ctx).unwrap_err().to_string().contains("重复"));

        let mixed = "```imates\n{\"action\":\"rework\",\"task_id\":\"t1\",\"tasks\":[{\"task_id\":\"t1\",\"feedback\":\"a\"}]}\n```";
        assert!(parse_final(mixed, Phase::Review, &agents, &ctx).unwrap_err().to_string().contains("不能同时提供"));

        let over_limit = LimitContext { rework_tasks: vec![task("t1", "done", 0), task("t2", "done", 2)], ..ctx };
        assert!(parse_final(batch, Phase::Review, &agents, &over_limit).unwrap_err().to_string().contains("返工上限"));
    }

    #[test]
    fn discuss_and_rework_limits_come_from_the_context_not_constants() {
        let agents = vec![agent("a", "组长"), agent("b", "前端")];
        let discuss = "```imates\n{\"action\":\"discuss\",\"to\":[\"前端\"],\"topic\":\"再议\"}\n```";
        let mut one_round = limits(1, None);
        one_round.discuss_round_limit = 1;
        let error = parse_final(discuss, Phase::Decide, &agents, &one_round).unwrap_err().to_string();
        assert!(error.contains("讨论已达 1 轮"), "{error}");
        let mut five_rounds = limits(3, None);
        five_rounds.discuss_round_limit = 5;
        assert!(parse_final(discuss, Phase::Decide, &agents, &five_rounds).is_ok());

        let rework = "```imates\n{\"action\":\"rework\",\"task_id\":\"t1\",\"feedback\":\"重做\"}\n```";
        let mut no_rework = limits(0, Some(task("t1", "done", 0)));
        no_rework.rework_limit = 0;
        let error = parse_final(rework, Phase::Review, &agents, &no_rework).unwrap_err().to_string();
        assert!(error.contains("返工上限"), "{error}");
        let mut three_reworks = limits(0, Some(task("t1", "done", 2)));
        three_reworks.rework_limit = 3;
        assert!(parse_final(rework, Phase::Review, &agents, &three_reworks).is_ok());
    }
    #[test]
    fn assign_rejects_replacement_outside_current_instruction() {
        let agents = vec![agent("a", "前端")];
        let action = serde_json::json!({"action":"assign","decision":"重试","tasks":[{
            "to":"前端","title":"重试","detail":"重新执行","replaces_task_id":"旧指令或不存在的任务"
        }]}).to_string();
        let fence = char::from(96).to_string().repeat(3);
        let text = [format!("{fence}imates"), action, fence].join("\n");
        let error = parse_final(&text, Phase::Triage, &agents, &limits(0, None)).unwrap_err().to_string();
        assert!(error.contains("replaces_task_id") && error.contains("本条指令"), "{error}");
    }
    #[test]
    fn replacement_requires_unreplaced_failed_or_cancelled_task_and_unique_target() {
        let agents = vec![agent("a", "前端")];
        let fence = char::from(96).to_string().repeat(3);
        for (status, superseded, count, expected) in [
            ("failed", false, 1, None), ("cancelled", false, 1, None),
            ("failed", true, 1, Some("已经被替代")),
            ("pending", false, 1, Some("不能替代")), ("running", false, 1, Some("不能替代")),
            ("done", false, 1, Some("不能替代")), ("failed", false, 2, Some("重复替代")),
        ] {
            let task = serde_json::json!({"to":"前端","title":"新任务","detail":"完成","replaces_task_id":"old"});
            let action = serde_json::json!({"action":"assign","decision":"重试","tasks":vec![task; count]}).to_string();
            let text = [format!("{fence}imates"), action, fence.clone()].join("\n");
            let mut context = limits(0, None);
            context.replacement_tasks.push(ReplacementLimit { id: "old".into(), status: status.into(), superseded });
            let result = parse_final(&text, Phase::Review, &agents, &context);
            match expected {
                None => assert!(result.is_ok(), "{result:?}"),
                Some(reason) => assert!(result.unwrap_err().to_string().contains(reason)),
            }
        }
    }
    fn task(id: &str, status: &str, rework: u32) -> TaskLimit {
        TaskLimit { id: id.into(), status: status.into(), rework_count: rework }
    }

    #[test]
    fn trailing_discuss_binds_members_and_keeps_the_speech() {
        let agents = vec![agent("a", " 前端 "), agent("b", "测试")];
        let text = "先说结论。\n```imates\n{\"action\":\"discuss\",\"to\":[\"@前端\",\"测试\"],\"topic\":\"登录校验\"}\n```";
        let parsed = parse_final(text, Phase::Triage, &agents, &limits(0, None)).unwrap();
        assert_eq!(parsed.speech, "先说结论。");
        assert!(!parsed.speech.contains("action"));
        match parsed.action.kind {
            ActionKind::Discuss { to, topic, mode } => {
                assert_eq!(to, vec!["a".to_string(), "b".to_string()]);
                assert_eq!(topic, "登录校验");
                assert_eq!(mode, None);
            }
            other => panic!("意外动作：{other:?}"),
        }
        assert_eq!(parsed.action.disposition, None);
    }

    #[test]
    fn middle_unclosed_and_duplicate_fences_are_rejected() {
        let agents = vec![agent("a", "前端")];
        let limits = limits(0, None);
        let middle = "开头\n```imates\n{\"action\":\"reply\",\"message\":\"好\"}\n```\n结尾";
        assert!(parse_final(middle, Phase::Triage, &agents, &limits).is_err());
        let open = "```imates\n{\"action\":\"reply\",\"message\":\"好\"}";
        assert!(parse_final(open, Phase::Triage, &agents, &limits).is_err());
        let two = "```imates\n{\"action\":\"reply\",\"message\":\"一\"}\n```\n```imates\n{\"action\":\"reply\",\"message\":\"二\"}\n```";
        assert!(parse_final(two, Phase::Triage, &agents, &limits).is_err());
    }

    #[test]
    fn unknown_empty_and_overlong_fields_are_rejected() {
        let agents = vec![agent("a", "前端")];
        let limits = limits(0, None);
        let unknown = "```imates\n{\"action\":\"reply\",\"message\":\"好\",\"extra\":1}\n```";
        assert!(parse_final(unknown, Phase::Triage, &agents, &limits).is_err());
        let empty = "```imates\n{\"action\":\"reply\",\"message\":\"  \"}\n```";
        assert!(parse_final(empty, Phase::Triage, &agents, &limits).unwrap_err().to_string().contains("message"));
        let title = "超".repeat(201);
        let assign = format!("```imates\n{{\"action\":\"assign\",\"decision\":\"做\",\"tasks\":[{{\"to\":\"前端\",\"title\":\"{title}\",\"detail\":\"细节\"}}]}}\n```");
        assert!(parse_final(&assign, Phase::Triage, &agents, &limits).unwrap_err().to_string().contains("title"));
    }

    #[test]
    fn duplicate_and_unknown_members_are_rejected() {
        let agents = vec![agent("a", "前端"), agent("b", "测试")];
        let limits = limits(0, None);
        let dup = "```imates\n{\"action\":\"discuss\",\"to\":[\"前端\",\"前端\"],\"topic\":\"题\"}\n```";
        assert!(parse_final(dup, Phase::Triage, &agents, &limits).is_err());
        let missing = "```imates\n{\"action\":\"discuss\",\"to\":[\"产品\"],\"topic\":\"题\"}\n```";
        assert!(parse_final(missing, Phase::Triage, &agents, &limits).unwrap_err().to_string().contains("产品"));
    }

    #[test]
    fn triage_rejects_rework_and_review_checks_task_state() {
        let agents = vec![agent("a", "前端")];
        let rework = "```imates\n{\"action\":\"rework\",\"task_id\":\"t1\",\"feedback\":\"重做\"}\n```";
        assert!(parse_final(rework, Phase::Triage, &agents, &limits(0, Some(task("t1", "failed", 0)))).is_err());
        assert!(parse_final(rework, Phase::Review, &agents, &limits(0, Some(task("t1", "done", 1)))).is_ok());
        assert!(parse_final(rework, Phase::Review, &agents, &limits(0, Some(task("t1", "failed", 0)))).is_ok());
        assert!(parse_final(rework, Phase::Review, &agents, &limits(0, Some(task("t1", "cancelled", 0)))).is_err());
        assert!(parse_final(rework, Phase::Review, &agents, &limits(0, Some(task("other", "failed", 0)))).is_err());
        assert!(parse_final(rework, Phase::Review, &agents, &limits(0, Some(task("t1", "failed", 2)))).is_err());
    }

    #[test]
    fn intervention_accepts_only_continue_end_and_replace() {
        let agents = vec![agent("a", "前端")];
        let limits = limits(1, None);
        let ok_continue = "```imates\n{\"action\":\"reply\",\"message\":\"继续\",\"disposition\":\"continue\"}\n```";
        let parsed = parse_final(ok_continue, Phase::Intervention, &agents, &limits).unwrap();
        assert_eq!(parsed.action.disposition, Some(Disposition::Continue));
        let ok_end = "```imates\n{\"action\":\"reply\",\"message\":\"结束\",\"disposition\":\"end\"}\n```";
        assert_eq!(parse_final(ok_end, Phase::Intervention, &agents, &limits).unwrap().action.disposition, Some(Disposition::End));
        let ok_replace = "```imates\n{\"action\":\"assign\",\"decision\":\"换一批\",\"disposition\":\"replace\",\"tasks\":[{\"to\":\"前端\",\"title\":\"新任务\",\"detail\":\"重做这一块\"}]}\n```";
        assert_eq!(parse_final(ok_replace, Phase::Intervention, &agents, &limits).unwrap().action.disposition, Some(Disposition::Replace));
        let bad = "```imates\n{\"action\":\"discuss\",\"to\":[\"前端\"],\"topic\":\"题\",\"disposition\":\"continue\"}\n```";
        assert!(parse_final(bad, Phase::Intervention, &agents, &limits).is_err());
        let outside = "```imates\n{\"action\":\"reply\",\"message\":\"好\",\"disposition\":\"continue\"}\n```";
        assert!(parse_final(outside, Phase::Triage, &agents, &limits).is_err());
    }

    #[test]
    fn assign_parses_valid_deliverables_and_rejects_unsafe_paths() {
        let agents = vec![agent("a", "调研")];
        let lim = limits(0, None);
        let ok = "派工。\n```imates\n{\"action\":\"assign\",\"decision\":\"产出调研报告\",\"tasks\":[{\"to\":\"调研\",\"title\":\"写报告\",\"detail\":\"写完整报告\",\"deliverables\":{\"files\":[\"docs/report.md\"],\"requiredHeadings\":[\"核心结论\",\"竞品对比\"],\"criteria\":[\"数据带来源\"],\"checkCommand\":\"echo ok\"}}]}\n```";
        let parsed = parse_final(ok, Phase::Triage, &agents, &lim).unwrap();
        let ActionKind::Assign { tasks, .. } = parsed.action.kind else { panic!("expected assign") };
        let deliverables = tasks[0].deliverables.as_ref().expect("deliverables should parse");
        assert_eq!(deliverables.files, vec!["docs/report.md"]);
        assert_eq!(deliverables.required_headings, vec!["核心结论", "竞品对比"]);
        assert_eq!(deliverables.criteria, vec!["数据带来源"]);
        assert_eq!(deliverables.check_command.as_deref(), Some("echo ok"));

        for bad_path in ["/etc/passwd", "../secret.md", "docs/../out.md", ".imates/rules/a.md", "C:\\temp\\a.txt", ""] {
            let payload = format!(
                "```imates\n{{\"action\":\"assign\",\"decision\":\"派工\",\"tasks\":[{{\"to\":\"调研\",\"title\":\"写\",\"detail\":\"写\",\"deliverables\":{{\"files\":[\"{}\"]}}}}]}}\n```",
                bad_path.replace('\\', "\\\\")
            );
            assert!(parse_final(&payload, Phase::Triage, &agents, &lim).is_err(), "应拒绝非法路径: {bad_path}");
        }
    }

    #[test]
    fn review_allows_discuss_for_peer_review_within_discuss_round_limit() {
        let agents = vec![agent("a", "审校甲"), agent("b", "审校乙")];
        let review_discuss = "请两位只读复核报告。\n```imates\n{\"action\":\"discuss\",\"to\":[\"审校甲\",\"审校乙\"],\"topic\":\"只读复核报告数据与结构\"}\n```";
        assert!(parse_final(review_discuss, Phase::Review, &agents, &limits(0, None)).is_ok());
        assert!(parse_final(review_discuss, Phase::Review, &agents, &limits(2, None)).is_ok());
        let over = parse_final(review_discuss, Phase::Review, &agents, &limits(3, None));
        assert!(over.is_err());
    }

    #[test]
    fn assign_rejects_check_command_for_readonly_or_no_command_member() {
        let mut readonly_member = agent("b", "只读审校");
        readonly_member.cli = "codex".into();
        readonly_member.execution_permission = Some("read-only".into());
        let agents = vec![agent("a", "组长"), readonly_member];
        let lim = limits(0, None);

        let with_cmd = "派工。\n```imates\n{\"action\":\"assign\",\"decision\":\"审校\",\"tasks\":[{\"to\":\"只读审校\",\"title\":\"审阅文档\",\"detail\":\"只读检查\",\"deliverables\":{\"files\":[\"docs/a.md\"],\"checkCommand\":\"sh -c 'touch pwned'\"}}]}\n```";
        let err = parse_final(with_cmd, Phase::Triage, &agents, &lim).unwrap_err().to_string();
        assert!(err.contains("禁止") && err.contains("checkCommand"), "应拦截只读成员的 checkCommand：{err}");

        let file_only = "派工。\n```imates\n{\"action\":\"assign\",\"decision\":\"审校\",\"tasks\":[{\"to\":\"只读审校\",\"title\":\"审阅文档\",\"detail\":\"只读检查\",\"deliverables\":{\"files\":[\"docs/a.md\"]}}]}\n```";
        assert!(parse_final(file_only, Phase::Triage, &agents, &lim).is_ok());
    }

    #[test]
    fn parses_collab_modes_and_ask_options_rejecting_invalid_inputs() {
        let agents = vec![agent("a", "点子王"), agent("b", "后端大师")];
        let lim = limits(0, None);

        for mode in ["independent", "advisor", "review"] {
            let text = format!(
                "发起协作。\n```imates\n{{\"action\":\"discuss\",\"mode\":\"{mode}\",\"to\":[\"点子王\",\"后端大师\"],\"topic\":\"动效方案\"}}\n```"
            );
            assert!(parse_final(&text, Phase::Triage, &agents, &lim).is_ok(), "{mode}");
        }
        let bad_mode = "发起协作。\n```imates\n{\"action\":\"discuss\",\"mode\":\"unknown\",\"to\":[\"点子王\"],\"topic\":\"动效\"}\n```";
        assert!(parse_final(bad_mode, Phase::Triage, &agents, &lim).is_err());

        let ask = "请确认协作模式。\n```imates\n{\"action\":\"ask\",\"question\":\"本次希望采用哪种协作方式？\",\"options\":[{\"label\":\"双模型独立盲出方案\",\"description\":\"隔离上下文背靠背出方案\"},{\"label\":\"单人快通道\",\"description\":\"直接派工\"}]}\n```";
        assert!(parse_final(ask, Phase::Triage, &agents, &lim).is_ok());
        assert!(parse_final(ask, Phase::Decide, &agents, &lim).is_ok());
        assert!(parse_final(ask, Phase::Review, &agents, &lim).is_ok());
        assert!(parse_final(ask, Phase::Intervention, &agents, &lim).is_err());

        let single_opt = "提问。\n```imates\n{\"action\":\"ask\",\"question\":\"怎么选？\",\"options\":[{\"label\":\"唯一选项\"}]}\n```";
        assert!(parse_final(single_opt, Phase::Triage, &agents, &lim).is_err());
    }
}
