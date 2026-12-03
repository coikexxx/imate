//! 团队六个阶段的提示词。讨论轮共用一份快照，只纳入消息上界以内的内容。

use crate::error::{AppError, AppResult};
use crate::prompts::build_opening;
use crate::rules::RuleDoc;
use crate::store::agents::Agent;
use crate::store::messages::Message;
use crate::store::projects::Project;

const CONSTRAINTS: &str = "\
# 回合约束\n\
本次调用只是你的一次发言，调度由应用负责。说完就结束，不要等其他成员回复，不要反复查看文件等别人的进展。\n\
以本回合的要求为准。群消息里更早的计划和发言只是参考，不是待办。\n\
严格遵循当前项目的人设角色与行业语境，不要套用与当前业务无关的全局研发流程术语；在发言与汇报中引用项目文件时只写相对路径（例如 docs/pricing.md），不要输出 file:// 或本机绝对路径。\n\
不得修改 .imates/，尤其是 .imates/rules/；需要调整规章时在汇报中提出，由用户通过规章编辑入口处理。";

const CONSTRAINTS_COMPACT: &str = "\
# 回合约束（沿用本会话开场约定）\n\
本次调用只作一次发言，说完即结束；以本回合要求为准；文件引用只写项目内相对路径，严禁修改 .imates/。";

const PROTOCOL: &str = "\
# 指令协议\n\
回复末尾只能有一个闭合的 imates 代码块，之前的文字是发言。代码块内必须是合法 JSON 对象且必填 action 字段（reply / discuss / assign / rework / ask）。\n\
reply 需要 message。\n\
discuss 需要 to（可同时指定多名成员显示名数组）和 topic，可选 mode 字段区分三种协作逻辑：\n\
- \"independent\"（独立出方案）：系统自动盲隔离组长初稿与历史讨论，让多名成员背靠背各自产出独立方案；\n\
- \"advisor\"（顾问评议）：在已有方案或上下文基础上补充盲点与意见，不重写平行全文；\n\
- \"review\"（风险审查）：按【阻断问题】与【改进建议】两级把关交付风险。\n\
ask 需要 question 与 options（2~5 项数组，每项含 label、可选 description、可选 recommended 布尔值），用于在路线分歧时输出选项请用户拍板确认（仅在未开启长任务免确认推进时使用）。\n\
assign 需要 decision 和 tasks，每项含 to、title、detail，可选 replaces_task_id 与 deliverables（files、requiredHeadings、criteria、checkCommand，用于自动核验客观产物）。\n\
to 字段必须精确填写上方花名册中的成员显示名（如花名册第一列所示），严禁自造英文代号或未登记的 ID。\n\
rework 可打回单个任务（task_id、feedback），也可使用 tasks: [{\"task_id\":\"...\",\"feedback\":\"...\"}] 一次并行打回多个互不冲突的任务。\n\
replaces_task_id 只能引用本条指令内尚未被替代的 failed/cancelled 任务，同一批不能重复替代；跨指令重试请新建任务，不要填写 replaces_task_id。旧消息里的任务编号不代表本条指令的任务。\n\
只有干预研判可以带 disposition：continue、end 或 replace。";

const PROTOCOL_COMPACT: &str = "\
# 指令协议（同会话精简提醒）\n\
回复末尾只带一个闭合 imates JSON 代码块，必填 action（reply / discuss / ask / assign / rework）：\n\
- reply: {\"action\":\"reply\",\"message\":\"...\"}\n\
- discuss: {\"action\":\"discuss\",\"to\":[\"显示名\"],\"topic\":\"...\",\"mode\":\"independent|advisor|review\"}\n\
- ask: {\"action\":\"ask\",\"question\":\"...\",\"options\":[{\"label\":\"...\",\"description\":\"...\",\"recommended\":true}]}（免确认模式禁用）\n\
- assign: {\"action\":\"assign\",\"decision\":\"...\",\"tasks\":[{\"to\":\"精确花名册显示名\",\"title\":\"...\",\"detail\":\"...\"}]}（可选 replaces_task_id——跨指令重试请新建任务不要填，可选 deliverables）\n\
- rework: {\"action\":\"rework\",\"task_id\":\"...\",\"feedback\":\"...\"} 或 tasks 数组批量打回\n\
- 仅干预研判阶段允许附加 disposition（continue / end / replace）。";

