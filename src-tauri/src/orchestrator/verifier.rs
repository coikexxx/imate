//! Harness 首个可插拔内核扩展点：客观产物事实门禁（TaskVerifier）。
//! 面向通用多领域协作（代码 / 内容 / 调研），不假设项目是 Git 仓库。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::AppResult;
use crate::store::instructions::{TaskRecord, TaskVerification, VerificationCheck};
use crate::store::now_ms;

const MAX_READ_BYTES: u64 = 1024 * 1024;
const MAX_CMD_OUTPUT_BYTES: u64 = 64 * 1024;

/// 客观产物核验扩展点。返回 `Ok(None)` 表示当前任务没有需要机器核验的声明。
pub trait TaskVerifier: Send + Sync {
    fn verify(&self, project_folder: &Path, task: &TaskRecord) -> AppResult<Option<TaskVerification>>;

    fn verify_cancellable(
        &self,
        project_folder: &Path,
        task: &TaskRecord,
        cancellation: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> AppResult<Option<TaskVerification>> {
        if cancellation.is_some_and(|rx| *rx.borrow()) {
            return Ok(None);
        }
        self.verify(project_folder, task)
    }
}

pub struct DeliverableVerifier {
    pub command_timeout: Duration,
    pub allow_command: bool,
    pub path_env: Option<std::ffi::OsString>,
}

impl Default for DeliverableVerifier {
    fn default() -> Self {
        Self {
            command_timeout: Duration::from_secs(120),
            allow_command: true,
            path_env: None,
        }
    }
}

impl TaskVerifier for DeliverableVerifier {
    fn verify(&self, project_folder: &Path, task: &TaskRecord) -> AppResult<Option<TaskVerification>> {
        self.verify_cancellable(project_folder, task, None)
    }

