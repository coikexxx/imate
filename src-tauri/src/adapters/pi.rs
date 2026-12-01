use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::cli_registry::{self, CliInfo, ResolvedCli};
use super::{AgentEvent, CliAdapter, CommandSpec, RunMode, TurnRequest, Usage};

/// Pi (`pi --mode json`) 适配器。提示词只经 stdin 传入，工具范围由 `--tools` 控制。
pub struct PiAdapter {
    program: PathBuf,
    path_env: Option<OsString>,
    mode: RunMode,
    elevated: bool,
    execution_permission: Option<&'static str>,
    reasoning_effort: Option<String>,
    active_tools: HashMap<String, String>,
    turn_usages: Vec<Value>,
    streamed_text: String,
    last_turn_text: String,
    model_reported: bool,
    failed: bool,
    completed: bool,
}

impl PiAdapter {
    pub fn new(program: PathBuf, mode: RunMode) -> Self {
        Self {
            program,
            path_env: None,
            mode,
            elevated: false,
            execution_permission: None,
            reasoning_effort: None,
            active_tools: HashMap::new(),
            turn_usages: Vec::new(),
            streamed_text: String::new(),
            last_turn_text: String::new(),
            model_reported: false,
            failed: false,
            completed: false,
        }
    }

    pub fn with_environment(mut self, resolved: &ResolvedCli) -> Self {
        self.program = resolved.program.clone();
        self.path_env = Some(resolved.path_env.clone());
        self
    }

    fn tools(&self) -> &'static str {
        crate::execution_permissions::PI.for_turn(self.mode, self.execution_permission, self.elevated)
    }

    fn fail(&mut self, message: String) -> Vec<AgentEvent> {
        self.failed = true;
        vec![AgentEvent::Error { message }]
    }

    /// 逐步归集 `turn_end.message.usage`。只把供应商明确回报（`totalFromProvider == true`）的费用计入 `cost_usd`。
    fn usage(&self) -> Option<Usage> {
        if self.turn_usages.is_empty() {
            return None;
        }
        let sum_u64 = |key: &str| {
            self.turn_usages
                .iter()
                .map(|u| u[key].as_u64())
                .collect::<Option<Vec<_>>>()
                .map(|vals| vals.into_iter().sum())
        };
        let cost_usd = self
            .turn_usages
            .iter()
            .map(|u| {
                let cost = &u["cost"];
                if cost["totalFromProvider"].as_bool() == Some(true) {
                    cost["total"].as_f64()
                } else {
                    None
                }
            })
            .collect::<Option<Vec<_>>>()
            .map(|vals| vals.into_iter().sum());

        Some(Usage {
            input_tokens: sum_u64("input"),
            output_tokens: sum_u64("output"),
            cache_read_input_tokens: sum_u64("cacheRead"),
            cache_creation_input_tokens: sum_u64("cacheWrite"),
            cost_usd,
            raw_usage: Some(json!({ "turns": self.turn_usages })),
        })
    }
}

