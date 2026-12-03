use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::error::{AppError, AppResult};

/// 一个已知 CLI：内部标识、界面名称和可执行文件名。
pub struct CliSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub binary: &'static str,
}

/// 顺序即界面上的排列顺序，也是内置助理选默认 CLI 的优先顺序。
pub const KNOWN_CLIS: [CliSpec; 6] = [
    CliSpec { id: "claude", label: "Claude Code", binary: "claude" },
    CliSpec { id: "codex", label: "Codex", binary: "codex" },
    CliSpec { id: "grok", label: "Grok", binary: "grok" },
    CliSpec { id: "dsh", label: "DeepSeek Harness", binary: "dsh" },
    CliSpec { id: "pi", label: "Pi", binary: "pi" },
    CliSpec { id: "antigravity", label: "Antigravity", binary: "agy" },
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvironmentSource {
    Process,
    LoginShell,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliEnvironment {
    pub path: OsString,
    pub source: EnvironmentSource,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CliInfo {
    pub id: String,
    pub label: String,
    pub installed: bool,
    pub supported: bool,
    pub path: Option<String>,
    pub version: Option<String>,
}

/// 同时供适配器构造命令与 runner 启动进程使用的解析结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedCli {
    pub info: CliInfo,
    pub program: PathBuf,
    pub path_env: OsString,
    pub environment_source: EnvironmentSource,
}

pub fn is_known(id: &str) -> bool {
    KNOWN_CLIS.iter().any(|spec| spec.id == id)
}

pub fn is_supported(id: &str) -> bool {
    matches!(id, "claude" | "codex" | "grok" | "dsh" | "pi" | "antigravity")
}

/// 应用管理里手动指定的 CLI 程序路径。进程内共享，保存配置和启动时写入。
static PATH_OVERRIDES: Mutex<Vec<(String, PathBuf)>> = Mutex::new(Vec::new());

const RESOLVE_CACHE_TTL: Duration = Duration::from_secs(60);

struct CachedCli {
    at: Instant,
    override_path: Option<PathBuf>,
    resolved: ResolvedCli,
}

struct CachedDetectAll {
    at: Instant,
    overrides: Vec<(String, PathBuf)>,
    items: Vec<CliInfo>,
}

static RESOLVED_CACHE: OnceLock<Mutex<HashMap<String, CachedCli>>> = OnceLock::new();
static DETECT_ALL_CACHE: OnceLock<Mutex<Option<CachedDetectAll>>> = OnceLock::new();
/// 探测过程互斥锁（Single-Flight）：避免并发 `list_clis` / `list_cli_configs` 同时派生两轮子进程。
static DETECT_ALL_INFLIGHT: OnceLock<Mutex<()>> = OnceLock::new();

fn resolve_cache() -> &'static Mutex<HashMap<String, CachedCli>> {
    RESOLVED_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn detect_all_cache() -> &'static Mutex<Option<CachedDetectAll>> {
    DETECT_ALL_CACHE.get_or_init(|| Mutex::new(None))
}

fn detect_all_inflight() -> &'static Mutex<()> {
    DETECT_ALL_INFLIGHT.get_or_init(|| Mutex::new(()))
}

/// 清空进程内 CLI 解析与全量快照缓存（用于应用管理手动刷新或单元测试隔离）。
pub fn clear_cache() {
    resolve_cache().lock().unwrap_or_else(|p| p.into_inner()).clear();
    *detect_all_cache().lock().unwrap_or_else(|p| p.into_inner()) = None;
}

fn invalidate_cached(id: &str) {
    resolve_cache().lock().unwrap_or_else(|p| p.into_inner()).remove(id);
    *detect_all_cache().lock().unwrap_or_else(|p| p.into_inner()) = None;
}

/// 设置或清除（传 `None`）某个 CLI 的手动路径。
pub fn set_path_override(id: &str, path: Option<PathBuf>) {
    let mut overrides = PATH_OVERRIDES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    overrides.retain(|(key, _)| key != id);
    if let Some(path) = path { overrides.push((id.to_string(), path)); }
    drop(overrides);
    invalidate_cached(id);
}

