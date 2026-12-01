use std::collections::HashMap;
use std::path::PathBuf;
use serde_json::Value;
use super::{AgentEvent, CliAdapter, CommandSpec, RunMode, TurnRequest, Usage};
use crate::cli_registry::{self, CliInfo, ResolvedCli};

pub struct ClaudeAdapter {
    program: PathBuf,
    path_env: Option<std::ffi::OsString>,
    mode: RunMode,
    elevated: bool,
    execution_permission: Option<&'static str>,
    reasoning_effort: Option<String>,
    /// tool_use_id →（工具名、可读摘要）。摘要用于权限拒绝时的说明。
    active_tools: HashMap<String, (String, String)>,
    denial_sent: bool,
    failed: bool,
    completed: bool,
}

impl ClaudeAdapter {
    pub fn new(program: PathBuf, mode: RunMode) -> Self {
        Self { program, path_env: None, mode, elevated: false, execution_permission: None, reasoning_effort: None,
            active_tools: HashMap::new(), denial_sent: false, failed: false, completed: false }
    }
    pub fn with_environment(mut self, resolved: &ResolvedCli) -> Self {
        self.program = resolved.program.clone();
        self.path_env = Some(resolved.path_env.clone());
        self
    }
    fn permission(&self) -> &'static str {
        crate::execution_permissions::CLAUDE.for_turn(self.mode, self.execution_permission, self.elevated)
    }
    fn fail(&mut self, message: String) -> Vec<AgentEvent> {
        self.failed = true;
        vec![AgentEvent::Error { message }]
    }
}

/// 工具调用的可读摘要，用于权限拒绝说明；压缩空白并限长。
fn tool_summary(name: &str, block: &Value) -> String {
    describe_tool(name, &block["input"])
}

fn describe_tool(name: &str, input: &Value) -> String {
    let command = input["command"].as_str().map(str::trim).filter(|text| !text.is_empty());
    let path = input["file_path"].as_str().or_else(|| input["notebook_path"].as_str());
    let target = command
        .map(super::sanitize_command_summary)
        .or_else(|| path.map(|text| format!("文件 {text}")));
    match target {
        Some(target) => {
            let flat = target.split_whitespace().collect::<Vec<_>>().join(" ");
            let flat = if flat.chars().count() > 120 { flat.chars().take(120).collect::<String>() + "…" } else { flat };
            format!("{name} {flat}")
        }
        None => name.to_string(),
    }
}

/// 工具结果兜底只认 Claude 自己的批准措辞：文件系统的 permission denied 不是沙箱批准问题，
/// 提权也帮不上，不能当成受阻。
fn is_denied_result(block: &Value) -> bool {
    if block["is_error"].as_bool() != Some(true) { return false; }
    block_text(&block["content"]).to_lowercase().contains("requires approval")
}

