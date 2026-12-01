use std::collections::HashMap;
use std::path::PathBuf;
use serde_json::Value;
use super::{AgentEvent, CliAdapter, CommandSpec, RunMode, TurnRequest, Usage};
use crate::cli_registry::{self, CliInfo, ResolvedCli};

/// grok 的无头适配器。事件格式依据 Windows 1.0.77 的 `streaming-messages-json` 样本。
pub struct GrokAdapter {
    program: PathBuf,
    path_env: Option<std::ffi::OsString>,
    mode: RunMode,
    bounded_background_wait: bool,
    streaming_controls: bool,
    elevated: bool,
    execution_permission: Option<&'static str>,
    reasoning_effort: Option<String>,
    /// tool_use_id →（工具名、脱敏后的可读摘要），供权限受阻时生成说明。
    active_tools: HashMap<String, (String, String)>,
    denial_sent: bool,
    saw_stream_text: bool,
    thinking_chars: usize,
    last_thinking_report: usize,
    failed: bool,
    completed: bool,
}

impl GrokAdapter {
    pub fn new(program: PathBuf, mode: RunMode) -> Self {
        Self { program, path_env: None, mode, bounded_background_wait: false, streaming_controls: false, elevated: false,
            execution_permission: None, reasoning_effort: None, active_tools: HashMap::new(), denial_sent: false, saw_stream_text: false,
            thinking_chars: 0, last_thinking_report: 0, failed: false, completed: false }
    }
    pub fn with_environment(mut self, resolved: &ResolvedCli) -> Self {
        self.program = resolved.program.clone();
        self.path_env = Some(resolved.path_env.clone());
        let parsed = resolved.info.version.as_deref().and_then(stable_version);
        self.bounded_background_wait = parsed.is_some_and(|version| version >= (1, 0, 89));
        // 1.0.92 实测支持：启用增量流事件防长思考静默，关闭跨会话全局记忆与嵌套子代理防卡顿和串味。
        self.streaming_controls = parsed.is_some_and(|version| version >= (1, 0, 92));
        self
    }
    /// plan 只是讨论意图：它拦住工作目录里的写，但 grok 仍会写自己的会话目录。
    fn permission(&self) -> &'static str {
        crate::execution_permissions::GROK.for_turn(self.mode, self.execution_permission, self.elevated)
    }
    fn fail(&mut self, message: String) -> Vec<AgentEvent> {
        self.failed = true;
        vec![AgentEvent::Error { message }]
    }
}

fn stable_version(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version.split('.');
    let mut number = || {
        let part = parts.next()?;
        if !part.bytes().all(|byte| byte.is_ascii_digit()) { return None; }
        part.parse().ok()
    };
    let version = (number()?, number()?, number()?);
    parts.next().is_none().then_some(version)
}

fn extract_tool_result_text(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if (trimmed.starts_with('[') || trimmed.starts_with('{'))
                && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            {
                let before = out.len();
                extract_tool_result_text(&parsed, out);
                if out.len() > before {
                    return;
                }
            }
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        Value::Array(items) => {
            for item in items {
                extract_tool_result_text(item, out);
            }
        }
        Value::Object(map) => {
            if let Some(text) = map.get("text").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                out.push(text.trim().to_string());
            } else if let Some(content) = map.get("content") {
                extract_tool_result_text(content, out);
            } else if let Some(message) = map.get("message").and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                out.push(message.trim().to_string());
            }
        }
        _ => {}
    }
}

/// 识别 Grok 无头模式在非 bypassPermissions 档位（如 acceptEdits/default/dontAsk）下因需要交互审批而取消工具调用。
/// 普通命令退出失败不当作权限受阻。
fn grok_denied_text(block: &Value) -> Option<String> {
    if block["is_error"].as_bool() != Some(true) {
        return None;
    }
    let mut parts = Vec::new();
    extract_tool_result_text(&block["content"], &mut parts);
    let text = parts.join("\n");
    let lower = text.to_ascii_lowercase();
    let matched = [
        "user cancelled the execution for tool",
        "cannot ask for approval",
        "permission required",
        "requires approval",
        "denied by permission",
    ]
    .iter()
    .any(|needle| lower.contains(needle));
    matched.then_some(text)
}

