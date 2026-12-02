use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::Duration;

use notify::{RecommendedWatcher, RecursiveMode, Watcher};

use crate::error::{AppError, AppResult};

/// 一段安静期之内合并上报。
const DEBOUNCE: Duration = Duration::from_millis(300);
/// 单批最多合并的原始事件数，持续写入时也能及时上报。
const MAX_RAW: usize = 4096;
/// 单个项目最多注册的非递归监听目录数，防止极端超深目录耗尽系统句柄。
const MAX_WATCHED_DIRS: usize = 4096;

/// 一次上报：改动的文件（相对路径）和规章目录是否有变化。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WatchBatch {
    pub paths: Vec<String>,
    pub rules_touched: bool,
}

/// 判断相对目录是否应当挂载非递归监听：
/// 放行项目根目录、`.imates` 与 `.imates/rules`（用于感知外部规章改动），跳过 `node_modules`、`target`、`.git` 等忽略子树。
fn should_watch_rel_dir(rel: &str) -> bool {
    if rel.is_empty() || rel == ".imates" || rel == ".imates/rules" || rel.starts_with(".imates/rules/") {
        return true;
    }
    !rel.split('/').any(crate::files::is_ignored)
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_dir() && !meta.file_type().is_symlink())
        .unwrap_or(false)
}

/// 从 `start` 起按广度优先收集尚未注册的非忽略目录，批量挂载 `NonRecursive` 监听；
/// 若 `collect_existing_files` 为真（运行期新建目录），在监听提交后再补扫一次目录内已落盘文件，消除“建目录+写文件”微秒竞态。
fn attach_non_recursive_dirs(
    root: &Path,
    starts: &[PathBuf],
    watcher: &mut RecommendedWatcher,
    watched_dirs: &mut BTreeSet<PathBuf>,
    watched_count: &AtomicUsize,
    require_root: bool,
    collect_existing_files: bool,
    discovered_files: &mut Vec<PathBuf>,
) -> AppResult<()> {
    let mut pending_starts: Vec<PathBuf> = starts.to_vec();
    loop {
        let mut queue: VecDeque<PathBuf> = pending_starts.into_iter().collect();
        let mut to_add = Vec::new();
        while let Some(dir) = queue.pop_front() {
            if watched_dirs.len() + to_add.len() >= MAX_WATCHED_DIRS {
                break;
            }
            if !is_real_dir(&dir) {
                continue;
            }
            let rel = if dir == root {
                String::new()
            } else {
                let Some(key) = crate::files::relative_key(root, &dir) else { continue };
                key
            };
            if !should_watch_rel_dir(&rel) {
                continue;
            }
            if watched_dirs.contains(&dir) || to_add.contains(&dir) {
                continue;
            }
            to_add.push(dir.clone());
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if let Ok(ft) = entry.file_type() {
                        if !ft.is_symlink() && ft.is_dir() {
                            queue.push_back(entry.path());
                        }
                    }
                }
            }
        }
        if to_add.is_empty() {
            break;
        }
        let mut batch = watcher.paths_mut();
        let mut added_now = Vec::with_capacity(to_add.len());
        for dir in to_add {
            match batch.add(&dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    watched_dirs.insert(dir.clone());
                    added_now.push(dir);
                }
                Err(error) if require_root && dir == root => {
                    return Err(AppError::Invalid(format!("无法监听项目文件夹：{error}")));
                }
                Err(_) => {}
            }
        }
        batch
            .commit()
            .map_err(|error| AppError::Invalid(format!("无法提交项目目录监听：{error}")))?;
        watched_count.store(watched_dirs.len(), Ordering::Relaxed);

        if !collect_existing_files || added_now.is_empty() {
            break;
        }
        let mut next_round = Vec::new();
        for dir in &added_now {
            let Ok(entries) = std::fs::read_dir(dir) else { continue };
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else { continue };
                if ft.is_symlink() {
                    continue;
                }
                let path = entry.path();
                if ft.is_dir() {
                    if !watched_dirs.contains(&path) {
                        next_round.push(path);
                    }
                } else {
                    discovered_files.push(path);
                }
            }
        }
        if next_round.is_empty() {
            break;
        }
        pending_starts = next_round;
    }
    Ok(())
}