/// 组长或成员正在执行的阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Triage,
    Discuss,
    Decide,
    Execute,
    Review,
    Intervention,
}

/// 验收和恢复包里展示的任务事实。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskBrief<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub assignee: &'a str,
    pub status: &'a str,
    pub detail: &'a str,
    pub report: Option<&'a str>,
    pub verification: Option<&'a str>,
    pub in_effective_batch: bool,
}

/// 一轮开始前固定下来的上下文。后启动的成员也只能看到这个上界之内的消息。
#[derive(Debug, Clone, Copy)]
pub struct TeamSnapshot<'a> {
    pub message_bound: i64,
    pub rules_version: &'a str,
    pub roster_version: &'a str,
    pub unread: &'a [Message],
    pub recent: &'a [Message],
    pub project: &'a Project,
    pub rules: &'a [RuleDoc],
    pub agent: &'a Agent,
    pub roster: &'a [Agent],
    pub goal: &'a str,
    pub topic: &'a str,
    pub round_index: u32,
    pub discuss_rounds: u32,
    /// 指令冻结的讨论轮数上限与单任务返工上限。
    pub discuss_round_limit: u32,
    pub rework_limit: u32,
    pub decision: Option<&'a str>,
    pub tasks: &'a [TaskBrief<'a>],
    pub current_task: Option<&'a TaskBrief<'a>>,
    pub intervention_note: &'a str,
    pub recovery: bool,
    pub fresh_session: bool,
    /// 当前会话最近一次成功回合已确认接收过的规章版本；一致时续接回合不重复展开全文。
    pub delivered_rules_version: Option<&'a str>,
    /// 当前会话最近一次成功回合已确认接收过的花名册版本；一致时续接回合不重复展开花名册与完整静态协议。
    pub delivered_roster_version: Option<&'a str>,
    /// 协议纠错重发回合强制附带完整指令协议说明。
    pub force_full_protocol: bool,
    /// 为 true 表示当前 Discuss 回合由组长在验收阶段发起，用于只读交叉审校产出。
    pub peer_review: bool,
    /// 显式协作模式（`independent` / `advisor` / `review`）。
    pub collab_mode: Option<super::protocol::CollabMode>,
    /// 若为成员互 `@` 触发的同级协助回合，记录呼叫方显示名。
    pub peer_from_name: Option<&'a str>,
    /// 是否处于「长任务免确认推进」（Goal 锁定）模式。
    pub goal_mode: bool,
    /// 用户点选或 Goal 自动选定的选项拍板结论，供组长在原阶段无缝继续推进。
    pub ask_resolution: Option<&'a str>,
}

pub fn build_leader_prompt(stage: Stage, snapshot: &TeamSnapshot<'_>) -> AppResult<String> {
    match stage {
        Stage::Triage | Stage::Decide | Stage::Review | Stage::Intervention => render(stage, snapshot),
        Stage::Discuss | Stage::Execute => Err(invalid("这个阶段不是组长回合")),
    }
}

pub fn build_member_prompt(stage: Stage, snapshot: &TeamSnapshot<'_>) -> AppResult<String> {
    match stage {
        Stage::Discuss | Stage::Execute => render(stage, snapshot),
        Stage::Triage | Stage::Decide | Stage::Review | Stage::Intervention => Err(invalid("这个阶段不是成员回合")),
    }
}

fn invalid(message: impl Into<String>) -> AppError {
    AppError::Invalid(message.into())
}

