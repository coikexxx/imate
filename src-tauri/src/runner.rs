pub mod platform;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use crate::adapters::{AgentEvent, CliAdapter, RunMode, TurnRequest, Usage};

#[derive(Debug, Clone)]
pub struct RunnerConfig {
    pub model_idle_timeout: Duration,
    pub discuss_tool_timeout: Duration,
    pub execute_tool_timeout: Duration,
    pub discuss_timeout: Duration,
    pub execute_timeout: Duration,
    /// 从收到完成事件、观察到 stdout 关闭或观察到进程退出中最早的一项起算。
    pub stdout_close_grace: Duration,
}
impl Default for RunnerConfig {
    fn default() -> Self { Self { model_idle_timeout: Duration::from_secs(300),
        discuss_tool_timeout: Duration::from_secs(600), execute_tool_timeout: Duration::from_secs(1800),
        discuss_timeout: Duration::from_secs(600), execute_timeout: Duration::from_secs(1800),
        stdout_close_grace: Duration::from_secs(30) } }
}

#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub status: String,
    pub session_id: Option<String>,
    pub final_text: String,
    pub partial_text: String,
    pub usage: Option<Usage>,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
    pub tool_seen: bool,
    pub cleanup_complete: bool,
    /// 这次回合里识别到的第一条权限拒绝。任务据此转为受阻，而不是当成完成。
    pub denial: Option<crate::adapters::Denial>,
}
impl RunOutcome {
    fn failed(message: String) -> Self { Self { status: "failed".into(), session_id: None,
        final_text: String::new(), partial_text: String::new(), usage: None, exit_code: None,
        error: Some(message), tool_seen: false, cleanup_complete: true, denial: None } }
}

enum StreamEvent { Bytes(bool, Vec<u8>), Eof(bool), ReadError(bool), StdinDone(Result<(), std::io::Error>) }
async fn read_stream<R: AsyncRead + Unpin>(mut stream: R, stdout: bool, tx: mpsc::Sender<StreamEvent>) {
    let mut buffer = [0u8; 8192];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) => { let _ = tx.send(StreamEvent::Eof(stdout)).await; return; }
            Ok(n) => if tx.send(StreamEvent::Bytes(stdout, buffer[..n].to_vec())).await.is_err() { return; },
            Err(_) => { let _ = tx.send(StreamEvent::ReadError(stdout)).await; return; }
        }
    }
}

/// 诊断只记录类型与长度，不落盘原始行、工具参数、stderr 或凭据。
fn log_diagnostic(path: Option<&PathBuf>, line: &[u8]) {
    if path.is_none() { return; }
    let kind = serde_json::from_slice::<serde_json::Value>(line).ok()
        .and_then(|v| v["type"].as_str().map(str::to_owned)).unwrap_or_else(|| "非 JSON".into());
    let kind: String = if kind == "非 JSON" { kind } else {
        kind.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '_').take(64).collect()
    };
    append_diagnostic(path, &format!("未归一事件 type={kind} bytes={}", line.len()));
}

fn append_diagnostic(path: Option<&PathBuf>, metadata: &str) {
    use std::io::Write;
    let Some(path) = path else { return; };
    if let Some(parent) = path.parent() { let _ = std::fs::create_dir_all(parent); }
    // 每个 run 最多记录 256 KiB 元信息。
    if std::fs::metadata(path).is_ok_and(|m| m.len() > 256 * 1024) { return; }
    let mut options = std::fs::OpenOptions::new(); options.create(true).append(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
    if let Ok(mut file) = options.open(path) { let _ = writeln!(file, "{metadata}"); }
}

/// 提示词文件随作用域删除，任何提前返回都不会把它留在磁盘上。
struct PromptFile(Option<PathBuf>);
impl Drop for PromptFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() { let _ = std::fs::remove_file(path); }
    }
}

/// 只新建，不覆盖已有文件。Unix 下只有当前用户可读写。
fn write_prompt_file(path: &std::path::Path, prompt: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
    let mut file = options.open(path)?;
    let result = file.write_all(prompt.as_bytes()).and_then(|_| file.flush());
    drop(file);
    // 文件已新建但写入失败时，也要删掉不完整的提示词。
    if result.is_err() { let _ = std::fs::remove_file(path); }
    result
}

#[cfg(test)]
pub async fn run_turn(
    adapter: Box<dyn CliAdapter>, request: TurnRequest, cancellation: watch::Receiver<bool>,
    on_event: impl FnMut(AgentEvent),
) -> RunOutcome {
    run_turn_with_config(adapter, request, cancellation, on_event, RunnerConfig::default()).await
}
#[cfg(test)]
pub async fn run_turn_with_config(
    adapter: Box<dyn CliAdapter>, request: TurnRequest, cancellation: watch::Receiver<bool>,
    on_event: impl FnMut(AgentEvent), config: RunnerConfig,
) -> RunOutcome {
    run_turn_managed(adapter, request, cancellation, on_event, config, None, |_| Ok(())).await
}