/// 测试里会改动 pi 手动路径的用例共用这把锁，避免并行时互相覆盖。
#[cfg(test)]
pub(crate) static PI_OVERRIDE_TEST_LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn path_override(id: &str) -> Option<PathBuf> {
    PATH_OVERRIDES.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
        .iter().find(|(key, _)| key == id).map(|(_, path)| path.clone())
}

/// 用手动指定的程序构造解析结果。PATH 前面补上程序所在目录，让 npm 垫片能找到同目录的 node。
fn resolved_from_override(id: &str, program: PathBuf, process_path: Option<OsString>) -> Option<ResolvedCli> {
    let spec = KNOWN_CLIS.iter().find(|spec| spec.id == id)?;
    if !program.is_absolute() || !program.is_file() { return None; }
    let mut dirs: Vec<PathBuf> = program.parent().map(|parent| vec![parent.to_path_buf()]).unwrap_or_default();
    if let Some(path) = &process_path { dirs.extend(std::env::split_paths(path)); }
    let path_env = std::env::join_paths(dirs).ok()?;
    Some(ResolvedCli {
        info: CliInfo {
            id: spec.id.to_string(),
            label: spec.label.to_string(),
            installed: true,
            supported: is_supported(spec.id),
            path: Some(program.to_string_lossy().into_owned()),
            version: None,
        },
        program,
        path_env,
        environment_source: EnvironmentSource::Process,
    })
}

/// 从 `--version` 输出里取出第一个以数字开头且含点的版本词。
pub fn parse_version(output: &str) -> Option<String> {
    output
        .split_whitespace()
        .map(|token| {
            token
                .trim_start_matches('v')
                .trim_end_matches([',', ';', ')'])
        })
        .find(|token| {
            token.contains('.') && token.chars().next().is_some_and(|c| c.is_ascii_digit())
        })
        .map(str::to_string)
}

/// 用进程 PATH；缺失时使用调用方提供的有界登录 shell 结果。
#[cfg(test)]
pub fn resolve_environment_with(
    process_path: Option<OsString>,
    login_shell: impl FnOnce(Duration) -> Option<OsString>,
) -> Option<CliEnvironment> {
    if let Some(path) = process_path.filter(|path| !path.is_empty()) {
        return Some(CliEnvironment { path, source: EnvironmentSource::Process });
    }
    login_shell(Duration::from_secs(3))
        .filter(|path| !path.is_empty())
        .map(|path| CliEnvironment { path, source: EnvironmentSource::LoginShell })
}

/// 输出写到私有临时文件，避免后代持有管道导致 reader 无界等待。
pub(crate) fn probe_output(mut command: Command, timeout: Duration) -> Option<String> {
    use std::fs::OpenOptions;
    use std::io::{Seek, SeekFrom};
    let path = std::env::temp_dir().join(format!("imates-probe-{}", uuid::Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.create_new(true).read(true).write(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
    let mut file = options.open(&path).ok()?;
    let result = (|| {
        command.stdin(Stdio::null()).stdout(file.try_clone().ok()?).stderr(Stdio::null());
        #[cfg(unix)]
        { use std::os::unix::process::CommandExt; command.process_group(0); }
        #[cfg(windows)]
        { use std::os::windows::process::CommandExt; command.creation_flags(0x0800_0000); }
        let mut child = command.spawn().ok()?;
        let started = Instant::now();
        let success = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.success(),
                Ok(None) if started.elapsed() < timeout => thread::sleep(Duration::from_millis(10)),
                _ => { let _ = child.kill(); let _ = child.wait(); break false; }
            }
        };
        #[cfg(unix)]
        unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL); }
        if !success { return None; }
        file.seek(SeekFrom::Start(0)).ok()?;
        let mut text = String::new();
        file.by_ref().take(64 * 1024).read_to_string(&mut text).ok()?;
        Some(text)
    })();
    drop(file);
    let _ = std::fs::remove_file(path);
    result
}