fn grok_usage(v: &Value) -> Option<Usage> {
    v.get("usage").filter(|u| u.is_object()).map(|u| {
        // 样本里每个模型一项 costUSD；任何一项缺失或非法就不给费用。
        let cost_usd = v["modelUsage"].as_object().filter(|models| !models.is_empty()).and_then(|models| {
            models.values().map(|m| m["costUSD"].as_f64().filter(|n| n.is_finite() && *n >= 0.0))
                .collect::<Option<Vec<_>>>().map(|costs| costs.into_iter().sum())
        });
        Usage {
            input_tokens: u["input_tokens"].as_u64(),
            output_tokens: u["output_tokens"].as_u64(),
            cache_read_input_tokens: u["cache_read_input_tokens"].as_u64(),
            cache_creation_input_tokens: u["cache_creation_input_tokens"].as_u64(),
            cost_usd,
            raw_usage: Some(u.clone()),
        }
    })
}

impl CliAdapter for GrokAdapter {
    fn id(&self) -> &'static str { "grok" }
    fn set_elevated(&mut self, elevated: bool) { self.elevated = elevated; }
    fn set_execution_permission(&mut self, permission: Option<&'static str>) { self.execution_permission = permission; }
    fn set_reasoning_effort(&mut self, effort: Option<String>) { self.reasoning_effort = effort; }
    fn detect(&self) -> Option<CliInfo> { cli_registry::resolve_cli(self.id()).ok().map(|cli| cli.info) }
    fn build_command(&self, req: &TurnRequest) -> CommandSpec {
        // 只决定路径。runner 在启动前写入提示词，回合结束后删除。
        let prompt_file = std::env::temp_dir().join(format!("imates-prompt-{}.md", uuid::Uuid::new_v4()));
        let mut args = vec!["--prompt-file".into(), prompt_file.to_string_lossy().into_owned(),
            "--output-format".into(), "streaming-messages-json".into(),
            "--permission-mode".into(), self.permission().into()];
        if self.bounded_background_wait {
            // 1.0.89 实测支持。给短后台任务留出收尾时间，超期由 CLI 报错并清理。
            args.extend(["--background-wait-timeout".into(), "60".into()]);
        }
        if self.streaming_controls {
            args.extend([
                "--include-partial-messages".into(),
                "--no-memory".into(),
                "--no-subagents".into(),
            ]);
        }
        if let Some(id) = &req.session_id { args.extend(["-r".into(), id.clone()]); }
        if let Some(model) = req.model.as_ref().filter(|model| !model.trim().is_empty()) {
            args.extend(["-m".into(), model.clone()]);
        }
        if let Some(effort) = &self.reasoning_effort { args.extend(["--reasoning-effort".into(), effort.clone()]); }
        CommandSpec { program: self.program.clone(), args, path_env: self.path_env.clone(),
            stdin: None, prompt_file: Some(prompt_file), support_files: vec![] }
    }
    fn parse_line(&mut self, line: &str) -> Vec<AgentEvent> {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![]; };
        if self.failed || self.completed { return vec![]; }
        match v["type"].as_str() {
            Some("system") if v["subtype"] == "init" => {
                if v["permissionMode"].as_str() != Some(self.permission()) {
                    return self.fail(format!("Grok 权限模式不符：期望 {}，收到 {}", self.permission(),
                        v["permissionMode"].as_str().unwrap_or("未回显")));
                }
                let mut events: Vec<AgentEvent> = v["session_id"].as_str()
                    .map(|id| AgentEvent::SessionStarted { session_id: id.into() }).into_iter().collect();
                events.extend(super::model_event(&v));
                events
            }
            Some("stream_event") => {
                let inner = &v["event"];
                match inner["type"].as_str() {
                    Some("message_start") | Some("message_stop") => {
                        self.saw_stream_text = false;
                        self.thinking_chars = 0;
                        self.last_thinking_report = 0;
                        vec![]
                    }
                    Some("content_block_start") if inner["content_block"]["type"].as_str() == Some("thinking") => {
                        self.thinking_chars = 0;
                        self.last_thinking_report = 0;
                        vec![]
                    }
                    Some("content_block_delta") => {
                        let delta = &inner["delta"];
                        match delta["type"].as_str() {
                            Some("text_delta") => {
                                if let Some(text) = delta["text"].as_str().filter(|s| !s.is_empty()) {
                                    self.saw_stream_text = true;
                                    return vec![AgentEvent::TextDelta { text: text.into() }];
                                }
                            }
                            Some("thinking_delta") => {
                                if let Some(text) = delta["thinking"].as_str().filter(|s| !s.is_empty()) {
                                    self.thinking_chars += text.chars().count();
                                    if self.last_thinking_report == 0 {
                                        self.last_thinking_report = self.thinking_chars.max(1);
                                        return vec![AgentEvent::Thinking { summary: "正在深度思考…".into() }];
                                    }
                                    if self.thinking_chars >= self.last_thinking_report + 250 {
                                        self.last_thinking_report = self.thinking_chars;
                                        return vec![AgentEvent::Thinking {
                                            summary: format!("正在深度思考（已推理约 {} 字）…", self.thinking_chars),
                                        }];
                                    }
                                }
                            }
                            _ => {}
                        }
                        vec![]
                    }
                    _ => vec![],
                }
            }
            Some("assistant" | "user") => {
                let mut events = vec![];
                let is_assistant = v["type"] == "assistant";
                if let Some(content) = v["message"]["content"].as_array() {
                    for block in content {
                        match block["type"].as_str() {
                            Some("text") if is_assistant && !self.saw_stream_text => {
                                if let Some(text) = block["text"].as_str() { events.push(AgentEvent::TextDelta { text: text.into() }); }
                            }
                            Some("tool_use") => {
                                if let Some(id) = block["id"].as_str() {
                                    if !self.active_tools.contains_key(id) {
                                        let name = block["name"].as_str().unwrap_or("工具");
                                        let summary = super::format_tool_activity(name, &block["input"]);
                                        self.active_tools.insert(id.into(), (name.into(), summary.clone()));
                                        events.push(AgentEvent::ToolUse { name: name.into(), summary });
                                        events.push(AgentEvent::ToolState { active: true });
                                    }
                                }
                            }
                            Some("tool_result") => {
                                if let Some(id) = block["tool_use_id"].as_str() {
                                    let info = self.active_tools.remove(id);
                                    events.push(AgentEvent::ToolState { active: !self.active_tools.is_empty() });
                                    if !self.denial_sent {
                                        if let Some(reason) = grok_denied_text(block) {
                                            let (tool, summary) = info.unwrap_or_else(|| ("工具".into(), String::new()));
                                            let detail = if !summary.is_empty() {
                                                format!("{summary}（当前权限档位需要审批，无头模式无法交互确认）")
                                            } else {
                                                format!("{tool}（{}）", super::denial_detail(&reason))
                                            };
                                            self.denial_sent = true;
                                            events.push(AgentEvent::ToolDenied { tool, detail });
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                if is_assistant {
                    self.saw_stream_text = false;
                }
                events
            }
            Some("result") => {
                let usage = grok_usage(&v);
                if v["is_error"].as_bool().unwrap_or(false) || v["subtype"] != "success" {
                    let raw_message = v["errors"].as_array()
                        .map(|errors| errors.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("；"))
                        .filter(|text| !text.is_empty())
                        .or_else(|| v["result"].as_str().filter(|text| !text.is_empty()).map(str::to_owned))
                        .unwrap_or_else(|| "Grok 回合失败".into());
                    let message = if self.denial_sent
                        && (v["stop_reason"].as_str() == Some("cancelled") || raw_message == "cancelled")
                    {
                        "当前权限档位拒绝了工具执行（无头模式无法交互审批）".into()
                    } else {
                        raw_message
                    };
                    let mut events = Vec::new();
                    if let Some(usage) = usage {
                        events.push(AgentEvent::UsageReported { usage });
                    }
                    events.extend(self.fail(message));
                    return events;
                }
                self.completed = true;
                vec![AgentEvent::TurnCompleted { final_text: v["result"].as_str().unwrap_or_default().into(), usage }]
            }
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{AgentEvent, CliAdapter, RunMode, TurnRequest};

    fn feed(text: &str, mode: RunMode) -> Vec<AgentEvent> {
        let mut adapter = GrokAdapter::new("grok".into(), mode);
        text.lines().flat_map(|line| adapter.parse_line(line)).collect()
    }
    fn completion(events: &[AgentEvent]) -> (&String, &crate::adapters::Usage) {
        let found: Vec<_> = events.iter().filter_map(|event| match event {
            AgentEvent::TurnCompleted { final_text, usage } => Some((final_text, usage.as_ref().unwrap())),
            _ => None,
        }).collect();
        assert_eq!(found.len(), 1, "应当恰好完成一次");
        found[0]
    }

    #[test]
    fn background_wait_is_bounded_on_supported_versions_without_breaking_older_grok() {
        for (version, expected) in [(None, false), (Some("1.0.77"), false), (Some("1.0.88"), false),
            (Some("1.0.89"), true), (Some("1.0.100"), true), (Some("1.1.0"), true),
            (Some("1.0.89-rc.1"), false), (Some("unknown"), false)] {
            let resolved = ResolvedCli {
                info: CliInfo { id: "grok".into(), label: "Grok".into(), installed: true, supported: true,
                    path: None, version: version.map(str::to_string) },
                program: "grok".into(), path_env: Default::default(),
                environment_source: cli_registry::EnvironmentSource::Process,
            };
            for mode in [RunMode::Discuss, RunMode::Execute] {
                let request = TurnRequest { prompt: "测试".into(), session_id: Some("续接".into()),
                    cwd: std::env::temp_dir(), mode, model: None };
                let adapter = GrokAdapter::new("grok".into(), mode).with_environment(&resolved);
                let spec = adapter.build_command(&request);
                assert_eq!(spec.args.windows(2).any(|pair| pair == ["--background-wait-timeout", "60"]),
                    expected, "{version:?} {mode:?}");
                assert!(spec.args.windows(2).any(|pair| pair == ["-r", "续接"]));
                assert!(!spec.args.iter().any(|arg| arg == "--no-wait-for-background"));
            }
        }
    }

    #[test]
    fn reasoning_effort_adds_the_effort_flag_only_when_selected() {
        let request = TurnRequest { prompt: "p".into(), session_id: None, cwd: std::env::temp_dir(), mode: RunMode::Discuss, model: None };
        let mut adapter = GrokAdapter::new("grok".into(), RunMode::Discuss);
        assert!(!adapter.build_command(&request).args.iter().any(|arg| arg == "--reasoning-effort"));
        adapter.set_reasoning_effort(Some("xhigh".into()));
        assert!(adapter.build_command(&request).args.windows(2).any(|pair| pair == ["--reasoning-effort", "xhigh"]));
    }

    #[test]
    fn real_discuss_has_session_two_tools_text_and_per_turn_usage() {
        let events = feed(include_str!("../../tests/fixtures/grok/discuss.jsonl"), RunMode::Discuss);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::SessionStarted { session_id } if session_id == "01a1c3f9-0dcd-7242-ac16-9904ab7a6eec")));
        let tools: Vec<&str> = events.iter().filter_map(|e| match e { AgentEvent::ToolUse { name, .. } => Some(name.as_str()), _ => None }).collect();
        assert_eq!(tools, ["read_file", "list_dir"]);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::TextDelta { text } if text.contains("README.md"))));
        // 两个工具都结束后才回到空闲
        let states: Vec<bool> = events.iter().filter_map(|e| match e { AgentEvent::ToolState { active } => Some(*active), _ => None }).collect();
        assert_eq!(states, [true, true, true, false]);
        let (final_text, usage) = completion(&events);
        assert!(final_text.contains("imates M0 测试目录"));
        assert_eq!(usage.input_tokens, Some(37525));
        assert_eq!(usage.output_tokens, Some(521));
        assert_eq!(usage.cache_read_input_tokens, Some(3200));
        assert_eq!(usage.cache_creation_input_tokens, Some(0));
        assert_eq!(usage.cost_usd, Some(0.079776));
        assert_eq!(usage.raw_usage.as_ref().unwrap()["output_tokens"], 521);
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::Error { .. })));
    }

