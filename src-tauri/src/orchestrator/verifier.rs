//! Harness 首个可插拔内核扩展点：客观产物事实门禁（TaskVerifier）。
//! 面向通用多领域协作（代码 / 内容 / 调研），不假设项目是 Git 仓库。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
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
}

pub struct DeliverableVerifier {
    pub command_timeout: Duration,
}

impl Default for DeliverableVerifier {
    fn default() -> Self {
        Self { command_timeout: Duration::from_secs(120) }
    }
}

impl TaskVerifier for DeliverableVerifier {
    fn verify(&self, project_folder: &Path, task: &TaskRecord) -> AppResult<Option<TaskVerification>> {
        let Some(deliverables) = task.deliverables.as_ref() else {
            return Ok(None);
        };
        let has_cmd = deliverables.check_command.as_deref().is_some_and(|c| !c.trim().is_empty());
        if deliverables.files.is_empty() && deliverables.required_headings.is_empty() && !has_cmd {
            return Ok(None);
        }

        let root = project_folder.canonicalize().unwrap_or_else(|_| project_folder.to_path_buf());
        let mut checks = Vec::new();
        let mut corpus = String::new();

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
                    corpus.push_str(&String::from_utf8_lossy(&buf));
                    corpus.push('\n');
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

        if let Some(cmd) = deliverables.check_command.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
            checks.push(run_check_command(&root, cmd, self.command_timeout));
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

fn run_check_command(folder: &Path, cmd: &str, timeout: Duration) -> VerificationCheck {
    let temp_path = std::env::temp_dir().join(format!("imates-verify-{}", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.create_new(true).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let Ok(mut out_file) = options.open(&temp_path) else {
        return VerificationCheck {
            kind: "command".into(),
            target: cmd.to_string(),
            passed: false,
            detail: "无法创建校验命令临时输出文件".into(),
        };
    };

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
        command
            .current_dir(folder)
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
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(15)),
                Ok(None) => {
                    timed_out = true;
                    #[cfg(unix)]
                    unsafe {
                        libc::kill(-(child.id() as i32), libc::SIGKILL);
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        #[cfg(unix)]
        unsafe {
            libc::kill(-(child.id() as i32), libc::SIGKILL);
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
    VerificationCheck {
        kind: "command".into(),
        target: cmd.to_string(),
        passed: result.0,
        detail: result.1,
    }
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
            files: vec![],
            required_headings: vec![],
            criteria: vec!["逻辑清晰".into()],
            check_command: None,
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
            criteria: vec![],
            check_command: None,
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
            criteria: vec![],
            check_command: None,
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
            required_headings: vec![],
            criteria: vec![],
            check_command: None,
        }));
        let result = DeliverableVerifier::default().verify(dir.path(), &task).unwrap().expect("应返回核验报告");
        assert!(!result.passed);
        assert!(result.checks[0].detail.contains("越出项目目录"));
    }

    #[test]
    fn runs_optional_check_command_with_bounded_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let ok_task = task_with(Some(TaskDeliverables {
            files: vec![],
            required_headings: vec![],
            criteria: vec![],
            check_command: Some("echo verify-ok".into()),
        }));
        let ok_res = DeliverableVerifier { command_timeout: Duration::from_secs(5) }
            .verify(dir.path(), &ok_task).unwrap().expect("应执行命令校验");
        assert!(ok_res.passed, "{ok_res:?}");

        let fail_cmd = if cfg!(windows) { "exit /b 2" } else { "echo fail-msg >&2; exit 2" };
        let fail_task = task_with(Some(TaskDeliverables {
            files: vec![],
            required_headings: vec![],
            criteria: vec![],
            check_command: Some(fail_cmd.into()),
        }));
        let fail_res = DeliverableVerifier { command_timeout: Duration::from_secs(5) }
            .verify(dir.path(), &fail_task).unwrap().expect("应执行命令校验");
        assert!(!fail_res.passed);
        assert!(fail_res.checks[0].detail.contains("退出码"));

        #[cfg(unix)]
        {
            let slow_task = task_with(Some(TaskDeliverables {
                files: vec![],
                required_headings: vec![],
                criteria: vec![],
                check_command: Some("sleep 5".into()),
            }));
            let slow_res = DeliverableVerifier { command_timeout: Duration::from_millis(200) }
                .verify(dir.path(), &slow_task).unwrap().expect("超时应返回失败报告");
            assert!(!slow_res.passed);
            assert!(slow_res.checks[0].detail.contains("超时"));
        }
    }
}
