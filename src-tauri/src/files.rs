use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::error::{AppError, AppResult};

/// 文件树和文件监听都不展示的目录名。
pub const IGNORED_DIRS: [&str; 8] = [".git", "node_modules", ".imates", "target", "dist", ".venv", "__pycache__", ".idea"];
/// 单次列出的条目上限，避免超大目录卡住界面。
pub const MAX_ENTRIES: usize = 2000;
/// 应用内只读文件预览的单次读取上限（256 KiB）。
pub const MAX_PREVIEW_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileEntry {
    pub path: String,
    pub name: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileListing {
    pub entries: Vec<FileEntry>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FilePreview {
    pub path: String,
    pub content: String,
    pub size_bytes: u64,
    pub truncated: bool,
    pub is_markdown: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileDiff {
    pub path: String,
    /// "not_git" | "clean" | "modified" | "untracked" | "binary"
    pub status: String,
    pub diff: String,
    pub additions: u32,
    pub deletions: u32,
    pub truncated: bool,
    pub can_revert: bool,
}

pub fn is_ignored(name: &str) -> bool {
    IGNORED_DIRS.iter().any(|dir| dir.eq_ignore_ascii_case(name))
}

/// 相对项目文件夹的路径，统一用 `/` 分隔。不在文件夹内或就是文件夹本身时返回 None。
pub fn relative_key(folder: &Path, path: &Path) -> Option<String> {
    let rest = path.strip_prefix(folder).ok()?;
    let parts = rest
        .components()
        .map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    if parts.is_empty() { None } else { Some(parts.join("/")) }
}

const MAX_SEARCH_SCAN_NODES: usize = 50_000;
const MAX_SEARCH_MATCHES: usize = 500;

#[cfg(test)]
pub fn list_files(folder: &Path) -> AppResult<FileListing> {
    list_files_filtered(folder, None)
}

pub fn list_files_filtered(folder: &Path, query: Option<&str>) -> AppResult<FileListing> {
    if !folder.is_dir() {
        return Err(AppError::Invalid("项目文件夹不存在".into()));
    }
    let needle = query.map(str::trim).filter(|q| !q.is_empty()).map(str::to_lowercase);
    let Some(needle) = needle else {
        let mut entries = Vec::new();
        let mut truncated = false;
        walk(folder, folder, &mut entries, &mut truncated)?;
        return Ok(FileListing { entries, truncated });
    };
    let mut all_matched = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    walk_search(
        folder,
        folder,
        &needle,
        &mut scanned,
        &mut all_matched,
        &mut truncated,
    )?;
    // 补齐命中项的祖先目录节点，保证前端 visibleRows 能还原完整目录树层级。
    let mut seen_dirs = std::collections::BTreeSet::new();
    let mut entries = Vec::new();
    for item in all_matched {
        if let Some((parent_dir, _)) = item.path.rsplit_once('/') {
            let mut prefix = String::new();
            for segment in parent_dir.split('/') {
                if !prefix.is_empty() {
                    prefix.push('/');
                }
                prefix.push_str(segment);
                if seen_dirs.insert(prefix.clone()) {
                    entries.push(FileEntry {
                        path: prefix.clone(),
                        name: segment.to_string(),
                        is_dir: true,
                    });
                }
            }
        }
        if item.is_dir {
            if seen_dirs.insert(item.path.clone()) {
                entries.push(item);
            }
        } else {
            entries.push(item);
        }
    }
    Ok(FileListing { entries, truncated })
}

fn walk_search(
    root: &Path,
    dir: &Path,
    needle: &str,
    scanned: &mut usize,
    matched: &mut Vec<FileEntry>,
    truncated: &mut bool,
) -> AppResult<()> {
    let mut children = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if kind.is_dir() && is_ignored(&name) {
            continue;
        }
        children.push((name, entry.path(), kind.is_dir()));
    }
    children.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
            .then_with(|| a.0.cmp(&b.0))
    });
    for (name, path, is_dir) in children {
        *scanned += 1;
        if *scanned > MAX_SEARCH_SCAN_NODES || matched.len() >= MAX_SEARCH_MATCHES {
            *truncated = true;
            return Ok(());
        }
        let Some(key) = relative_key(root, &path) else { continue };
        if key.to_lowercase().contains(needle) {
            matched.push(FileEntry { path: key, name, is_dir });
        }
        if is_dir {
            let _ = walk_search(root, &path, needle, scanned, matched, truncated);
            if *truncated {
                return Ok(());
            }
        }
    }
    Ok(())
}