    #[test]
    fn execute_and_resume_share_a_session_and_report_per_turn_numbers() {
        let execute = feed(include_str!("../../tests/fixtures/grok/execute.jsonl"), RunMode::Execute);
        assert!(execute.iter().any(|e| matches!(e, AgentEvent::SessionStarted { session_id } if session_id == "01a1c3fa-67ee-7753-b052-bd4b77b54600")));
        assert!(execute.iter().any(|e| matches!(e, AgentEvent::ToolUse { name, summary } if name == "write" && summary.contains("写入文件：") && summary.contains("hello.txt"))));
        let (final_text, usage) = completion(&execute);
        assert!(final_text.contains("hello.txt"));
        assert_eq!((usage.input_tokens, usage.output_tokens, usage.cost_usd), (Some(18531), Some(260), Some(0.049374)));

        let resume = feed(include_str!("../../tests/fixtures/grok/resume.jsonl"), RunMode::Discuss);
        assert!(resume.iter().any(|e| matches!(e, AgentEvent::SessionStarted { session_id } if session_id == "01a1c3fa-67ee-7753-b052-bd4b77b54600")));
        let (_, usage) = completion(&resume);
        // 同一会话的后一回合数值更小，证明不是累计。
        assert_eq!((usage.input_tokens, usage.output_tokens, usage.cost_usd), (Some(316), Some(257), Some(0.012222)));
    }