pub async fn run_turn_managed(
    mut adapter: Box<dyn CliAdapter>, request: TurnRequest, cancellation: watch::Receiver<bool>,
    mut on_event: impl FnMut(AgentEvent), config: RunnerConfig, diagnostic_path: Option<PathBuf>,
    mut on_started: impl FnMut(u32) -> Result<(), String>,
) -> RunOutcome {
    if *cancellation.borrow() { let mut out = RunOutcome::failed("回合已停止".into()); out.status = "cancelled".into(); return out; }
    let spec = adapter.build_command(&request);
    let mut _support_files = Vec::new();
    for file in &spec.support_files {
        if let Err(error) = write_prompt_file(&file.path, &file.content) {
            return RunOutcome::failed(format!("无法准备 CLI 辅助文件：{error}"));
        }
        _support_files.push(PromptFile(Some(file.path.clone())));
    }
    let _prompt_file = match &spec.prompt_file {
        Some(path) => match write_prompt_file(path, &request.prompt) {
            Ok(()) => PromptFile(Some(path.clone())),
            Err(e) => return RunOutcome::failed(format!("无法写入提示词文件：{e}")),
        },
        None => PromptFile(None),
    };
    let (program, args) = match platform::resolve_program(&spec.program, &spec.args, spec.path_env.as_deref()) {
        Ok(command) => command, Err(e) => return RunOutcome::failed(e),
    };
    let mut command = Command::new(program);
    let stdin_stdio = if spec.stdin.is_some() { Stdio::piped() } else { Stdio::null() };
    command.args(args).current_dir(&request.cwd).stdin(stdin_stdio).stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some(path) = spec.path_env { command.env("PATH", path); }
    for (key, value) in adapter.environment() {
        if let Some(value) = value { command.env(key, value); } else { command.env_remove(key); }
    }
    platform::configure(&mut command);
    let mut child = match command.spawn() { Ok(child) => child, Err(e) => return RunOutcome::failed(format!("无法启动 CLI：{e}")) };
    let pid = child.id().expect("刚启动的进程有 PID");
    // 必须在写入提示词、子进程创建后代之前挂上进程组。观察在独立线程，不占用输出排空。
    let _tree = platform::track(pid);
    let mut out = RunOutcome::failed(String::new()); out.error = None;
    out.session_id = request.session_id.clone();
    if let Err(e) = on_started(pid) {
        out.error = Some(e); out.cleanup_complete = platform::terminate_tree(&mut child, pid, &_tree).await;
        if let Some(metadata) = platform::cleanup_diagnostic(&_tree) { append_diagnostic(diagnostic_path.as_ref(), &metadata); }
        return out;
    }
    let (tx, mut rx) = mpsc::channel(64);
    let stdout = tokio::spawn(read_stream(child.stdout.take().unwrap(), true, tx.clone()));
    let stderr = tokio::spawn(read_stream(child.stderr.take().unwrap(), false, tx.clone()));
    let stdin = spec.stdin.map(|prompt| {
        let mut input = child.stdin.take().unwrap();
        let tx = tx.clone();
        tokio::spawn(async move {
            let result = async { input.write_all(prompt.as_bytes()).await?; input.shutdown().await }.await;
            drop(input); let _ = tx.send(StreamEvent::StdinDone(result)).await;
        })
    });
    let start = Instant::now(); let mut last_output = start;
    let mut tool_start: Option<Instant> = None;
    let mut stdout_closed: Option<Instant> = None;
    let mut saw_stdout = false;
    let mut stderr_closed = false;
    let mut exited: Option<Instant> = None;
    let mut completed_at: Option<Instant> = None;
    let mut latched: Option<(&str, &str)> = None;
    let mut stdin_error: Option<String> = None;
    let mut line = Vec::new(); let mut dropping_line = false;
    let mut stderr_tail = Vec::new();
    let total_timeout = match request.mode { RunMode::Discuss => config.discuss_timeout, RunMode::Execute => config.execute_timeout };
    let tool_timeout = match request.mode { RunMode::Discuss => config.discuss_tool_timeout, RunMode::Execute => config.execute_tool_timeout };
    loop {
        if latched.is_some() { break; }
        if *cancellation.borrow() {
            latched = Some(("cancelled", "cancelled"));
            out.error = Some("回合已停止，文件修改不会自动撤销".into());
            break;
        }
        let now = Instant::now();
        if exited.is_none() {
            #[cfg(target_os = "macos")]
            let status = platform::try_wait(&mut child, pid, &_tree).await;
            #[cfg(not(target_os = "macos"))]
            let status = child.try_wait();
            match status {
                Ok(Some(status)) => { out.exit_code = status.code(); exited = Some(now); }
                Err(e) => {
                    latched = Some(("failed", "process_status_error"));
                    out.error = Some(format!("读取进程状态失败：{e}"));
                    break;
                }
                _ => {}
            }
        }
        if stdout_closed.is_some() && stderr_closed && exited.is_some() { break; }
        if now.duration_since(start) >= total_timeout {
            latched = Some(("timeout", "total_timeout"));
            out.error = Some("回合超过总时长，已停止".into());
            break;
        }
        let shutdown_started = [completed_at, stdout_closed, exited].into_iter().flatten().min();
        if let Some(at) = shutdown_started {
            if now.duration_since(at) >= config.stdout_close_grace {
                let (reason, message) = if completed_at.is_some() {
                    ("completion_grace", "CLI 已报告回合完成，但进程或输出管道未在宽限期内结束，已启动清理")
                } else {
                    ("output_close_grace", "CLI 退出或输出关闭后仍有进程或管道未结束，已启动清理")
                };
                latched = Some(("failed", reason));
                out.error = Some(message.into());
                break;
            }
        } else if let Some(at) = tool_start {
            if now.duration_since(at) >= tool_timeout {
                latched = Some(("timeout", "tool_timeout"));
                out.error = Some("工具运行超过时限，已停止".into());
                break;
            }
        } else if now.duration_since(last_output) >= config.model_idle_timeout {
            latched = Some(("timeout", if saw_stdout { "model_idle" } else { "startup_idle" }));
            out.error = Some(if saw_stdout {
                "CLI 长时间没有输出，已停止".into()
            } else {
                "CLI 启动后未收到任何输出即静默超时，已停止（请检查网络代理、登录态或全局 MCP 初始化）".into()
            });
            break;
        }
        let event = tokio::select! { item = rx.recv() => item, _ = tokio::time::sleep(Duration::from_millis(10)) => continue };
        let mut lines = Vec::new();
        match event {
            Some(StreamEvent::Bytes(is_stdout, bytes)) => {
                if is_stdout {
                    // 仅 stdout 进展才刷新静默计时器，避免 stderr 重试/警告刷屏无限续命。
                    last_output = Instant::now();
                    if !bytes.is_empty() { saw_stdout = true; }
                    for byte in bytes {
                        if byte == b'\n' {
                            if dropping_line { log_diagnostic(diagnostic_path.as_ref(), b"overlong line ignored"); }
                            else { lines.push(std::mem::take(&mut line)); }
                            line.clear(); dropping_line = false;
                        } else if !dropping_line {
                            if line.len() < 8 * 1024 * 1024 { line.push(byte); }
                            else { line.clear(); dropping_line = true; }
                        }
                    }
                } else {
                    stderr_tail.extend(bytes);
                    if stderr_tail.len() > 8192 { stderr_tail.drain(..stderr_tail.len() - 8192); }
                }
            }
            Some(StreamEvent::Eof(true)) => { stdout_closed = Some(Instant::now()); if !line.is_empty() { lines.push(std::mem::take(&mut line)); } }
            Some(StreamEvent::Eof(false)) => stderr_closed = true,
            Some(StreamEvent::ReadError(is_stdout)) => {
                latched = Some(("failed", if is_stdout { "stdout_read_error" } else { "stderr_read_error" }));
                out.error = Some(format!("读取 CLI {} 失败", if is_stdout { "stdout" } else { "stderr" }));
            }
            Some(StreamEvent::StdinDone(Err(e))) => {
                let message = format!("写入 CLI 提示词失败：{e}");
                if e.kind() == std::io::ErrorKind::BrokenPipe {
                    // 子进程可能提前报错退出导致 stdin 断开，不立即锁死，待排空 stdout/stderr 保留真实错误。
                    stdin_error = Some(message);
                } else {
                    latched = Some(("failed", "stdin_write_error"));
                    out.error = Some(message);
                }
            }
            _ => {}
        }
        for bytes in lines {
            if latched.is_some() { break; }
            let events = adapter.parse_line(&String::from_utf8_lossy(&bytes));
            if events.is_empty() { log_diagnostic(diagnostic_path.as_ref(), &bytes); }
            for event in events {
                if latched.is_some() { break; }
                match &event {
                    AgentEvent::SessionStarted { session_id } => out.session_id = Some(session_id.clone()),
                    // 模型名由各调用方按需写入运行记录，不进入回合结果。
                    AgentEvent::ModelReported { .. } => {}
                    AgentEvent::UsageReported { usage } => out.usage = Some(usage.clone()),
                    AgentEvent::Thinking { .. } => {}
                    AgentEvent::TextDelta { text } => out.partial_text.push_str(text),
                    AgentEvent::ToolUse { .. } => out.tool_seen = true,
                    AgentEvent::ToolState { active } => {
                        if *active { out.tool_seen = true; tool_start.get_or_insert(Instant::now()); }
                        else { tool_start = None; last_output = Instant::now(); }
                    }
                    AgentEvent::ToolDenied { tool, detail } => {
                        out.tool_seen = true;
                        if out.denial.is_none() {
                            out.denial = Some(crate::adapters::Denial {
                                tool: tool.clone(), detail: detail.clone(), source: crate::adapters::DenialSource::Adapter,
                            });
                        }
                    }
                    AgentEvent::TurnCompleted { final_text, usage } => {
                        completed_at.get_or_insert_with(Instant::now);
                        out.final_text = final_text.clone();
                        out.usage = usage.clone();
                    }
                    AgentEvent::Error { message } => {
                        latched = Some(("failed", "cli_error"));
                        out.error = Some(message.clone());
                    }
                }
                on_event(event);
            }
        }
    }
    let (status, reason) = latched.unwrap_or(match (completed_at, out.exit_code) {
        (Some(_), Some(0)) => ("ok", "normal_exit"),
        (None, Some(0)) => ("failed", "missing_completion"),
        _ => ("failed", "process_exit_error"),
    });
    // macOS 成功根进程也可能留下关闭管道的独立后代，仍须清理并核对。
    out.cleanup_complete = if status == "ok" && !cfg!(target_os = "macos") { true }
        else { platform::terminate_tree(&mut child, pid, &_tree).await };
    if let Some(metadata) = platform::cleanup_diagnostic(&_tree) { append_diagnostic(diagnostic_path.as_ref(), &metadata); }
    // 等待取消完成，确保不留下读写任务或持有管道的 future。
    for task in [stdout, stderr] { task.abort(); let _ = task.await; }
    if let Some(task) = stdin { task.abort(); let _ = task.await; }
    out.status = status.into();
    if !out.cleanup_complete {
        out.status = "failed".into();
        let cleanup = "进程树清理未完成，请人工确认后再运行";
        out.error = Some(out.error.take().map(|error| format!("{error}；{cleanup}")).unwrap_or_else(|| cleanup.into()));
    }
    if out.status != "ok" && out.error.is_none() {
        let exit = out.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "未知".into());
        // stderr 原文可能含隐私，不写入 error；只把“会话不存在”这类可识别的原因换成固定说明，供重建判断使用。
        out.error = Some(if crate::chat::mentions_missing_session(&String::from_utf8_lossy(&stderr_tail)) {
            format!("CLI 报告续接的会话不存在（退出码 {exit}，原文未写入日志）")
        } else if let Some(message) = stdin_error {
            message
        } else {
            format!("CLI 未正常完成（退出码 {exit}，stderr 尾部 {} 字节，诊断内容未写入日志）", stderr_tail.len())
        });
    }
    if diagnostic_path.is_some() {
        let metadata = serde_json::json!({
            "type": "run_end",
            "cli": adapter.id(),
            "status": out.status,
            "reason": reason,
            "completionReceived": completed_at.is_some(),
            "completionElapsedMs": completed_at.map(|at| at.duration_since(start).as_millis()),
            "processExited": exited.is_some(),
            "exitCode": out.exit_code,
            "stdoutClosed": stdout_closed.is_some(),
            "stderrClosed": stderr_closed,
            "cleanupComplete": out.cleanup_complete,
        });
        append_diagnostic(diagnostic_path.as_ref(), &metadata.to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapters::{FakeAdapter, RunMode, TurnRequest};
    use std::time::Duration;

    #[test]
    #[ignore = "仅供 runner 在隔离子进程中调用"]
    fn subprocess_helper() {
        use std::io::{BufRead, Read, Write};
        let event = |kind: &str, text: &str| println!("{}", serde_json::json!({"type":kind,"text":text}));
        let mut stdin = std::io::BufReader::new(std::io::stdin().lock());
        let mut first_line = String::new();
        let _ = stdin.read_line(&mut first_line);
        match first_line.trim_end_matches(&['\r', '\n'][..]) {
            "early_error_before_stdin" => {
                event("error", "真实 CLI 认证失败");
                let _ = std::io::stdout().flush();
                std::process::exit(1);
            }
            "early_missing_session_before_stdin" => {
                eprintln!("Error: thread/resume failed: no rollout found for thread id 0000-私密 (code -32600)");
                let _ = std::io::stderr().flush();
                std::process::exit(1);
            }
            _ => {}
        }
        let mut rest = String::new();
        stdin.read_to_string(&mut rest).unwrap();
        let mut input = format!("{first_line}{rest}");
        if input.is_empty() { input = std::fs::read_to_string("prompt-under-test.md").unwrap_or_default(); }
        let Some((scenario, text)) = input.split_once('\n') else { return; };
        match scenario {
            "codex_reconnect_success" | "codex_reconnect_exhausted" | "codex_network_recovered" => {
                let fixture = match scenario {
                    "codex_reconnect_success" => include_str!("../tests/fixtures/codex/reconnect-success.jsonl"),
                    "codex_reconnect_exhausted" => include_str!("../tests/fixtures/codex/reconnect-exhausted.jsonl"),
                    _ => include_str!("../tests/fixtures/codex/reconnect-network-recovered.jsonl"),
                };
                for line in fixture.lines() {
                    println!("{line}");
                    std::io::stdout().flush().unwrap();
                    std::thread::sleep(Duration::from_millis(40));
                }
                if scenario == "codex_reconnect_exhausted" { std::process::exit(1); }
            }
            "proxy_env" => {
                let vars: std::collections::BTreeMap<_, _> = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"]
                    .into_iter().map(|key| (key, std::env::var(key).ok())).collect();
                event("complete", &serde_json::to_string(&vars).unwrap());
            }
            "echo" => { event("text", text); event("complete", "已完成"); }
            "completed_but_failed" => { event("complete", "已输出"); std::process::exit(7); }
            "completed_but_hung" | "completed_then_exit" => {
                println!("{{\"type\":\"tool\",\"active\":true}}");
                event("text", "部分回答");
                event("complete", "CLI 私密最终正文");
                std::io::stdout().flush().unwrap();
                std::thread::sleep(if scenario == "completed_then_exit" {
                    Duration::from_millis(280)
                } else {
                    Duration::from_secs(10)
                });
            }
            "error_then_complete" => { event("text", "部分回答"); event("error", "致命错误"); event("complete", "迟到成功"); }
            "silent" => std::thread::sleep(Duration::from_secs(30)),
            "partial" => { event("text", "部分回答"); std::io::stdout().flush().unwrap(); std::thread::sleep(Duration::from_secs(30)); }
            "flood" => { for _ in 0..10000 { eprintln!("诊断持续输出"); } event("complete", "已完成"); }
            "stderr_only_spam" => {
                for _ in 0..40 {
                    eprintln!("stderr 重试噪音");
                    let _ = std::io::stderr().flush();
                    std::thread::sleep(Duration::from_millis(30));
                }
            }
            "chatter" => {
                for _ in 0..60 { event("text", "持续输出"); std::io::stdout().flush().unwrap(); std::thread::sleep(Duration::from_millis(50)); }
                event("complete", "说完了");
            }
            "flood_fail" => { for _ in 0..10000 { eprintln!("stderr 中的私密字节"); } event("complete", "完成事件不能掩盖非零退出"); std::process::exit(9); }
            "missing_session" => {
                eprintln!("Error: thread/resume: thread/resume failed: no rollout found for thread id 0000-私密线程 (code -32600)");
                std::process::exit(1);
            }
            "unknown" => { println!("CLI 私密原始输出不应写入诊断日志"); event("complete", "已完成"); }
            "long_line" => {
                let line = serde_json::to_string(&serde_json::json!({"type":"text","text":"长".repeat(150000)})).unwrap();
                for chunk in line.as_bytes().chunks(2000) { std::io::stdout().write_all(chunk).unwrap(); std::io::stdout().flush().unwrap(); std::thread::sleep(Duration::from_millis(2)); }
                println!(); event("complete", "已完成");
            }
            "tool" | "tool_end" | "tool_never_ends" => {
                println!("{{\"type\":\"tool\",\"active\":true}}"); std::io::stdout().flush().unwrap();
                std::thread::sleep(Duration::from_millis(if scenario == "tool_never_ends" { 1500 } else { 250 }));
                if scenario == "tool_end" {
                    println!("{{\"type\":\"tool\",\"active\":false}}"); std::io::stdout().flush().unwrap(); std::thread::sleep(Duration::from_secs(30));
                }
                event("complete", "工具完成");
            }
            #[cfg(unix)]
            "eof" => { unsafe { libc::close(1); } std::thread::sleep(Duration::from_secs(30)); }
            #[cfg(windows)]
            "eof" => {
                unsafe {
                    unsafe extern "system" {
                        fn GetStdHandle(kind: u32) -> *mut std::ffi::c_void;
                        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
                    }
                    CloseHandle(GetStdHandle(-11i32 as u32));
                }
                std::thread::sleep(Duration::from_secs(30));
            }
            #[cfg(unix)]
            "tree" | "orphan_pipe" => {
                std::fs::write("parent-pid", std::process::id().to_string()).unwrap();
                let mut child = std::process::Command::new("/bin/sh").args(["-c", "echo $$ >> pids; /bin/sh -c 'echo $$ >> pids; sleep 30' & wait"]).spawn().unwrap();
                if scenario == "orphan_pipe" { event("complete", "父进程退出"); std::process::exit(0); }
                event("text", "进程树已启动"); std::io::stdout().flush().unwrap(); let _ = child.wait();
            }
            #[cfg(target_os = "macos")]
            "detached_tree" | "detached_orphan_pipe" | "detached_success" => {
                use std::os::unix::process::CommandExt;
                std::fs::write("parent-pid", std::process::id().to_string()).unwrap();
                let mut command = std::process::Command::new("/bin/sh");
                // 只生成有限寿命的隔离测试后代，失败时也会自行退出。
                command.args(["-c", "trap '' TERM; echo $$ >> pids; /bin/sh -c 'trap \"\" TERM; echo $$ >> pids; sleep 3' & wait"]);
                if scenario == "detached_success" { command.stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()); }
                unsafe { command.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) }); }
                let mut child = command.spawn().unwrap();
                let group = unsafe { libc::getpgid(child.id() as i32) };
                assert_eq!(group, child.id() as i32, "后代必须真的离开根进程组");
                std::fs::write("detached-group", group.to_string()).unwrap();
                std::thread::sleep(Duration::from_millis(100));
                if scenario != "detached_tree" { event("complete", "父进程先退出"); std::process::exit(0); }
                event("text", "独立进程组已启动"); std::io::stdout().flush().unwrap(); let _ = child.wait();
            }
            #[cfg(windows)]
            "tree" | "orphan_pipe" => {
                std::fs::write("parent-pid", std::process::id().to_string()).unwrap();
                let mut child = std::process::Command::new("cmd.exe");
                child.args(["/D", "/C", "ping -n 40 127.0.0.1 >NUL"]);
                child.stdin(std::process::Stdio::null());
                let mut child = child.spawn().unwrap();
                let child_pid = child.id();
                let child_created = platform::process_created(child_pid).expect("测试子进程已启动");
                let started = std::time::Instant::now();
                let mut descendants = Vec::new();
                while started.elapsed() < Duration::from_secs(3) {
                    descendants = platform::descendant_processes(child_pid, child_created);
                    if !descendants.is_empty() { break; }
                    std::thread::sleep(Duration::from_millis(30));
                }
                let mut lines = vec![child_pid.to_string()];
                lines.extend(descendants.iter().map(|(pid, _)| pid.to_string()));
                std::fs::write("pids", lines.join("\n")).unwrap();
                if scenario == "orphan_pipe" { event("complete", "父进程退出"); std::process::exit(0); }
                event("text", "进程树已启动"); std::io::stdout().flush().unwrap(); let _ = child.wait();
            }
            _ => panic!("未知测试场景"),
        }
    }

    fn config() -> RunnerConfig {
        RunnerConfig { model_idle_timeout: Duration::from_millis(180), discuss_tool_timeout: Duration::from_millis(800),
            execute_tool_timeout: Duration::from_millis(800), discuss_timeout: Duration::from_secs(3),
            execute_timeout: Duration::from_secs(3), stdout_close_grace: Duration::from_millis(150) }
    }

    /// 用真实子进程输出已录制的 Codex 事件，验证 runner 不在重连提示处杀进程。
    struct CodexFixtureAdapter(crate::adapters::codex::CodexAdapter);
    impl CliAdapter for CodexFixtureAdapter {
        fn id(&self) -> &'static str { "codex" }
        fn detect(&self) -> Option<crate::cli_registry::CliInfo> { None }
        fn build_command(&self, request: &TurnRequest) -> crate::adapters::CommandSpec {
            FakeAdapter::new(std::env::current_exe().unwrap(), vec!["--ignored".into(), "--exact".into(),
                "runner::tests::subprocess_helper".into(), "--nocapture".into()]).build_command(request)
        }
        fn parse_line(&mut self, line: &str) -> Vec<AgentEvent> { self.0.parse_line(line) }
    }

    #[tokio::test]
    async fn codex_reconnect_survives_the_runner_until_success_or_terminal_failure() {
        for (scenario, expected, final_text) in [
            ("codex_reconnect_success", "ok", "IMATES_RETRY_OK"),
            ("codex_reconnect_exhausted", "failed", ""),
            ("codex_network_recovered", "ok", "IMATES_NETWORK_RECOVERED"),
        ] {
            let folder = tempfile::tempdir().unwrap();
            let request = TurnRequest { prompt: format!("{scenario}\n重连验证"), session_id: None,
                cwd: folder.path().into(), mode: RunMode::Execute, model: None };
            let adapter = CodexFixtureAdapter(crate::adapters::codex::CodexAdapter::new("codex".into(), RunMode::Execute, None));
            let (_sender, cancellation) = tokio::sync::watch::channel(false);
            let mut cfg = config();
            cfg.model_idle_timeout = Duration::from_secs(2);
            cfg.execute_timeout = Duration::from_secs(10);
            cfg.stdout_close_grace = Duration::from_secs(2);
            let outcome = run_turn_with_config(Box::new(adapter), request, cancellation, |_| {}, cfg).await;
            assert_eq!(outcome.status, expected, "{scenario}: {outcome:?}");
            assert!(outcome.cleanup_complete);
            if expected == "ok" {
                assert_eq!(outcome.exit_code, Some(0));
                assert_eq!(outcome.final_text, final_text);
                assert_eq!(outcome.usage.unwrap().input_tokens, Some(12));
            } else {
                assert_eq!(outcome.error.as_deref(), Some("stream disconnected before completion: stream closed before response.completed"));
            }
        }
    }
    async fn run(scenario: &str, cancel_after: Option<Duration>, cfg: RunnerConfig) -> (RunOutcome, tempfile::TempDir) {
        let folder = tempfile::tempdir().unwrap();
        let request = TurnRequest { prompt: format!("{scenario}\n- 多行\n下一行"), session_id: None, cwd: folder.path().into(), mode: RunMode::Execute, model: None };
        let adapter = FakeAdapter::new(std::env::current_exe().unwrap(), vec!["--ignored".into(), "--exact".into(), "runner::tests::subprocess_helper".into(), "--nocapture".into()]);
        let (sender, cancellation) = tokio::sync::watch::channel(false);
        if let Some(delay) = cancel_after { tokio::spawn(async move { tokio::time::sleep(delay).await; let _ = sender.send(true); }); }
        let outcome = run_turn_with_config(Box::new(adapter), request, cancellation, |_| {}, cfg).await;
        (outcome, folder)
    }
    #[tokio::test]
    async fn proxy_overrides_reach_only_child_and_direct_mode_removes_them() {
        let before: Vec<_> = ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"].map(std::env::var_os).into();
        for manual in [true, false] {
            let folder = tempfile::tempdir().unwrap();
            let request = TurnRequest { prompt: "proxy_env\n检查子进程环境".into(), session_id: None,
                cwd: folder.path().into(), mode: RunMode::Execute, model: None };
            let inner = FakeAdapter::new(std::env::current_exe().unwrap(), vec!["--ignored".into(), "--exact".into(), "runner::tests::subprocess_helper".into(), "--nocapture".into()]);
            let proxy = if manual { crate::proxy::manual_environment(&crate::proxy::ProxySettings {
                mode: crate::proxy::ProxyMode::Manual, url: "http://127.0.0.1:7890".into(),
            }).unwrap() } else { crate::proxy::ProxyEnvironment::default() };
            let adapter = crate::proxy::ProxyAdapter::new(Box::new(inner), crate::proxy::overrides(&proxy));
            let (_sender, cancellation) = tokio::sync::watch::channel(false);
            let out = run_turn(Box::new(adapter), request, cancellation, |_| {}).await;
            assert_eq!(out.status, "ok");
            let vars: serde_json::Value = serde_json::from_str(&out.final_text).unwrap();
            for key in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"] {
                if manual { assert_eq!(vars[key], "http://127.0.0.1:7890"); } else { assert!(vars[key].is_null()); }
            }
        }
        assert_eq!(before, ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"].map(std::env::var_os));
    }
    #[tokio::test]
    async fn real_process_preserves_stdin_and_requires_zero_exit_and_completion() {
        let (out, _) = run("echo", None, config()).await;
        assert_eq!(out.status, "ok"); assert_eq!(out.partial_text, "- 多行\n下一行"); assert_eq!(out.final_text, "已完成");
        assert_eq!(run("completed_but_failed", None, config()).await.0.status, "failed");
        let (out, _) = run("error_then_complete", None, config()).await;
        assert_eq!(out.status, "failed"); assert_eq!(out.partial_text, "部分回答"); assert!(out.error.unwrap().contains("致命错误"));
    }
    #[tokio::test]
    async fn completion_has_its_own_deadline_even_with_an_open_tool_and_pipes() {
        let folder = tempfile::tempdir().unwrap();
        let request = TurnRequest { prompt: "completed_but_hung\n提示词".into(), session_id: None,
            cwd: folder.path().into(), mode: RunMode::Execute, model: None };
        let adapter = FakeAdapter::new(std::env::current_exe().unwrap(), vec!["--ignored".into(), "--exact".into(),
            "runner::tests::subprocess_helper".into(), "--nocapture".into()]);
        let (_sender, cancellation) = watch::channel(false);
        let path = folder.path().join("诊断.log");
        let mut cfg = config();
        cfg.execute_timeout = Duration::from_secs(2);
        let outcome = run_turn_managed(Box::new(adapter), request, cancellation, |_| {}, cfg, Some(path.clone()), |_| Ok(())).await;
        assert_eq!(outcome.status, "failed", "{outcome:?}");
        assert_eq!(outcome.error.as_deref(), Some("CLI 已报告回合完成，但进程或输出管道未在宽限期内结束，已启动清理"));
        assert_eq!(outcome.exit_code, None);
        assert!(outcome.cleanup_complete);
        assert_eq!(outcome.partial_text, "部分回答");
        assert_eq!(outcome.final_text, "CLI 私密最终正文");
        let log = std::fs::read_to_string(path).unwrap();
        let metadata: serde_json::Value = log.lines().filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|value| value["type"] == "run_end").expect("应记录回合的结束条件");
        assert_eq!(metadata["completionReceived"], true);
        assert_eq!(metadata["processExited"], false);
        assert_eq!(metadata["stdoutClosed"], false);
        assert_eq!(metadata["stderrClosed"], false);
        assert_eq!(metadata["status"], "failed");
        assert_eq!(metadata["reason"], "completion_grace");
        assert_eq!(metadata["cleanupComplete"], true);
        assert!(!log.contains("提示词") && !log.contains("私密最终正文") && !log.contains("部分回答"));
    }

    #[tokio::test]
    async fn completion_can_wait_for_a_clean_exit_beyond_the_model_and_tool_deadlines() {
        let mut cfg = config();
        cfg.execute_tool_timeout = Duration::from_millis(200);
        cfg.stdout_close_grace = Duration::from_secs(2);
        let (outcome, _) = run("completed_then_exit", None, cfg.clone()).await;
        assert_eq!(outcome.status, "ok", "{outcome:?}");
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.final_text, "CLI 私密最终正文");

        cfg.execute_timeout = Duration::from_millis(220);
        let (outcome, _) = run("completed_but_hung", None, cfg).await;
        assert_eq!(outcome.status, "timeout");
        assert_eq!(outcome.error.as_deref(), Some("回合超过总时长，已停止"));
        assert!(outcome.cleanup_complete);
    }

    #[tokio::test]
    async fn cancellation_and_idle_timeout_preserve_partial_and_never_revive() {
        let (out, _) = run("partial", Some(Duration::from_millis(100)), config()).await;
        assert_eq!(out.status, "cancelled"); assert_eq!(out.partial_text, "部分回答");
        assert_eq!(run("silent", None, config()).await.0.status, "timeout");
    }
    #[tokio::test]
    async fn stderr_and_long_lines_do_not_block_or_trigger_idle() {
        let mut cfg = config();
        // long_line 需构造 450KB JSON 并按 225 段（每段间隔 2ms，总计 >450ms）流式写出；
        // 400ms 空闲阈值仍小于总写出时长以验证流式续命，同时容忍 CI 虚拟机冷启动抖动。
        cfg.model_idle_timeout = Duration::from_millis(400);
        cfg.execute_timeout = Duration::from_secs(10);
        cfg.stdout_close_grace = Duration::from_secs(1);
        let flood = run("flood", None, cfg.clone()).await.0;
        assert_eq!(flood.status, "ok", "exit={:?} err={:?}", flood.exit_code, flood.error);
        let failed = run("flood_fail", None, cfg.clone()).await.0;
        assert_eq!(failed.status, "failed");
        assert!(failed.error.unwrap().contains("尾部 8192 字节"));
        let (out, _) = run("long_line", None, cfg).await;
        assert_eq!(out.status, "ok"); assert_eq!(out.partial_text.chars().count(), 150000);
    }
    #[tokio::test]
    async fn stderr_missing_session_is_reported_without_raw_text() {
        let (out, _) = run("missing_session", None, config()).await;
        assert_eq!(out.status, "failed");
        let error = out.error.clone().unwrap();
        assert!(!error.contains("私密线程") && !error.contains("rollout"), "不写入 stderr 原文：{error}");
        assert!(crate::chat::should_rebuild_session(&out, true, false), "会话不存在应当允许重建：{error}");
        let failed = run("flood_fail", None, config()).await.0;
        assert!(!crate::chat::should_rebuild_session(&failed, true, false));
    }
    #[tokio::test]
    async fn broken_pipe_on_stdin_preserves_real_cli_and_stderr_errors() {
        let huge = "x".repeat(2 * 1024 * 1024);
        for (scenario, expected) in [
            ("early_error_before_stdin", "真实 CLI 认证失败"),
            ("early_missing_session_before_stdin", "续接的会话不存在"),
        ] {
            let folder = tempfile::tempdir().unwrap();
            let request = TurnRequest {
                prompt: format!("{scenario}\n{huge}"),
                session_id: None,
                cwd: folder.path().into(),
                mode: RunMode::Execute,
                model: None,
            };
            let adapter = FakeAdapter::new(
                std::env::current_exe().unwrap(),
                vec!["--ignored".into(), "--exact".into(), "runner::tests::subprocess_helper".into(), "--nocapture".into()],
            );
            let (_, cancellation) = tokio::sync::watch::channel(false);
            let out = run_turn_with_config(Box::new(adapter), request, cancellation, |_| {}, config()).await;
            assert_eq!(out.status, "failed");
            let err = out.error.unwrap_or_default();
            assert!(err.contains(expected), "期望保留真实错误 `{expected}`，实际得到：{err}");
            assert!(!err.contains("写入 CLI 提示词失败"), "BrokenPipe 不得掩盖真实错误：{err}");
        }
    }
    #[tokio::test]
    async fn stderr_only_output_triggers_startup_idle_timeout() {
        // 1. 真正零 stdout、持续写 stderr 的子进程必须触发 startup_idle（不能被 stderr 刷屏无限续命）
        let folder = tempfile::tempdir().unwrap();
        let diag = folder.path().join("startup-stderr-idle.log");
        let request = TurnRequest {
            prompt: String::new(),
            session_id: None,
            cwd: folder.path().into(),
            mode: RunMode::Execute,
            model: None,
        };
        #[cfg(unix)]
        let adapter = FakeAdapter::new(
            std::path::PathBuf::from("/bin/sh"),
            vec!["-c".into(), "i=0; while [ $i -lt 40 ]; do echo stderr_noise >&2; i=$((i+1)); sleep 0.03; done".into()],
        );
        #[cfg(windows)]
        let adapter = FakeAdapter::new(
            std::path::PathBuf::from("cmd.exe"),
            vec!["/D".into(), "/C".into(), "for /L %i in (1,1,40) do @(echo stderr_noise 1>&2 & ping -n 2 127.0.0.1 >NUL)".into()],
        );
        let (_, cancellation) = tokio::sync::watch::channel(false);
        let out = run_turn_managed(Box::new(adapter), request, cancellation, |_| {}, config(), Some(diag.clone()), |_| Ok(())).await;
        assert_eq!(out.status, "timeout", "err={:?}", out.error);
        let err = out.error.unwrap_or_default();
        assert!(err.contains("静默超时"), "零 stdout 仅 stderr 输出必须触发 startup_idle：{err}");
        let log = std::fs::read_to_string(&diag).unwrap();
        assert!(log.contains("\"reason\":\"startup_idle\""), "诊断日志应记录 startup_idle：{log}");

        // 2. 已有 stdout 输出后若仅持续写 stderr，同样必须触发 model_idle
        let diag2 = folder.path().join("model-stderr-idle.log");
        let request2 = TurnRequest {
            prompt: "stderr_only_spam\n只写 stderr".into(),
            session_id: None,
            cwd: folder.path().into(),
            mode: RunMode::Execute,
            model: None,
        };
        let adapter2 = FakeAdapter::new(
            std::env::current_exe().unwrap(),
            vec!["--ignored".into(), "--exact".into(), "runner::tests::subprocess_helper".into(), "--nocapture".into()],
        );
        let (_, cancellation2) = tokio::sync::watch::channel(false);
        let out2 = run_turn_managed(Box::new(adapter2), request2, cancellation2, |_| {}, config(), Some(diag2.clone()), |_| Ok(())).await;
        assert_eq!(out2.status, "timeout", "err={:?}", out2.error);
        let log2 = std::fs::read_to_string(&diag2).unwrap();
        assert!(log2.contains("\"reason\":\"model_idle\""), "诊断日志应记录 model_idle：{log2}");
    }
    #[tokio::test]
    async fn tools_have_separate_timeout_and_switch_back_to_model_idle() {
        assert_eq!(run("tool", None, config()).await.0.status, "ok");
        assert_eq!(run("tool_end", None, config()).await.0.status, "timeout");
        assert_eq!(run("tool_never_ends", None, config()).await.0.status, "timeout");
        let mut cfg = config(); cfg.execute_timeout = Duration::from_millis(120);
        assert_eq!(run("tool", None, cfg).await.0.status, "timeout");
    }
    #[tokio::test]
    async fn continuous_output_cannot_extend_the_total_timeout_from_settings() {
        let cfg = crate::runtime_settings::RuntimeLimits { execute_total_seconds: 1, ..Default::default() }.runner_config();
        let started = std::time::Instant::now();
        let (out, _) = run("chatter", None, cfg).await;
        assert_eq!(out.status, "timeout", "err={:?}", out.error);
        assert!(started.elapsed() < Duration::from_millis(2500), "持续输出不能延长总时长：{:?}", started.elapsed());
        assert!(out.partial_text.contains("持续输出"));
        assert!(out.cleanup_complete);
    }
    #[tokio::test]
    async fn diagnostics_keep_metadata_without_raw_cli_text() {
        let folder = tempfile::tempdir().unwrap();
        let request = TurnRequest { prompt: "unknown\n提示词".into(), session_id: None,
            cwd: folder.path().into(), mode: RunMode::Execute, model: None };
        let adapter = FakeAdapter::new(std::env::current_exe().unwrap(), vec!["--ignored".into(), "--exact".into(), "runner::tests::subprocess_helper".into(), "--nocapture".into()]);
        let (_sender, cancellation) = tokio::sync::watch::channel(false);
        let path = folder.path().join("诊断.log");
        let outcome = run_turn_managed(Box::new(adapter), request, cancellation, |_| {}, config(), Some(path.clone()), |_| Ok(())).await;
        assert_eq!(outcome.status, "ok");
        let log = std::fs::read_to_string(path).unwrap();
        assert!(log.contains("type=非 JSON"));
        assert!(log.contains("bytes="));
        assert!(!log.contains("私密原始输出"));
        if cfg!(target_os = "macos") {
            let cleanup: serde_json::Value = log.lines().find_map(|line| serde_json::from_str(line).ok())
                .expect("macOS 记录可区分清理条件的匿名诊断");
            assert_eq!(cleanup["type"], "process_cleanup");
            assert_eq!(cleanup["cleanupComplete"], true);
            assert_eq!(cleanup["rootConfirmed"], true);
            assert_eq!(cleanup["observationComplete"], true);
            assert_eq!(cleanup["rootReaped"], true);
            assert_eq!(cleanup["aliveProcesses"], 0);
            assert_eq!(cleanup["identityQueryErrors"], 0);
            assert_eq!(cleanup["groupListed"], true);
            assert_eq!(cleanup["groupAliveProcesses"], 0);
            assert_eq!(cleanup["groupIdentityErrors"], 0);
            assert!(!log.contains("提示词"));
            assert!(!log.contains(&folder.path().to_string_lossy().to_string()));
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn eof_and_inherited_pipes_have_bounded_cleanup() {
        let now = std::time::Instant::now();
        assert_eq!(run("eof", None, config()).await.0.status, "failed");
        let (out, folder) = run("orphan_pipe", None, config()).await;
        assert_eq!(out.status, "failed"); assert!(now.elapsed() < Duration::from_secs(3));
        assert_tree_gone(folder.path());
        let (out, folder) = run("tree", Some(Duration::from_millis(150)), config()).await;
        assert_eq!(out.status, "cancelled"); assert_tree_gone(folder.path());
    }
    #[tokio::test]
    #[cfg(target_os = "macos")]
    async fn macos_detached_process_tree_cancel_and_timeout_are_cleaned() {
        for cancelled in [true, false] {
            let mut cfg = config();
            if cancelled { cfg.model_idle_timeout = Duration::from_secs(2); }
            let (out, folder) = run("detached_tree", cancelled.then_some(Duration::from_millis(250)), cfg).await;
            assert_eq!(out.status, if cancelled { "cancelled" } else { "timeout" }, "{:?}", out.error);
            assert!(out.cleanup_complete, "独立进程组的后代也必须确认清理完成");
            assert_ne!(std::fs::read_to_string(folder.path().join("detached-group")).unwrap(),
                std::fs::read_to_string(folder.path().join("parent-pid")).unwrap());
            assert_tree_gone(folder.path());
        }
    }
    #[tokio::test]
    #[cfg(target_os = "macos")]
    async fn macos_observed_detached_tree_is_cleaned_after_parent_exit() {
        let mut cfg = config();
        cfg.model_idle_timeout = Duration::from_secs(2);
        let (out, folder) = run("detached_orphan_pipe", None, cfg).await;
        assert_eq!(out.status, "failed");
        assert!(out.cleanup_complete, "根进程先退出后仍须清理已观察到的独立进程组后代");
        assert_tree_gone(folder.path());
    }
    #[tokio::test]
    #[cfg(target_os = "macos")]
    async fn macos_successful_root_cleans_observed_detached_children_without_inherited_pipes() {
        let mut cfg = config();
        cfg.model_idle_timeout = Duration::from_secs(2);
        cfg.stdout_close_grace = Duration::from_secs(1);
        let (out, folder) = run("detached_success", None, cfg).await;
        assert_eq!(out.status, "ok", "{:?}", out.error);
        assert!(out.cleanup_complete, "根进程成功不等于已观察后代清理完成");
        assert_tree_gone(folder.path());
    }
    #[tokio::test]
    #[cfg(windows)]
    async fn windows_process_tree_cancel_and_orphan_pipe_are_cleaned() {
        let now = std::time::Instant::now();
        assert_eq!(run("eof", None, config()).await.0.status, "failed");
        let (out, folder) = run("orphan_pipe", None, config()).await;
        assert_eq!(out.status, "failed");
        assert!(out.cleanup_complete, "父进程退出后仍须确认后代已被清理");
        assert_tree_gone(folder.path());
        let folder = tempfile::tempdir().unwrap();
        let pids = folder.path().join("pids");
        let request = TurnRequest { prompt: "tree\n- 多行\n下一行".into(), session_id: None, cwd: folder.path().into(), mode: RunMode::Execute, model: None };
        let adapter = FakeAdapter::new(std::env::current_exe().unwrap(), vec!["--ignored".into(), "--exact".into(), "runner::tests::subprocess_helper".into(), "--nocapture".into()]);
        let (sender, cancellation) = tokio::sync::watch::channel(false);
        let signal = pids.clone();
        tokio::spawn(async move {
            for _ in 0..100 {
                if signal.is_file() { break; }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let _ = sender.send(true);
        });
        let outcome = run_turn_with_config(Box::new(adapter), request, cancellation, |_| {}, config()).await;
        assert_eq!(outcome.status, "cancelled");
        assert!(outcome.cleanup_complete);
        assert_tree_gone(folder.path());
        assert!(now.elapsed() < Duration::from_secs(15), "进程树清理超过有界时间");
    }

    #[cfg(windows)]
    fn assert_tree_gone(folder: &std::path::Path) {
        let pids = std::fs::read_to_string(folder.join("pids")).unwrap();
        let pids: Vec<u32> = pids.lines().filter_map(|line| line.trim().parse().ok()).collect();
        assert!(pids.len() >= 2, "没有记录到子进程和孙进程");
        for pid in pids {
            let output = std::process::Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"]).output().unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            let alive = text.split(',').any(|field| field.trim().trim_matches('"') == pid.to_string());
            assert!(!alive, "后代仍在运行：{pid} {text}");
        }
    }
    #[cfg(unix)]
    fn assert_tree_gone(folder: &std::path::Path) {
        let pids = std::fs::read_to_string(folder.join("pids")).unwrap();
        assert!(pids.lines().count() >= 2);
        for pid in pids.lines() {
            let output = std::process::Command::new("/bin/ps").args(["-o", "stat=", "-p", pid]).output().unwrap();
            let state = String::from_utf8_lossy(&output.stdout);
            assert!(state.trim().is_empty() || state.trim().starts_with('Z'), "后代仍在运行：{pid} {state}");
        }
    }
    #[tokio::test]
    async fn prompt_file_is_written_before_start_and_always_removed() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("prompt-under-test.md");
        let helper = || FakeAdapter::new(std::env::current_exe().unwrap(), vec!["--ignored".into(), "--exact".into(), "runner::tests::subprocess_helper".into(), "--nocapture".into()]).with_prompt_file();
        let request = |scenario: &str| TurnRequest { prompt: format!("{scenario}\n- 多行\n下一行"), session_id: None, cwd: folder.path().into(), mode: RunMode::Execute, model: None };

        let (_sender, cancellation) = tokio::sync::watch::channel(false);
        let outcome = run_turn_with_config(Box::new(helper()), request("echo"), cancellation, |_| {}, config()).await;
        assert_eq!(outcome.status, "ok", "{:?}", outcome.error);
        assert_eq!(outcome.partial_text, "- 多行\n下一行");
        assert!(!file.exists(), "成功后要删除提示词文件");

        let (_sender, cancellation) = tokio::sync::watch::channel(false);
        let outcome = run_turn_with_config(Box::new(helper()), request("silent"), cancellation, |_| {}, config()).await;
        assert_eq!(outcome.status, "timeout");
        assert!(!file.exists(), "超时后也要删除提示词文件");

        std::fs::write(&file, "别人的文件").unwrap();
        let (_sender, cancellation) = tokio::sync::watch::channel(false);
        let outcome = run_turn_with_config(Box::new(helper()), request("echo"), cancellation, |_| {}, config()).await;
        assert_eq!(outcome.status, "failed");
        assert!(outcome.error.unwrap().contains("无法写入提示词文件"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "别人的文件", "已存在的文件不覆盖也不删除");
    }

    struct SupportAdapter { inner: FakeAdapter, files: Vec<crate::adapters::SupportFile> }
    impl CliAdapter for SupportAdapter {
        fn id(&self) -> &'static str { "fake" }
        fn detect(&self) -> Option<crate::cli_registry::CliInfo> { None }
        fn build_command(&self, req: &TurnRequest) -> crate::adapters::CommandSpec {
            let mut spec = self.inner.build_command(req); spec.support_files = self.files.clone(); spec
        }
        fn parse_line(&mut self, line: &str) -> Vec<AgentEvent> { self.inner.parse_line(line) }
    }

    #[tokio::test]
    async fn support_files_exist_before_spawn_and_are_removed_on_every_exit() {
        use crate::adapters::SupportFile;
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("bridge.mjs");
        for scenario in ["echo", "silent", "cancel", "spawn_error"] {
            let inner = FakeAdapter::new(if scenario == "spawn_error" { folder.path().join("不存在.exe") } else { std::env::current_exe().unwrap() },
                vec!["--ignored".into(), "--exact".into(), "runner::tests::subprocess_helper".into(), "--nocapture".into()]);
            let adapter = SupportAdapter { inner, files: vec![SupportFile { path: file.clone(), content: "应用辅助代码".into() }] };
            let request = TurnRequest { prompt: if scenario == "echo" { "echo\n辅助文件测试".into() } else { "silent\n辅助文件测试".into() },
                session_id: None, cwd: folder.path().into(), mode: RunMode::Execute, model: None };
            let (sender, cancellation) = watch::channel(false);
            if scenario == "cancel" { tokio::spawn(async move { tokio::time::sleep(Duration::from_millis(80)).await; let _ = sender.send(true); }); }
            let outcome = run_turn_managed(Box::new(adapter), request, cancellation, |_| {}, config(), None, |_| {
                assert_eq!(std::fs::read_to_string(&file).unwrap(), "应用辅助代码"); Ok(())
            }).await;
            assert_eq!(outcome.status, match scenario { "echo" => "ok", "silent" => "timeout", "cancel" => "cancelled", _ => "failed" });
            assert!(!file.exists(), "{scenario} 后应删除辅助文件");
        }
    }

    #[tokio::test]
    async fn support_file_preparation_failure_preserves_existing_files_and_cleans_owned_files() {
        use crate::adapters::SupportFile;
        let folder = tempfile::tempdir().unwrap();
        let owned = folder.path().join("新文件"); let existing = folder.path().join("已存在");
        std::fs::write(&existing, "原内容").unwrap();
        let adapter = SupportAdapter { inner: FakeAdapter::new("不会启动".into(), vec![]), files: vec![
            SupportFile { path: owned.clone(), content: "新内容".into() }, SupportFile { path: existing.clone(), content: "不能覆盖".into() }] };
        let request = TurnRequest { prompt: "不会发送".into(), session_id: None, cwd: folder.path().into(), mode: RunMode::Discuss, model: None };
        let (_sender, cancellation) = watch::channel(false);
        let outcome = run_turn(Box::new(adapter), request, cancellation, |_| {}).await;
        assert_eq!(outcome.status, "failed"); assert!(!owned.exists());
        assert_eq!(std::fs::read_to_string(existing).unwrap(), "原内容");
    }

}