fn walk(root: &Path, dir: &Path, entries: &mut Vec<FileEntry>, truncated: &mut bool) -> AppResult<()> {
    let mut children = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        // file_type 不跟随符号链接；链接一律不展示，避免走出项目文件夹或成环。
        let kind = entry.file_type()?;
        if kind.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if kind.is_dir() && is_ignored(&name) {
            continue;
        }
        children.push((name, entry.path(), kind.is_dir()));
    }
    children.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.0.to_lowercase().cmp(&b.0.to_lowercase()))
            .then_with(|| a.0.cmp(&b.0))
    });
    for (name, path, is_dir) in children {
        if entries.len() >= MAX_ENTRIES {
            *truncated = true;
            return Ok(());
        }
        let Some(key) = relative_key(root, &path) else { continue };
        entries.push(FileEntry { path: key, name, is_dir });
        if is_dir {
            // 读不了的子目录只是不展开，不让整棵树失败。
            let _ = walk(root, &path, entries, truncated);
            if *truncated {
                return Ok(());
            }
        }
    }
    Ok(())
}

/// 把前端传来的相对路径解析成项目文件夹内的真实路径。
pub fn resolve_inside(folder: &Path, relative: &str) -> AppResult<PathBuf> {
    let rel = Path::new(relative);
    let components: Vec<String> = rel
        .components()
        .map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    if relative.trim().is_empty() || components.is_empty() {
        return Err(AppError::Invalid("文件路径不合法".into()));
    }
    // 任何中间目录命中忽略名单（忽略大小写）立即拒绝；末段若为普通文件则由下方按真实类型放行，与 walk() 一致。
    if components[..components.len().saturating_sub(1)].iter().any(|part| is_ignored(part)) {
        return Err(AppError::Invalid("该路径不在文件列表中".into()));
    }
    let root = folder.canonicalize().map_err(|_| AppError::Invalid("项目文件夹不存在".into()))?;
    // 逐段检查 symlink_metadata，禁止沿途或末段通过符号链接跳进忽略目录或项目外。
    let mut cursor = root.clone();
    for (idx, part) in components.iter().enumerate() {
        cursor.push(part);
        let meta = std::fs::symlink_metadata(&cursor).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                AppError::NotFound(format!("文件 {relative}"))
            } else {
                AppError::Invalid("文件路径不可访问".into())
            }
        })?;
        if meta.file_type().is_symlink() {
            return Err(AppError::Invalid("该路径不在文件列表中".into()));
        }
        let is_last = idx + 1 == components.len();
        if is_ignored(part) && (!is_last || meta.is_dir()) {
            return Err(AppError::Invalid("该路径不在文件列表中".into()));
        }
    }
    let target = cursor.canonicalize().map_err(|_| AppError::NotFound(format!("文件 {relative}")))?;
    let stripped = target
        .strip_prefix(&root)
        .map_err(|_| AppError::Invalid("文件不在项目文件夹内".into()))?;
    let target_is_dir = target.is_dir();
    let stripped_parts: Vec<String> = stripped
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    for (idx, part) in stripped_parts.iter().enumerate() {
        let is_last = idx + 1 == stripped_parts.len();
        if is_ignored(part) && (!is_last || target_is_dir) {
            return Err(AppError::Invalid("该路径不在文件列表中".into()));
        }
    }
    Ok(target)
}

/// 交给系统打开时去掉 Windows 的 `\\?\` 前缀，UNC 形式保持原样。
pub fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    match text.strip_prefix(r"\\?\") {
        Some(rest) if !rest.starts_with("UNC\\") => rest.to_string(),
        _ => text,
    }
}