fn login_shell_path(timeout: Duration) -> Option<OsString> {
    #[cfg(windows)]
    { let _ = timeout; None }
    #[cfg(not(windows))]
    {
        let shell = std::env::var_os("SHELL").map(PathBuf::from)
            .filter(|path| path.is_absolute()).unwrap_or_else(|| "/bin/sh".into());
        let mut command = Command::new(shell);
        command.args(["-l", "-c", "printf '\\n__IMATES_PATH__%s\\n' \"$PATH\""]);
        let output = probe_output(command, timeout)?;
        let (_, path) = output.rsplit_once("__IMATES_PATH__")?;
        let path = path.lines().next()?.trim();
        (!path.is_empty()).then(|| OsString::from(path))
    }
}

#[cfg(not(windows))]
fn cached_login_shell_path(timeout: Duration) -> Option<OsString> {
    static CACHED_LOGIN_PATH: OnceLock<Option<OsString>> = OnceLock::new();
    CACHED_LOGIN_PATH
        .get_or_init(|| login_shell_path(timeout))
        .clone()
}

#[cfg(windows)]
fn cached_login_shell_path(_timeout: Duration) -> Option<OsString> {
    None
}

/// 返回合并了进程 PATH 与登录 Shell PATH（仅首次探测并缓存）的有效 PATH，
/// 供 Finder 启动的桌面应用在运行产物核验命令时定位 cargo / npm / python 等开发工具。
pub fn effective_shell_path() -> Option<OsString> {
    let process_path = std::env::var_os("PATH");
    #[cfg(windows)]
    {
        process_path
    }
    #[cfg(not(windows))]
    {
        let login = cached_login_shell_path(Duration::from_secs(3));
        match (process_path, login) {
            (Some(proc_p), Some(login_p)) => {
                let mut merged: Vec<PathBuf> = std::env::split_paths(&proc_p).collect();
                for entry in std::env::split_paths(&login_p) {
                    if !entry.as_os_str().is_empty() && !merged.contains(&entry) {
                        merged.push(entry);
                    }
                }
                std::env::join_paths(merged).ok().or(Some(proc_p))
            }
            (Some(proc_p), None) => Some(proc_p),
            (None, Some(login_p)) => Some(login_p),
            (None, None) => None,
        }
    }
}

fn find_in_path(binary: &str, path: &OsString) -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    which::which_in(binary, Some(path), cwd).ok()
}

fn resolve_cli_with(
    id: &str,
    path: Option<OsString>,
    find: impl FnOnce(&str, &OsString) -> Option<PathBuf>,
) -> Option<ResolvedCli> {
    let spec = KNOWN_CLIS.iter().find(|spec| spec.id == id)?;
    let path_env = path.filter(|path| !path.is_empty())?;
    let program = find(spec.binary, &path_env)?;
    if !program.is_absolute() {
        return None;
    }
    Some(ResolvedCli {
        info: CliInfo {
            id: spec.id.to_string(),
            label: spec.label.to_string(),
            installed: true,
            supported: is_supported(spec.id),
            path: Some(program.to_string_lossy().into_owned()),
            version: None,
        },
        program,
        path_env,
        environment_source: EnvironmentSource::Process,
    })
}

fn resolve_with_fallback(
    id: &str,
    process_path: Option<OsString>,
    login_shell: impl FnOnce(Duration) -> Option<OsString>,
    find: impl Fn(&str, &OsString) -> Option<PathBuf>,
) -> Option<ResolvedCli> {
    if let Some(resolved) = resolve_cli_with(id, process_path, &find) { return Some(resolved); }
    let mut resolved = resolve_cli_with(id, login_shell(Duration::from_secs(3)), find)?;
    resolved.environment_source = EnvironmentSource::LoginShell;
    Some(resolved)
}