fn render(stage: Stage, snapshot: &TeamSnapshot<'_>) -> AppResult<String> {
    let mut sections = Vec::new();
    if snapshot.fresh_session {
        sections.push(build_opening(snapshot.project, snapshot.rules, snapshot.agent, snapshot.roster));
    } else if snapshot.agent.persona_dirty {
        // 已有会话不重发开场，只把新人设全文放在最前面。
        sections.push(format!(
            "# 已更新的人设（本回合立即生效，取代此前的人设）\n{}",
            snapshot.agent.persona.trim()
        ));
    }
    sections.push(format!(
        "# 本轮快照\n消息上界：{}\n规章版本：{}\n花名册版本：{}",
        snapshot.message_bound, snapshot.rules_version, snapshot.roster_version
    ));
    if !snapshot.fresh_session {
        if snapshot.delivered_rules_version == Some(snapshot.rules_version) {
            sections.push(format!(
                "# 冻结的项目规章（版本 {}）\n与本会话已加载规章一致，沿用上文，不重复展开全文。",
                snapshot.rules_version
            ));
        } else {
            sections.push(frozen_rules(snapshot));
        }
        if snapshot.delivered_roster_version == Some(snapshot.roster_version) {
            sections.push(format!(
                "# 冻结的花名册（版本 {}）\n与本会话已加载花名册一致，to 字段沿用上文成员显示名。",
                snapshot.roster_version
            ));
        } else {
            sections.push(frozen_roster(snapshot));
        }
    }
    let unread = visible(snapshot.unread, snapshot.message_bound, &snapshot.agent.id);
    if !unread.is_empty() {
        sections.push(format!("# 自上次读取后新增的项目消息\n{}", format_messages(&unread, snapshot.roster)));
    }
    if snapshot.recovery {
        sections.push(recovery_section(snapshot));
        let recent = visible(snapshot.recent, snapshot.message_bound, &snapshot.agent.id);
        if !recent.is_empty() {
            let start = recent.len().saturating_sub(20);
            sections.push(format!(
                "# 最近历史补充（仅供参考，不能代替恢复包）\n{}",
                format_messages(&recent[start..], snapshot.roster)
            ));
        }
    }
    sections.push(stage_body(stage, snapshot)?);
    if !snapshot.fresh_session {
        let compact = snapshot.delivered_roster_version.is_some() && !snapshot.force_full_protocol;
        sections.push(if compact { CONSTRAINTS_COMPACT } else { CONSTRAINTS }.to_string());
    }
    Ok(sections.join("\n\n"))
}

fn render_goal_lock(goal_mode: bool) -> &'static str {
    if goal_mode {
        "\n【长任务免确认推进（Goal 模式）已锁定】：本条指令全程免人工确认阻断。严禁输出 ask 动作停下等待用户选择；遇到协作模式（independent / advisor / review）或技术路线取舍时，请自主选定最优方案并直接推进；审查阶段无阻断级问题时直接合并建议签收，一鼓作气跑完整个任务。"
    } else {
        "\n若存在影响全局方向的关键协作方式（如是否需要多模型盲出独立方案 vs 快通道直接执行）或架构分歧，可使用 ask 输出 2~4 个清晰候选项（首项标 recommended: true）交用户确认后再推进。"
    }
}

fn render_inline_mentions(goal: &str, roster: &[Agent]) -> String {
    let mentioned = crate::chat::extract_inline_mentions(goal, roster);
    if mentioned.is_empty() {
        return String::new();
    }
    let list = mentioned
        .iter()
        .map(|a| format!("@{}（{}）", a.name.trim(), a.role.trim()))
        .collect::<Vec<_>>()
        .join("、");
    format!(
        "\n# 用户点名协作要求\n用户在原指令中按序点名了：{list}。请严格尊重用户指定的角色分工与先后顺序，通过 discuss（independent / advisor / review）与 assign 调度这些角色完成协作。"
    )
}

fn render_ask_resolution(ask_resolution: Option<&str>) -> String {
    let Some(note) = ask_resolution.map(str::trim).filter(|s| !s.is_empty()) else {
        return String::new();
    };
    format!(
        "\n# 已确认的选项决策\n{note}\n请直接基于该决策在当前阶段继续推进（可直接发起 discuss / assign / reply，切勿就同一问题重复输出 ask）。"
    )
}