/// 把原始路径归成相对路径，去重排序，并丢掉忽略目录。监听不判断是谁改的。
pub fn classify(folder: &Path, raw: &[PathBuf]) -> WatchBatch {
    let mut paths = BTreeSet::new();
    let mut rules_touched = false;
    for path in raw {
        let Some(key) = crate::files::relative_key(folder, path) else { continue };
        if key == ".imates/rules" || key.starts_with(".imates/rules/") {
            rules_touched = true;
            continue;
        }
        if key.split('/').any(crate::files::is_ignored) {
            continue;
        }
        // 目录本身的创建/元数据事件不加入变更文件列表，仅用于触发子目录动态挂载监听。
        if is_real_dir(path) {
            continue;
        }
        paths.insert(key);
    }
    WatchBatch { paths: paths.into_iter().collect(), rules_touched }
}

struct Entry {
    folder: PathBuf,
    _watcher: Arc<Mutex<RecommendedWatcher>>,
    #[cfg_attr(not(test), allow(dead_code))]
    watched_count: Arc<AtomicUsize>,
    changed: BTreeSet<String>,
}

/// 每个项目最多一个监听器。高亮集合只存在内存里。
#[derive(Default)]
pub struct WatchHub {
    entries: Arc<Mutex<HashMap<String, Entry>>>,
}

