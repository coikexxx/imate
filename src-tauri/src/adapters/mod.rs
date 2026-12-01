pub mod antigravity;
pub mod dsh;
pub mod grok;
pub mod codex;
pub mod claude;
pub mod pi;
use std::ffi::OsString;
use std::path::PathBuf;
use serde::{Deserialize, Serialize};
use crate::cli_registry::CliInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunMode { Discuss, Execute }

#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub prompt: String,
    pub session_id: Option<String>,
    pub cwd: PathBuf,
    pub mode: RunMode,
    pub model: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub path_env: Option<OsString>,
    pub stdin: Option<String>,
    pub prompt_file: Option<PathBuf>,
    pub support_files: Vec<SupportFile>,
}

/// runner 为本次调用创建并清理的辅助脚本或配置，不包含用户凭据。
#[derive(Debug, Clone)]
pub struct SupportFile { pub path: PathBuf, pub content: String }

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub raw_usage: Option<serde_json::Value>,
}

/// 拒绝证据的来源。只有适配器从 CLI 事件流里识别出的拒绝可以触发自动提权；
/// 成员在正文里报告的受阻一律等用户授权。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenialSource {
    Adapter,
    MemberReport,
}

/// 一次权限拒绝的证据。`detail` 只放操作和首行原因，不放完整原始输出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denial {
    pub tool: String,
    pub detail: String,
    pub source: DenialSource,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
    SessionStarted { session_id: String },
    /// CLI 在事件流里回报的实际模型名（只有 Claude、Grok 的 init 事件带它）。
    ModelReported { model: String },
    TextDelta { text: String },
    ToolUse { name: String, summary: String },
    ToolState { active: bool },
    /// 工具被权限拦截。适配器只上报能识别的拒绝；识别不了由成员汇报兜底。
    ToolDenied { tool: String, detail: String },
    TurnCompleted { final_text: String, usage: Option<Usage> },
    Error { message: String },
}

/// 从 CLI 事件对象的 `model` 字段生成 `ModelReported`。
/// 去掉首尾空白后为空、超过 200 个字符或含控制字符的值一律不接受。
pub(crate) fn model_event(value: &serde_json::Value) -> Option<AgentEvent> {
    let model = value["model"].as_str()?.trim();
    if model.is_empty() || model.chars().count() > 200 || model.chars().any(char::is_control) {
        return None;
    }
    Some(AgentEvent::ModelReported { model: model.into() })
}

/// 从 CLI 文本里认出权限拒绝。宁可漏认，交给成员汇报兜底，也不把普通失败当成受阻。
pub(crate) fn looks_like_permission_denial(text: &str) -> bool {
    let lower = text.to_lowercase();
    ["permission denied", "access is denied", "operation not permitted", "eperm",
        "fs_sandbox_denied", "sandbox_denied", "read-only file system", "readonly file system",
        "拒绝访问", "权限不足", "权限被拒绝", "无权限操作"]
        .iter().any(|needle| lower.contains(needle))
}

/// 拒绝说明：只保留第一段有意义的文本，压掉换行和控制字符，最多 300 个字符。
pub(crate) fn denial_detail(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("");
    let cleaned: String = line.chars().map(|ch| if ch.is_control() { ' ' } else { ch }).collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= 300 { trimmed.to_string() }
    else { trimmed.chars().take(300).collect::<String>() + "…" }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_string()
    } else {
        text.chars().take(max_chars).collect::<String>() + "…"
    }
}

fn strip_wrapping_quotes(text: &str) -> &str {
    let trimmed = text.trim();
    if trimmed.len() >= 2 {
        if (trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\''))
        {
            return &trimmed[1..trimmed.len() - 1];
        }
    }
    trimmed
}

/// 剥离常见的壳包装（`bash -lc ...`、`zsh -c ...`、`cmd /c ...`、`pwsh.exe -NoProfile -Command ...`），
/// 露出真正要执行的短命令。
fn unwrap_shell_command(raw: &str) -> String {
    let flat = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect::<String>();
    let flat = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let lower = flat.to_lowercase();

    for flag in [" -command ", " -lc ", " -c ", " /c "] {
        if let Some(pos) = lower.find(flag) {
            let head = &lower[..pos];
            let is_shell = ["bash", "zsh", "sh", "pwsh", "powershell", "cmd"]
                .iter()
                .any(|shell| head.contains(shell));
            if is_shell {
                let inner = strip_wrapping_quotes(&flat[pos + flag.len()..]);
                if !inner.is_empty() {
                    return inner.to_string();
                }
            }
        }
    }
    flat
}