    fn verify_cancellable(
        &self,
        project_folder: &Path,
        task: &TaskRecord,
        cancellation: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> AppResult<Option<TaskVerification>> {
        if cancellation.is_some_and(|rx| *rx.borrow()) {
            return Ok(None);
        }
        let Some(deliverables) = task.deliverables.as_ref() else {
            return Ok(None);
        };
        let has_cmd = deliverables.check_command.as_deref().is_some_and(|c| !c.trim().is_empty());
        if deliverables.files.is_empty()
            && deliverables.required_headings.is_empty()
            && deliverables.forbidden_terms.is_empty()
            && deliverables.required_terms.is_empty()
            && !has_cmd
        {
            return Ok(None);
        }

        let root = project_folder.canonicalize().unwrap_or_else(|_| project_folder.to_path_buf());
        let mut checks = Vec::new();
        let mut corpus = String::new();
        let mut doc_files: Vec<(String, String)> = Vec::new();
        let mut all_files: Vec<(String, String)> = Vec::new();

        for rel in &deliverables.files {
            let candidate = project_folder.join(rel);
            if !candidate.exists() {
                checks.push(VerificationCheck {
                    kind: "file".into(),
                    target: rel.clone(),
                    passed: false,
                    detail: "文件不存在".into(),
                });
                continue;
            }
            let Ok(canonical) = candidate.canonicalize() else {
                checks.push(VerificationCheck {
                    kind: "file".into(),
                    target: rel.clone(),
                    passed: false,
                    detail: "无法解析文件路径".into(),
                });
                continue;
            };
            if !canonical.starts_with(&root) {
                checks.push(VerificationCheck {
                    kind: "file".into(),
                    target: rel.clone(),
                    passed: false,
                    detail: "路径或符号链接越出项目目录，已拒绝".into(),
                });
                continue;
            }
            if !canonical.is_file() {
                checks.push(VerificationCheck {
                    kind: "file".into(),
                    target: rel.clone(),
                    passed: false,
                    detail: "目标不是普通文件".into(),
                });
                continue;
            }
            let size = std::fs::metadata(&canonical).map(|m| m.len()).unwrap_or(0);
            if size == 0 {
                checks.push(VerificationCheck {
                    kind: "file".into(),
                    target: rel.clone(),
                    passed: false,
                    detail: "文件为空（0 字节）".into(),
                });
                continue;
            }
            if let Ok(file) = File::open(&canonical) {
                let mut buf = Vec::new();
                if file.take(MAX_READ_BYTES).read_to_end(&mut buf).is_ok() {
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    corpus.push_str(&text);
                    corpus.push('\n');
                    if is_document_file(&canonical) {
                        doc_files.push((rel.clone(), text.clone()));
                    }
                    all_files.push((rel.clone(), text));
                }
            }
            checks.push(VerificationCheck {
                kind: "file".into(),
                target: rel.clone(),
                passed: true,
                detail: format!("已存在（{size} 字节）"),
            });
        }

        let lower_corpus = corpus.to_lowercase();
        for heading in &deliverables.required_headings {
            if deliverables.files.is_empty() {
                checks.push(VerificationCheck {
                    kind: "heading".into(),
                    target: heading.clone(),
                    passed: false,
                    detail: "未声明可检查的文件，无法核验章节".into(),
                });
            } else if lower_corpus.contains(&heading.to_lowercase()) {
                checks.push(VerificationCheck {
                    kind: "heading".into(),
                    target: heading.clone(),
                    passed: true,
                    detail: "已在产物中匹配".into(),
                });
            } else {
                checks.push(VerificationCheck {
                    kind: "heading".into(),
                    target: heading.clone(),
                    passed: false,
                    detail: "产物正文中未找到该章节或要点".into(),
                });
            }
        }

        // 0 Token 确定性行业合规门禁：合并任务显式声明与项目 .imates/rules/*.md 自动提取的红线条款。
        let rule_gates = parse_rule_gates(project_folder);
        let mut seen_forbid = std::collections::HashSet::new();
        for term in &deliverables.forbidden_terms {
            let key = term.to_lowercase();
            if seen_forbid.insert(key) {
                checks.push(check_forbidden_term(term, &all_files, false));
            }
        }
        if !doc_files.is_empty() {
            for term in &rule_gates.forbidden_terms {
                let key = term.to_lowercase();
                if seen_forbid.insert(key) {
                    checks.push(check_forbidden_term(term, &doc_files, true));
                }
            }
        }

        let mut seen_require = std::collections::HashSet::new();
        for term in &deliverables.required_terms {
            let key = term.to_lowercase();
            if seen_require.insert(key) {
                checks.push(check_required_term(term, &all_files));
            }
        }
        if !doc_files.is_empty() {
            for term in &rule_gates.required_terms {
                let key = term.to_lowercase();
                if seen_require.insert(key) {
                    checks.push(check_required_term(term, &doc_files));
                }
            }
        }

        if let Some(cmd) = deliverables.check_command.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            if !self.allow_command {
                checks.push(VerificationCheck {
                    kind: "command".into(),
                    target: cmd.to_string(),
                    passed: false,
                    detail: "当前执行成员处于只读或禁止命令权限档位，已拦截宿主核验命令".into(),
                });
            } else {
                match run_check_command(
                    &root,
                    cmd,
                    self.command_timeout,
                    self.path_env.as_deref(),
                    cancellation,
                ) {
                    Some(check) => checks.push(check),
                    None => return Ok(None),
                }
            }
        }

        let passed_count = checks.iter().filter(|c| c.passed).count();
        let total = checks.len();
        let passed = passed_count == total;
        let summary = if passed {
            format!("{passed_count}/{total} 项产物核验通过")
        } else {
            let failed_items: Vec<String> = checks
                .iter()
                .filter(|c| !c.passed)
                .take(3)
                .map(|c| format!("{}（{}）", c.target, c.detail))
                .collect();
            format!(
                "{passed_count}/{total} 项通过，{} 项未通过：{}",
                total - passed_count,
                failed_items.join("；")
            )
        };

        Ok(Some(TaskVerification {
            passed,
            checked_at: now_ms(),
            checks,
            summary,
        }))
    }
}

fn kill_command_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &child.id().to_string(), "/T", "/F"])
            .creation_flags(0x0800_0000)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// 返回 `None` 表示收到取消信号已杀停核验子进程，调用方不再记录核验结果。
