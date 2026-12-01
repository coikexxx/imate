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

pub fn list_files(folder: &Path) -> AppResult<FileListing> {
    if !folder.is_dir() {
        return Err(AppError::Invalid("项目文件夹不存在".into()));
    }
    let mut entries = Vec::new();
    let mut truncated = false;
    walk(folder, folder, &mut entries, &mut truncated)?;
    Ok(FileListing { entries, truncated })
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
}
