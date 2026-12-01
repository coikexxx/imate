use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::{json, Value};

use crate::cli_registry::{self, CliInfo, ResolvedCli};
use super::{AgentEvent, CliAdapter, CommandSpec, RunMode, TurnRequest, Usage};

/// Antigravity CLI (`agy --input-format stream-json --output-format stream-json`) 适配器。
/// 提示词以单行 NDJSON 经 stdin 发送，绝不进入命令行参数；用量优先累加本回合各 `step_update` 避免复用会话时重复计入历史。
pub struct AntigravityAdapter {
    program: PathBuf,
    path_env: Option<OsString>,
    mode: RunMode,
    elevated: bool,
    execution_permission: Option<&'static str>,
    reasoning_effort: Option<String>,
    resumed: AtomicBool,
    active_tools: HashMap<String, String>,
    step_usages: BTreeMap<u64, Value>,
    streamed_text: String,
    session_reported: bool,
    model_reported: bool,
    failed: bool,
    completed: bool,
}

impl AntigravityAdapter {
    pub fn new(program: PathBuf, mode: RunMode) -> Self {
        Self {
            program,
            path_env: None,
            mode,
            elevated: false,
            execution_permission: None,
            reasoning_effort: None,
            resumed: AtomicBool::new(false),
            active_tools: HashMap::new(),
            step_usages: BTreeMap::new(),
            streamed_text: String::new(),
            session_reported: false,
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

    fn permission(&self) -> &'static str {
        crate::execution_permissions::ANTIGRAVITY.for_turn(self.mode, self.execution_permission, self.elevated)
    }

    fn fail(&mut self, message: String) -> Vec<AgentEvent> {
        self.failed = true;
        vec![AgentEvent::Error { message }]
    }

    fn usage(&self, result_usage: Option<&Value>) -> Option<Usage> {
        if !self.step_usages.is_empty() {
            let sum_u64 = |key: &str| {
                self.step_usages
                    .values()
                    .map(|u| u[key].as_u64())
                    .collect::<Option<Vec<_>>>()
                    .map(|vals| vals.into_iter().sum())
            };
            let steps: Vec<&Value> = self.step_usages.values().collect();
            return Some(Usage {
                input_tokens: sum_u64("input_tokens"),
                output_tokens: sum_u64("output_tokens"),
                cache_read_input_tokens: sum_u64("cache_read_tokens"),
                cache_creation_input_tokens: None,
                cost_usd: None,
                raw_usage: Some(json!({ "steps": steps })),
            });
        }
        // 续接会话时 `result.usage` 是跨回合累计值，没有单步明细时宁可留空也不误记全量。
        if self.resumed.load(Ordering::Relaxed) {
            return None;
        }
        let raw = result_usage.filter(|u| u.is_object())?;
        Some(Usage {
            input_tokens: raw["input_tokens"].as_u64(),
            output_tokens: raw["output_tokens"].as_u64(),
            cache_read_input_tokens: raw["cache_read_tokens"].as_u64(),
            cache_creation_input_tokens: None,
            cost_usd: None,
            raw_usage: Some(raw.clone()),
        })
    }
}

fn agy_tool_denial(tool: &str, tool_info: &Value) -> Option<String> {
    let error = &tool_info["error"];
    if !error.is_object() {
        return None;
    }
    let message = error["message"].as_str().unwrap_or("");
    let kind = error["type"].as_str().unwrap_or("");
    let combined = format!("{kind} {message}");
    if !super::looks_like_permission_denial(&combined)
        && !combined.to_ascii_lowercase().contains("approval")
        && !combined.to_ascii_lowercase().contains("denied")
    {
        return None;
    }
    Some(format!("{tool}（{}）", super::denial_detail(if message.is_empty() { kind } else { message })))
}

impl CliAdapter for AntigravityAdapter {
    fn id(&self) -> &'static str { "antigravity" }
    fn detect(&self) -> Option<CliInfo> { cli_registry::resolve_cli(self.id()).ok().map(|cli| cli.info) }
    fn set_elevated(&mut self, elevated: bool) { self.elevated = elevated; }
    fn set_execution_permission(&mut self, permission: Option<&'static str>) { self.execution_permission = permission; }
    fn set_reasoning_effort(&mut self, effort: Option<String>) { self.reasoning_effort = effort; }

    fn build_command(&self, req: &TurnRequest) -> CommandSpec {
        let mut args = vec![
            "--input-format".into(), "stream-json".into(),
            "--output-format".into(), "stream-json".into(),
        ];
        match self.permission() {
            "plan" => args.extend(["--mode".into(), "plan".into()]),
            "sandbox" => args.extend(["--mode".into(), "accept-edits".into(), "--sandbox".into()]),
            "bypass" => args.push("--dangerously-skip-permissions".into()),
            _ => args.extend(["--mode".into(), "accept-edits".into()]),
        }
        if let Some(id) = &req.session_id {
            self.resumed.store(true, Ordering::Relaxed);
            args.extend(["--conversation".into(), id.clone()]);
        }
        if let Some(model) = req.model.as_ref().filter(|m| !m.trim().is_empty()) {
            args.extend(["--model".into(), model.clone()]);
        }
        if let Some(effort) = &self.reasoning_effort {
            args.extend(["--effort".into(), effort.clone()]);
        }
        let payload = format!(
            "{}\n",
            json!({ "event": "user", "message": { "content": req.prompt } })
        );
        CommandSpec {
            program: self.program.clone(),
            args,
            path_env: self.path_env.clone(),
            stdin: Some(payload),
            prompt_file: None,
            support_files: vec![],
        }
    }

    fn parse_line(&mut self, line: &str) -> Vec<AgentEvent> {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![]; };
        if self.failed || self.completed { return vec![]; }

        match v["event"].as_str() {
            Some("init") => {
                let mut events = Vec::new();
                if let Some(id) = v["conversation_id"].as_str().filter(|s| !s.is_empty()) {
                    self.session_reported = true;
                    events.push(AgentEvent::SessionStarted { session_id: id.into() });
                }
                if !self.model_reported {
                    if let Some(ev) = super::model_event(&v["init"]) {
                        self.model_reported = true;
                        events.push(ev);
                    }
                }
                events
            }
            Some("step_update") => {
                let u = &v["step_update"];
                let state = u["state"].as_str().unwrap_or("");
                let step_type = u["step_type"].as_str().unwrap_or("");
                let mut events = Vec::new();
                if !self.session_reported {
                    if let Some(id) = u["conversation_id"].as_str().filter(|s| !s.is_empty()) {
                        self.session_reported = true;
                        events.push(AgentEvent::SessionStarted { session_id: id.into() });
                    }
                }
                if !self.model_reported {
                    if let Some(ev) = super::model_event(u) {
                        self.model_reported = true;
                        events.push(ev);
                    }
                }
                if state == "DONE" && u["usage"].is_object() {
                    let step_index = u["step_index"].as_u64().unwrap_or(0);
                    self.step_usages.insert(step_index, u["usage"].clone());
                }
                match step_type {
                    "tool" => {
                        let tool_name = u["tool_name"]
                            .as_str()
                            .or_else(|| u["tool_info"]["name"].as_str())
                            .unwrap_or("工具");
                        let key = format!("{}:{tool_name}", u["step_index"].as_u64().unwrap_or(0));
                        if state == "ACTIVE" {
                            if self.active_tools.insert(key, tool_name.into()).is_none() {
                                let summary = super::format_tool_activity(tool_name, &u["tool_info"]["parameters"]);
                                events.push(AgentEvent::ToolUse { name: tool_name.into(), summary });
                                events.push(AgentEvent::ToolState { active: true });
                            }
                        } else if state == "DONE" {
                            let name = self.active_tools.remove(&key).unwrap_or_else(|| tool_name.into());
                            events.push(AgentEvent::ToolState { active: !self.active_tools.is_empty() });
                            if let Some(detail) = agy_tool_denial(&name, &u["tool_info"]) {
                                events.push(AgentEvent::ToolDenied { tool: name, detail });
                            }
                        }
                    }
                    "agent_response" => {
                        if let Some(delta) = u["text_delta"].as_str().filter(|s| !s.is_empty()) {
                            self.streamed_text.push_str(delta);
                            events.push(AgentEvent::TextDelta { text: delta.into() });
                        }
                    }
                    _ => {}
                }
                events
            }
            Some("result") => {
                let r = &v["result"];
                let mut events = Vec::new();
                if !self.session_reported {
                    if let Some(id) = r["conversation_id"].as_str().filter(|s| !s.is_empty()) {
                        self.session_reported = true;
                        events.push(AgentEvent::SessionStarted { session_id: id.into() });
                    }
                }
                if !self.model_reported {
                    if let Some(ev) = super::model_event(r) {
                        self.model_reported = true;
                        events.push(ev);
                    }
                }
                if r["num_turns"].as_u64().is_some_and(|n| n > 1) {
                    self.resumed.store(true, Ordering::Relaxed);
                }
                let status = r["status"].as_str().unwrap_or("ERROR");
                if status != "SUCCESS" {
                    let message = r["error"]
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("Antigravity 回合未成功（{status}）"));
                    events.extend(self.fail(message));
                    return events;
                }
                self.completed = true;
                let final_text = r["response"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| self.streamed_text.clone());
                let usage = self.usage(r.get("usage"));
                events.push(AgentEvent::TurnCompleted { final_text, usage });
                events
            }
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(text: &str, mode: RunMode) -> Vec<AgentEvent> {
        let mut adapter = AntigravityAdapter::new("agy".into(), mode);
        text.lines().flat_map(|line| adapter.parse_line(line)).collect()
    }

    #[test]
    fn command_sends_prompt_as_stream_json_stdin_and_maps_permissions() {
        let mut discuss = AntigravityAdapter::new("agy".into(), RunMode::Discuss);
        discuss.set_reasoning_effort(Some("low".into()));
        let req = TurnRequest {
            prompt: "不能出现在参数里".into(),
            session_id: Some("conv-42".into()),
            cwd: ".".into(),
            mode: RunMode::Discuss,
            model: Some("gemini-4-neon-low".into()),
        };
        let spec = discuss.build_command(&req);
        assert!(!spec.args.iter().any(|arg| arg.contains("不能出现在参数里")));
        assert!(spec.args.windows(2).any(|w| w == ["--input-format", "stream-json"]));
        assert!(spec.args.windows(2).any(|w| w == ["--output-format", "stream-json"]));
        assert!(spec.args.windows(2).any(|w| w == ["--mode", "plan"]));
        assert!(spec.args.windows(2).any(|w| w == ["--conversation", "conv-42"]));
        assert!(spec.args.windows(2).any(|w| w == ["--model", "gemini-4-neon-low"]));
        assert!(spec.args.windows(2).any(|w| w == ["--effort", "low"]));
        let stdin_json: Value = serde_json::from_str(spec.stdin.as_deref().unwrap().trim()).unwrap();
        assert_eq!(stdin_json["event"], "user");
        assert_eq!(stdin_json["message"]["content"], "不能出现在参数里");

        let mut elevated = AntigravityAdapter::new("agy".into(), RunMode::Execute);
        elevated.set_elevated(true);
        let elev_spec = elevated.build_command(&TurnRequest { mode: RunMode::Execute, ..req });
        assert!(elev_spec.args.iter().any(|a| a == "--dangerously-skip-permissions"));
    }

    #[test]
    fn real_fixtures_parse_discuss_execute_resume_per_turn_usage_and_error() {
        let discuss = feed(include_str!("../../tests/fixtures/antigravity/discuss.jsonl"), RunMode::Discuss);
        assert!(discuss.iter().any(|e| matches!(e, AgentEvent::SessionStarted { session_id } if session_id == "c06f891a-0757-42d9-b6a2-a475ff9391a2")));
        assert!(discuss.iter().any(|e| matches!(e, AgentEvent::ToolUse { name, summary } if name == "read_file" && summary.contains("读取文件：") && summary.contains("readme.txt"))));
        assert!(discuss.iter().any(|e| matches!(e, AgentEvent::TurnCompleted { final_text, usage: Some(u) }
            if final_text.contains("hi") && u.input_tokens == Some(12338 + 2254) && u.output_tokens == Some(104 + 47))));

        let execute = feed(include_str!("../../tests/fixtures/antigravity/execute.jsonl"), RunMode::Execute);
        assert!(execute.iter().any(|e| matches!(e, AgentEvent::ToolUse { name, summary } if name == "write_file" && summary.contains("写入文件：") && summary.contains("hello.txt"))));
        assert!(execute.iter().any(|e| matches!(e, AgentEvent::TurnCompleted { final_text, .. } if final_text.contains("hello.txt"))));

        // 续接回合只记本回合单步用量（2323 input），不重复计入跨回合累计的 result.usage（16916）
        let resume = feed(include_str!("../../tests/fixtures/antigravity/resume.jsonl"), RunMode::Discuss);
        assert!(resume.iter().any(|e| matches!(e, AgentEvent::TurnCompleted { final_text, usage: Some(u) }
            if final_text.trim() == "hello.txt" && u.input_tokens == Some(2323) && u.output_tokens == Some(47) && u.cache_read_input_tokens == Some(10487))));

        let error = feed(include_str!("../../tests/fixtures/antigravity/error.jsonl"), RunMode::Discuss);
        assert!(error.iter().any(|e| matches!(e, AgentEvent::Error { message } if message.contains("does-not-exist-2026"))));
        assert!(!error.iter().any(|e| matches!(e, AgentEvent::TurnCompleted { .. })));
    }

    #[test]
    fn reports_model_once_when_emitted_in_step_update_or_result() {
        let stream = concat!(
            "{\"event\":\"init\",\"conversation_id\":\"c1\",\"init\":{}}\n",
            "{\"event\":\"step_update\",\"step_update\":{\"state\":\"DONE\",\"step_type\":\"agent_response\",\"model\":\"Gemini 4 Neon (High)\"}}\n",
            "{\"event\":\"result\",\"result\":{\"conversation_id\":\"c1\",\"status\":\"SUCCESS\",\"model\":\"Gemini 4 Carbon (Low)\",\"response\":\"ok\"}}\n"
        );
        let events = feed(stream, RunMode::Discuss);
        let models: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AgentEvent::ModelReported { model } => Some(model.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(models, vec!["Gemini 4 Neon (High)"]);
    }

    #[test]
    fn with_environment_uses_resolved_program_and_dedupes_step_usages_and_resumed_flag() {
        let resolved = ResolvedCli {
            info: CliInfo {
                id: "antigravity".into(), label: "Antigravity".into(), installed: true, supported: true,
                path: Some("/custom/bin/agy".into()), version: Some("1.0.0".into()),
            },
            program: PathBuf::from("/custom/bin/agy"),
            path_env: OsString::from("/custom/bin"),
            environment_source: cli_registry::EnvironmentSource::Process,
        };
        let mut adapter = AntigravityAdapter::new("agy".into(), RunMode::Discuss).with_environment(&resolved);
        let req = TurnRequest {
            prompt: "继续".into(),
            session_id: Some("conv-99".into()),
            cwd: ".".into(),
            mode: RunMode::Discuss,
            model: None,
        };
        let spec = adapter.build_command(&req);
        assert_eq!(spec.program, PathBuf::from("/custom/bin/agy"), "with_environment 必须同步 resolved.program");

        // 续接会话时即使 num_turns 缺失/为 1 且无 step_update，也不能误把累计 result.usage 当单回合用量
        let resumed_events = adapter.parse_line(
            r#"{"event":"result","result":{"conversation_id":"conv-99","status":"SUCCESS","num_turns":1,"response":"ok","usage":{"input_tokens":99999,"output_tokens":500,"cache_read_tokens":0}}}"#,
        );
        assert!(resumed_events.iter().any(|e| matches!(e, AgentEvent::TurnCompleted { usage: None, .. })));

        // 相同 step_index 的重复 DONE step_update 必须按 step_index 去重，不能双倍累计
        let dup_stream = concat!(
            "{\"event\":\"step_update\",\"step_update\":{\"step_index\":2,\"state\":\"DONE\",\"step_type\":\"agent_response\",\"usage\":{\"input_tokens\":100,\"output_tokens\":20,\"cache_read_tokens\":5}}}\n",
            "{\"event\":\"step_update\",\"step_update\":{\"step_index\":2,\"state\":\"DONE\",\"step_type\":\"agent_response\",\"usage\":{\"input_tokens\":100,\"output_tokens\":20,\"cache_read_tokens\":5}}}\n",
            "{\"event\":\"step_update\",\"step_update\":{\"step_index\":4,\"state\":\"DONE\",\"step_type\":\"agent_response\",\"usage\":{\"input_tokens\":50,\"output_tokens\":10,\"cache_read_tokens\":15}}}\n",
            "{\"event\":\"result\",\"result\":{\"conversation_id\":\"c2\",\"status\":\"SUCCESS\",\"response\":\"done\"}}\n"
        );
        let events = feed(dup_stream, RunMode::Discuss);
        assert!(events.iter().any(|e| matches!(
            e,
            AgentEvent::TurnCompleted { usage: Some(u), .. }
            if u.input_tokens == Some(150) && u.output_tokens == Some(30) && u.cache_read_input_tokens == Some(20)
        )));
    }
}