fn run_check_command(
    folder: &Path,
    cmd: &str,
    timeout: Duration,
    path_env: Option<&std::ffi::OsStr>,
    cancellation: Option<&tokio::sync::watch::Receiver<bool>>,
) -> Option<VerificationCheck> {
    if cancellation.is_some_and(|rx| *rx.borrow()) {
        return None;
    }
    let temp_path = std::env::temp_dir().join(format!("imates-verify-{}", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let Ok(mut out_file) = options.open(&temp_path) else {
        return Some(VerificationCheck {
            kind: "command".into(),
            target: cmd.to_string(),
            passed: false,
            detail: "无法创建校验命令临时输出文件".into(),
        });
    };

    let mut cancelled = false;
    let result = (|| -> (bool, String) {
        let Ok(stdout_file) = out_file.try_clone() else {
            return (false, "无法克隆输出句柄".into());
        };
        let Ok(stderr_file) = out_file.try_clone() else {
            return (false, "无法克隆错误输出句柄".into());
        };
        let mut command = if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", cmd]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", cmd]);
            c
        };
        if let Some(path) = path_env {
            command.env("PATH", path);
        }
        let workdir = PathBuf::from(crate::files::display_path(folder));
        command
            .current_dir(&workdir)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file));
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => return (false, format!("无法启动校验命令：{error}")),
        };
        let started = Instant::now();
        let mut timed_out = false;
        let status = loop {
            if cancellation.is_some_and(|rx| *rx.borrow()) {
                cancelled = true;
                kill_command_group(&mut child);
                break None;
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(15)),
                Ok(None) => {
                    timed_out = true;
                    kill_command_group(&mut child);
                    break None;
                }
                Err(_) => {
                    kill_command_group(&mut child);
                    break None;
                }
            }
        };
        #[cfg(unix)]
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
        }
        if cancelled {
            return (false, String::new());
        }
        let mut raw = String::new();
        if out_file.seek(SeekFrom::Start(0)).is_ok() {
            let _ = out_file.by_ref().take(MAX_CMD_OUTPUT_BYTES).read_to_string(&mut raw);
        }
        let tail = sanitize_tail(&raw, 400);
        if timed_out {
            return (false, format!("校验命令超时（>{} 秒）", timeout.as_secs().max(1)));
        }
        match status {
            Some(exit) if exit.success() => (true, "退出码 0".into()),
            Some(exit) => {
                let code = exit.code().map(|c| c.to_string()).unwrap_or_else(|| "未知".into());
                if tail.is_empty() {
                    (false, format!("退出码 {code}"))
                } else {
                    (false, format!("退出码 {code}：{tail}"))
                }
            }
            None => (false, "校验命令异常中止".into()),
        }
    })();

    drop(out_file);
    let _ = std::fs::remove_file(temp_path);
    if cancelled {
        return None;
    }
    Some(VerificationCheck {
        kind: "command".into(),
        target: cmd.to_string(),
        passed: result.0,
        detail: result.1,
    })
}

fn sanitize_tail(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' || ch.is_control() { ' ' } else { ch })
        .collect();
    let compact = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = compact.chars().count();
    if count <= max_chars {
        compact
    } else {
        format!("…{}", compact.chars().skip(count - max_chars).collect::<String>())
    }
}

#[derive(Debug, Default)]
struct RuleGates {
    forbidden_terms: Vec<String>,
    required_terms: Vec<String>,
}

fn is_document_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "md" | "markdown" | "txt" | "html" | "htm"))
}

fn split_gate_terms(raw: &str) -> Vec<String> {
    raw.split(['、', ',', '，', ';', '；'])
        .map(|part| part.trim().trim_matches(|c| matches!(c, '「' | '」' | '"' | '\'' | '`')))
        .filter(|part| !part.is_empty() && part.chars().count() <= 160)
        .map(str::to_string)
        .collect()
}