/// 在项目文件夹内安全只读读取文本文件用于应用内预览。拒绝越界路径、目录与二进制文件，超长时按 UTF-8 边界截断。
pub fn read_file_preview(folder: &Path, relative: &str) -> AppResult<FilePreview> {
    let normalized = relative.trim().replace('\\', "/");
    let clean = normalized.trim_start_matches("./");
    let target = resolve_inside(folder, clean)?;
    let meta = std::fs::metadata(&target)?;
    if meta.is_dir() {
        return Err(AppError::Invalid("请选择文件而非目录".into()));
    }
    let size_bytes = meta.len();
    let file = std::fs::File::open(&target)?;
    let mut buf = Vec::new();
    file.take((MAX_PREVIEW_BYTES + 1) as u64).read_to_end(&mut buf)?;
    let truncated = buf.len() > MAX_PREVIEW_BYTES;
    if truncated {
        buf.truncate(MAX_PREVIEW_BYTES);
    }
    let probe_len = buf.len().min(8192);
    if buf[..probe_len].contains(&0) {
        return Err(AppError::Invalid("该文件为二进制格式，请点击「用默认程序打开」查看".into()));
    }
    // 截断时可能落在多字节 UTF-8 字符中间，向前退到合法边界。
    let mut end = buf.len();
    if truncated {
        while end > 0 && std::str::from_utf8(&buf[..end]).is_err() && buf.len() - end < 4 {
            end -= 1;
        }
    }
    let content = String::from_utf8_lossy(&buf[..end]).into_owned();
    let is_markdown = target
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "md" | "markdown" | "mdx"));
    Ok(FilePreview {
        path: clean.to_string(),
        content,
        size_bytes,
        truncated,
        is_markdown,
    })
}

fn truncate_utf8(mut buf: Vec<u8>, limit: usize) -> (String, bool) {
    let truncated = buf.len() > limit;
    if truncated {
        buf.truncate(limit);
    }
    let mut end = buf.len();
    if truncated {
        while end > 0 && std::str::from_utf8(&buf[..end]).is_err() && buf.len() - end < 4 {
            end -= 1;
        }
    }
    (String::from_utf8_lossy(&buf[..end]).into_owned(), truncated)
}

/// 校验相对路径在项目目录内且不命中符号链接或忽略目录（允许末段已从工作区删除，用于读取删除 Diff 或还原）。
fn validate_safe_relative(folder: &Path, relative: &str) -> AppResult<(PathBuf, String)> {
    let normalized = relative.trim().replace('\\', "/");
    let clean = normalized.trim_start_matches("./").trim_end_matches('/');
    let rel = Path::new(clean);
    let components: Vec<String> = rel
        .components()
        .map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    if clean.is_empty() || components.is_empty() {
        return Err(AppError::Invalid("文件路径不合法".into()));
    }
    if components[..components.len().saturating_sub(1)].iter().any(|part| is_ignored(part)) {
        return Err(AppError::Invalid("该路径不在文件列表中".into()));
    }
    if components.last().is_some_and(|last| matches!(last.to_ascii_lowercase().as_str(), ".git" | ".imates")) {
        return Err(AppError::Invalid("该路径不在文件列表中".into()));
    }
    let root = folder.canonicalize().map_err(|_| AppError::Invalid("项目文件夹不存在".into()))?;
    let mut cursor = root.clone();
    for (idx, part) in components.iter().enumerate() {
        cursor.push(part);
        let is_last = idx + 1 == components.len();
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(AppError::Invalid("该路径不在文件列表中".into()));
                }
                if is_last && meta.is_dir() {
                    return Err(AppError::Invalid("请选择文件而非目录".into()));
                }
                if is_ignored(part) && (!is_last || meta.is_dir()) {
                    return Err(AppError::Invalid("该路径不在文件列表中".into()));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
            Err(_) => return Err(AppError::Invalid("文件路径不可访问".into())),
        }
    }
    if cursor.exists() {
        let canonical = cursor.canonicalize().map_err(|_| AppError::Invalid("文件路径不可访问".into()))?;
        if !canonical.starts_with(&root) {
            return Err(AppError::Invalid("文件不在项目文件夹内".into()));
        }
    }
    Ok((root, components.join("/")))
}