fn stage_body(stage: Stage, snapshot: &TeamSnapshot<'_>) -> AppResult<String> {
    let goal_hint = render_goal_lock(snapshot.goal_mode);
    let ask_note = render_ask_resolution(snapshot.ask_resolution);
    let proto = if !snapshot.fresh_session
        && snapshot.delivered_roster_version == Some(snapshot.roster_version)
        && !snapshot.force_full_protocol
    {
        PROTOCOL_COMPACT
    } else {
        PROTOCOL
    };
    let body = match stage {
        Stage::Triage => {
            let mention_hint = render_inline_mentions(snapshot.goal, snapshot.roster);
            format!(
                "# 组长研判\n当前目标：{}{mention_hint}{goal_hint}{ask_note}\n单人快通道：能直接答复就使用 reply；目标单一明确时可直接一步 assign 给最合适的一名成员，不要为了显得忙而发起多余讨论。\n\
需要多视角碰撞大方案时，优先用 discuss 设 mode=\"independent\" 让多名成员盲出独立方案（系统会自动隔离你的初稿）；只需挑刺补漏时用 mode=\"advisor\"。\n\
派工时每个任务的 detail 要写清要做什么、交付什么、怎样算完成，必要时附带 deliverables（files/requiredHeadings/criteria/checkCommand）供系统自动核验；\
把互不冲突的不同文件任务分给不同成员并声明 deliverables.files 时，系统会自动并行执行以提速。\n\
把活拆小：单个执行任务控制在十分钟左右，预计更久的拆成多个可独立验证的任务。快速给出简洁结论与合法指令块。\n\n{proto}",
                snapshot.goal.trim()
            )
        }
        Stage::Discuss if snapshot.peer_from_name.is_some() => format!(
            "# 同事点名协助（来自 @{}）\n原项目目标：{}\n协助问题：{}\n请站在你的职责视角给出只读专业解答、核查结论或接口约定建议。本回合严禁修改任何文件；直奔问题核心（约 150~350 字）。\n如需再请另一位同事补充核对，可在末尾单独一行写：协助请求：@成员名｜<具体问题>。",
            snapshot.peer_from_name.unwrap_or("成员"),
            snapshot.goal.trim(),
            snapshot.topic.trim()
        ),
        Stage::Discuss
            if snapshot.collab_mode == Some(super::protocol::CollabMode::Review) || snapshot.peer_review =>
        {
            format!(
                "# 只读交叉审校与风险分级审查\n审查议题：{}\n请只读检查交付产物与汇报，严格按以下两级给出结论：\n\
1. 【阻断问题】：仅限会导致安全/隐私风险、崩溃、数据错误、核心需求缺失或违背硬性规章的严重问题（若无必须写「【阻断问题】无」）；\n\
2. 【改进建议】：不阻塞上线的体验、文风、命名或后续边缘优化建议。\n\
本回合严禁修改任何文件，严禁把次要建议夸大为阻断问题，精炼回复（约 200~400 字）。\n\n当前任务与客观核验事实：\n{}",
                snapshot.topic.trim(),
                format_tasks(snapshot.tasks)
            )
        }
        Stage::Discuss if snapshot.collab_mode == Some(super::protocol::CollabMode::Independent) => format!(
            "# 独立出方案（盲隔离提案）\n原始目标：{}\n方案议题：{}\n系统已刻意隔离其他模型的初稿以保护你的独立思考框架。请结合项目规章与你的专业定位，独立给出一套完整、可直接落地的方案（含核心思路、关键取舍与风险点，约 250~500 字）。本回合不得修改任何文件。",
            snapshot.goal.trim(),
            snapshot.topic.trim()
        ),
        Stage::Discuss => format!(
            "# 顾问评议与讨论\n议题：{}\n请在已有上下文或初稿基础上指出盲点、风险与增量改进意见（可反驳他人，不要推倒重写平行全文）。本回合不得修改文件；直奔重点、精炼发言（约 200~400 字），非必要不扫描无关目录或联网检索。\n如需点名其他成员补充核对，可在末尾单独一行写：协助请求：@成员名｜<具体问题>。",
            snapshot.topic.trim()
        ),
        Stage::Decide => {
            let remaining = snapshot.discuss_round_limit.saturating_sub(snapshot.discuss_rounds);
            let mut text = format!(
                "# 组长裁定\n当前是第 {} 轮，已用 {} 轮，剩余 {} 轮。{goal_hint}{ask_note}",
                snapshot.round_index, snapshot.discuss_rounds, remaining
            );
            if remaining == 0 {
                text.push_str(&format!("\n讨论已达 {} 轮，必须使用 assign 或 reply。", snapshot.discuss_round_limit));
            }
            text.push_str("\n派工时把活拆小：单个执行任务控制在十分钟左右，预计更久的拆成多个可独立验证的任务。\n");
            text.push_str("\n\n");
            text.push_str(proto);
            text
        }
        Stage::Execute => {
            let Some(task) = snapshot.current_task else {
                return Err(invalid("执行阶段缺少任务"));
            };
            format!(
                "# 成员执行\n任务编号：{}\n标题：{}\n详情：{}\n\
执行效率要求：聚焦任务和交付契约指定的目标路径，已有足够上下文时直接读写目标文件，避免盲扫无关目录；除非任务明确要求外部最新资料，否则不要主动联网检索。\n\
开始前先做权限预检：仅在需要外部命令/环境时用一条几秒钟的只读命令确认关键工具可用（例如 npm --version、psql --version、which docker），再开始耗时的改动。\n\
如果某个操作被权限拦截且无法绕过，不要声称它已经完成，也不要反复重试或绕路；立即收尾，\
在汇报末尾单独一行写：受阻：<操作>｜<原文摘要>。\n\
如需其他成员提供只读核对或顾问协助（不得转包本职编码/写作），可在汇报末尾单独一行写：协助请求：@成员名｜<具体问题>。\n\
完成后给出简短汇报：做了什么、改了哪些文件、还有什么遗留问题。\n\
你只汇报自己的任务，不能宣布整条指令完成。",
                task.id, task.title, task.detail.trim()
            )
        }
        Stage::Review => {
            let rework_rule = if snapshot.rework_limit == 0 {
                "本条指令不允许返工：不要使用 rework，违反规章或越界时用 assign 重新派工或 reply 说明。".to_string()
            } else {
                format!(
                    "违反规章、客观门禁失败或存在【阻断问题】时，可用 rework 打回当前有效批次中未被替代的 done/failed 任务。\
必须写任务编号，每个任务最多返工 {} 次；若多个不同文件的任务同时需要修订，优先用 rework.tasks 一次并行打回，避免多轮串行等待。\
注意分级放行原则：若审查仅提出非阻断的【改进建议】（无安全/崩溃/数据错误/硬规章违背），严禁消耗返工轮次打回，请将有价值的建议整理附在 reply 交付说明中直接签收！需要处理其他未完成的工作时，用 assign 派发新任务。",
                    snapshot.rework_limit
                )
            };
            let remaining_discuss = snapshot.discuss_round_limit.saturating_sub(snapshot.discuss_rounds);
            let review_discuss_rule = if remaining_discuss > 0 {
                format!(
                    "如需多视角复核重要产出，可使用 discuss（mode=\"review\"）指派其他成员进行只读并行交叉审校与风险审查（当前剩余 {remaining_discuss} 轮讨论/审校额度），审校后回到本阶段拍板。"
                )
            } else {
                "讨论/审校轮次已用满，请直接用 reply、rework 或 assign 做出验收决定。".to_string()
            };
            format!(
                "# 组长验收\n对照项目规章、客观产物核验结果和各成员的边界检查。{goal_hint}{ask_note}\n{rework_rule}\n{review_discuss_rule}\n\
状态 blocked 表示任务因权限受阻没有完成，不算完成；它需要用户授权后才能重跑。\n\
需要新派工时同样把活拆小：单个执行任务控制在十分钟左右。\n{}\n\n{proto}",
                format_tasks(snapshot.tasks)
            )
        }
        Stage::Intervention => format!(
            "# 干预研判\n{}\n本阶段只能使用 reply 加 continue、reply 加 end，或 assign 加 replace。其他组合都是协议错误。\n\
不得清零已用的讨论轮数和总回合数。\n\n{proto}",
            snapshot.intervention_note.trim()
        ),
    };
    Ok(body)
}