impl WatchHub {
    fn lock(&self) -> AppResult<MutexGuard<'_, HashMap<String, Entry>>> {
        self.entries.lock().map_err(|_| AppError::Invalid("文件监听状态不可用，请重启应用".into()))
    }

    pub fn ensure(&self, project_id: &str, folder: &Path, on_batch: impl Fn(WatchBatch) + Send + 'static) -> AppResult<bool> {
        // 用规范化后的路径监听，事件里的路径才能和它对上（macOS 的 /private、Windows 的 \\?\）。
        let folder = folder.canonicalize().map_err(|_| AppError::Invalid("项目目录不存在或无法读取".into()))?;
        let mut entries = self.lock()?;
        if entries.get(project_id).is_some_and(|entry| entry.folder == folder) {
            return Ok(false);
        }
        let (tx, rx) = mpsc::channel::<PathBuf>();
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
            let Ok(event) = result else { return };
            if matches!(event.kind, notify::EventKind::Access(_)) {
                return;
            }
            for path in event.paths {
                let _ = tx.send(path);
            }
        })
        .map_err(|error| AppError::Invalid(format!("无法监听项目文件夹：{error}")))?;
        let mut watched_dirs = BTreeSet::new();
        let watched_count = Arc::new(AtomicUsize::new(0));
        let mut initial_unused = Vec::new();
        attach_non_recursive_dirs(
            &folder,
            std::slice::from_ref(&folder),
            &mut watcher,
            &mut watched_dirs,
            &watched_count,
            true,
            false,
            &mut initial_unused,
        )?;
        let watcher = Arc::new(Mutex::new(watcher));
        let weak_watcher = Arc::downgrade(&watcher);
        let worker_count = watched_count.clone();
        let shared = self.entries.clone();
        let id = project_id.to_string();
        let root = folder.clone();
        std::thread::Builder::new()
            .name("imates-fs-watch".into())
            .spawn(move || {
                // Entry 移除后强引用归零，底层 watcher 释放并关闭发送端，循环自然结束。
                while let Ok(first) = rx.recv() {
                    let mut raw = vec![first];
                    while raw.len() < MAX_RAW {
                        match rx.recv_timeout(DEBOUNCE) {
                            Ok(next) => raw.push(next),
                            Err(_) => break,
                        }
                    }
                    let candidate_dirs: Vec<PathBuf> = raw
                        .iter()
                        .filter(|p| !watched_dirs.contains(*p) && is_real_dir(p))
                        .cloned()
                        .collect();
                    if !candidate_dirs.is_empty() {
                        if let Some(strong) = weak_watcher.upgrade() {
                            if let Ok(mut guard) = strong.lock() {
                                let mut discovered = Vec::new();
                                let _ = attach_non_recursive_dirs(
                                    &root,
                                    &candidate_dirs,
                                    &mut guard,
                                    &mut watched_dirs,
                                    &worker_count,
                                    false,
                                    true,
                                    &mut discovered,
                                );
                                raw.extend(discovered);
                            }
                        }
                    }
                    let batch = classify(&root, &raw);
                    if batch.paths.is_empty() && !batch.rules_touched {
                        continue;
                    }
                    {
                        let Ok(mut entries) = shared.lock() else { break };
                        match entries.get_mut(&id) {
                            Some(entry) if entry.folder == root => entry.changed.extend(batch.paths.iter().cloned()),
                            _ => break,
                        }
                    }
                    on_batch(batch);
                }
            })
            .map_err(|error| AppError::Invalid(format!("无法启动文件监听线程：{error}")))?;
        // 线程要拿到同一把锁才能记录，所以一定晚于这次插入。
        entries.insert(
            project_id.to_string(),
            Entry { folder, _watcher: watcher, watched_count, changed: BTreeSet::new() },
        );
        Ok(true)
    }

    pub fn remove(&self, project_id: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(project_id);
        }
    }

    pub fn changed(&self, project_id: &str) -> Vec<String> {
        self.entries
            .lock()
            .ok()
            .and_then(|entries| entries.get(project_id).map(|entry| entry.changed.iter().cloned().collect()))
            .unwrap_or_default()
    }

    pub fn reset_changed(&self, project_id: &str) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(entry) = entries.get_mut(project_id) {
                entry.changed.clear();
            }
        }
    }

    pub fn remove_changed(&self, project_id: &str, relative_path: &str) -> Vec<String> {
        let normalized = relative_path.trim().replace('\\', "/");
        let clean = normalized.trim_start_matches("./");
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(entry) = entries.get_mut(project_id) {
                entry.changed.remove(clean);
                return entry.changed.iter().cloned().collect();
            }
        }
        Vec::new()
    }

    #[cfg(test)]
    pub fn watched_dir_count(&self, project_id: &str) -> usize {
        self.entries
            .lock()
            .ok()
            .and_then(|entries| entries.get(project_id).map(|entry| entry.watched_count.load(Ordering::Relaxed)))
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn classify_drops_ignored_directories_and_flags_rule_changes() {
        let root = std::path::Path::new("/项目");
        let raw = vec![
            root.join("src").join("main.rs"),
            root.join("src").join("main.rs"),
            root.join("node_modules").join("x.js"),
            root.join(".git").join("index"),
            root.join(".imates").join("rules").join("协作规范.md"),
            root.join("README.md"),
            std::path::PathBuf::from("/别处/a.txt"),
        ];
        let batch = classify(root, &raw);
        assert_eq!(batch.paths, ["README.md", "src/main.rs"]);
        assert!(batch.rules_touched);
        let quiet = classify(root, &[root.join(".imates").join("其他.json"), root.join("target").join("debug")]);
        assert!(quiet.paths.is_empty());
        assert!(!quiet.rules_touched);
    }

    fn wait_for(rx: &mpsc::Receiver<WatchBatch>, mut done: impl FnMut(&WatchBatch) -> bool) -> WatchBatch {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = WatchBatch::default();
        while Instant::now() < deadline && !done(&seen) {
            if let Ok(batch) = rx.recv_timeout(Duration::from_millis(500)) {
                seen.paths.extend(batch.paths);
                seen.rules_touched |= batch.rules_touched;
            }
        }
        seen
    }

    #[test]
    fn hub_reports_changes_once_per_project_and_tracks_the_changed_set() {
        let dir = tempfile::tempdir().unwrap();
        let hub = WatchHub::default();
        let (tx, rx) = mpsc::channel();
        assert!(hub.ensure("甲", dir.path(), move |batch| { let _ = tx.send(batch); }).unwrap());
        assert!(!hub.ensure("甲", dir.path(), |_| {}).unwrap(), "同一目录不应重复监听");
        std::fs::write(dir.path().join("a.txt"), "1").unwrap();
        let seen = wait_for(&rx, |batch| batch.paths.iter().any(|path| path == "a.txt"));
        assert!(seen.paths.iter().any(|path| path == "a.txt"), "没有收到 a.txt 的变化");
        assert_eq!(hub.changed("甲"), ["a.txt"]);
        hub.reset_changed("甲");
        assert!(hub.changed("甲").is_empty());

        std::fs::create_dir_all(dir.path().join(".imates").join("rules")).unwrap();
        std::fs::write(dir.path().join(".imates").join("rules").join("协作规范.md"), "x").unwrap();
        let seen = wait_for(&rx, |batch| batch.rules_touched);
        assert!(seen.rules_touched, "规章目录的变化没有上报");
        assert!(hub.changed("甲").is_empty(), "规章文件不进入文件高亮");

        hub.remove("甲");
        assert!(hub.changed("甲").is_empty());
        assert!(hub.ensure("乙", &dir.path().join("不存在"), |_| {}).is_err());
    }

    #[test]
    fn hub_skips_ignored_subtrees_and_dynamically_watches_new_subdirectories() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/pkg_a/deep")).unwrap();
        std::fs::write(dir.path().join("node_modules/pkg_a/deep/index.js"), "module.exports = 1;").unwrap();
        std::fs::create_dir_all(dir.path().join("target/debug/deps")).unwrap();
        std::fs::write(dir.path().join("target/debug/deps/a.d"), "dep").unwrap();
        std::fs::create_dir_all(dir.path().join(".git/objects/aa")).unwrap();
        std::fs::write(dir.path().join(".git/objects/aa/bb"), "blob").unwrap();
        std::fs::create_dir_all(dir.path().join("src/existing")).unwrap();
        std::fs::write(dir.path().join("src/existing/lib.rs"), "pub fn a() {}").unwrap();

        let hub = WatchHub::default();
        let (tx, rx) = mpsc::channel();
        assert!(hub.ensure("精简监听", dir.path(), move |batch| {
            let _ = tx.send(batch);
        }).unwrap());

        // 只监听根目录、src、src/existing，完全不向 OS 注册 node_modules / target / .git 子树。
        assert_eq!(hub.watched_dir_count("精简监听"), 3);

        // 动态创建忽略目录与业务子目录：忽略目录不挂监听，新建多级业务目录自动挂监听并捕获文件写入。
        std::fs::create_dir_all(dir.path().join("node_modules/pkg_b/nested")).unwrap();
        std::fs::write(dir.path().join("node_modules/pkg_b/nested/main.js"), "console.log(1);").unwrap();
        std::fs::create_dir_all(dir.path().join("src/new_mod/sub")).unwrap();
        std::fs::write(dir.path().join("src/new_mod/sub/mod.rs"), "pub mod sub;").unwrap();

        let seen = wait_for(&rx, |batch| batch.paths.iter().any(|p| p == "src/new_mod/sub/mod.rs"));
        assert!(seen.paths.iter().any(|p| p == "src/new_mod/sub/mod.rs"));
        assert!(!seen.paths.iter().any(|p| p.starts_with("node_modules/")));
        assert_eq!(hub.watched_dir_count("精简监听"), 5);
    }
}