    #[test]
    fn real_error_fails_with_the_cli_message_and_never_completes() {
        let events = feed(include_str!("../../tests/fixtures/grok/error.jsonl"), RunMode::Discuss);
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Error { message } if message.contains("unknown model id"))));
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::TurnCompleted { .. })));
        assert_eq!(events.iter().filter(|e| matches!(e, AgentEvent::Error { .. })).count(), 1, "stderr 的纯文本行不再报一次");
    }

    #[test]
    fn permission_echo_is_checked_and_failures_latch() {
        let mut adapter = GrokAdapter::new("grok".into(), RunMode::Discuss);
        let events = adapter.parse_line(r#"{"type":"system","subtype":"init","session_id":"s","permissionMode":"bypassPermissions"}"#);
        assert!(matches!(events.as_slice(), [AgentEvent::Error { message }] if message.contains("权限模式不符")));
        assert!(adapter.parse_line(r#"{"type":"result","subtype":"success","is_error":false,"result":"迟到成功"}"#).is_empty());

        let mut adapter = GrokAdapter::new("grok".into(), RunMode::Execute);
        assert!(matches!(adapter.parse_line(r#"{"type":"system","subtype":"init","session_id":"s","permissionMode":"bypassPermissions"}"#).as_slice(), [AgentEvent::SessionStarted { .. }]));
        assert!(matches!(adapter.parse_line(r#"{"type":"result","subtype":"success","is_error":false,"result":"好","usage":{"output_tokens":3}}"#).as_slice(),
            [AgentEvent::TurnCompleted { usage: Some(usage), .. }] if usage.cost_usd.is_none() && usage.input_tokens.is_none() && usage.output_tokens == Some(3)));
        assert!(adapter.parse_line(r#"{"type":"result","subtype":"success","is_error":false,"result":"第二次"}"#).is_empty());
    }

    #[test]
    fn command_passes_the_prompt_only_through_a_temp_file() {
        let resolved = crate::cli_registry::ResolvedCli {
            info: crate::cli_registry::CliInfo { id: "grok".into(), label: "Grok".into(), installed: true,
                supported: true, path: Some("/opt/bin/grok".into()), version: None },
            program: "/opt/bin/grok".into(), path_env: "/opt/bin:/usr/bin".into(),
            environment_source: crate::cli_registry::EnvironmentSource::Process,
        };
        let request = TurnRequest { prompt: "- 第一行\n第二行".into(), session_id: Some("会话一".into()),
            cwd: "/tmp/项目".into(), mode: RunMode::Execute, model: Some("模型一".into()) };
        let adapter = GrokAdapter::new("ignored".into(), RunMode::Execute).with_environment(&resolved);
        let spec = adapter.build_command(&request);
        assert_eq!(spec.program, std::path::PathBuf::from("/opt/bin/grok"));
        assert_eq!(spec.path_env.as_deref(), Some(std::ffi::OsStr::new("/opt/bin:/usr/bin")));
        assert!(spec.stdin.is_none());
        let file = spec.prompt_file.clone().unwrap();
        assert!(file.is_absolute() && !file.exists(), "适配器只给路径，不创建文件");
        assert!(file.file_name().unwrap().to_string_lossy().starts_with("imates-prompt-"));
        assert!(spec.args.windows(2).any(|a| a[0] == "--prompt-file" && a[1] == file.to_string_lossy()));
        assert!(spec.args.windows(2).any(|a| a == ["--output-format", "streaming-messages-json"]));
        assert!(spec.args.windows(2).any(|a| a == ["--permission-mode", "bypassPermissions"]));
        assert!(spec.args.windows(2).any(|a| a == ["-r", "会话一"]));
        assert!(spec.args.windows(2).any(|a| a == ["-m", "模型一"]));
        assert!(!spec.args.iter().any(|arg| arg == &request.prompt || arg == "--cwd"));
        assert_ne!(adapter.build_command(&request).prompt_file, spec.prompt_file, "每次调用用新的文件名");

        let discuss = GrokAdapter::new("grok".into(), RunMode::Discuss);
        let spec = discuss.build_command(&TurnRequest { session_id: None, model: Some("  ".into()), ..request });
        assert!(spec.args.windows(2).any(|a| a == ["--permission-mode", "plan"]));
        assert!(!spec.args.iter().any(|arg| arg == "-r" || arg == "-m"));
    }

    fn reported(events: &[AgentEvent]) -> Vec<&str> {
        events.iter().filter_map(|event| match event { AgentEvent::ModelReported { model } => Some(model.as_str()), _ => None }).collect()
    }

    #[test]
    fn init_reports_the_model_the_cli_says_it_used() {
        let discuss = feed(include_str!("../../tests/fixtures/grok/discuss.jsonl"), RunMode::Discuss);
        assert_eq!(reported(&discuss), ["grok-4.7"]);
        let execute = feed(include_str!("../../tests/fixtures/grok/execute.jsonl"), RunMode::Execute);
        assert_eq!(reported(&execute), ["grok-4.7"]);
        let resume = feed(include_str!("../../tests/fixtures/grok/resume.jsonl"), RunMode::Discuss);
        assert_eq!(reported(&resume), ["grok-4.7"]);
        let session = discuss.iter().position(|e| matches!(e, AgentEvent::SessionStarted { .. })).unwrap();
        let model = discuss.iter().position(|e| matches!(e, AgentEvent::ModelReported { .. })).unwrap();
        assert!(session < model);
    }

    #[test]
    fn init_reports_whatever_model_the_cli_echoes_even_when_unknown() {
        let events = feed(include_str!("../../tests/fixtures/grok/error.jsonl"), RunMode::Discuss);
        assert_eq!(reported(&events), ["no-such-model"]);
    }

    #[test]
    fn init_with_unsafe_model_reports_nothing_but_keeps_the_session() {
        let init = |model: &str| format!(r#"{{"type":"system","subtype":"init","session_id":"s","permissionMode":"plan"{model}}}"#);
        let mut adapter = GrokAdapter::new("grok".into(), RunMode::Discuss);
        let control = adapter.parse_line(&init(r#","model":"bad\u0007name""#));
        assert!(matches!(control.as_slice(), [AgentEvent::SessionStarted { .. }]));
        let long = adapter.parse_line(&init(&format!(r#","model":"{}""#, "m".repeat(201))));
        assert!(matches!(long.as_slice(), [AgentEvent::SessionStarted { .. }]));
        let limit = adapter.parse_line(&init(&format!(r#","model":"{}""#, "m".repeat(200))));
        assert_eq!(reported(&limit), ["m".repeat(200).as_str()]);
    }

    #[test]
    fn streaming_controls_enable_on_1_0_92_and_deduplicate_partial_text() {
        let resolved = ResolvedCli {
            info: CliInfo {
                id: "grok".into(), label: "Grok".into(), installed: true, supported: true,
                path: None, version: Some("1.0.92".into()),
            },
            program: "grok".into(), path_env: Default::default(),
            environment_source: cli_registry::EnvironmentSource::Process,
        };
        let req = TurnRequest { prompt: "hi".into(), session_id: None, cwd: std::env::temp_dir(), mode: RunMode::Discuss, model: None };
        let spec = GrokAdapter::new("grok".into(), RunMode::Discuss).with_environment(&resolved).build_command(&req);
        assert!(spec.args.iter().any(|a| a == "--include-partial-messages"));
        assert!(spec.args.iter().any(|a| a == "--no-memory"));
        assert!(spec.args.iter().any(|a| a == "--no-subagents"));

        let stream = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s92\",\"permissionMode\":\"plan\",\"model\":\"grok-4.7\"}\n",
            "{\"type\":\"stream_event\",\"event\":{\"type\":\"message_start\"}}\n",
            "{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"思考中\"}}}\n",
            "{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"你好\"}}}\n",
            "{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"世界\"}}}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"你好世界\"}]}}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"你好世界\",\"usage\":{\"input_tokens\":10,\"output_tokens\":4}}\n"
        );
        let events = feed(stream, RunMode::Discuss);
        let streamed: String = events.iter().filter_map(|e| match e {
            AgentEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(streamed, "你好世界", "增量文本与完整 assistant 消息不得重复拼接");
    }

    #[test]
    fn saw_stream_text_resets_after_assistant_and_message_stop_across_turns() {
        let stream = concat!(
            "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s93\",\"permissionMode\":\"plan\",\"model\":\"grok-4.7\"}\n",
            // 第 1 轮：走 stream_event 增量，再收到完整 assistant（应去重并在结尾复位 saw_stream_text）
            "{\"type\":\"stream_event\",\"event\":{\"type\":\"message_start\"}}\n",
            "{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"第一轮\"}}}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"第一轮\"},{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"read_file\",\"input\":{\"file_path\":\"a.txt\"}}]}}\n",
            "{\"type\":\"user\",\"message\":{\"content\":[{\"type\":\"tool_result\",\"tool_use_id\":\"t1\",\"content\":\"ok\"}]}}\n",
            // 第 2 轮：无 message_start，直接给完整 assistant（若未复位会被吞掉）
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"第二轮\"}]}}\n",
            // 第 3 轮：仅给 stream_event + message_stop（无对应 assistant），随后给无 message_start 的第 4 轮 assistant
            "{\"type\":\"stream_event\",\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"第三轮\"}}}\n",
            "{\"type\":\"stream_event\",\"event\":{\"type\":\"message_stop\"}}\n",
            "{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"第四轮\"}]}}\n",
            "{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"完成\"}\n"
        );
        let events = feed(stream, RunMode::Discuss);
        let deltas: Vec<&str> = events.iter().filter_map(|e| match e {
            AgentEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(deltas, vec!["第一轮", "第二轮", "第三轮", "第四轮"]);
    }

    #[test]
    fn headless_permission_cancellation_emits_tool_denied_and_clear_error() {
        let mut adapter = GrokAdapter::new("grok".into(), RunMode::Execute);
        adapter.set_execution_permission(Some("acceptEdits"));
        let lines = [
            r#"{"type":"system","subtype":"init","session_id":"s97","permissionMode":"acceptEdits","model":"grok-4.7"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"call-1","name":"run_terminal_command","input":{"command":"API_KEY=secret123 curl -sS https://api.gateio.ws/api/v4/spot/candlesticks && date"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":"[{\"type\":\"content\",\"content\":{\"type\":\"text\",\"text\":\"User cancelled the execution for tool `run_terminal_command`\"}}]","is_error":true}]}}"#,
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"stop_reason":"cancelled","errors":["cancelled"]}"#,
        ];
        let events: Vec<AgentEvent> = lines.iter().flat_map(|line| adapter.parse_line(line)).collect();
        let denial = events.iter().find_map(|e| match e {
            AgentEvent::ToolDenied { tool, detail } => Some((tool.as_str(), detail.as_str())),
            _ => None,
        });
        let (tool, detail) = denial.expect("Grok 无头审批取消必须上报 ToolDenied 以触发自动提权或人工授权");
        assert_eq!(tool, "run_terminal_command");
        assert!(detail.contains("curl"), "{detail}");
        assert!(!detail.contains("secret123"), "权限拒绝说明不得泄露密钥：{detail}");
        let err = events.iter().find_map(|e| match e {
            AgentEvent::Error { message } => Some(message.as_str()),
            _ => None,
        });
        assert_eq!(err, Some("当前权限档位拒绝了工具执行（无头模式无法交互审批）"));
    }

    #[test]
    fn ordinary_tool_error_is_not_misclassified_as_permission_denial() {
        let mut adapter = GrokAdapter::new("grok".into(), RunMode::Execute);
        let lines = [
            r#"{"type":"system","subtype":"init","session_id":"s98","permissionMode":"bypassPermissions","model":"grok-4.7"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"call-2","name":"run_terminal_command","input":{"command":"curl https://example.invalid"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-2","content":"curl: (22) The requested URL returned error: 404","is_error":true}]}}"#,
        ];
        let events: Vec<AgentEvent> = lines.iter().flat_map(|line| adapter.parse_line(line)).collect();
        assert!(!events.iter().any(|e| matches!(e, AgentEvent::ToolDenied { .. })));
    }

    #[test]
    fn failed_result_still_reports_real_usage_before_error_and_streams_thinking_pulse() {
        let mut adapter = GrokAdapter::new("grok".into(), RunMode::Execute);
        adapter.set_execution_permission(Some("acceptEdits"));
        let long_thought = "思".repeat(260);
        let lines = vec![
            r#"{"type":"system","subtype":"init","session_id":"s99","permissionMode":"acceptEdits","model":"grok-4.7"}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}}"#.to_string(),
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"先看数据"}}}"#.to_string(),
            format!(r#"{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"thinking_delta","thinking":"{long_thought}"}}}}}}"#),
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"call-3","name":"run_terminal_command","input":{"command":"python3 - << 'PY'\nprint(1)\nPY","description":"Verify raw JSON completeness"}}]}}"#.to_string(),
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call-3","content":"[{\"type\":\"content\",\"content\":{\"type\":\"text\",\"text\":\"User cancelled the execution for tool `run_terminal_command`\"}}]","is_error":true}]}}"#.to_string(),
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"stop_reason":"cancelled","usage":{"input_tokens":60000,"output_tokens":1200,"cache_read_input_tokens":30000,"cache_creation_input_tokens":0},"modelUsage":{"grok-4.7-build":{"costUSD":0.318}},"errors":["cancelled"]}"#.to_string(),
        ];
        let events: Vec<AgentEvent> = lines.iter().flat_map(|line| adapter.parse_line(line)).collect();
        let thoughts: Vec<&str> = events.iter().filter_map(|e| match e {
            AgentEvent::Thinking { summary } => Some(summary.as_str()),
            _ => None,
        }).collect();
        assert_eq!(thoughts.len(), 2, "思考脉冲应按阈值节流：{thoughts:?}");
        assert_eq!(thoughts[0], "正在深度思考…");
        assert!(thoughts[1].contains("264"), "{thoughts:?}");

        let tool_summary = events.iter().find_map(|e| match e {
            AgentEvent::ToolUse { summary, .. } => Some(summary.as_str()),
            _ => None,
        }).unwrap();
        assert_eq!(tool_summary, "运行命令：python3 -（Verify raw JSON completeness）");

        let usage_pos = events.iter().position(|e| matches!(e, AgentEvent::UsageReported { usage } if usage.input_tokens == Some(60000) && usage.cost_usd == Some(0.318)));
        let error_pos = events.iter().position(|e| matches!(e, AgentEvent::Error { .. }));
        assert!(usage_pos.is_some() && error_pos.is_some() && usage_pos < error_pos, "失败回合的真实用量必须在 Error 之前上报");
    }
}