fn recovery_section(snapshot: &TeamSnapshot<'_>) -> String {
    let decision = snapshot.decision.unwrap_or("尚无有效决议").trim();
    format!("# 恢复包\n当前目标：{}\n有效决议：{}\n任务状态：\n{}", snapshot.goal.trim(), decision, format_tasks(snapshot.tasks))
}

fn format_tasks(tasks: &[TaskBrief<'_>]) -> String {
    if tasks.is_empty() {
        return "当前没有任务。".to_string();
    }
    tasks.iter().map(|task| {
        let report = task.report.unwrap_or("尚无汇报");
        let batch = if task.in_effective_batch { "当前有效批次" } else { "非当前有效任务" };
        let verified = task.verification.map(|v| format!("｜产物核验：{v}")).unwrap_or_default();
        format!("- 编号 {}｜{}｜{}｜{}｜状态 {}{}｜汇报：{}", task.id, task.title, task.assignee, batch, task.status, verified, report)
    }).collect::<Vec<_>>().join("\n")
}

fn frozen_rules(snapshot: &TeamSnapshot<'_>) -> String {
    if snapshot.rules.is_empty() {
        return format!("# 冻结的项目规章（版本 {}）\n当前尚未配置项目规章。", snapshot.rules_version);
    }
    let mut text = format!("# 冻结的项目规章（版本 {}）\n", snapshot.rules_version);
    for rule in snapshot.rules {
        text.push_str(&format!("\n## {}\n{}\n", rule.filename, rule.content.trim()));
    }
    text
}

fn frozen_roster(snapshot: &TeamSnapshot<'_>) -> String {
    let mut text = format!(
        "# 冻结的花名册（版本 {}；to 字段请精确填写下列成员显示名）\n",
        snapshot.roster_version
    );
    for member in snapshot.roster {
        text.push_str(&format!("- {}｜{}\n", member.name, member.role));
    }
    text
}

fn visible<'a>(messages: &'a [Message], bound: i64, agent_id: &str) -> Vec<&'a Message> {
    messages.iter().filter(|message| message.id <= bound && message.sender_agent_id.as_deref() != Some(agent_id)).collect()
}