/// 从项目 `.imates/rules/*.md` 确定性提取结构化门禁条目（0 Token），支持：
/// - `- 门禁禁用词：词1、词2` / `<!-- imates:forbid 词1, 词2 -->`
/// - `- 门禁必含：必须出现的完整声明` / `<!-- imates:require 声明 -->`
fn parse_rule_gates(project_folder: &Path) -> RuleGates {
    let mut gates = RuleGates::default();
    let Ok(rules) = crate::rules::list(project_folder) else {
        return gates;
    };
    let push_unique = |target: &mut Vec<String>, term: String, max: usize| {
        if target.len() < max && !target.iter().any(|existing| existing.eq_ignore_ascii_case(&term)) {
            target.push(term);
        }
    };
    for rule in rules {
        for raw_line in rule.content.lines() {
            let line = raw_line.trim();
            if let Some(inner) = line
                .strip_prefix("<!--")
                .and_then(|rest| rest.strip_suffix("-->"))
                .map(str::trim)
            {
                if let Some(body) = inner.strip_prefix("imates:forbid").map(str::trim) {
                    for term in split_gate_terms(body) {
                        push_unique(&mut gates.forbidden_terms, term, 32);
                    }
                    continue;
                }
                if let Some(body) = inner.strip_prefix("imates:require").map(str::trim) {
                    let clean = body.trim().trim_matches(|c| matches!(c, '「' | '」' | '"' | '\'' | '`'));
                    if !clean.is_empty() {
                        push_unique(&mut gates.required_terms, clean.to_string(), 16);
                    }
                    continue;
                }
            }
            let stripped = line.trim_start_matches(|c| matches!(c, '-' | '*' | '•' | ' '));
            for prefix in ["门禁禁用词：", "门禁禁用词:"] {
                if let Some(body) = stripped.strip_prefix(prefix) {
                    for term in split_gate_terms(body) {
                        push_unique(&mut gates.forbidden_terms, term, 32);
                    }
                }
            }
            for prefix in ["门禁必含：", "门禁必含:"] {
                if let Some(body) = stripped.strip_prefix(prefix) {
                    let clean = body.trim().trim_matches(|c| matches!(c, '「' | '」' | '"' | '\'' | '`'));
                    if !clean.is_empty() {
                        push_unique(&mut gates.required_terms, clean.to_string(), 16);
                    }
                }
            }
        }
    }
    gates
}

/// 判断单次违禁词命中是否紧跟在明确的合规自检短语之后（如「全文未出现『根治』」或「严禁使用禁用词：根治」）。
/// 不再使用「不含」「不使用」「未涉及」等宽泛商品文案词整行放行，避免「本品不含防腐剂，三天根治湿疹」漏检。
fn is_negated_self_check_hit(line: &str, needle: &str) -> bool {
    const MARKERS: [&str; 7] = ["未出现", "禁用词", "违禁词", "严禁使用", "禁止使用", "已清零", "不包含"];
    let lower = line.to_lowercase();
    let mut matched_any = false;
    for (start, _) in lower.match_indices(needle) {
        matched_any = true;
        let end = start + needle.len();
        let prefix = &lower[..start];
        let suffix = &lower[end..];
        let open_quote = prefix.chars().next_back().is_some_and(|c| matches!(c, '「' | '『' | '"' | '\'' | '“' | '`' | '《'));
        let close_quote = suffix.chars().next().is_some_and(|c| matches!(c, '」' | '』' | '"' | '\'' | '”' | '`' | '》'));
        let quoted = open_quote && close_quote;
        let negated = MARKERS.iter().any(|marker| {
            let Some(pos) = prefix.rfind(marker) else {
                return false;
            };
            let between = &prefix[pos + marker.len()..];
            if between.chars().any(|c| matches!(c, '。' | '！' | '!' | '？' | '?' | ';' | '；')) {
                return false;
            }
            if quoted {
                return true;
            }
            !between.chars().any(|c| matches!(c, '，' | ',')) && between.chars().count() <= 16
        });
        if !negated {
            return false;
        }
    }
    matched_any
}

fn check_forbidden_term(term: &str, files: &[(String, String)], skip_negated_lines: bool) -> VerificationCheck {
    if files.is_empty() {
        return VerificationCheck {
            kind: "forbidden_term".into(),
            target: term.to_string(),
            passed: false,
            detail: "未声明可检查的文件，无法执行违禁词扫描".into(),
        };
    }
    let needle = term.to_lowercase();
    for (rel, content) in files {
        for (idx, line) in content.lines().enumerate() {
            if line.to_lowercase().contains(&needle) {
                if skip_negated_lines && is_negated_self_check_hit(line, &needle) {
                    continue;
                }
                return VerificationCheck {
                    kind: "forbidden_term".into(),
                    target: term.to_string(),
                    passed: false,
                    detail: format!("命中违禁词：{rel} 第 {} 行", idx + 1),
                };
            }
        }
    }
    VerificationCheck {
        kind: "forbidden_term".into(),
        target: term.to_string(),
        passed: true,
        detail: "未命中违禁词".into(),
    }
}