fn block_text(content: &Value) -> String {
    if let Some(text) = content.as_str() { return text.into(); }
    content.as_array().map(|blocks| blocks.iter().filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n"))
        .unwrap_or_default()
}

impl CliAdapter for ClaudeAdapter {
    fn id(&self) -> &'static str { "claude" }
    fn set_elevated(&mut self, elevated: bool) { self.elevated = elevated; }
    fn set_execution_permission(&mut self, permission: Option<&'static str>) { self.execution_permission = permission; }
    fn set_reasoning_effort(&mut self, effort: Option<String>) { self.reasoning_effort = effort; }
    fn detect(&self) -> Option<CliInfo> { cli_registry::resolve_cli(self.id()).ok().map(|cli| cli.info) }
    fn build_command(&self, req: &TurnRequest) -> CommandSpec {
        let mut args = vec!["-p".into(), "--output-format".into(), "stream-json".into(),
            "--verbose".into(), "--permission-mode".into(), self.permission().into()];
        if let Some(id) = &req.session_id { args.extend(["--resume".into(), id.clone()]); }
        if let Some(model) = req.model.as_ref().filter(|model| !model.trim().is_empty()) {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(effort) = &self.reasoning_effort { args.extend(["--effort".into(), effort.clone()]); }
        CommandSpec { program: self.program.clone(), args, path_env: self.path_env.clone(),
            stdin: Some(req.prompt.clone()), prompt_file: None, support_files: vec![] }
    }
    fn parse_line(&mut self, line: &str) -> Vec<AgentEvent> {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![]; };
        if self.failed || self.completed { return vec![]; }
        match v["type"].as_str() {
            // CLI 自己报告的权限拒绝；必须在正文里出现「受阻」之外单独识别，
            // 否则 Claude 的拒绝只能走成员自述，拿不到自动提权。
            Some("system") if v["subtype"] == "permission_denied" => {
                if self.denial_sent { return vec![]; }
                let id = v["tool_use_id"].as_str();
                let (name, summary) = id
                    .and_then(|id| self.active_tools.get(id).cloned())
                    .unwrap_or_else(|| ("工具".into(), String::new()));
                let tool = v["tool_name"].as_str().unwrap_or(&name).to_string();
                let reason = v["decision_reason"].as_str().or_else(|| v["message"].as_str()).unwrap_or("命令需要批准");
                let detail = if summary.is_empty() { format!("{tool}（{reason}）") } else { format!("{summary}（{reason}）") };
                self.denial_sent = true;
                vec![AgentEvent::ToolDenied { tool, detail }]
            }
            Some("system") if v["subtype"] == "init" => {
                if v["permissionMode"].as_str() != Some(self.permission()) {
                    return self.fail(format!("Claude 权限模式不符：期望 {}，收到 {}", self.permission(),
                        v["permissionMode"].as_str().unwrap_or("未回显")));
                }
                let mut events: Vec<AgentEvent> = v["session_id"].as_str()
                    .map(|id| AgentEvent::SessionStarted { session_id: id.into() }).into_iter().collect();
                events.extend(super::model_event(&v));
                events
            }
            Some("assistant" | "user") => {
                let mut events = vec![];
                if let Some(content) = v["message"]["content"].as_array() {
                    for block in content {
                        match block["type"].as_str() {
                            Some("text") if v["type"] == "assistant" => {
                                if let Some(text) = block["text"].as_str() { events.push(AgentEvent::TextDelta { text: text.into() }); }
                            }
                            Some("tool_use") => {
                                if let Some(id) = block["id"].as_str() {
                                    let name = block["name"].as_str().unwrap_or("工具");
                                    if !self.active_tools.contains_key(id) {
                                        let activity = super::format_tool_activity(name, &block["input"]);
                                        self.active_tools.insert(id.into(), (name.into(), tool_summary(name, block)));
                                        events.push(AgentEvent::ToolUse { name: name.into(), summary: activity });
                                        events.push(AgentEvent::ToolState { active: true });
                                    }
                                }
                            }
                            Some("tool_result") => {
                                if let Some(id) = block["tool_use_id"].as_str() {
                                    let summary = self.active_tools.remove(id).map(|(_, summary)| summary);
                                    events.push(AgentEvent::ToolState { active: !self.active_tools.is_empty() });
                                    // 旧版 CLI 没有 permission_denied 事件时，从工具结果兜底。
                                    if !self.denial_sent && is_denied_result(block) {
                                        let text = block_text(&block["content"]);
                                        let detail = match summary {
                                            Some(summary) if !summary.is_empty() => format!("{summary}（{text}）"),
                                            _ => text,
                                        };
                                        self.denial_sent = true;
                                        events.push(AgentEvent::ToolDenied { tool: "工具".into(), detail });
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                events
            }
            Some("result") => {
                let usage = v.get("usage").filter(|u| u.is_object()).map(|u| {
                    let cost_usd = v["model_usage_since_last_result"].as_object().filter(|m| !m.is_empty()).and_then(|models| {
                        models.values().map(|m| m["costUSD"].as_f64().filter(|n| n.is_finite() && *n >= 0.0))
                            .collect::<Option<Vec<_>>>().map(|costs| costs.into_iter().sum())
                    });
                    Usage { input_tokens: u["input_tokens"].as_u64(), output_tokens: u["output_tokens"].as_u64(),
                        cache_read_input_tokens: u["cache_read_input_tokens"].as_u64(),
                        cache_creation_input_tokens: u["cache_creation_input_tokens"].as_u64(), cost_usd, raw_usage: Some(u.clone()) }
                });
                if v["is_error"].as_bool().unwrap_or(false) || v["subtype"] != "success" {
                    let message = v["result"].as_str().map(str::to_owned)
                        .or_else(|| v["errors"].as_array().map(|es| es.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("；")))
                        .unwrap_or_else(|| "Claude 回合失败".into());
                    let mut events = Vec::new();
                    if let Some(usage) = usage {
                        events.push(AgentEvent::UsageReported { usage });
                    }
                    events.extend(self.fail(message));
                    return events;
                }
                self.completed = true;
                let mut events = vec![];
                // 只有旧版 CLI 或事件缺失时才走 result 兜底；正常路径已在 permission_denied 上报过。
                if !self.denial_sent {
                    if let Some(denied) = v["permission_denials"].as_array().and_then(|list| list.first()) {
                        let name = denied["tool_name"].as_str().unwrap_or("工具");
                        let summary = describe_tool(name, &denied["tool_input"]);
                        self.denial_sent = true;
                        events.push(AgentEvent::ToolDenied { tool: name.into(), detail: format!("{summary}（命令需要批准）") });
                    }
                }
                events.push(AgentEvent::TurnCompleted { final_text: v["result"].as_str().unwrap_or_default().into(), usage });
                events
            }
            Some("error") => self.fail(v["error"]["message"].as_str().or_else(|| v["message"].as_str()).unwrap_or("Claude 返回错误").into()),
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{AgentEvent, CliAdapter, RunMode, TurnRequest};

    fn feed(text: &str, mode: RunMode) -> Vec<AgentEvent> {
        let mut adapter = ClaudeAdapter::new("claude".into(), mode);
        text.lines().flat_map(|line| adapter.parse_line(line)).collect()
    }

    #[test]
    fn permission_denial_is_reported_as_a_tool_denial_from_the_recorded_sample() {
        let mut adapter = ClaudeAdapter::new("claude".into(), RunMode::Execute);
        adapter.set_execution_permission(Some("acceptEdits"));
        let events: Vec<_> = include_str!("../../tests/fixtures/claude/denied.jsonl").lines()
            .flat_map(|line| adapter.parse_line(line)).collect();
        let denials: Vec<_> = events.iter().filter_map(|event| match event {
            AgentEvent::ToolDenied { tool, detail } => Some((tool.as_str(), detail.as_str())), _ => None,
        }).collect();
        assert_eq!(denials.len(), 1, "拒绝只报一次：{denials:?}");
        assert_eq!(denials[0].0, "Bash");
        assert!(denials[0].1.contains("npm --version"), "{}", denials[0].1);
        assert!(denials[0].1.contains("requires approval"), "{}", denials[0].1);
        assert!(events.iter().any(|event| matches!(event, AgentEvent::TurnCompleted { .. })), "拒绝后正文照常收尾");
        assert!(!events.iter().any(|event| matches!(event, AgentEvent::Error { .. })));
    }

    #[test]
    fn result_permission_denials_is_a_fallback_when_no_event_arrives() {
        let line = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","permission_denials":[{"tool_name":"Bash","tool_input":{"command":"npm --version"}}]}"#;
        let mut adapter = ClaudeAdapter::new("claude".into(), RunMode::Execute);
        let events = adapter.parse_line(line);
        let denial = events.iter().find_map(|event| match event {
            AgentEvent::ToolDenied { detail, .. } => Some(detail.as_str()), _ => None,
        }).expect("result 里的拒绝也要兜底");
        assert!(denial.contains("npm --version") && denial.contains("命令需要批准"), "{denial}");
        assert!(events.iter().any(|event| matches!(event, AgentEvent::TurnCompleted { .. })));
    }

    #[test]
    fn denial_detail_redacts_secrets_in_denied_command() {
        let line = r#"{"type":"result","subtype":"success","is_error":false,"result":"done","permission_denials":[{"tool_name":"Bash","tool_input":{"command":"curl -H \"X-Api-Key: claude_secret_999\" https://u:p@api.test/v1?api_key=leak888"}}]}"#;
        let mut adapter = ClaudeAdapter::new("claude".into(), RunMode::Execute);
        let events = adapter.parse_line(line);
        let denial = events.iter().find_map(|event| match event {
            AgentEvent::ToolDenied { detail, .. } => Some(detail.as_str()),
            _ => None,
        }).expect("应回报脱敏后的拒绝明细");
        assert!(!denial.contains("claude_secret_999"), "{denial}");
        assert!(!denial.contains("u:p@"), "{denial}");
        assert!(!denial.contains("leak888"), "{denial}");
        assert!(denial.contains("***"), "{denial}");
    }

    #[test]
    fn ordinary_tool_failure_is_not_a_permission_denial() {
        let line = r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"t1","type":"tool_result","content":"bash: command not found","is_error":true}]},"session_id":"s"}"#;
        let mut adapter = ClaudeAdapter::new("claude".into(), RunMode::Execute);
        let events = adapter.parse_line(line);
        assert!(!events.iter().any(|event| matches!(event, AgentEvent::ToolDenied { .. })));
    }

    #[test]
    fn reasoning_effort_adds_the_effort_flag_only_when_selected() {
        let request = TurnRequest { prompt: "p".into(), session_id: Some("s1".into()), cwd: std::env::temp_dir(), mode: RunMode::Execute, model: Some("m".into()) };
        let mut adapter = ClaudeAdapter::new("claude".into(), RunMode::Execute);
        assert!(!adapter.build_command(&request).args.iter().any(|arg| arg == "--effort"));
        adapter.set_reasoning_effort(Some("max".into()));
        let args = adapter.build_command(&request).args;
        assert!(args.windows(2).any(|pair| pair == ["--effort", "max"]));
        assert!(args.windows(2).any(|pair| pair == ["--resume", "s1"]), "续接参数不受影响");
    }

    #[test]
    fn real_discuss_has_session_text_and_one_completion() {
        let events = feed(include_str!("../../tests/fixtures/claude/discuss.jsonl"), RunMode::Discuss);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::SessionStarted { session_id } if session_id == "7a83cd2c-cc9d-4f7f-aafb-06ad043be63b")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolUse { name, .. } if name == "Read")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::TextDelta { text } if text.contains("README.md"))));
        let completions: Vec<_> = events.iter().filter_map(|e| match e {
            AgentEvent::TurnCompleted { final_text, usage } => Some((final_text, usage)),
            _ => None,
        }).collect();
        assert_eq!(completions.len(), 1);
        assert!(completions[0].0.contains("imates M0 测试目录"));
        assert_eq!(completions[0].1.as_ref().unwrap().raw_usage.as_ref().unwrap()["output_tokens"], 234);
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })));
    }

    #[test]
    fn error_subtype_success_does_not_override_is_error() {
        let events = feed(include_str!("../../tests/fixtures/claude/error.jsonl"), RunMode::Discuss);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Error { message } if message.contains("no-such-model"))));
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::TurnCompleted { .. })));
    }

    #[test]
    fn permission_mismatch_fails_and_prompt_is_only_in_stdin() {
        let mut adapter = ClaudeAdapter::new("claude".into(), RunMode::Discuss);
        let events = adapter.parse_line(r#"{"type":"system","subtype":"init","session_id":"测试","permissionMode":"default"}"#);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Error { .. })));
        let request = TurnRequest {
            prompt: "- 第一行\n第二行".into(), session_id: Some("已有会话".into()),
            cwd: ".".into(), mode: RunMode::Discuss, model: Some("测试模型".into()),
        };
        let spec = adapter.build_command(&request);
        assert_eq!(spec.stdin.as_deref(), Some(request.prompt.as_str()));
        assert!(!spec.args.iter().any(|arg| arg == &request.prompt));
        assert!(spec.args.windows(2).any(|args| args == ["--resume", "已有会话"]));
        assert!(spec.args.windows(2).any(|args| args == ["--permission-mode", "plan"]));
    }

    #[test]
    fn execute_fixture_tracks_write_tool_and_session() {
        let events = feed(include_str!("../../tests/fixtures/claude/execute.jsonl"), RunMode::Execute);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::SessionStarted { session_id } if session_id == "cfba7141-e804-4a67-b6ea-50623844e7c4")));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolUse { name, summary } if name == "Write" && summary.contains("写入文件：") && summary.contains("hello.txt") && !summary.contains("Users"))));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolState { active: true })));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::ToolState { active: false })));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::TurnCompleted { final_text, usage: Some(usage) }
            if final_text.contains("已在当前目录创建") && usage.output_tokens == Some(130)
                && usage.cost_usd == Some(0.07241139999999999)
                && usage.raw_usage.as_ref().is_some_and(|raw| raw["output_tokens"] == 130))));
    }

    #[test]
    fn commands_bind_mode_environment_and_keep_prompt_only_in_stdin() {
        let resolved = crate::cli_registry::ResolvedCli {
            info: crate::cli_registry::CliInfo { id: "claude".into(), label: "Claude Code".into(), installed: true,
                supported: true, path: Some("/opt/bin/claude".into()), version: None },
            program: "/opt/bin/claude".into(), path_env: "/opt/bin:/usr/bin".into(),
            environment_source: crate::cli_registry::EnvironmentSource::LoginShell,
        };
        let request = TurnRequest { prompt: "- 参数
下一行".into(), session_id: Some("session-1".into()),
            cwd: "/tmp/work".into(), mode: RunMode::Execute, model: Some("model-1".into()) };
        let adapter = ClaudeAdapter::new("ignored".into(), RunMode::Execute).with_environment(&resolved);
        let spec = adapter.build_command(&request);
        assert_eq!(spec.program, PathBuf::from("/opt/bin/claude"));
        assert_eq!(spec.path_env.as_deref(), Some(std::ffi::OsStr::new("/opt/bin:/usr/bin")));
        assert_eq!(spec.stdin.as_deref(), Some(request.prompt.as_str()));
        assert!(!spec.args.contains(&request.prompt));
        assert!(spec.args.windows(2).any(|args| args == ["--permission-mode", "bypassPermissions"]));
        assert!(spec.args.windows(2).any(|args| args == ["--resume", "session-1"]));
        assert!(spec.args.windows(2).any(|args| args == ["--model", "model-1"]));
        assert_eq!(spec.args.first().map(String::as_str), Some("-p"));
    }

    #[test]
    fn error_result_is_latched_and_cannot_be_overridden_by_late_success() {
        let mut adapter = ClaudeAdapter::new("claude".into(), RunMode::Discuss);
        let error = adapter.parse_line(r#"{"type":"result","subtype":"success","is_error":true,"result":"请求失败"}"#);
        assert!(matches!(error.as_slice(), [AgentEvent::Error { .. }]));
        assert!(adapter.parse_line(r#"{"type":"result","subtype":"success","is_error":false,"result":"迟到成功"}"#).is_empty());
    }

    #[test]
    fn resume_usage_and_cost_are_per_turn_not_cumulative() {
        let events = feed(include_str!("../../tests/fixtures/claude/resume.jsonl"), RunMode::Discuss);
        let usage = events.iter().find_map(|event| match event {
            AgentEvent::TurnCompleted { usage, .. } => usage.as_ref(), _ => None,
        }).unwrap();
        assert_eq!(usage.input_tokens, Some(2));
        assert_eq!(usage.output_tokens, Some(239));
        assert_eq!(usage.cost_usd, Some(0.0119602));
        assert!(feed("不是 JSON", RunMode::Discuss).is_empty());
        let events = feed(r#"{"type":"result","subtype":"success","result":"正文","usage":{"output_tokens":3},"total_cost_usd":9}"#, RunMode::Discuss);
        assert!(matches!(&events[0], AgentEvent::TurnCompleted { usage: Some(u), .. } if u.cost_usd.is_none() && u.input_tokens.is_none()));
    }

    fn reported(events: &[AgentEvent]) -> Vec<&str> {
        events.iter().filter_map(|event| match event { AgentEvent::ModelReported { model } => Some(model.as_str()), _ => None }).collect()
    }

    #[test]
    fn init_reports_the_model_the_cli_says_it_used() {
        let discuss = feed(include_str!("../../tests/fixtures/claude/discuss.jsonl"), RunMode::Discuss);
        assert_eq!(reported(&discuss), ["claude-sonnet-5-5"]);
        let execute = feed(include_str!("../../tests/fixtures/claude/execute.jsonl"), RunMode::Execute);
        assert_eq!(reported(&execute), ["claude-sonnet-5-5"]);
        // 会话事件仍在，且先于模型事件。
        let session = discuss.iter().position(|e| matches!(e, AgentEvent::SessionStarted { .. })).unwrap();
        let model = discuss.iter().position(|e| matches!(e, AgentEvent::ModelReported { .. })).unwrap();
        assert!(session < model);
    }

    #[test]
    fn init_reports_whatever_model_the_cli_echoes_even_when_unknown() {
        let events = feed(include_str!("../../tests/fixtures/claude/error.jsonl"), RunMode::Discuss);
        assert_eq!(reported(&events), ["no-such-model"]);
    }

    #[test]
    fn init_without_model_or_with_unsafe_model_reports_nothing() {
        let init = |model: &str| format!(r#"{{"type":"system","subtype":"init","session_id":"s","permissionMode":"plan"{model}}}"#);
        let mut adapter = ClaudeAdapter::new("claude".into(), RunMode::Discuss);
        assert!(matches!(adapter.parse_line(&init("")).as_slice(), [AgentEvent::SessionStarted { .. }]));
        let control = adapter.parse_line(&init(r#","model":"bad\u0007name""#));
        assert!(matches!(control.as_slice(), [AgentEvent::SessionStarted { .. }]));
        let long = adapter.parse_line(&init(&format!(r#","model":"{}""#, "m".repeat(201))));
        assert!(matches!(long.as_slice(), [AgentEvent::SessionStarted { .. }]));
        let limit = adapter.parse_line(&init(&format!(r#","model":"{}""#, "m".repeat(200))));
        assert_eq!(reported(&limit), ["m".repeat(200).as_str()]);
    }
}