fn run_git(workdir: &Path, args: &[&str], readonly: bool) -> Option<std::process::Output> {
    let mut cmd = std::process::Command::new("git");
    if readonly {
        cmd.arg("--no-optional-locks");
        cmd.env("GIT_OPTIONAL_LOCKS", "0");
    }
    cmd.args(args)
        .current_dir(display_path(workdir))
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    if let Some(path) = crate::cli_registry::effective_shell_path() {
        cmd.env("PATH", path);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.output().ok()
}

fn count_diff_stats(diff: &str) -> (u32, u32) {
    let mut additions = 0u32;
    let mut deletions = 0u32;
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("@@ ") {
            in_hunk = true;
            continue;
        }
        if line.starts_with("diff --git ") {
            in_hunk = false;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if line.starts_with('+') && !line.starts_with("+++") {
            additions += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            deletions += 1;
        }
    }
    (additions, deletions)
}

pub fn read_file_diff(folder: &Path, relative: &str) -> AppResult<FileDiff> {
    let (root, clean) = validate_safe_relative(folder, relative)?;
    let inside = run_git(&root, &["rev-parse", "--is-inside-work-tree"], true)
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim() == "true")
        .unwrap_or(false);
    if !inside {
        return Ok(FileDiff {
            path: clean,
            status: "not_git".into(),
            diff: String::new(),
            additions: 0,
            deletions: 0,
            truncated: false,
            can_revert: false,
        });
    }

    let pathspec = format!("./{clean}");
    let status_out = run_git(&root, &["status", "--porcelain", "--untracked-files=all", "--", &pathspec], true);
    let status_text = status_out
        .as_ref()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    if status_text.trim().is_empty() {
        if !root.join(&clean).exists() {
            return Err(AppError::NotFound(format!("文件 {clean}")));
        }
        return Ok(FileDiff {
            path: clean,
            status: "clean".into(),
            diff: String::new(),
            additions: 0,
            deletions: 0,
            truncated: false,
            can_revert: false,
        });
    }

    let is_untracked = status_text.lines().any(|line| line.starts_with("?? "));
    if is_untracked {
        let target = root.join(&clean);
        let file = std::fs::File::open(&target)?;
        let mut buf = Vec::new();
        file.take((MAX_PREVIEW_BYTES + 1) as u64).read_to_end(&mut buf)?;
        let probe_len = buf.len().min(8192);
        if buf[..probe_len].contains(&0) {
            return Ok(FileDiff {
                path: clean,
                status: "binary".into(),
                diff: String::new(),
                additions: 0,
                deletions: 0,
                truncated: false,
                can_revert: false,
            });
        }
        let (text, truncated) = truncate_utf8(buf, MAX_PREVIEW_BYTES);
        let normalized = text.replace("\r\n", "\n");
        let trimmed = normalized.strip_suffix('\n').unwrap_or(&normalized);
        let lines: Vec<&str> = if trimmed.is_empty() { Vec::new() } else { trimmed.split('\n').collect() };
        let additions = lines.len() as u32;
        let diff = if lines.is_empty() {
            String::new()
        } else {
            let body = lines.iter().map(|line| format!("+{line}")).collect::<Vec<_>>().join("\n");
            format!("--- /dev/null\n+++ b/{clean}\n@@ -0,0 +1,{} @@\n{body}\n", lines.len())
        };
        return Ok(FileDiff {
            path: clean,
            status: "untracked".into(),
            diff,
            additions,
            deletions: 0,
            truncated,
            can_revert: false,
        });
    }

    let has_head = run_git(&root, &["rev-parse", "--verify", "HEAD"], true)
        .is_some_and(|out| out.status.success());
    let diff_args: Vec<&str> = if has_head {
        vec!["diff", "--no-color", "--no-ext-diff", "HEAD", "--", &pathspec]
    } else {
        vec!["diff", "--no-color", "--no-ext-diff", "--", &pathspec]
    };
    let Some(diff_out) = run_git(&root, &diff_args, true).filter(|out| out.status.success()) else {
        return Ok(FileDiff {
            path: clean,
            status: "clean".into(),
            diff: String::new(),
            additions: 0,
            deletions: 0,
            truncated: false,
            can_revert: false,
        });
    };

    let probe_len = diff_out.stdout.len().min(8192);
    let raw_head = String::from_utf8_lossy(&diff_out.stdout[..probe_len]);
    if diff_out.stdout[..probe_len].contains(&0)
        || raw_head.lines().any(|line| line.starts_with("Binary files "))
    {
        return Ok(FileDiff {
            path: clean,
            status: "binary".into(),
            diff: String::new(),
            additions: 0,
            deletions: 0,
            truncated: false,
            can_revert: has_head,
        });
    }

    let (diff, truncated) = truncate_utf8(diff_out.stdout, MAX_PREVIEW_BYTES);
    if diff.trim().is_empty() {
        return Ok(FileDiff {
            path: clean,
            status: "clean".into(),
            diff: String::new(),
            additions: 0,
            deletions: 0,
            truncated: false,
            can_revert: false,
        });
    }
    let (additions, deletions) = count_diff_stats(&diff);
    Ok(FileDiff {
        path: clean,
        status: "modified".into(),
        diff,
        additions,
        deletions,
        truncated,
        can_revert: has_head,
    })
}