pub fn resolve_cli(id: &str) -> AppResult<ResolvedCli> {
    let spec = KNOWN_CLIS.iter().find(|spec| spec.id == id)
        .ok_or_else(|| AppError::Invalid(format!("未知 CLI：{id}")))?;
    let current_override = path_override(id);
    {
        let cache = resolve_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = cache.get(id) {
            if entry.at.elapsed() < RESOLVE_CACHE_TTL
                && entry.override_path == current_override
                && entry.resolved.program.is_file()
            {
                return Ok(entry.resolved.clone());
            }
        }
    }
    let mut resolved = if let Some(program) = current_override.clone() {
        resolved_from_override(id, program, std::env::var_os("PATH"))
            .ok_or_else(|| AppError::Invalid(format!("手动指定的 {} 路径不可用，请在应用管理中重新指定", spec.label)))?
    } else {
        resolve_with_fallback(id, std::env::var_os("PATH"), cached_login_shell_path, find_in_path)
            .ok_or_else(|| AppError::Invalid(format!("未找到 {}，请检查 PATH 或登录 shell 启动配置", spec.label)))?
    };
    resolved.info.version = run_version(&resolved.program, &resolved.path_env);
    resolve_cache().lock().unwrap_or_else(|p| p.into_inner()).insert(
        id.to_string(),
        CachedCli { at: Instant::now(), override_path: current_override, resolved: resolved.clone() },
    );
    Ok(resolved)
}

/// 测试用的探测入口，由调用方注入路径与版本结果，按 `KNOWN_CLIS` 顺序并行取版本。
#[cfg(test)]
pub fn detect_with(
    find: impl Fn(&str) -> Option<PathBuf> + Sync,
    get_version: impl Fn(&Path) -> Option<String> + Sync,
) -> Vec<CliInfo> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = KNOWN_CLIS
            .iter()
            .map(|spec| {
                let find_ref = &find;
                let ver_ref = &get_version;
                scope.spawn(move || {
                    let path = find_ref(spec.binary);
                    let version = path.as_deref().and_then(ver_ref);
                    CliInfo {
                        id: spec.id.to_string(),
                        label: spec.label.to_string(),
                        installed: path.is_some(),
                        supported: is_supported(spec.id),
                        path: path.map(|path| path.to_string_lossy().into_owned()),
                        version,
                    }
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("CLI 探测线程异常")).collect()
    })
}