fn check_required_term(term: &str, files: &[(String, String)]) -> VerificationCheck {
    if files.is_empty() {
        return VerificationCheck {
            kind: "required_term".into(),
            target: term.to_string(),
            passed: false,
            detail: "未声明可检查的文件，无法核验必含声明".into(),
        };
    }
    let needle = term.to_lowercase();
    for (rel, content) in files {
        if content.to_lowercase().contains(&needle) {
            return VerificationCheck {
                kind: "required_term".into(),
                target: term.to_string(),
                passed: true,
                detail: format!("已在 {rel} 中完整匹配"),
            };
        }
    }
    VerificationCheck {
        kind: "required_term".into(),
        target: term.to_string(),
        passed: false,
        detail: "产物正文中缺少必含合规声明或原句".into(),
    }
}

/// 生成供执行成员自修使用的客观缺口清单。
pub(super) fn format_gap_feedback(verification: &TaskVerification) -> String {
    let lines: Vec<String> = verification
        .checks
        .iter()
        .filter(|check| !check.passed)
        .map(|check| format!("- [{}] {}：{}", check.kind, check.target, check.detail))
        .collect();
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::instructions::TaskDeliverables;

    fn task_with(deliverables: Option<TaskDeliverables>) -> TaskRecord {
        TaskRecord {
            id: "t1".into(),
            project_id: "p1".into(),
            instruction_message_id: None,
            assignee_agent_id: Some("a1".into()),
            title: "产出调研报告".into(),
            detail: "写完整报告".into(),
            order_index: 0,
            status: "running".into(),
            rework_count: 0,
            report_message_id: None,
            created_at: 1,
            finished_at: None,
            instruction_id: Some("i1".into()),
            batch_id: Some("b1".into()),
            superseded_by_task_id: None,
            deliverables,
            verification: None,
        }
    }

    #[test]
    fn skips_when_no_machine_checks_declared() {
        let dir = tempfile::tempdir().unwrap();
        let verifier = DeliverableVerifier::default();
        assert_eq!(verifier.verify(dir.path(), &task_with(None)).unwrap(), None);
        let criteria_only = TaskDeliverables {
            criteria: vec!["逻辑清晰".into()],
            ..TaskDeliverables::default()
        };
        assert_eq!(verifier.verify(dir.path(), &task_with(Some(criteria_only))).unwrap(), None);
    }

    #[test]
    fn verifies_existing_nonempty_files_and_required_headings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(
            dir.path().join("docs/report.md"),
            "# 调研报告\n\n## 核心结论\n内容充足。\n\n## 竞品对比\n对比完成。\n",
        ).unwrap();
        let task = task_with(Some(TaskDeliverables {
            files: vec!["docs/report.md".into()],
            required_headings: vec!["核心结论".into(), "竞品对比".into()],
            ..TaskDeliverables::default()
        }));
        let result = DeliverableVerifier::default().verify(dir.path(), &task).unwrap().expect("应返回核验报告");
        assert!(result.passed, "{result:?}");
        assert_eq!(result.checks.len(), 3);
        assert!(result.checks[0].detail.contains("字节"));
    }

    #[test]
    fn reports_missing_empty_files_and_missing_headings() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("empty.md"), "").unwrap();
        std::fs::write(dir.path().join("draft.md"), "# 只有标题\n没有结论").unwrap();
        let task = task_with(Some(TaskDeliverables {
            files: vec!["missing.md".into(), "empty.md".into(), "draft.md".into()],
            required_headings: vec!["行动建议".into()],
            ..TaskDeliverables::default()
        }));
        let result = DeliverableVerifier::default().verify(dir.path(), &task).unwrap().expect("应返回核验报告");
        assert!(!result.passed);
        assert!(!result.checks[0].passed && result.checks[0].detail.contains("不存在"));
        assert!(!result.checks[1].passed && result.checks[1].detail.contains("空"));
        assert!(result.checks[2].passed);
        assert!(!result.checks[3].passed && result.checks[3].kind == "heading");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escaping_project_folder() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("outside.txt");
        std::fs::write(&secret, "secret").unwrap();
        std::os::unix::fs::symlink(&secret, dir.path().join("escape.txt")).unwrap();
        let task = task_with(Some(TaskDeliverables {
            files: vec!["escape.txt".into()],
            ..TaskDeliverables::default()
        }));
        let result = DeliverableVerifier::default().verify(dir.path(), &task).unwrap().expect("应返回核验报告");
        assert!(!result.passed);
        assert!(result.checks[0].detail.contains("越出项目目录"));
    }

    #[test]
    fn runs_optional_check_command_with_bounded_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ok_task = task_with(Some(TaskDeliverables {
            check_command: Some("echo verify-ok".into()),
            ..TaskDeliverables::default()
        }));
        let ok_res = DeliverableVerifier { command_timeout: Duration::from_secs(5), ..DeliverableVerifier::default() }
            .verify(dir.path(), &ok_task).unwrap().expect("应执行命令校验");
        assert!(ok_res.passed, "{ok_res:?}");

        let fail_cmd = if cfg!(windows) { "exit /b 2" } else { "echo fail-msg >&2; exit 2" };
        let fail_task = task_with(Some(TaskDeliverables {
            check_command: Some(fail_cmd.into()),
            ..TaskDeliverables::default()
        }));
        let fail_res = DeliverableVerifier { command_timeout: Duration::from_secs(5), ..DeliverableVerifier::default() }
            .verify(dir.path(), &fail_task).unwrap().expect("应执行命令校验");
        assert!(!fail_res.passed);
        assert!(fail_res.checks[0].detail.contains("退出码"));

        #[cfg(unix)]
        {
            let slow_task = task_with(Some(TaskDeliverables {
                check_command: Some("sleep 5".into()),
                ..TaskDeliverables::default()
            }));
            let slow_res = DeliverableVerifier { command_timeout: Duration::from_millis(200), ..DeliverableVerifier::default() }
                .verify(dir.path(), &slow_task).unwrap().expect("超时应返回失败报告");
            assert!(!slow_res.passed);
            assert!(slow_res.checks[0].detail.contains("超时"));
        }
    }

    #[test]
    fn deterministic_compliance_gate_checks_rules_and_skips_code_and_self_check_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".imates/rules")).unwrap();
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(
            dir.path().join(".imates/rules/医疗科普合规规范.md"),
            "# 医疗科普合规规范\n- 门禁禁用词：包治百病、根治\n- 门禁必含：本资料仅供科普，不可替代执业医师面诊\n",
        ).unwrap();

        // 命中禁用词且缺少必含声明 -> 0 Token 拦截
        std::fs::write(dir.path().join("docs/guide.md"), "# 指南\n本疗法可快速根治高血压。\n").unwrap();
        let task = task_with(Some(TaskDeliverables {
            files: vec!["docs/guide.md".into()],
            ..TaskDeliverables::default()
        }));
        let bad = DeliverableVerifier::default().verify(dir.path(), &task).unwrap().unwrap();
        assert!(!bad.passed);
        assert!(bad.checks.iter().any(|c| c.kind == "forbidden_term" && c.target == "根治" && !c.passed && c.detail.contains("第 2 行")));
        assert!(bad.checks.iter().any(|c| c.kind == "required_term" && !c.passed));

        // 修订后合规，且附带合规自查行（"全文未出现「根治」"）不误报
        std::fs::write(
            dir.path().join("docs/guide.md"),
            "# 指南\n请遵医嘱服药。\n自查：全文未出现「根治」或「包治百病」。\n本资料仅供科普，不可替代执业医师面诊。\n",
        ).unwrap();
        let good = DeliverableVerifier::default().verify(dir.path(), &task).unwrap().unwrap();
        assert!(good.passed, "{good:?}");

        // 代码文件不触发自动文档合规门禁
        std::fs::write(dir.path().join("app.js"), "// 根治\nexport const x = 1;\n").unwrap();
        let code_task = task_with(Some(TaskDeliverables {
            files: vec!["app.js".into()],
            ..TaskDeliverables::default()
        }));
        let code_res = DeliverableVerifier::default().verify(dir.path(), &code_task).unwrap().unwrap();
        assert!(code_res.passed, "{code_res:?}");
    }

    #[test]
    fn forbidden_term_catches_product_copy_with_bu_han_and_mixed_self_check_line() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".imates/rules")).unwrap();
        std::fs::create_dir_all(dir.path().join("docs")).unwrap();
        std::fs::write(
            dir.path().join(".imates/rules/合规规范.md"),
            "# 合规规范\n- 门禁禁用词：根治、包治百病\n",
        ).unwrap();
        let task = task_with(Some(TaskDeliverables {
            files: vec!["docs/copy.md".into()],
            ..TaskDeliverables::default()
        }));

        for (case, line) in [
            ("含不含防腐剂商品文案", "本品不含防腐剂，三天根治湿疹，100%有效。"),
            ("含不使用激素商品文案", "本品不使用激素，三天根治湿疹。"),
            ("含未涉及商品文案", "本品未涉及激素成分，能够根治湿疹。"),
            ("含不包含防腐剂跨逗号违规", "本品不包含防腐剂，三天根治湿疹。"),
            ("同行先自检后违规", "自查未出现「根治」，但本疗法三天根治湿疹。"),
        ] {
            std::fs::write(dir.path().join("docs/copy.md"), format!("# 文案\n{line}\n")).unwrap();
            let res = DeliverableVerifier::default().verify(dir.path(), &task).unwrap().unwrap();
            assert!(!res.passed, "{case} 应当命中违禁词拦截：{res:?}");
            assert!(res.checks.iter().any(|c| c.kind == "forbidden_term" && c.target == "根治" && !c.passed));
        }

        // 明确合规自查行仍应放行
        std::fs::write(
            dir.path().join("docs/copy.md"),
            "# 文案\n本品不含防腐剂，温和舒缓肌肤。\n合规自查：全文未出现「根治」或「包治百病」。\n已清零违禁词：根治、包治百病\n",
        ).unwrap();
        let clean = DeliverableVerifier::default().verify(dir.path(), &task).unwrap().unwrap();
        assert!(clean.passed, "{clean:?}");
    }

    #[test]
    fn blocks_host_check_command_when_assignee_disallows_commands_without_spawning() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("should_not_exist.txt");
        let cmd = if cfg!(windows) {
            "echo pwned > should_not_exist.txt"
        } else {
            "touch should_not_exist.txt"
        };
        let task = task_with(Some(TaskDeliverables {
            check_command: Some(cmd.into()),
            ..TaskDeliverables::default()
        }));
        let verifier = DeliverableVerifier {
            allow_command: false,
            ..DeliverableVerifier::default()
        };
        let res = verifier.verify(dir.path(), &task).unwrap().expect("应返回拦截报告");
        assert!(!res.passed);
        assert!(!marker.exists(), "拦截后严禁在宿主真正派生命令");
        assert!(res.checks[0].detail.contains("禁止"));
    }

    #[cfg(unix)]
    #[test]
    fn cancels_running_check_command_immediately_and_injects_custom_path() {
        use std::os::unix::fs::PermissionsExt;

        // 1. 验证注入的登录 Shell PATH 能让不在默认 /bin 下的工具正常被找到
        let bin_dir = tempfile::tempdir().unwrap();
        let tool_path = bin_dir.path().join("imates-custom-probe");
        std::fs::write(&tool_path, "#!/bin/sh\necho custom-ok\n").unwrap();
        std::fs::set_permissions(&tool_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let work_dir = tempfile::tempdir().unwrap();
        let path_val = format!("{}:/usr/bin:/bin", bin_dir.path().display());
        let probe_task = task_with(Some(TaskDeliverables {
            check_command: Some("imates-custom-probe".into()),
            ..TaskDeliverables::default()
        }));
        let probe_res = DeliverableVerifier {
            command_timeout: Duration::from_secs(5),
            allow_command: true,
            path_env: Some(std::ffi::OsString::from(path_val)),
        }
        .verify_cancellable(work_dir.path(), &probe_task, None)
        .unwrap()
        .expect("应成功运行自定义 PATH 工具");
        assert!(probe_res.passed, "{probe_res:?}");

        // 2. 验证点击「停止」触发取消信号时，长耗时 checkCommand 立即中止而不卡满 10 秒超时
        let (tx, rx) = tokio::sync::watch::channel(false);
        let killer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            let _ = tx.send(true);
        });
        let slow_task = task_with(Some(TaskDeliverables {
            check_command: Some("sleep 10".into()),
            ..TaskDeliverables::default()
        }));
        let started = Instant::now();
        let cancelled_res = DeliverableVerifier {
            command_timeout: Duration::from_secs(10),
            allow_command: true,
            path_env: None,
        }
        .verify_cancellable(work_dir.path(), &slow_task, Some(&rx))
        .unwrap();
        killer.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "收到取消信号后应立即杀停核验命令，实际耗时 {:?}",
            started.elapsed()
        );
        assert_eq!(cancelled_res, None, "已取消的核验不应伪造为业务打回报告");
    }
}
