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
    /// 失败回合或流中附带的真实用量回报（例如权限拒绝或报错退出前仍消耗了模型 token）。
    UsageReported { usage: Usage },
    /// 深度思考进度脉冲（用于长推理期间展示存活状态，不泄露思维链原文）。
    Thinking { summary: String },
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
    // 必须使用 ASCII 大小写转换，避免 'İ'(U+0130)/'K'(U+212A) 等字符改变字节长度导致切片越界 panic。
    let lower = flat.to_ascii_lowercase();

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

fn is_valid_url_scheme(scheme: &str) -> bool {
    !scheme.is_empty()
        && scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn redact_query_params(segment: &str) -> String {
    segment
        .split('&')
        .map(|part| {
            if let Some((k, v)) = part.split_once('=') {
                if looks_secret_key(k) || looks_secret_value(v) {
                    return format!("{k}=***");
                }
            }
            part.to_string()
        })
        .collect::<Vec<_>>()
        .join("&")
}

/// 脱敏 URL 中的 userinfo（`user:pass@` -> `***@`）及查询串/锚点里的敏感键值参数。
fn sanitize_url_token(token: &str) -> Option<String> {
    let (quote_l, inner, quote_r) = if token.len() >= 2
        && ((token.starts_with('\'') && token.ends_with('\''))
            || (token.starts_with('"') && token.ends_with('"')))
    {
        (&token[..1], &token[1..token.len() - 1], &token[token.len() - 1..])
    } else {
        ("", token, "")
    };
    let (scheme, rest) = inner.split_once("://")?;
    if !is_valid_url_scheme(scheme) {
        return None;
    }
    let (before_frag, frag_opt) = match rest.split_once('#') {
        Some((before, frag)) => (before, Some(frag)),
        None => (rest, None),
    };
    let (before_query, query_opt) = match before_frag.split_once('?') {
        Some((before, query)) => (before, Some(query)),
        None => (before_frag, None),
    };
    let (authority, path) = match before_query.find('/') {
        Some(idx) => (&before_query[..idx], &before_query[idx..]),
        None => (before_query, ""),
    };
    let new_authority = match authority.rfind('@') {
        Some(at) => format!("***@{}", &authority[at + 1..]),
        None => authority.to_string(),
    };
    let mut result = format!("{quote_l}{scheme}://{new_authority}{path}");
    if let Some(query) = query_opt {
        result.push('?');
        result.push_str(&redact_query_params(query));
    }
    if let Some(frag) = frag_opt {
        result.push('#');
        if frag.contains('=') {
            result.push_str(&redact_query_params(frag));
        } else {
            result.push_str(frag);
        }
    }
    result.push_str(quote_r);
    Some(result)
}

/// 剥离 URL 的 `?query` 与 `userinfo@`，避免联网检索摘要泄漏凭据。
fn strip_url_userinfo_and_query(raw: &str) -> String {
    let clean = raw.split('?').next().unwrap_or(raw);
    if let Some((scheme, rest)) = clean.split_once("://") {
        if is_valid_url_scheme(scheme) {
            let (authority, path) = match rest.find('/') {
                Some(idx) => (&rest[..idx], &rest[idx..]),
                None => (rest, ""),
            };
            if let Some(at) = authority.rfind('@') {
                return format!("{scheme}://{}{path}", &authority[at + 1..]);
            }
        }
    }
    clean.to_string()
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
            let stripped = strip_wrapping_quotes(token).to_ascii_lowercase();
            if matches!(stripped.as_str(), "bearer" | "basic") {
                out.push(token.to_string());
                continue;
            }
            out.push("***".to_string());
            redact_next = false;
            continue;
        }
        let lower = strip_wrapping_quotes(token).to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "--token" | "--api-key" | "--apikey" | "--secret" | "--password" | "--auth"
                | "-u" | "--user" | "bearer" | "basic"
        ) {
            out.push(token.to_string());
            redact_next = true;
            continue;
        }
        if let Some(redacted_url) = sanitize_url_token(token) {
            out.push(redacted_url);
            continue;
        }
        if let Some((left, right)) = token.split_once('=') {
            let left_lower = strip_wrapping_quotes(left).to_ascii_lowercase();
            if looks_secret_key(left)
                || matches!(left_lower.as_str(), "-u" | "--user")
                || looks_secret_value(right)
            {
                out.push(format!("{left}=***"));
                continue;
            }
            if let Some(redacted_url) = sanitize_url_token(right) {
                out.push(format!("{left}={redacted_url}"));
                continue;
            }
        }
        if let Some((left, right)) = token.split_once(':') {
            if looks_secret_key(left) {
                if right.is_empty()
                    || matches!(strip_wrapping_quotes(right).to_ascii_lowercase().as_str(), "bearer" | "basic")
                {
                    out.push(token.to_string());
                    redact_next = true;
                    continue;
                }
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

fn sanitize_description_summary(raw: &str) -> String {
    let flat: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let tokens: Vec<String> = flat
        .split_whitespace()
        .map(|token| {
            if let Some(redacted) = sanitize_url_token(token) {
                redacted
            } else if looks_secret_value(token) {
                "***".to_string()
            } else if let Some((left, right)) = token.split_once('=') {
                if looks_secret_key(left) || looks_secret_value(right) {
                    format!("{left}=***")
                } else {
                    token.to_string()
                }
            } else {
                token.to_string()
            }
        })
        .collect();
    truncate_chars(&tokens.join(" "), 48)
}

/// 将各 CLI 适配器的工具调用归一为面向界面的中文可读短摘要。
pub(crate) fn format_tool_activity(tool_name: &str, input: &serde_json::Value) -> String {
    let lower = tool_name.trim().to_ascii_lowercase();
    let path = first_str(input, &["file_path", "path", "Path", "notebook_path", "target_file", "TargetFile", "filename", "AbsolutePath"])
        .map(sanitize_path_summary)
        .filter(|s| !s.is_empty());
    let cmd = first_str(input, &["command", "CommandLine", "cmd", "script"]);
    let desc = first_str(input, &["description", "Description", "title", "Title"]);
    let query = first_str(input, &["query", "Query", "pattern", "Pattern", "q", "url", "Url"]);

    if matches!(
        lower.as_str(),
        "bash" | "shell" | "exec" | "terminal" | "command_execution" | "run_command" | "execute_command" | "run_terminal_command"
    ) {
        return match cmd {
            Some(raw_cmd) => {
                let base = sanitize_command_summary(raw_cmd);
                if raw_cmd.contains("<<") {
                    if let Some(note) = desc.map(sanitize_description_summary).filter(|s| !s.is_empty()) {
                        return format!("{base}（{note}）");
                    }
                }
                base
            }
            None => desc
                .map(sanitize_description_summary)
                .filter(|s| !s.is_empty())
                .map(|note| format!("运行命令：{note}"))
                .unwrap_or_else(|| "运行命令".into()),
        };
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
        "edit" | "multiedit" | "edit_file" | "apply_patch" | "patch" | "file_change" | "replace_file_content" | "search_replace"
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
            let clean = strip_url_userinfo_and_query(q);
            return format!("联网检索：{}", truncate_chars(&clean, 56));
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
        assert_eq!(
            format_tool_activity("web_fetch", &serde_json::json!({"url": "https://alice:s3cr3t@example.com/private?key=abc"})),
            "联网检索：https://example.com/private"
        );
    }

    #[test]
    fn unwrap_shell_command_handles_unicode_case_length_changes_without_panic() {
        // U+0130 ('İ') 转小写后字节数变长，U+212A ('K') 转小写后字节数变短，均不得 panic
        assert_eq!(unwrap_shell_command("\u{0130}bash -c 'echo hi'"), "echo hi");
        assert_eq!(unwrap_shell_command("\u{212A}sh -c 'echo ok'"), "echo ok");
        assert_eq!(unwrap_shell_command("bash \u{0130}\u{212A} -c 'ls -la'"), "ls -la");
        assert!(sanitize_command_summary("\u{0130}\u{212A}bash -c 'echo ok'").contains("echo ok"));
    }

    #[test]
    fn sanitize_command_blocks_header_basic_user_and_url_redaction_bypasses() {
        // 1. 冒号后空值（如 "X-Api-Key:" / "Cookie:" 后跟空格与值）必须脱敏下一个 token
        let header_cmd = r#"curl -H "X-Api-Key: topsecretkey" -H "Cookie: sid_987654" https://api.example.com"#;
        let out = sanitize_command_summary(header_cmd);
        assert!(!out.contains("topsecretkey"), "{out}");
        assert!(!out.contains("sid_987654"), "{out}");

        // Authorization: Basic / Bearer 后跟凭据
        let basic_cmd = r#"curl -H "Authorization: Basic dXNlcjpwYXNz" https://api.example.com"#;
        let out = sanitize_command_summary(basic_cmd);
        assert!(out.contains("Basic ***"), "{out}");
        assert!(!out.contains("dXNlcjpwYXNz"), "{out}");

        // 2. -u / --user / --user=u:p / -u=u:p
        for cmd in [
            "curl -u alice:pw1234 https://api.example.com",
            "curl --user alice:pw1234 https://api.example.com",
            "curl --user=alice:pw1234 https://api.example.com",
            "curl -u=alice:pw1234 https://api.example.com",
        ] {
            let out = sanitize_command_summary(cmd);
            assert!(!out.contains("pw1234"), "{cmd} => {out}");
            assert!(!out.contains("alice:pw1234"), "{cmd} => {out}");
            assert!(out.contains("***"), "{cmd} => {out}");
        }

        // 3. URL userinfo 与 & 分隔的敏感查询参数
        let url_cmd = "curl https://user:pass123@host.io/v1?foo=1&api_key=sec999&bar=2";
        let out = sanitize_command_summary(url_cmd);
        assert_eq!(out, "运行命令：curl https://***@host.io/v1?foo=1&api_key=***&bar=2");
        assert!(!out.contains("pass123") && !out.contains("sec999"), "{out}");
    }
}