fn format_messages(messages: &[&Message], roster: &[Agent]) -> String {
    messages.iter().map(|message| {
        let sender = match message.sender_type.as_str() {
            "user" => "用户".to_owned(),
            "system" => "系统".to_owned(),
            _ => message.sender_agent_id.as_deref()
                .and_then(|id| roster.iter().find(|agent| agent.id == id))
                .map(|agent| agent.name.clone())
                .unwrap_or_else(|| "成员".to_owned()),
        };
        format!("[{sender}] {}", message.content)
    }).collect::<Vec<_>>().join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::RuleDoc;
    use crate::store::agents::{self, Agent, NewAgent};
    use crate::store::messages::Message;
    use crate::store::projects::Project;
    use crate::store::{open_in_memory, projects};

    const PERSONA: &str = "## 定位\n\n本人定位\n\n## 职责\n\n本人职责\n\n## 边界\n\n本人边界\n\n## 工作风格\n\n本人风格\n";

    fn message(id: i64, content: &str, sender: Option<&str>) -> Message {
        Message {
            id, project_id: "p".into(),
            sender_type: if sender.is_some() { "agent" } else { "user" }.into(),
            sender_agent_id: sender.map(str::to_owned),
            kind: "chat".into(), content: content.into(), round: None, created_at: id, model_info: None,
        }
    }

    fn world() -> (Project, Agent, Agent) {
        let conn = open_in_memory().unwrap();
        let project = projects::create(&conn, "网站", "登录", "/tmp/site").unwrap();
        let leader = agents::create(&conn, &project.id, &NewAgent {
            name: "组长".into(), role: "管理".into(), persona: PERSONA.into(),
            cli: "claude".into(), model: None, is_leader: true, reasoning_effort: None, execution_permission: None,
        }).unwrap();
        let member = agents::create(&conn, &project.id, &NewAgent {
            name: "前端".into(), role: "开发".into(), persona: PERSONA.into(),
            cli: "codex".into(), model: None, is_leader: false, reasoning_effort: None, execution_permission: None,
        }).unwrap();
        (project, leader, member)
    }

    fn task_brief<'a>() -> TaskBrief<'a> {
        TaskBrief { id: "task-7", title: "登录校验", assignee: "前端", status: "done", detail: "写清校验规则",
            report: Some("已经写好校验"), verification: None, in_effective_batch: true }
    }

    fn snapshot<'a>(
        project: &'a Project, agent: &'a Agent, roster: &'a [Agent], rules: &'a [RuleDoc],
        unread: &'a [Message], recent: &'a [Message], tasks: &'a [TaskBrief<'a>], current: Option<&'a TaskBrief<'a>>,
    ) -> TeamSnapshot<'a> {
        TeamSnapshot {
            message_bound: 10, rules_version: "rules-3", roster_version: "roster-2",
            unread, recent, project, rules, agent, roster,
            goal: "当前目标是登录", topic: "登录校验", round_index: 3, discuss_rounds: 3,
            discuss_round_limit: 3, rework_limit: 2,
            decision: Some("有效决议：用手写校验"), tasks, current_task: current,
            intervention_note: "用户补充了验收标准", recovery: false, fresh_session: false,
            delivered_rules_version: None,
            delivered_roster_version: None,
            force_full_protocol: false,
            peer_review: false,
            collab_mode: None,
            peer_from_name: None,
            goal_mode: false,
            ask_resolution: None,
        }
    }

    #[test]
    fn six_templates_state_turn_limits_and_stage_rules() {
        let (project, leader, member) = world();
        let roster = vec![leader.clone(), member.clone()];
        let rules = vec![RuleDoc { filename: "协作.md".into(), content: "必须写测试".into() }];
        let tasks = vec![task_brief()];
        let current = task_brief();
        let leader_snap = snapshot(&project, &leader, &roster, &rules, &[], &[], &tasks, Some(&current));
        let member_snap = snapshot(&project, &member, &roster, &rules, &[], &[], &tasks, Some(&current));
        let prompts = [
            build_leader_prompt(Stage::Triage, &leader_snap).unwrap(),
            build_leader_prompt(Stage::Decide, &leader_snap).unwrap(),
            build_leader_prompt(Stage::Review, &leader_snap).unwrap(),
            build_leader_prompt(Stage::Intervention, &leader_snap).unwrap(),
            build_member_prompt(Stage::Discuss, &member_snap).unwrap(),
            build_member_prompt(Stage::Execute, &member_snap).unwrap(),
        ];
        for prompt in &prompts {
            assert!(prompt.contains("说完就结束"), "{prompt}");
            assert!(prompt.contains("不得修改 .imates/"), "{prompt}");
        }
        assert!(prompts[0].contains("能直接答复就") && prompts[0].contains("reply"));
        for prompt in &prompts[..4] {
            assert!(prompt.contains("跨指令重试请新建任务，不要填写 replaces_task_id"));
        }
        assert!(prompts[1].contains("必须") && prompts[1].contains("assign") && prompts[1].contains("reply"));
        assert!(prompts[2].contains("task-7") && prompts[2].contains("已经写好校验"));
        assert!(prompts[4].contains("登录校验"));
        assert!(prompts[5].contains("不能宣布整条指令完成") && prompts[5].contains("写清校验规则"));
        // 权限摩擦的两次预防：派工拆小、执行前预检。
        assert!(prompts[0].contains("拆小") && prompts[1].contains("拆小") && prompts[2].contains("拆小"));
        assert!(prompts[5].contains("权限预检") && prompts[5].contains("npm --version") && prompts[5].contains("不要反复重试"));
    }

    #[test]
    fn decide_and_review_prompts_state_the_configured_limits() {
        let (project, leader, _) = world();
        let roster = vec![leader.clone()];
        let tasks = vec![task_brief()];
        let mut snap = snapshot(&project, &leader, &roster, &[], &[], &[], &tasks, None);
        snap.discuss_rounds = 2;
        snap.round_index = 2;
        snap.discuss_round_limit = 5;
        snap.rework_limit = 4;
        let decide = build_leader_prompt(Stage::Decide, &snap).unwrap();
        assert!(decide.contains("已用 2 轮，剩余 3 轮"), "{decide}");
        assert!(!decide.contains("讨论已达"), "{decide}");
        snap.discuss_rounds = 5;
        let capped = build_leader_prompt(Stage::Decide, &snap).unwrap();
        assert!(capped.contains("剩余 0 轮") && capped.contains("讨论已达 5 轮"), "{capped}");
        let review = build_leader_prompt(Stage::Review, &snap).unwrap();
        assert!(review.contains("最多返工 4 次"), "{review}");
        snap.rework_limit = 0;
        let no_rework = build_leader_prompt(Stage::Review, &snap).unwrap();
        assert!(no_rework.contains("不允许返工"), "{no_rework}");
    }

    #[test]
    fn discuss_round_shares_the_snapshot_and_hides_messages_after_the_bound() {
        let (project, leader, member) = world();
        let roster = vec![leader.clone(), member.clone()];
        let rules = vec![RuleDoc { filename: "协作.md".into(), content: "必须写测试".into() }];
        let unread = vec![
            message(5, "上界内的旧发言", None),
            message(11, "本轮刚写的发言", Some(&leader.id)),
        ];
        let tasks = vec![task_brief()];
        let early = snapshot(&project, &leader, &roster, &rules, &unread, &[], &tasks, None);
        let late = snapshot(&project, &member, &roster, &rules, &unread, &[], &tasks, None);
        let first = build_member_prompt(Stage::Discuss, &early).unwrap();
        let second = build_member_prompt(Stage::Discuss, &late).unwrap();
        assert_eq!(first, build_member_prompt(Stage::Discuss, &early).unwrap());
        for prompt in [&first, &second] {
            assert!(prompt.contains("上界内的旧发言"));
            assert!(!prompt.contains("本轮刚写的发言"));
            assert!(prompt.contains("消息上界：10"));
            assert!(prompt.contains("规章版本：rules-3"));
            assert!(prompt.contains("花名册版本：roster-2"));
            assert!(prompt.contains("登录校验"));
            assert!(prompt.contains("必须写测试"));
        }
    }

    #[test]
    fn recovery_keeps_goal_decision_and_task_state_and_limits_recent_history() {
        let (project, leader, _) = world();
        let roster = vec![leader.clone()];
        let tasks = vec![TaskBrief { id: "t1", title: "校验", assignee: "前端", status: "failed", detail: "补齐失败路径",
            report: Some("写到一半失败"), verification: None, in_effective_batch: true }];
        let mut recent: Vec<Message> = (0..25).map(|index| message(index, &format!("历史{index}"), None)).collect();
        recent.push(message(200, "越界消息不能出现", None));
        let mut snap = snapshot(&project, &leader, &roster, &[], &[], &recent, &tasks, None);
        snap.recovery = true;
        snap.message_bound = 100;
        let prompt = build_leader_prompt(Stage::Triage, &snap).unwrap();
        assert!(prompt.contains("当前目标是登录"));
        assert!(prompt.contains("有效决议：用手写校验"));
        assert!(prompt.contains("t1") && prompt.contains("failed"));
        assert!(prompt.contains("补充"));
        assert!(prompt.contains("历史24") && prompt.contains("历史5"));
        assert!(!prompt.contains("历史4"));
        assert!(!prompt.contains("越界消息不能出现"));
    }
}