fn assistant_text(message: &Value) -> String {
    message["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b["type"].as_str() == Some("text"))
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn pi_tool_denial(tool: &str, v: &Value) -> Option<String> {
    if v["isError"].as_bool() != Some(true) {
        return None;
    }
    let text = v["result"]
        .as_str()
        .or_else(|| v["error"].as_str())
        .or_else(|| {
            v["result"]["content"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|item| item["text"].as_str())
        })?;
    if !super::looks_like_permission_denial(text) {
        return None;
    }
    Some(format!("{tool}（{}）", super::denial_detail(text)))
}

impl CliAdapter for PiAdapter {
    fn id(&self) -> &'static str { "pi" }
    fn detect(&self) -> Option<CliInfo> { cli_registry::resolve_cli(self.id()).ok().map(|cli| cli.info) }
    fn set_elevated(&mut self, elevated: bool) { self.elevated = elevated; }
    fn set_execution_permission(&mut self, permission: Option<&'static str>) { self.execution_permission = permission; }
    fn set_reasoning_effort(&mut self, effort: Option<String>) { self.reasoning_effort = effort; }

    fn build_command(&self, req: &TurnRequest) -> CommandSpec {
        let mut args = vec![
            "--mode".into(), "json".into(),
            "--tools".into(), self.tools().into(),
            "--no-extensions".into(),
            "--no-skills".into(),
            "--no-prompt-templates".into(),
            "--no-themes".into(),
            "--no-mcp".into(),
        ];
        if let Some(id) = &req.session_id {
            args.extend(["--session".into(), id.clone()]);
        }
        if let Some(model) = req.model.as_ref().filter(|m| !m.trim().is_empty()) {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(effort) = &self.reasoning_effort {
            args.extend(["--thinking".into(), effort.clone()]);
        }
        CommandSpec {
            program: self.program.clone(),
            args,
            path_env: self.path_env.clone(),
            stdin: Some(req.prompt.clone()),
            prompt_file: None,
            support_files: vec![],
        }
    }

    fn parse_line(&mut self, line: &str) -> Vec<AgentEvent> {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![]; };
        if self.failed || self.completed { return vec![]; }

        match v["type"].as_str() {
            Some("session") => v["id"]
                .as_str()
                .map(|id| vec![AgentEvent::SessionStarted { session_id: id.into() }])
                .unwrap_or_default(),
            Some("message_start") if v["message"]["role"].as_str() == Some("assistant") => {
                if !self.model_reported {
                    if let Some(ev) = super::model_event(&v["message"]) {
                        self.model_reported = true;
                        return vec![ev];
                    }
                }
                vec![]
            }
            Some("message_update") => {
                let inner = &v["assistantMessageEvent"];
                if inner["type"].as_str() == Some("text_delta") {
                    if let Some(delta) = inner["delta"].as_str().filter(|s| !s.is_empty()) {
                        self.streamed_text.push_str(delta);
                        return vec![AgentEvent::TextDelta { text: delta.to_string() }];
                    }
                }
                vec![]
            }
            Some("tool_execution_start") => {
                let Some(id) = v["toolCallId"].as_str() else { return vec![]; };
                let name = v["toolName"].as_str().unwrap_or("工具");
                if self.active_tools.insert(id.into(), name.into()).is_some() {
                    return vec![];
                }
                let summary = super::format_tool_activity(name, &v["args"]);
                vec![
                    AgentEvent::ToolUse { name: name.into(), summary },
                    AgentEvent::ToolState { active: true },
                ]
            }
            Some("tool_execution_end") => {
                let Some(id) = v["toolCallId"].as_str() else { return vec![]; };
                let tool = self.active_tools.remove(id).unwrap_or_else(|| "工具".into());
                let mut events = vec![AgentEvent::ToolState { active: !self.active_tools.is_empty() }];
                if let Some(detail) = pi_tool_denial(&tool, &v) {
                    events.push(AgentEvent::ToolDenied { tool, detail });
                }
                events
            }
            Some("turn_end") => {
                let msg = &v["message"];
                let mut events = Vec::new();
                if !self.model_reported {
                    if let Some(ev) = super::model_event(msg) {
                        self.model_reported = true;
                        events.push(ev);
                    }
                }
                if msg["usage"].is_object() {
                    self.turn_usages.push(msg["usage"].clone());
                }
                if msg["stopReason"].as_str() == Some("error") {
                    let err = msg["errorMessage"]
                        .as_str()
                        .or_else(|| v["error"].as_str())
                        .unwrap_or("Pi 回合失败");
                    return self.fail(err.into());
                }
                let text = assistant_text(msg);
                if !text.is_empty() {
                    self.last_turn_text = text;
                }
                events
            }
            Some("agent_end") => {
                if v["willRetry"].as_bool() == Some(true) {
                    return vec![];
                }
                self.completed = true;
                let final_text = if !self.last_turn_text.is_empty() {
                    self.last_turn_text.clone()
                } else {
                    self.streamed_text.clone()
                };
                vec![AgentEvent::TurnCompleted { final_text, usage: self.usage() }]
            }
            Some("error") => self.fail(
                v["message"]
                    .as_str()
                    .or_else(|| v["error"].as_str())
                    .unwrap_or("Pi 返回错误")
                    .into(),
            ),
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(text: &str, mode: RunMode) -> Vec<AgentEvent> {
        let mut adapter = PiAdapter::new("pi".into(), mode);
        text.lines().flat_map(|line| adapter.parse_line(line)).collect()
    }

    #[test]
    fn command_uses_stdin_tools_and_thinking_without_prompt_in_args() {
        let mut adapter = PiAdapter::new("pi".into(), RunMode::Discuss);
        adapter.set_reasoning_effort(Some("low".into()));
        let req = TurnRequest {
            prompt: "秘密提示词".into(),
            session_id: Some("sess-1".into()),
            cwd: ".".into(),
            mode: RunMode::Discuss,
            model: Some("deepseek-offical/deepseek-flash".into()),
        };
        let spec = adapter.build_command(&req);
        assert_eq!(spec.stdin.as_deref(), Some("秘密提示词"));
        assert!(!spec.args.iter().any(|arg| arg.contains("秘密提示词")));
        assert!(spec.args.windows(2).any(|w| w == ["--tools", "read"]));
        assert!(spec.args.windows(2).any(|w| w == ["--thinking", "low"]));
        assert!(spec.args.windows(2).any(|w| w == ["--session", "sess-1"]));
        assert!(spec.args.windows(2).any(|w| w == ["--model", "deepseek-offical/deepseek-flash"]));

        let exec = PiAdapter::new("pi".into(), RunMode::Execute);
        let exec_spec = exec.build_command(&TurnRequest { mode: RunMode::Execute, ..req });
        assert!(exec_spec.args.windows(2).any(|w| w == ["--tools", "read,edit,write,bash"]));
    }

    #[test]
    fn real_fixtures_parse_session_tools_text_and_usage() {
        let discuss = feed(include_str!("../../tests/fixtures/pi/discuss.jsonl"), RunMode::Discuss);
        assert!(discuss.iter().any(|e| matches!(e, AgentEvent::SessionStarted { session_id } if session_id == "01a1cb9b-6ed4-73a5-a01a-6dafe884a80e")));
        assert!(discuss.iter().any(|e| matches!(e, AgentEvent::ToolUse { name, summary } if name == "read" && summary.contains("读取文件：readme.txt"))));
        assert!(discuss.iter().any(|e| matches!(e, AgentEvent::TurnCompleted { usage: Some(u), .. } if u.input_tokens.is_some() && u.cost_usd.is_none())));

        let execute = feed(include_str!("../../tests/fixtures/pi/execute.jsonl"), RunMode::Execute);
        assert!(execute.iter().any(|e| matches!(e, AgentEvent::ToolUse { name, summary } if name == "write" && summary.contains("写入文件：hello.txt"))));
        assert!(execute.iter().any(|e| matches!(e, AgentEvent::TurnCompleted { .. })));

        let resume = feed(include_str!("../../tests/fixtures/pi/resume.jsonl"), RunMode::Discuss);
        assert!(resume.iter().any(|e| matches!(e, AgentEvent::TurnCompleted { final_text, usage: Some(u) }
            if final_text == "hello.txt" && u.input_tokens == Some(76) && u.cache_read_input_tokens == Some(1152))));
    }

    #[test]
    fn with_environment_uses_resolved_program() {
        let resolved = ResolvedCli {
            info: CliInfo {
                id: "pi".into(), label: "Pi".into(), installed: true, supported: true,
                path: Some("/custom/bin/pi".into()), version: Some("1.5.1".into()),
            },
            program: PathBuf::from("/custom/bin/pi"),
            path_env: OsString::from("/custom/bin"),
            environment_source: cli_registry::EnvironmentSource::Process,
        };
        let adapter = PiAdapter::new("pi".into(), RunMode::Discuss).with_environment(&resolved);
        let req = TurnRequest {
            prompt: "hi".into(), session_id: None, cwd: ".".into(), mode: RunMode::Discuss, model: None,
        };
        let spec = adapter.build_command(&req);
        assert_eq!(spec.program, PathBuf::from("/custom/bin/pi"), "with_environment 必须同步 resolved.program");
        assert_eq!(spec.path_env, Some(OsString::from("/custom/bin")));
    }
}