fn current_overrides_snapshot() -> Vec<(String, PathBuf)> {
    PATH_OVERRIDES.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

fn snapshot_still_valid(entry: &CachedDetectAll, current_overrides: &[(String, PathBuf)]) -> bool {
    if entry.at.elapsed() >= RESOLVE_CACHE_TTL || entry.overrides != current_overrides {
        return false;
    }
    // 已标记安装但目标可执行文件已被删除时，立即失效重探。
    entry.items.iter().all(|item| match (&item.installed, &item.path) {
        (true, Some(p)) => Path::new(p).is_file(),
        _ => true,
    })
}

/// 探测本机安装情况（命中 60 秒内存快照并合并并发请求；手动强刷请调 `detect_all_fresh`）。
pub fn detect_all() -> Vec<CliInfo> {
    let _flight = detect_all_inflight().lock().unwrap_or_else(|p| p.into_inner());
    let overrides = current_overrides_snapshot();
    {
        let cache = detect_all_cache().lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = cache.as_ref() {
            if snapshot_still_valid(entry, &overrides) {
                return entry.items.clone();
            }
        }
    }
    let items = probe_all_parallel();
    *detect_all_cache().lock().unwrap_or_else(|p| p.into_inner()) = Some(CachedDetectAll {
        at: Instant::now(),
        overrides,
        items: items.clone(),
    });
    items
}

/// 强制清空缓存并并行重探全部 CLI（用于应用管理页用户主动点击刷新）。
pub fn detect_all_fresh() -> Vec<CliInfo> {
    clear_cache();
    detect_all()
}

fn probe_all_parallel() -> Vec<CliInfo> {
    let process_path = std::env::var_os("PATH");
    let needs_fallback = KNOWN_CLIS.iter().any(|spec| {
        path_override(spec.id).is_none()
            && process_path.as_ref().and_then(|path| find_in_path(spec.binary, path)).is_none()
    });
    let fallback = needs_fallback.then(|| cached_login_shell_path(Duration::from_secs(3))).flatten();
    std::thread::scope(|scope| {
        let process_ref = &process_path;
        let fallback_ref = &fallback;
        let handles: Vec<_> = KNOWN_CLIS
            .iter()
            .map(|spec| {
                let override_path = path_override(spec.id);
                scope.spawn(move || {
                    detect_one_with(
                        spec.id,
                        override_path,
                        process_ref.clone(),
                        || resolve_with_fallback(spec.id, process_ref.clone(), |_| fallback_ref.clone(), find_in_path),
                        |resolved| run_version(&resolved.program, &resolved.path_env),
                    )
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("CLI 探测线程异常")).collect()
    })
}

/// 探测单个 CLI，规则与 `detect_all` 一致：有手动路径只看该路径，失效就报未安装（路径仍带出）。
pub fn detect_one(id: &str) -> CliInfo {
    invalidate_cached(id);
    let process_path = std::env::var_os("PATH");
    detect_one_with(
        id,
        path_override(id),
        process_path.clone(),
        || resolve_with_fallback(id, process_path, cached_login_shell_path, find_in_path),
        |resolved| run_version(&resolved.program, &resolved.path_env),
    )
}

/// 单个 CLI 的探测决策。有手动路径时只看该路径，失效就报未安装，不回退 PATH（与 `resolve_cli` 一致）。
fn detect_one_with(
    id: &str,
    override_path: Option<PathBuf>,
    process_path: Option<OsString>,
    fallback: impl FnOnce() -> Option<ResolvedCli>,
    get_version: impl Fn(&ResolvedCli) -> Option<String>,
) -> CliInfo {
    let (label, supported) = KNOWN_CLIS.iter().find(|spec| spec.id == id)
        .map(|spec| (spec.label, is_supported(spec.id))).unwrap_or((id, false));
    let resolved = match &override_path {
        Some(program) => resolved_from_override(id, program.clone(), process_path),
        None => fallback(),
    };
    match resolved {
        Some(resolved) => { let version = get_version(&resolved); CliInfo { version, ..resolved.info } }
        None => CliInfo {
            id: id.into(), label: label.into(), installed: false, supported,
            path: override_path.map(|path| path.to_string_lossy().into_owned()), version: None,
        },
    }
}

/// 取版本号时实际启动的程序。`.cmd` 启动器先解析成真实入口，不经过 cmd.exe；解析不了就不取版本。
fn version_command(program: &Path, path_env: &OsString) -> Option<(PathBuf, Vec<String>)> {
    crate::runner::platform::resolve_program(program, &["--version".to_string()], Some(path_env.as_os_str())).ok()
}

fn run_version(program: &Path, path_env: &OsString) -> Option<String> {
    let (program, args) = version_command(program, path_env)?;
    let mut command = Command::new(program);
    command.args(args).env("PATH", path_env);
    parse_version(&probe_output(command, Duration::from_secs(3))?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_handles_real_outputs() {
        assert_eq!(
            parse_version("grok 1.0.77 (50ca579fa996)").as_deref(),
            Some("1.0.77")
        );
        assert_eq!(
            parse_version("2.1.319 (Claude Code)").as_deref(),
            Some("2.1.319")
        );
        assert_eq!(
            parse_version("codex-cli 0.167.0").as_deref(),
            Some("0.167.0")
        );
        assert_eq!(parse_version("0.2.2-rc.1\n").as_deref(), Some("0.2.2-rc.1"));
        assert_eq!(parse_version("tool v1.2.3,").as_deref(), Some("1.2.3"));
    }

    #[test]
    fn parse_version_returns_none_without_version() {
        assert_eq!(parse_version("command not found"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn is_known_matches_the_six_ids() {
        for id in ["claude", "codex", "grok", "dsh", "pi", "antigravity"] {
            assert!(is_known(id), "{id} 应当是已知 CLI");
        }
        assert!(!is_known("gemini"));
        assert!(!is_known(""));
    }

    #[test]
    fn detect_with_reports_installed_and_missing() {
        let found = detect_with(
            |binary| (binary == "codex").then(|| PathBuf::from("C:/bin/codex.cmd")),
            |_path| Some("0.167.0".to_string()),
        );

        assert_eq!(found.len(), 6);
        let ids: Vec<&str> = found.iter().map(|cli| cli.id.as_str()).collect();
        assert_eq!(ids, ["claude", "codex", "grok", "dsh", "pi", "antigravity"]);

        let codex = &found[1];
        assert!(codex.installed);
        assert!(codex.supported);
        assert_eq!(codex.path.as_deref(), Some("C:/bin/codex.cmd"));
        assert_eq!(codex.version.as_deref(), Some("0.167.0"));

        let claude = &found[0];
        assert!(!claude.installed);
        assert!(claude.supported);
        assert_eq!(claude.path, None);
        assert_eq!(claude.version, None);
    }

    #[test]
    fn supported_clis_preserve_display_order_for_all_six() {
        let clis = detect_with(|_| None, |_| None);
        let ids: Vec<&str> = clis.iter().map(|cli| cli.id.as_str()).collect();
        assert_eq!(ids, ["claude", "codex", "grok", "dsh", "pi", "antigravity"]);
        assert_eq!(
            clis.iter().map(|cli| cli.supported).collect::<Vec<_>>(),
            [true, true, true, true, true, true]
        );
    }

    #[test]
    fn process_path_wins_and_login_shell_is_only_used_as_fallback() {
        let process = OsString::from("/usr/bin:/bin");
        let environment = resolve_environment_with(Some(process.clone()), |_| {
            panic!("进程 PATH 可用时不应调用登录 shell")
        })
        .unwrap();
        assert_eq!(environment.path, process);
        assert_eq!(environment.source, EnvironmentSource::Process);

        let environment = resolve_environment_with(None, |timeout| {
            assert_eq!(timeout, Duration::from_secs(3));
            Some(OsString::from("/custom/bin:/usr/bin"))
        })
        .unwrap();
        assert_eq!(environment.path, "/custom/bin:/usr/bin");
        assert_eq!(environment.source, EnvironmentSource::LoginShell);

        assert!(resolve_environment_with(Some("".into()), |_| None).is_none());
    }

    #[test]
    fn resolve_cli_uses_the_absolute_executable_from_its_path_snapshot() {
        let program = std::path::PathBuf::from(if cfg!(windows) { r"C:\custom\bin\claude" } else { "/custom/bin/claude" });
        let resolved = resolve_cli_with(
            "claude",
            Some("/custom/bin:/usr/bin".into()),
            |binary, path| {
                assert_eq!(binary, "claude");
                assert_eq!(path, "/custom/bin:/usr/bin");
                Some(program.clone())
            },
        )
        .unwrap();
        assert_eq!(resolved.program, std::path::PathBuf::from(if cfg!(windows) { r"C:\custom\bin\claude" } else { "/custom/bin/claude" }));
        assert_eq!(resolved.path_env, "/custom/bin:/usr/bin");
        assert!(resolved.program.is_absolute());
    }
    #[test]
    fn existing_but_incomplete_path_falls_back_without_changing_global_environment() {
        let resolved = resolve_with_fallback("codex", Some("/usr/bin:/bin".into()), |_| {
            Some("/custom/bin:/usr/bin".into())
        }, |binary, path| {
            assert_eq!(binary, "codex");
            (path == "/custom/bin:/usr/bin").then(|| {
                std::path::PathBuf::from(if cfg!(windows) { r"C:\custom\bin\codex" } else { "/custom/bin/codex" })
            })
        }).unwrap();
        assert_eq!(resolved.environment_source, EnvironmentSource::LoginShell);
        assert_eq!(resolved.path_env, "/custom/bin:/usr/bin");
    }

    #[test]
    #[cfg(unix)]
    fn probe_timeout_and_inherited_output_are_bounded() {
        let start = Instant::now();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 10 & wait"]);
        assert!(probe_output(command, Duration::from_millis(80)).is_none());
        assert!(start.elapsed() < Duration::from_secs(2));
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 10 & printf '0.1.2'"]);
        assert_eq!(probe_output(command, Duration::from_secs(1)).as_deref(), Some("0.1.2"));
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn version_probe_resolves_cmd_shims_instead_of_skipping_them() {
        let dir = tempfile::tempdir().unwrap();
        let path_env = OsString::from(dir.path());
        let plain = dir.path().join("grok.exe");
        assert_eq!(version_command(&plain, &path_env), Some((plain.clone(), vec!["--version".to_string()])));

        let node = dir.path().join("node.exe");
        let script = dir.path().join("bin.js");
        std::fs::write(&node, "").unwrap();
        std::fs::write(&script, "").unwrap();
        let shim = dir.path().join("dsh.cmd");
        std::fs::write(&shim, format!("@echo off\r\n\"{}\" \"{}\" %*\r\n", node.display(), script.display())).unwrap();
        assert_eq!(version_command(&shim, &path_env), Some((node, vec![script.to_string_lossy().into_owned(), "--version".to_string()])));

        std::fs::write(&shim, "echo 不认识的脚本").unwrap();
        assert_eq!(version_command(&shim, &path_env), None);
    }

    #[test]
    fn override_resolves_an_existing_absolute_file_and_prepends_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join(if cfg!(windows) { "claude.exe" } else { "claude" });
        std::fs::write(&program, b"").unwrap();
        let resolved = resolved_from_override("claude", program.clone(), Some("/usr/bin".into())).unwrap();
        assert!(resolved.info.installed && resolved.info.supported);
        assert_eq!(resolved.program, program);
        assert_eq!(resolved.info.path.as_deref(), Some(program.to_string_lossy().as_ref()));
        let first = std::env::split_paths(&resolved.path_env).next().unwrap();
        assert_eq!(first, dir.path());
    }

    #[test]
    fn override_rejects_relative_or_missing_files() {
        assert!(resolved_from_override("claude", PathBuf::from("claude"), None).is_none());
        let missing = std::env::temp_dir().join("imates-no-such-cli-binary");
        assert!(resolved_from_override("claude", missing, None).is_none());
        assert!(resolved_from_override("unknown", std::env::temp_dir(), None).is_none());
    }

    #[test]
    fn set_path_override_replaces_and_clears() {
        // pi 没有适配器，其他测试不会用到它的覆盖；改动它的测试共用同一把锁，避免并行时互相干扰
        let _guard = PI_OVERRIDE_TEST_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        set_path_override("pi", Some(PathBuf::from("/a")));
        set_path_override("pi", Some(PathBuf::from("/b")));
        assert_eq!(path_override("pi"), Some(PathBuf::from("/b")));
        set_path_override("pi", None);
        assert_eq!(path_override("pi"), None);
    }

    #[test]
    fn detect_one_reports_a_stale_override_as_missing_but_keeps_its_path() {
        let _guard = PI_OVERRIDE_TEST_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let missing = std::env::temp_dir().join("imates-no-such-cli-binary");
        set_path_override("pi", Some(missing.clone()));
        let info = detect_one("pi");
        set_path_override("pi", None);
        assert!(!info.installed && info.supported);
        assert_eq!(info.path.as_deref(), Some(missing.to_string_lossy().as_ref()));
        assert_eq!(info.version, None);
        assert_eq!(info.label, "Pi");
    }

    #[test]
    fn detect_one_with_a_valid_override_is_installed_at_that_path() {
        let _guard = PI_OVERRIDE_TEST_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join(if cfg!(windows) { "pi.exe" } else { "pi" });
        std::fs::write(&program, b"").unwrap();
        set_path_override("pi", Some(program.clone()));
        let info = detect_one("pi");
        set_path_override("pi", None);
        assert!(info.installed);
        assert_eq!(info.path.as_deref(), Some(program.to_string_lossy().as_ref()));
    }

    #[test]
    fn detect_with_override_uses_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join(if cfg!(windows) { "claude.exe" } else { "claude" });
        std::fs::write(&program, b"").unwrap();
        let info = detect_one_with("claude", Some(program.clone()), None,
            || panic!("有手动路径时不应回退 PATH"), |_| Some("9.9.9".into()));
        assert!(info.installed);
        assert_eq!(info.path.as_deref(), Some(program.to_string_lossy().as_ref()));
        assert_eq!(info.version.as_deref(), Some("9.9.9"));
    }

    #[test]
    fn detect_with_missing_override_reports_not_installed_without_falling_back() {
        let missing = std::env::temp_dir().join("imates-no-such-cli-binary");
        let calls = std::cell::Cell::new(0);
        let info = detect_one_with("claude", Some(missing.clone()), None, || { calls.set(calls.get() + 1); None },
            |_| panic!("路径失效时不应取版本"));
        assert!(!info.installed && info.supported);
        assert_eq!(info.path.as_deref(), Some(missing.to_string_lossy().as_ref()));
        assert_eq!(info.version, None);
        assert_eq!(calls.get(), 0, "覆盖失效时不能回退 PATH");
    }

    #[test]
    fn detect_without_override_uses_the_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("claude.exe");
        let resolved = ResolvedCli {
            info: CliInfo { id: "claude".into(), label: "Claude Code".into(), installed: true, supported: true,
                path: Some(program.to_string_lossy().into_owned()), version: None },
            program: program.clone(), path_env: OsString::new(), environment_source: EnvironmentSource::Process,
        };
        let info = detect_one_with("claude", None, None, || Some(resolved), |_| Some("1.0.0".into()));
        assert!(info.installed);
        assert_eq!(info.version.as_deref(), Some("1.0.0"));
        let none = detect_one_with("codex", None, None, || None, |_| None);
        assert!(!none.installed && none.path.is_none());
    }

    #[test]
    fn resolve_cli_cache_hits_and_invalidates_when_override_or_file_changes() {
        let _guard = PI_OVERRIDE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        clear_cache();
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("fake-pi");
        std::fs::write(&program, b"#!/bin/sh\necho 1.2.3\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        set_path_override("pi", Some(program.clone()));
        let first = resolve_cli("pi").unwrap();
        assert_eq!(first.program, program);
        assert_eq!(first.info.version.as_deref(), Some("1.2.3"));

        // 命中缓存，即便文件已写入不同版本输出也不重复跑 --version
        std::fs::write(&program, b"#!/bin/sh\necho 9.9.9\n").unwrap();
        let cached = resolve_cli("pi").unwrap();
        assert_eq!(cached.info.version.as_deref(), Some("1.2.3"));

        // 移除文件后缓存立即失效，不能把已删除的程序当作有效缓存返回
        std::fs::remove_file(&program).unwrap();
        assert!(resolve_cli("pi").is_err());

        set_path_override("pi", None);
        clear_cache();
    }

    #[test]
    fn detect_with_runs_version_probes_in_parallel_preserving_order() {
        let start = Instant::now();
        let list = detect_with(
            |binary| Some(PathBuf::from(format!("/usr/local/bin/{binary}"))),
            |path| {
                std::thread::sleep(Duration::from_millis(80));
                Some(format!("1.0.{}", path.file_name().unwrap().to_string_lossy().len()))
            },
        );
        let elapsed = start.elapsed();
        assert_eq!(
            list.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["claude", "codex", "grok", "dsh", "pi", "antigravity"]
        );
        assert!(list.iter().all(|c| c.installed && c.version.is_some()));
        // 6 个各耗时 80ms 的版本探测若串行需 >= 480ms，并行应在 300ms 内完成。
        assert!(elapsed < Duration::from_millis(300), "探测未并行，耗时 {elapsed:?}");
    }

    #[test]
    fn detect_all_snapshot_cache_hits_and_invalidates_on_clear_or_override() {
        let _guard = PI_OVERRIDE_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        clear_cache();
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("count");
        let script = dir.path().join("fake-pi");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho x >> '{}'\necho 2.0.1\n", counter.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        set_path_override("pi", Some(script.clone()));

        let first = detect_all();
        let pi_first = first.iter().find(|c| c.id == "pi").unwrap();
        assert_eq!(pi_first.version.as_deref(), Some("2.0.1"));
        let count_after_first = std::fs::read_to_string(&counter).unwrap_or_default().lines().count();
        assert_eq!(count_after_first, 1);

        // 连续第二次调用 detect_all() 必须命中快照缓存，不再重复派生子进程。
        let second = detect_all();
        let pi_second = second.iter().find(|c| c.id == "pi").unwrap();
        assert_eq!(pi_second.version.as_deref(), Some("2.0.1"));
        let count_after_second = std::fs::read_to_string(&counter).unwrap_or_default().lines().count();
        assert_eq!(count_after_second, 1, "重复 detect_all 不应再次派生 --version 子进程");

        // clear_cache 后重新探测。
        clear_cache();
        let _third = detect_all();
        let count_after_clear = std::fs::read_to_string(&counter).unwrap_or_default().lines().count();
        assert_eq!(count_after_clear, 2);

        set_path_override("pi", None);
        clear_cache();
    }
}