fn looks_secret_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    ["KEY", "TOKEN", "SECRET", "PASS", "AUTH", "COOKIE", "CREDENTIAL"]
        .iter()
        .any(|needle| upper.contains(needle))
}

fn looks_secret_value(token: &str) -> bool {
    let trimmed = strip_wrapping_quotes(token);
    if trimmed.len() < 8 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    ["sk-", "ghp_", "gho_", "github_pat_", "xoxb-", "xoxp-", "akia", "eyj"]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

/// 生成面向界面的脱敏短命令摘要：剥壳、截断 heredoc 正文、屏蔽密钥/令牌参数、限长 72 字。
pub(crate) fn sanitize_command_summary(raw: &str) -> String {
    let inner = unwrap_shell_command(raw);
    if inner.is_empty() {
        return "运行命令".to_string();
    }
    // 含 heredoc（如 `cat > a.md <<'EOF' ...`）时只保留命令头，避免把整段文件正文塞进活动条。
    let inner = match inner.find("<<") {
        Some(pos) if pos > 0 => inner[..pos].trim_end().to_string(),
        _ => inner,
    };
    let tokens: Vec<&str> = inner.split_whitespace().collect();
    let mut out = Vec::with_capacity(tokens.len());
    let mut redact_next = false;
    for token in tokens {
        if redact_next {
            out.push("***".to_string());
            redact_next = false;
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "--token" | "--api-key" | "--apikey" | "--secret" | "--password" | "--auth" | "bearer"
        ) {
            out.push(token.to_string());
            redact_next = true;
            continue;
        }
        if let Some((left, right)) = token.split_once('=') {
            if looks_secret_key(left) || looks_secret_value(right) {
                out.push(format!("{left}=***"));
                continue;
            }
        }
        if let Some((left, right)) = token.split_once(':') {
            if looks_secret_key(left) && !right.is_empty() {
                out.push(format!("{left}:***"));
                continue;
            }
        }
        if looks_secret_value(token) {
            out.push("***".to_string());
            continue;
        }
        out.push(token.to_string());
    }
    let summary = truncate_chars(&out.join(" "), 72);
    format!("运行命令：{summary}")
}

/// 路径摘要：转为正斜杠并裁剪绝对路径前缀（仅保留尾部 2~3 段），不暴露用户主目录全路径。
pub(crate) fn sanitize_path_summary(raw: &str) -> String {
    let normalized = raw.trim().replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    if trimmed.is_empty() {
        return String::new();
    }
    let is_abs = trimmed.starts_with('/')
        || (trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':');
    let compact = if is_abs {
        let parts: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
        let keep = parts.len().min(3);
        parts[parts.len() - keep..].join("/")
    } else {
        trimmed.to_string()
    };
    truncate_chars(&compact, 64)
}

fn first_str<'a>(value: &'a serde_json::Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// 将各 CLI 适配器的工具调用归一为面向界面的中文可读短摘要。
pub(crate) fn format_tool_activity(tool_name: &str, input: &serde_json::Value) -> String {
    let lower = tool_name.trim().to_ascii_lowercase();
    let path = first_str(input, &["file_path", "path", "Path", "notebook_path", "target_file", "TargetFile", "filename", "AbsolutePath"])
        .map(sanitize_path_summary)
        .filter(|s| !s.is_empty());
    let cmd = first_str(input, &["command", "CommandLine", "cmd", "script"]);
    let query = first_str(input, &["query", "Query", "pattern", "Pattern", "q", "url", "Url"]);

    if matches!(
        lower.as_str(),
        "bash" | "shell" | "exec" | "terminal" | "command_execution" | "run_command" | "execute_command"
    ) {
        return cmd.map(sanitize_command_summary).unwrap_or_else(|| "运行命令".into());
    }
    if matches!(lower.as_str(), "read" | "read_file" | "view_file" | "file_read" | "cat") {
        return match path {
            Some(p) => format!("读取文件：{p}"),
            None => "读取文件".into(),
        };
    }
    if matches!(lower.as_str(), "write" | "write_file" | "create_file" | "file_write") {
        return match path {
            Some(p) => format!("写入文件：{p}"),
            None => "写入文件".into(),
        };
    }
    if matches!(
        lower.as_str(),
        "edit" | "multiedit" | "edit_file" | "apply_patch" | "patch" | "file_change" | "replace_file_content"
    ) {
        return match path {
            Some(p) => format!("编辑文件：{p}"),
            None => "编辑文件".into(),
        };
    }
    if matches!(
        lower.as_str(),
        "grep" | "glob" | "search" | "find_files" | "list_dir" | "ls" | "ripgrep"
    ) {
        if let Some(q) = query {
            return format!("搜索内容：{}", truncate_chars(q, 48));
        }
        return match path {
            Some(p) => format!("浏览目录：{p}"),
            None => "搜索项目文件".into(),
        };
    }
    if matches!(lower.as_str(), "websearch" | "web_search" | "webfetch" | "web_fetch" | "fetch") {
        if let Some(q) = query {
            let clean = q.split('?').next().unwrap_or(q);
            return format!("联网检索：{}", truncate_chars(clean, 56));
        }
        return "联网检索".into();
    }
    let clean_name = truncate_chars(tool_name.trim(), 40);
    if clean_name.is_empty() {
        "调用工具".into()
    } else if let Some(p) = path {
        format!("调用 {clean_name}：{p}")
    } else {
        format!("调用工具：{clean_name}")
    }
}

pub trait CliAdapter: Send + Sync {
    fn id(&self) -> &'static str;
    #[allow(dead_code, reason = "保留手册定义的适配器探测接口，应用通过 CLI 注册表统一探测")]
    fn detect(&self) -> Option<CliInfo>;
    fn build_command(&self, req: &TurnRequest) -> CommandSpec;
    /// 只覆盖本次子进程的环境；None 表示移除继承的变量。
    fn environment(&self) -> Vec<(String, Option<String>)> { vec![] }
    /// 本次回合是否使用用户授权的高权限档。默认不改变。
    fn set_elevated(&mut self, _elevated: bool) {}
    /// 在构造命令前传入同一 CLI 的已校验档位。讨论回合仍使用固定权限。
    fn set_execution_permission(&mut self, _permission: Option<&'static str>) {}
    /// 本次回合使用的推理强度；None 表示沿用 CLI 自己的配置。Dsh 的强度在模型选择里，不走这里。
    fn set_reasoning_effort(&mut self, _effort: Option<String>) {}
    fn parse_line(&mut self, line: &str) -> Vec<AgentEvent>;
}

/// 测试与故障演练使用显式进程，不经过 shell 拼接提示词。
#[cfg(test)]
pub struct FakeAdapter { program: PathBuf, args: Vec<String>, prompt_in_file: bool }
#[cfg(test)]
impl FakeAdapter {
    pub fn new(program: PathBuf, args: Vec<String>) -> Self { Self { program, args, prompt_in_file: false } }
    /// 提示词改为经 `<cwd>/prompt-under-test.md` 传入，用来测 runner 的文件通道。
    pub fn with_prompt_file(mut self) -> Self { self.prompt_in_file = true; self }
}
#[cfg(test)]
impl CliAdapter for FakeAdapter {
    fn id(&self) -> &'static str { "fake" }
    fn detect(&self) -> Option<CliInfo> { None }
    fn build_command(&self, req: &TurnRequest) -> CommandSpec {
        if self.prompt_in_file {
            return CommandSpec { program: self.program.clone(), args: self.args.clone(), path_env: None,
                stdin: None, prompt_file: Some(req.cwd.join("prompt-under-test.md")), support_files: vec![] };
        }
        CommandSpec { program: self.program.clone(), args: self.args.clone(), path_env: None,
            stdin: Some(req.prompt.clone()), prompt_file: None, support_files: vec![] }
    }
    fn parse_line(&mut self, line: &str) -> Vec<AgentEvent> {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { return vec![]; };
        let text = v["text"].as_str().unwrap_or_default().to_string();
        match v["type"].as_str() {
            Some("text") => vec![AgentEvent::TextDelta { text }],
            Some("session") => vec![AgentEvent::SessionStarted { session_id: text }],
            Some("tool") => vec![AgentEvent::ToolState { active: v["active"].as_bool().unwrap_or(false) }],
            Some("complete") => vec![AgentEvent::TurnCompleted { final_text: text, usage: None }],
            Some("error") => vec![AgentEvent::Error { message: text }],
            _ => vec![],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_uses_camel_case_and_preserves_unknown_fields_as_null() {
        let usage = Usage { input_tokens: Some(12), output_tokens: Some(3), ..Default::default() };
        let json = serde_json::to_value(&usage).unwrap();
        assert_eq!(json["inputTokens"], 12);
        assert_eq!(json["outputTokens"], 3);
        assert!(json["cacheReadInputTokens"].is_null());
        assert!(json.get("input_tokens").is_none());
        assert_eq!(serde_json::to_value(RunMode::Discuss).unwrap(), "discuss");
        assert_eq!(serde_json::to_value(RunMode::Execute).unwrap(), "execute");
    }

    #[test]
    fn model_event_accepts_plain_names_and_rejects_unsafe_values() {
        let event = |model: serde_json::Value| model_event(&serde_json::json!({ "model": model }));
        assert_eq!(event("claude-sonnet-5-5".into()), Some(AgentEvent::ModelReported { model: "claude-sonnet-5-5".into() }));
        assert_eq!(event("  grok-4.7 ".into()), Some(AgentEvent::ModelReported { model: "grok-4.7".into() }));
        assert_eq!(event("模型一".into()), Some(AgentEvent::ModelReported { model: "模型一".into() }));
        assert_eq!(event("m".repeat(200).into()), Some(AgentEvent::ModelReported { model: "m".repeat(200) }));
        for rejected in [serde_json::Value::Null, 5.into(), "".into(), "   ".into(), "a\u{7}b".into(), "a\nb".into(), "m".repeat(201).into()] {
            assert_eq!(event(rejected.clone()), None, "{rejected}");
        }
        assert_eq!(model_event(&serde_json::json!({})), None);
    }

    #[test]
    fn fake_adapter_passes_prompt_through_stdin_and_keeps_cwd_on_request() {
        let adapter = FakeAdapter::new("/bin/test-helper".into(), vec![]);
        let request = TurnRequest {
            prompt: "- 参数一样的提示词\n下一行".into(),
            session_id: None,
            cwd: "/tmp/当前目录".into(),
            mode: RunMode::Discuss,
            model: None,
        };
        let spec = adapter.build_command(&request);
        assert_eq!(spec.stdin.as_deref(), Some(request.prompt.as_str()));
        assert!(!spec.args.contains(&request.prompt));
        assert_eq!(request.cwd, std::path::PathBuf::from("/tmp/当前目录"));
        assert_eq!(spec.program, std::path::PathBuf::from("/bin/test-helper"));
        assert!(spec.prompt_file.is_none());
    }

    #[test]
    fn sanitize_command_unwraps_shells_and_redacts_secrets() {
        let pwsh = r#""C:\Program Files\PowerShell\7\pwsh.exe" -NoProfile -Command "Get-Content -LiteralPath .\README.md -Raw""#;
        let out = sanitize_command_summary(pwsh);
        assert_eq!(out, r"运行命令：Get-Content -LiteralPath .\README.md -Raw");
        assert!(!out.contains("PowerShell"));

        let bash = "/bin/zsh -lc 'OPENAI_API_KEY=sk-1234567890abcdef curl -H Authorization:secretvalue --token mytok https://api.example.com'";
        let sanitized = sanitize_command_summary(bash);
        assert!(sanitized.contains("OPENAI_API_KEY=***"), "{sanitized}");
        assert!(sanitized.contains("Authorization:***"), "{sanitized}");
        assert!(sanitized.contains("--token ***"), "{sanitized}");
        assert!(!sanitized.contains("sk-1234567890abcdef"));
        assert!(!sanitized.contains("mytok"));

        // mkdir -p 等常见短参数不能误脱敏，heredoc 正文应截断只留命令头
        let heredoc = "mkdir -p docs && cat > docs/part-a.md <<'EOF'\n## 要点\n内容\nEOF";
        assert_eq!(sanitize_command_summary(heredoc), "运行命令：mkdir -p docs && cat > docs/part-a.md");
    }

    #[test]
    fn format_tool_activity_covers_files_commands_and_web() {
        assert_eq!(
            format_tool_activity("Read", &serde_json::json!({"file_path": "/Users/alice/work/project/docs/brief.md"})),
            "读取文件：project/docs/brief.md"
        );
        assert_eq!(
            format_tool_activity("Write", &serde_json::json!({"file_path": "./docs/brief.md"})),
            "写入文件：docs/brief.md"
        );
        assert_eq!(
            format_tool_activity("Bash", &serde_json::json!({"command": "npm test -- src/lib/verification.test.ts"})),
            "运行命令：npm test -- src/lib/verification.test.ts"
        );
        assert_eq!(
            format_tool_activity("web_search", &serde_json::json!({"query": "https://example.com/docs?token=secret"})),
            "联网检索：https://example.com/docs"
        );
    }
}
