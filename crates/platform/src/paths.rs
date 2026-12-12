//! 路径相关平台功能（Task 19 / P1-B）：在文件管理器中定位/打开文件与目录。
//! 跨平台：Linux 为主要开发验证平台，Windows 已实现平台集成，macOS 为实验性支持。
//!
//! - [`reveal_in_file_manager`]：单文件定位（打开所在目录，历史 API，行为不变）；
//! - [`reveal_many`]：批量定位（上游 3FUI 6.6.0 P1-B 行为参考）：Linux 下先尝试调用
//!   `org.freedesktop.FileManager1.ShowItems`（`gdbus`/`dbus-send` 子进程，文件 URI
//!   百分号编码）让文件管理器**多选高亮**；无 D-Bus / FileManager1 / 调用失败时
//!   回退为按父目录去重后打开目录（`xdg-open`/`gio open`），并返回成功/失败明细。
//!
//! Windows 通过 `ShellExecuteW` 由系统外壳打开目录；其他平台回退打开目录。

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
#[cfg_attr(not(target_os = "linux"), allow(unused_imports))]
use std::time::Duration;

/// 定位文件失败的错误（中文可读）。
#[derive(Debug, thiserror::Error)]
pub enum RevealError {
    /// 传入路径为空。
    #[error("无法定位文件：路径为空")]
    EmptyPath,
    /// 没有可用的文件管理器启动命令。
    #[error("无法打开文件管理器：未找到 {tried:?} 中的任何一个命令，请手动打开所在目录")]
    NoLauncher {
        /// 已尝试的命令名。
        tried: Vec<&'static str>,
    },
    /// 启动文件管理器失败。
    #[error("启动文件管理器失败（{program}）：{source}")]
    Spawn {
        /// 命令名。
        program: &'static str,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
}

// ---------------------------------------------------------------------------
// 批量定位（P1-B：多文件「在文件管理器中定位」）
// ---------------------------------------------------------------------------

/// 定位单个文件失败明细（批量 API 用，不 panic、不中断）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevealFailure {
    /// 相关路径（文件或目录）。
    pub path: PathBuf,
    /// 中文可读原因。
    pub error: String,
}

/// 批量定位结果汇总。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RevealOutcome {
    /// 通过 `FileManager1.ShowItems` 成功批量选中的文件（去重，保持输入顺序）。
    pub selected: Vec<PathBuf>,
    /// 回退路径实际打开成功的目录（去重，确定性顺序）。
    pub opened_dirs: Vec<PathBuf>,
    /// 失败明细（打开目录失败等）。
    pub failures: Vec<RevealFailure>,
}

impl RevealOutcome {
    /// 是否完全没有失败。
    #[must_use]
    pub fn is_success(&self) -> bool {
        self.failures.is_empty()
    }

    /// 成功处理的文件数：ShowItems 选中数；回退打开目录时按目录计（0 个文件亦算打开成功）。
    #[must_use]
    pub fn succeeded_files(&self) -> usize {
        self.selected.len()
    }

    /// 中文摘要（供日志/测试；UI 侧会拼接分类计数）。
    #[must_use]
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if !self.selected.is_empty() {
            parts.push(format!("已定位 {} 个文件", self.selected.len()));
        }
        if !self.opened_dirs.is_empty() {
            parts.push(format!("已打开 {} 个目录", self.opened_dirs.len()));
        }
        if !self.failures.is_empty() {
            let first: Vec<String> = self
                .failures
                .iter()
                .take(3)
                .map(|failure| format!("{}：{}", failure.path.display(), failure.error))
                .collect();
            parts.push(format!(
                "失败 {} 个（{}）",
                self.failures.len(),
                first.join("；")
            ));
        }
        if parts.is_empty() {
            "没有可定位的文件".to_owned()
        } else {
            parts.join("；")
        }
    }
}

/// 可注入的定位后端（单测用假实现；生产用 [`SystemRevealLauncher`]）。
pub trait RevealLauncher: Send + Sync {
    /// 尝试 `org.freedesktop.FileManager1.ShowItems` 批量选中文件。
    ///
    /// 返回 `Ok(true)` 表示成功；`Ok(false)` 表示桌面/文件管理器不支持，调用方回退；
    /// 启动失败（如命令不存在）也返回 `Ok(false)`。
    fn show_items(&self, paths: &[PathBuf]) -> std::io::Result<bool>;