/// 将单个已纳入 Git HEAD 的文件还原到最近一次提交状态；拒绝非 Git 仓库与未跟踪新文件。
pub fn revert_file(folder: &Path, relative: &str) -> AppResult<()> {
    let (root, clean) = validate_safe_relative(folder, relative)?;
    let inside = run_git(&root, &["rev-parse", "--is-inside-work-tree"], true)
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim() == "true")
        .unwrap_or(false);
    if !inside {
        return Err(AppError::Invalid("当前项目目录不是 Git 仓库，无法自动还原".into()));
    }
    let has_head = run_git(&root, &["rev-parse", "--verify", "HEAD"], true)
        .is_some_and(|out| out.status.success());
    if !has_head {
        return Err(AppError::Invalid("当前 Git 仓库尚无提交基线（HEAD），无法还原".into()));
    }
    let pathspec = format!("./{clean}");
    let status_out = run_git(&root, &["status", "--porcelain", "--untracked-files=all", "--", &pathspec], true);
    let status_text = status_out
        .as_ref()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    if status_text.lines().any(|line| line.starts_with("?? ")) {
        return Err(AppError::Invalid("未纳入版本控制的新增文件不支持还原，避免误删文件".into()));
    }
    let out = run_git(&root, &["checkout", "HEAD", "--", &pathspec], false)
        .ok_or_else(|| AppError::Invalid("无法调用本机 git 执行还原".into()))?;
    if !out.status.success() {
        return Err(AppError::Invalid("该文件不在最近一次提交（HEAD）中，无法还原".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for sub in ["src", "node_modules", ".git", ".imates/rules", "docs/深层"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        for (file, text) in [
            ("b.txt", "b"), ("A.md", "a"), ("src/main.rs", "fn main() {}"),
            ("node_modules/x.js", "x"), (".git/config", "c"), (".imates/rules/协作规范.md", "r"),
            ("docs/深层/说明.md", "d"),
        ] {
            std::fs::write(root.join(file), text).unwrap();
        }
        dir
    }

    #[test]
    fn lists_directories_first_and_skips_ignored_directories() {
        let dir = project();
        let listing = list_files(dir.path()).unwrap();
        let paths: Vec<&str> = listing.entries.iter().map(|entry| entry.path.as_str()).collect();
        assert_eq!(paths, ["docs", "docs/深层", "docs/深层/说明.md", "src", "src/main.rs", "A.md", "b.txt"]);
        assert!(!listing.truncated);
        assert!(listing.entries[0].is_dir);
        assert_eq!(listing.entries[2].name, "说明.md");
        assert!(list_files(&dir.path().join("不存在")).is_err());
    }

    #[test]
    fn listing_stops_at_the_entry_limit() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..(MAX_ENTRIES + 5) {
            std::fs::write(dir.path().join(format!("f{index:05}.txt")), "").unwrap();
        }
        let listing = list_files(dir.path()).unwrap();
        assert_eq!(listing.entries.len(), MAX_ENTRIES);
        assert!(listing.truncated);

        // 目录优先排序下，若前序目录已塞满 2,000 项，后续目录在默认列表中会被截断，但关键字检索仍能跨越上限命中
        let early = dir.path().join("aaa_early");
        std::fs::create_dir_all(&early).unwrap();
        for index in 0..(MAX_ENTRIES + 5) {
            std::fs::write(early.join(format!("e{index:05}.txt")), "").unwrap();
        }
        let deep = dir.path().join("zzz_late/deep");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(deep.join("needle_target.rs"), "pub fn ok() {}\n").unwrap();
        let plain = list_files(dir.path()).unwrap();
        assert!(!plain.entries.iter().any(|e| e.path.contains("needle_target.rs")));
        let searched = list_files_filtered(dir.path(), Some("needle_target")).unwrap();
        assert!(searched.entries.iter().any(|e| e.path == "zzz_late" && e.is_dir));
        assert!(searched.entries.iter().any(|e| e.path == "zzz_late/deep" && e.is_dir));
        assert!(searched.entries.iter().any(|e| e.path == "zzz_late/deep/needle_target.rs" && !e.is_dir));
    }

    #[test]
    fn resolve_inside_rejects_escapes_and_hidden_areas() {
        let dir = project();
        let target = resolve_inside(dir.path(), "src/main.rs").unwrap();
        assert!(target.ends_with("main.rs"));
        let absolute = dir.path().join("b.txt").to_string_lossy().into_owned();
        for bad in [
            "", "  ", "../外面.txt", "src/../../外面.txt",
            "node_modules/x.js", ".imates/rules/协作规范.md", ".GIT/config", ".Imates/rules/协作规范.md",
            "Node_Modules/x.js", ".git", "不存在.txt", absolute.as_str(),
        ] {
            assert!(resolve_inside(dir.path(), bad).is_err(), "应拒绝：{bad}");
        }
        // 与 walk() 一致：项目根下恰好名为 target 的普通文件可预览，但目录 target 仍被拒绝
        std::fs::write(dir.path().join("target"), "plain file").unwrap();
        assert!(resolve_inside(dir.path(), "target").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn resolve_inside_rejects_symlinks_into_ignored_dirs() {
        let dir = project();
        std::os::unix::fs::symlink(dir.path().join(".git/config"), dir.path().join("note.md")).unwrap();
        std::os::unix::fs::symlink(dir.path().join(".git"), dir.path().join("linkdir")).unwrap();
        assert!(resolve_inside(dir.path(), "note.md").is_err(), "指向忽略目录内文件的符号链接应被拒绝");
        assert!(resolve_inside(dir.path(), "linkdir/config").is_err(), "经过符号链接目录访问忽略目录应被拒绝");
    }

    #[test]
    fn relative_key_uses_forward_slashes_and_rejects_outside_paths() {
        let root = std::path::Path::new("/项目");
        assert_eq!(relative_key(root, &root.join("src").join("main.rs")).as_deref(), Some("src/main.rs"));
        assert_eq!(relative_key(root, root), None);
        assert_eq!(relative_key(root, std::path::Path::new("/别处/a.txt")), None);
    }

    #[test]
    fn display_path_drops_the_windows_verbatim_prefix() {
        assert_eq!(display_path(std::path::Path::new(r"\\?\C:\项目\a.txt")), r"C:\项目\a.txt");
        assert_eq!(display_path(std::path::Path::new(r"\\?\UNC\server\share\a.txt")), r"\\?\UNC\server\share\a.txt");
        assert_eq!(display_path(std::path::Path::new("/项目/a.txt")), "/项目/a.txt");
    }

    #[test]
    fn read_file_preview_reads_markdown_truncates_large_and_rejects_binary_or_escape() {
        let dir = project();
        let preview = read_file_preview(dir.path(), "./docs/深层/说明.md").unwrap();
        assert_eq!(preview.path, "docs/深层/说明.md");
        assert_eq!(preview.content, "d");
        assert!(preview.is_markdown);
        assert!(!preview.truncated);

        std::fs::write(dir.path().join("bin.dat"), [0x89u8, 0x50, 0x00, 0x47]).unwrap();
        assert!(read_file_preview(dir.path(), "bin.dat").unwrap_err().to_string().contains("二进制"));
        assert!(read_file_preview(dir.path(), "docs").is_err());
        assert!(read_file_preview(dir.path(), "../outside.txt").is_err());

        let big = "中".repeat((MAX_PREVIEW_BYTES / 3) + 100);
        std::fs::write(dir.path().join("big.txt"), &big).unwrap();
        let big_preview = read_file_preview(dir.path(), "big.txt").unwrap();
        assert!(big_preview.truncated);
        assert!(!big_preview.is_markdown);
        assert!(big_preview.content.len() <= MAX_PREVIEW_BYTES);
        assert!(big_preview.content.chars().all(|c| c == '中'));
    }

    #[test]
    fn git_diff_tracks_modified_deleted_untracked_and_reverts_safely() {
        use std::process::Command;

        // 1. 非 Git 目录优雅返回 not_git，且禁止还原
        let plain = tempfile::tempdir().unwrap();
        std::fs::write(plain.path().join("note.md"), "hello\n").unwrap();
        let plain_diff = read_file_diff(plain.path(), "note.md").unwrap();
        assert_eq!(plain_diff.status, "not_git");
        assert!(!plain_diff.can_revert);
        assert!(revert_file(plain.path(), "note.md").is_err());

        // 2. 初始化真实临时 Git 仓库
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .output()
                .expect("git 命令应可用");
            assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init"]);
        git(&["config", "user.email", "test@imates.local"]);
        git(&["config", "user.name", "imates-test"]);
        std::fs::create_dir_all(repo.path().join("src")).unwrap();
        std::fs::write(repo.path().join("src/calc.rs"), "pub fn old() -> i32 {\n    1\n}\n").unwrap();
        std::fs::write(repo.path().join("src/drop.rs"), "pub const DROP: i32 = 1;\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);

        let clean = read_file_diff(repo.path(), "src/calc.rs").unwrap();
        assert_eq!(clean.status, "clean");
        assert!(!clean.can_revert);

        // 修改已跟踪文件
        std::fs::write(
            repo.path().join("src/calc.rs"),
            "pub fn old() -> i32 {\n    2\n}\npub fn add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .unwrap();
        let modified = read_file_diff(repo.path(), "./src/calc.rs").unwrap();
        assert_eq!(modified.path, "src/calc.rs");
        assert_eq!(modified.status, "modified");
        assert_eq!(modified.additions, 2);
        assert_eq!(modified.deletions, 1);
        assert!(modified.can_revert);
        assert!(modified.diff.contains("+pub fn add"));

        // 删除已跟踪文件：仍可读取删除 Diff 并还原回磁盘
        std::fs::remove_file(repo.path().join("src/drop.rs")).unwrap();
        let deleted = read_file_diff(repo.path(), "src/drop.rs").unwrap();
        assert_eq!(deleted.status, "modified");
        assert_eq!(deleted.deletions, 1);
        assert!(deleted.can_revert);
        revert_file(repo.path(), "src/drop.rs").unwrap();
        assert_eq!(std::fs::read_to_string(repo.path().join("src/drop.rs")).unwrap(), "pub const DROP: i32 = 1;\n");

        // 未跟踪新文件：展示新增预览，但不允许危险删除还原
        std::fs::write(repo.path().join("src/new_helper.rs"), "pub fn helper() {}\n").unwrap();
        let untracked = read_file_diff(repo.path(), "src/new_helper.rs").unwrap();
        assert_eq!(untracked.status, "untracked");
        assert_eq!(untracked.additions, 1);
        assert!(!untracked.can_revert);
        assert!(revert_file(repo.path(), "src/new_helper.rs").is_err());
        assert!(repo.path().join("src/new_helper.rs").exists());

        // 越界与忽略目录一律拦截
        assert!(read_file_diff(repo.path(), "../escape.rs").is_err());
        assert!(read_file_diff(repo.path(), ".git/config").is_err());
        assert!(revert_file(repo.path(), "../escape.rs").is_err());

        // 还原已修改文件后回到 clean
        revert_file(repo.path(), "src/calc.rs").unwrap();
        assert_eq!(
            std::fs::read_to_string(repo.path().join("src/calc.rs")).unwrap(),
            "pub fn old() -> i32 {\n    1\n}\n"
        );
        assert_eq!(read_file_diff(repo.path(), "src/calc.rs").unwrap().status, "clean");
    }
}