    /// 回退：打开目录（不等待文件管理器退出）。
    fn open_directory(&self, directory: &Path) -> std::io::Result<()>;
}

/// 批量定位文件（生产实现：优先 D-Bus FileManager1，失败回退打开父目录）。
///
/// - 去重（同一路径只处理一次）；按父目录分组回退（同一目录只打开一次）；
/// - 不 panic、不等待文件管理器（打开目录为分离启动）；
/// - 返回成功/失败明细，供 UI 汇总通知。
#[must_use]
pub fn reveal_many(paths: &[PathBuf]) -> RevealOutcome {
    reveal_many_with(paths, &SystemRevealLauncher)
}

/// 批量定位（可注入后端，便于单测覆盖 D-Bus 成功/回退/失败分支）。
#[must_use]
pub fn reveal_many_with(paths: &[PathBuf], launcher: &dyn RevealLauncher) -> RevealOutcome {
    let unique = dedupe_paths(paths);
    if unique.is_empty() {
        return RevealOutcome::default();
    }
    match launcher.show_items(&unique) {
        Ok(true) => {
            return RevealOutcome {
                selected: unique,
                ..RevealOutcome::default()
            };
        }
        Ok(false) => {}
        Err(_) => {}
    }
    // 回退：按父目录分组去重后逐目录打开。
    let mut outcome = RevealOutcome::default();
    for directory in batch_directories(&unique) {
        match launcher.open_directory(&directory) {
            Ok(()) => outcome.opened_dirs.push(directory),
            Err(error) => outcome.failures.push(RevealFailure {
                path: directory,
                error: error.to_string(),
            }),
        }
    }
    outcome
}

/// 去重（保持首次出现顺序）。
#[must_use]
pub fn dedupe_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = std::collections::HashSet::new();
    let mut unique = Vec::with_capacity(paths.len());
    for path in paths {
        if path.as_os_str().is_empty() {
            continue;
        }
        if seen.insert(path.clone()) {
            unique.push(path.clone());
        }
    }
    unique
}

/// 按父目录分组（用于回退打开目录）：返回去重、绝对化后的目录列表。
///
/// 文件 → 父目录；目录 → 自身；无父目录的相对文件 → 当前目录。
#[must_use]
pub fn batch_directories(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut directories = BTreeSet::new();
    for path in paths {
        if path.as_os_str().is_empty() {
            continue;
        }
        let target = if path.is_dir() {
            path.clone()
        } else {
            match path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                Some(parent) => parent.to_path_buf(),
                None => PathBuf::from("."),
            }
        };
        let target = std::path::absolute(&target).unwrap_or(target);
        directories.insert(target);
    }
    directories.into_iter().collect()
}

/// `file://` URI（RFC 8089 风格）：路径先绝对化，再做百分号编码（保留 `/`）。
#[must_use]
pub fn file_uri(path: &Path) -> String {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut uri = String::from("file://");
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt;
        absolute.as_os_str().as_bytes().to_vec()
    };
    #[cfg(not(unix))]
    let bytes = absolute.to_string_lossy().into_owned().into_bytes();
    for byte in bytes {
        match byte {
            b'/' | b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                uri.push(byte as char);
            }
            other => {
                let _ = write!(uri, "%{other:02X}");
            }
        }
    }
    uri
}

/// `gdbus` 调用 `ShowItems` 的参数（GVariant 文本格式数组）。
#[must_use]
pub fn gdbus_show_items_argv(uris: &[String]) -> Vec<String> {
    let array = format!(
        "[{}]",
        uris.iter()
            .map(|uri| format!("'{uri}'"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    vec![
        "call".to_owned(),
        "--session".to_owned(),
        "--dest".to_owned(),
        "org.freedesktop.FileManager1".to_owned(),
        "--object-path".to_owned(),
        "/org/freedesktop/FileManager1".to_owned(),
        "--method".to_owned(),
        "org.freedesktop.FileManager1.ShowItems".to_owned(),
        array,
        String::new(),
    ]
}

/// `dbus-send` 调用 `ShowItems` 的参数（`array:string:...` 语法）。
#[must_use]
pub fn dbus_send_show_items_argv(uris: &[String]) -> Vec<String> {
    let array = format!(
        "array:string:{}",
        uris.iter()
            .map(|uri| format!("\"{uri}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    vec![
        "--session".to_owned(),
        "--print-reply".to_owned(),
        "--dest=org.freedesktop.FileManager1".to_owned(),
        "/org/freedesktop/FileManager1".to_owned(),
        "org.freedesktop.FileManager1.ShowItems".to_owned(),
        array,
        "string:".to_owned(),
    ]
}

/// 生产后端：优先 `gdbus` → `dbus-send` 调 FileManager1；回退打开目录。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRevealLauncher;

impl RevealLauncher for SystemRevealLauncher {
    fn show_items(&self, paths: &[PathBuf]) -> std::io::Result<bool> {
        let uris: Vec<String> = paths.iter().map(|path| file_uri(path)).collect();
        if uris.is_empty() {
            return Ok(true);
        }
        // 注意：无 D-Bus 会话/无 FileManager1 时命令会失败，这里统一视为「需回退」。
        if run_launcher_with_timeout("gdbus", &gdbus_show_items_argv(&uris)) {
            return Ok(true);
        }
        if run_launcher_with_timeout("dbus-send", &dbus_send_show_items_argv(&uris)) {
            return Ok(true);
        }
        Ok(false)
    }

    fn open_directory(&self, directory: &Path) -> std::io::Result<()> {
        open_directory(directory).map_err(|error| std::io::Error::other(error.to_string()))
    }
}

/// 运行定位命令并等待（带 3s 超时）；命令不存在/失败/超时返回 `false`。
#[cfg(target_os = "linux")]
fn run_launcher_with_timeout(program: &str, args: &[String]) -> bool {
    let Ok(mut child) = std::process::Command::new(program)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    else {
        return false;
    };
    // 有界等待，避免 D-Bus 会话异常时卡住 UI 后台线程。
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {}
            Err(_) => return false,
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// 非 Linux 平台：无 D-Bus，直接回退打开目录。
#[cfg(not(target_os = "linux"))]
fn run_launcher_with_timeout(_program: &str, _args: &[String]) -> bool {
    false
}

/// 在系统文件管理器中打开（并尽量选中）`path` 所在目录。
///
/// - 传入文件 → 打开其父目录；
/// - 传入目录 → 打开该目录；
/// - 路径不存在也允许（凭父目录定位，任务失败后常用）。
pub fn reveal_in_file_manager(path: impl AsRef<Path>) -> Result<(), RevealError> {
    let path = path.as_ref();
    if path.as_os_str().is_empty() {
        return Err(RevealError::EmptyPath);
    }
    let target = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };
    let target = std::path::absolute(&target).unwrap_or(target);
    open_directory(&target)
}

#[cfg(target_os = "linux")]
fn open_directory(directory: &Path) -> Result<(), RevealError> {
    // 优先 xdg-open；容器/精简系统没有时回退 gio open。
    let candidates: &[(&str, &[&str])] = &[("xdg-open", &[]), ("gio", &["open"])];
    let mut tried = Vec::new();
    for (program, prefix_args) in candidates {
        tried.push(*program);
        match spawn_detached(program, prefix_args, directory) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => return Err(RevealError::Spawn { program, source }),
        }
    }
    Err(RevealError::NoLauncher { tried })
}

#[cfg(windows)]
fn open_directory(directory: &Path) -> Result<(), RevealError> {
    // Windows：ShellExecuteW 交给系统外壳打开目录（不直接 spawn explorer）。
    open_with_shell(directory).map_err(|error| RevealError::Spawn {
        program: "ShellExecuteW",
        source: std::io::Error::other(error),
    })
}

/// Windows：用默认关联程序打开文件（`ShellExecuteW`，不创建控制台窗口）。
#[cfg(windows)]
pub fn open_file(path: &Path) -> Result<(), String> {
    open_with_shell(path)
}

/// Windows：`ShellExecuteW("open", path)`；文件/目录共用。
#[cfg(windows)]
fn open_with_shell(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let file: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: 两个 PCWSTR 都以 NUL 结尾且在调用期间存活；hwnd/参数/目录传空表示默认。
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 {
        Err(format!(
            "ShellExecuteW 打开失败（{}）：返回 {}",
            path.display(),
            result as isize
        ))
    } else {
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn open_directory(directory: &Path) -> Result<(), RevealError> {
    spawn_detached("xdg-open", &[], directory).map_err(|source| RevealError::Spawn {
        program: "xdg-open",
        source,
    })
}

/// 分离启动文件管理器：stdin/stdout/stderr 全部丢弃，不等待进程结束。
#[cfg(unix)]
fn spawn_detached(
    program: &'static str,
    prefix_args: &[&'static str],
    directory: &Path,
) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;

    let mut command = std::process::Command::new(program);
    command
        .args(prefix_args)
        .arg(directory)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // 新进程组：文件管理器不继承我们的进程组，避免被任务终止操作误杀。
    command.process_group(0);
    let mut child = command.spawn()?;
    // 不让文件管理器成为僵尸：交给后台线程收尸（spawn 失败也无妨）。
    let _ = std::thread::Builder::new()
        .name("ffmpegfreeui-rs-reveal-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
    Ok(())
}

#[cfg(not(unix))]
fn spawn_detached(
    program: &'static str,
    prefix_args: &[&'static str],
    directory: &Path,
) -> std::io::Result<()> {
    crate::command::new(program)
        .args(prefix_args)
        .arg(directory)
        .spawn()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffmpeg::test_support::TempDir;

    #[test]
    fn empty_path_is_rejected() {
        let err = reveal_in_file_manager("").expect_err("空路径应报错");
        assert!(matches!(err, RevealError::EmptyPath));
        assert!(err.to_string().contains("路径"));
    }

    #[test]
    fn file_resolves_to_existing_parent_without_launching() {
        let dir = TempDir::new("reveal");
        let file = dir.path().join("输出.mkv");
        std::fs::write(&file, b"x").unwrap();
        // 只校验路径推导，不真正打开文件管理器（测试环境无显示器）。
        let resolved = if file.is_dir() {
            file.clone()
        } else {
            file.parent().unwrap().to_path_buf()
        };
        assert_eq!(resolved, std::path::absolute(dir.path()).unwrap());
    }

    // ---- P1-B：批量定位（纯函数 / 注入后端） ----

    #[derive(Debug)]
    enum FakeShow {
        Ok(bool),
        Err,
    }

    #[derive(Debug)]
    struct FakeLauncher {
        show: FakeShow,
        opened: std::sync::Mutex<Vec<PathBuf>>,
        fail: std::sync::Mutex<Vec<PathBuf>>,
    }

    impl FakeLauncher {
        fn new(show: FakeShow) -> Self {
            Self {
                show,
                opened: std::sync::Mutex::new(Vec::new()),
                fail: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    impl RevealLauncher for FakeLauncher {
        fn show_items(&self, _paths: &[PathBuf]) -> std::io::Result<bool> {
            match self.show {
                FakeShow::Ok(value) => Ok(value),
                FakeShow::Err => Err(std::io::Error::other("无 D-Bus 会话")),
            }
        }

        fn open_directory(&self, directory: &Path) -> std::io::Result<()> {
            if self.fail.lock().unwrap().contains(&directory.to_path_buf()) {
                return Err(std::io::Error::other("无法打开目录"));
            }
            self.opened.lock().unwrap().push(directory.to_path_buf());
            Ok(())
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_uri_percent_encodes_reserved_and_non_ascii() {
        assert_eq!(
            file_uri(Path::new("/tmp/输出 文件.mkv")),
            "file:///tmp/%E8%BE%93%E5%87%BA%20%E6%96%87%E4%BB%B6.mkv"
        );
        assert_eq!(
            file_uri(Path::new("/tmp/a#b%c?.mkv")),
            "file:///tmp/a%23b%25c%3F.mkv"
        );
        // 保留字符与未保留字符：`/ - . _ ~` 不编码。
        assert_eq!(
            file_uri(Path::new("/tmp/plain-1_2.3~.mkv")),
            "file:///tmp/plain-1_2.3~.mkv"
        );
    }

    #[cfg(unix)]
    #[test]
    fn dedupe_and_directory_grouping() {
        let paths = vec![
            PathBuf::from("/media/a/x.mkv"),
            PathBuf::from("/media/a/y.mkv"),
            PathBuf::from("/media/b/z.mkv"),
            PathBuf::from("/media/a/x.mkv"),
        ];
        let unique = dedupe_paths(&paths);
        assert_eq!(unique.len(), 3, "重复路径只保留一次");
        let dirs = batch_directories(&unique);
        assert_eq!(
            dirs,
            vec![PathBuf::from("/media/a"), PathBuf::from("/media/b")],
            "同一父目录只回退打开一次，且顺序确定"
        );
        assert!(dedupe_paths(&[PathBuf::new()]).is_empty(), "空路径被忽略");
        assert!(batch_directories(&[]).is_empty());
    }

    #[test]
    fn dbus_argv_contains_file_uris() {
        let uris = vec![
            "file:///tmp/a.mkv".to_owned(),
            "file:///tmp/b%20%E6%96%87%E4%BB%B6.mkv".to_owned(),
        ];
        let gdbus = gdbus_show_items_argv(&uris);
        assert_eq!(gdbus[0], "call");
        assert!(gdbus
            .iter()
            .any(|arg| arg == "org.freedesktop.FileManager1"));
        let array = &gdbus[8];
        assert!(array.starts_with('[') && array.ends_with(']'));
        assert!(array.contains("file:///tmp/a.mkv"));
        assert!(array.contains("file:///tmp/b%20%E6%96%87%E4%BB%B6.mkv"));
        assert_eq!(gdbus[9], "", "startup id 为空字符串");

        let dbus_send = dbus_send_show_items_argv(&uris);
        assert!(dbus_send
            .iter()
            .any(|arg| arg == "--dest=org.freedesktop.FileManager1"));
        let array = dbus_send
            .iter()
            .find(|arg| arg.starts_with("array:string:"))
            .expect("dbus-send 应包含 array:string: 参数");
        assert!(array.contains("\"file:///tmp/a.mkv\""));
        assert!(dbus_send.iter().any(|arg| arg == "string:"));
    }

    #[test]
    fn reveal_many_prefers_show_items() {
        let launcher = FakeLauncher::new(FakeShow::Ok(true));
        let paths = vec![
            PathBuf::from("/media/a/x.mkv"),
            PathBuf::from("/media/a/y.mkv"),
        ];
        let outcome = reveal_many_with(&paths, &launcher);
        assert_eq!(outcome.selected, paths, "ShowItems 成功时直接批量选中");
        assert!(outcome.opened_dirs.is_empty());
        assert!(outcome.failures.is_empty());
        assert!(outcome.is_success());
        assert!(outcome.summary().contains("已定位 2 个文件"));
    }

    #[cfg(unix)]
    #[test]
    fn reveal_many_falls_back_to_grouped_directories() {
        let launcher = FakeLauncher::new(FakeShow::Ok(false));
        let paths = vec![
            PathBuf::from("/media/a/x.mkv"),
            PathBuf::from("/media/a/y.mkv"),
            PathBuf::from("/media/b/z.mkv"),
        ];
        let outcome = reveal_many_with(&paths, &launcher);
        assert!(outcome.selected.is_empty());
        assert_eq!(
            outcome.opened_dirs,
            vec![PathBuf::from("/media/a"), PathBuf::from("/media/b")]
        );
        assert_eq!(launcher.opened.lock().unwrap().len(), 2);
        assert!(outcome.is_success());
        assert!(outcome.summary().contains("已打开 2 个目录"));
    }

    #[cfg(unix)]
    #[test]
    fn reveal_many_falls_back_on_show_items_error_and_reports_failures() {
        let launcher = FakeLauncher::new(FakeShow::Err);
        launcher
            .fail
            .lock()
            .unwrap()
            .push(PathBuf::from("/media/b"));
        let paths = vec![
            PathBuf::from("/media/a/x.mkv"),
            PathBuf::from("/media/b/z.mkv"),
        ];
        let outcome = reveal_many_with(&paths, &launcher);
        assert_eq!(outcome.opened_dirs, vec![PathBuf::from("/media/a")]);
        assert_eq!(outcome.failures.len(), 1, "打开失败的目录进入失败明细");
        assert_eq!(outcome.failures[0].path, PathBuf::from("/media/b"));
        assert!(!outcome.is_success());
        assert!(outcome.summary().contains("失败 1 个"));
    }

    #[test]
    fn reveal_many_empty_input_is_noop() {
        let launcher = FakeLauncher::new(FakeShow::Err);
        assert_eq!(reveal_many_with(&[], &launcher), RevealOutcome::default());
    }

    /// 真实回退冒烟（手动运行）：把 PATH 临时换成只含假 `xdg-open` 的目录（无 gdbus/dbus-send/gio），
    /// 验证无 D-Bus/FileManager1 时 `reveal_many` 回退为按目录打开且不 panic。
    /// 运行：`--ignored reveal_many_real_fallback_without_launchers --nocapture`。
    #[test]
    #[ignore = "改进程 PATH；手动运行验证无 D-Bus 回退"]
    fn reveal_many_real_fallback_without_launchers() {
        struct PathGuard(String);
        impl Drop for PathGuard {
            fn drop(&mut self) {
                std::env::set_var("PATH", &self.0);
            }
        }
        let dir = TempDir::new("reveal-fallback");
        let first = dir.path().join("输出 一.mkv");
        let second = dir.path().join("输出 二.mkv");
        std::fs::write(&first, b"x").unwrap();
        std::fs::write(&second, b"x").unwrap();
        let bin = dir.path().join("fake-bin");
        std::fs::create_dir_all(&bin).unwrap();
        let marker = dir.path().join("opened-dirs.txt");
        let script = bin.join("xdg-open");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho \"$1\" >> {:?}\nexit 0\n", marker),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let old_path = std::env::var("PATH").unwrap_or_default();
        let _guard = PathGuard(old_path);
        std::env::set_var("PATH", &bin);
        let outcome = reveal_many(&[first, second]);
        eprintln!("[real reveal_many fallback] {outcome:?}");
        assert!(
            !outcome.opened_dirs.is_empty(),
            "无 gdbus/dbus-send 时应回退打开目录：{outcome:?}"
        );
        assert!(
            outcome.selected.is_empty(),
            "无 D-Bus 时不应有 ShowItems 选中"
        );
        // spawn_detached 是分离启动：等假 xdg-open 脚本落盘（≤2s）。
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut opened = String::new();
        while std::time::Instant::now() < deadline {
            opened = std::fs::read_to_string(&marker).unwrap_or_default();
            if opened.contains("reveal-fallback") {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            opened.contains("reveal-fallback"),
            "假 xdg-open 应收到目录参数，实际：{opened:?}"
        );
    }

    /// 真实桌面冒烟（手动运行）：`--ignored reveal_many_real_filemanager1`。
    /// 会在文件管理器中多选高亮两个临时文件；无 FileManager1/无 D-Bus 时回退打开目录。
    #[test]
    #[ignore = "真实桌面：会打开文件管理器；手动运行验证 FileManager1 路径"]
    fn reveal_many_real_filemanager1() {
        let dir = TempDir::new("reveal-many-real");
        let first = dir.path().join("输出 一.mkv");
        let second = dir.path().join("输出 二.mkv");
        std::fs::write(&first, b"x").unwrap();
        std::fs::write(&second, b"x").unwrap();
        let outcome = reveal_many(&[first, second]);
        eprintln!("[real reveal_many] {outcome:?}");
        assert!(
            !outcome.selected.is_empty() || !outcome.opened_dirs.is_empty(),
            "真实桌面应至少成功选中或回退打开目录：{outcome:?}"
        );
    }
}
