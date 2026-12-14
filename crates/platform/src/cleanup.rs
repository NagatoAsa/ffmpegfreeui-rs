//! 临时产物 RAII 清理。
//!
//! 队列任务会生成帧服务器脚本(`.avs`/`.vpy`)、二压 passlog（`ffmpeg2pass-0.log`、
//! `.log.mbtree` 前缀族）、concat 清单、VMAF/PSNR/SSIM 统计文件、临时图/字幕等。
//! [`TempArtifacts`] 按「显式登记」清理，任务结束（含错误/ panic 展开）时 `Drop` 自动删除。
//!
//! ## 便携化：运行时临时文件只落 `<数据目录>/tmp`
//!
//! 便携版要求「运行时产生的文件全部在软件目录下」：本模块的默认临时目录由
//! [`runtime_temp_dir`] 提供（`core::settings::runtime_tmp_dir()` = `<数据目录>/tmp`），
//! **不再使用系统临时目录**（Windows `%TEMP%`、`/tmp`）。旧版本残留在系统临时目录里的
//! `ffmpegfreeui-rs*` 条目由 [`purge_legacy_system_temp`] / 启动清理（`DataPaths::ensure_dirs`
//! → `core::portable_temp::purge_at_startup`）删除。
//!
//! ## 队列引擎的清理边界（含 passlog 决策）
//!
//! - **帧服务器脚本**：core 队列引擎在任务开始时生成并登记到自己的 `TempCleanup`，
//!   任务结束（成功/失败/停止）时删除；退出 `Detach` 时保留（运行中进程仍可能使用），
//!   下次启动恢复时按「内容与模板渲染一致」清理残留（见 `core::command::frameserver`）。
//! - **二压 passlog 不清理**：3FUI 生成 `3fui-v6-passlog-*` 后**从不删除**（
//!   `预设命令行核心_v6.vb:298-304` 只生成路径，任务结束/移除/退出均无删除逻辑）。
//!   本项目的队列引擎因此也**不**登记 passlog，保持与上游一致，并避免误删复用输入词干
//!   的文件族；这是有意差异（相对本模块早期「Rust 版会清理 passlog」的说法），
//!   调用方如确需清理，可显式 [`TempArtifacts::register_prefix`] 登记前缀（本类型支持）。
//! - 只有显式登记的文件/目录/前缀匹配项会被删除；拒绝删除根目录、单级相对路径等
//!   危险目标（记录到 [`CleanupReport::failed`]，绝不 panic）。

use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_core::portable_temp::{self, TempPurgeReport};

/// 运行时临时根目录：`<数据目录>/tmp`（便携化；绝不用系统临时目录）。
///
/// 取 `core::settings::runtime_tmp_dir()`：app 可用
/// `core::settings::set_runtime_tmp_dir(paths.tmp_dir.clone())` 注入 `--data-dir` 结果；
/// 未注入时按「可执行文件目录/data」推导。
pub fn runtime_temp_dir() -> PathBuf {
    ffmpegfreeui_rs_core::settings::runtime_tmp_dir()
}

/// 清理旧版本残留在**系统临时目录**里的 `ffmpegfreeui-rs*` 条目。
///
/// 只删除文件名以 `ffmpegfreeui-rs` 开头、且年龄超过
/// `core::portable_temp::LEGACY_TEMP_MIN_AGE`（24h）的一级条目（目录递归删除的是本程序
/// 自己的目录），其它用户文件一律不碰；刚写入的条目保留——升级后仍在运行的旧实例可能
/// 还在用它们。**Unix socket 一律不删**：Linux 单实例锁
/// `/tmp/ffmpegfreeui-rs-<uid>.sock` 与本前缀相同，删掉会导致双主实例。
/// 失败只进报告，不 panic、不阻塞启动。
///
/// 通常不需要显式调用：`DataPaths::ensure_dirs()` 已通过
/// `core::portable_temp::purge_at_startup` 在启动时执行一次（每进程一次）。
pub fn purge_legacy_system_temp() -> TempPurgeReport {
    portable_temp::purge_legacy_temp_in(&std::env::temp_dir())
}

/// 清理结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupReport {
    /// 成功删除的条目数。
    pub removed: usize,
    /// 删除失败的条目（路径 + 中文原因）。
    pub failed: Vec<(PathBuf, String)>,
}

impl CleanupReport {
    /// 是否有失败项。
    pub fn has_failures(&self) -> bool {
        !self.failed.is_empty()
    }
}

/// 临时产物登记器：登记文件 / 前缀族 / 目录，`Drop` 时清理。
///
/// ```no_run
/// # use ffmpegfreeui_rs_platform::cleanup::TempArtifacts;
/// let mut artifacts = TempArtifacts::new();
/// artifacts.register_prefix(std::path::Path::new("/tmp/ffmpeg2pass"));
/// artifacts.register_file(std::path::Path::new("/tmp/concat.txt"));
/// // 离开作用域时自动删除
/// ```
#[derive(Debug, Default)]
pub struct TempArtifacts {
    files: Vec<PathBuf>,
    prefixes: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
    base_dir: Option<PathBuf>,
    keep_on_drop: bool,
    cleaned: bool,
}

impl TempArtifacts {
    /// 新建空登记器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 新建并指定"临时文件默认创建目录"（通常为 `data_dir/tmp` 或任务临时目录）。
    pub fn with_base_dir(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            files: Vec::new(),
            prefixes: Vec::new(),
            dirs: Vec::new(),
            base_dir: Some(base_dir.into()),
            keep_on_drop: false,
            cleaned: false,
        }
    }

    /// 默认临时目录（`create_temp_file` / `create_temp_dir` 使用）。
    pub fn base_dir(&self) -> Option<&Path> {
        self.base_dir.as_deref()
    }

    /// 登记单个文件（已存在与否都行；清理时不存在视为已清理）。
    pub fn register_file(&mut self, path: impl Into<PathBuf>) {
        self.files.push(path.into());
    }

    /// 批量登记文件。
    pub fn register_files<I, P>(&mut self, paths: I)
    where
        I: IntoIterator<Item = P>,
        P: Into<PathBuf>,
    {
        self.files.extend(paths.into_iter().map(Into::into));
    }

    /// 登记"前缀族"：删除父目录下所有以该前缀开头的条目（如 passlog 文件族）。
    ///
    /// 例如登记 `/tmp/ffmpeg2pass` 会删除 `/tmp/ffmpeg2pass-0.log`、
    /// `/tmp/ffmpeg2pass-0.log.mbtree` 等。**队列引擎当前不登记二压 passlog**
    /// （3FUI 不清理，见模块文档），调用方需要清理时显式登记。
    pub fn register_prefix(&mut self, prefix: impl Into<PathBuf>) {
        self.prefixes.push(prefix.into());
    }

    /// 登记目录（清理时递归删除）。
    pub fn register_dir(&mut self, dir: impl Into<PathBuf>) {
        self.dirs.push(dir.into());
    }

    /// 保留产物不清理（任务失败需要保留诊断文件时调用）。
    pub fn keep(&mut self) {
        self.keep_on_drop = true;
    }

    /// 在默认临时目录中创建唯一临时目录并自动登记。
    pub fn create_temp_dir(&mut self, name_hint: &str) -> std::io::Result<PathBuf> {
        let base = self.resolved_base_dir()?;
        std::fs::create_dir_all(&base)?;
        for attempt in 0..1000 {
            let candidate = base.join(unique_name(name_hint, attempt));
            match std::fs::create_dir(&candidate) {
                Ok(()) => {
                    self.register_dir(&candidate);
                    return Ok(candidate);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("无法在 {} 中创建唯一临时目录", base.display()),
        ))
    }

    /// 在默认临时目录中创建唯一空文件并自动登记。
    pub fn create_temp_file(&mut self, name_hint: &str) -> std::io::Result<PathBuf> {
        let base = self.resolved_base_dir()?;
        std::fs::create_dir_all(&base)?;
        for attempt in 0..1000 {
            let candidate = base.join(unique_name(name_hint, attempt));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
            {
                Ok(_) => {
                    self.register_file(&candidate);
                    return Ok(candidate);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("无法在 {} 中创建唯一临时文件", base.display()),
        ))
    }

    /// 立即清理全部登记项（幂等；Drop 会自动调用）。
    pub fn cleanup(&mut self) -> CleanupReport {
        if self.cleaned {
            return CleanupReport::default();
        }
        self.cleaned = true;
        let mut report = CleanupReport::default();

        for file in std::mem::take(&mut self.files) {
            remove_path(&file, &mut report);
        }
        for directory in std::mem::take(&mut self.dirs) {
            remove_path(&directory, &mut report);
        }
        for prefix in std::mem::take(&mut self.prefixes) {
            remove_by_prefix(&prefix, &mut report);
        }
        report
    }

    fn resolved_base_dir(&self) -> std::io::Result<PathBuf> {
        match &self.base_dir {
            Some(dir) => Ok(dir.clone()),
            // 便携化：默认落在 `<数据目录>/tmp`，绝不回退到系统临时目录。
            None => Ok(runtime_temp_dir()),
        }
    }
}

impl Drop for TempArtifacts {
    fn drop(&mut self) {
        if self.keep_on_drop {
            return;
        }
        let report = self.cleanup();
        for (path, reason) in report.failed {
            eprintln!(
                "[ffmpegfreeui-rs] 警告：临时文件清理失败 {}：{reason}",
                path.display()
            );
        }
    }
}

/// 删除单个文件或目录（目录递归）。
fn remove_path(path: &Path, report: &mut CleanupReport) {
    if !is_safe_target(path) {
        report.failed.push((
            path.to_path_buf(),
            "拒绝清理不安全路径（根目录/单级路径）".to_string(),
        ));
        return;
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            report
                .failed
                .push((path.to_path_buf(), format!("读取元数据失败：{error}")));
            return;
        }
    };
    let result = if metadata.file_type().is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match result {
        Ok(()) => report.removed += 1,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => report
            .failed
            .push((path.to_path_buf(), format!("删除失败：{error}"))),
    }
}

/// 删除父目录下所有以 prefix 的文件名开头的条目（只删文件/符号链接，目录递归删除）。
fn remove_by_prefix(prefix: &Path, report: &mut CleanupReport) {
    let Some(parent) = prefix.parent() else {
        report.failed.push((
            prefix.to_path_buf(),
            "前缀没有父目录，无法匹配文件族".to_string(),
        ));
        return;
    };
    let Some(prefix_name) = prefix.file_name() else {
        report.failed.push((
            prefix.to_path_buf(),
            "前缀没有文件名部分，无法匹配文件族".to_string(),
        ));
        return;
    };
    let prefix_name = prefix_name.to_string_lossy().into_owned();
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            report
                .failed
                .push((parent.to_path_buf(), format!("读取目录失败：{error}")));
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&prefix_name) {
            remove_path(&entry.path(), report);
        }
    }
}

/// 危险路径保护：拒绝删除 `/`、空路径、单级相对路径（如 `foo`）。
fn is_safe_target(path: &Path) -> bool {
    if path.as_os_str().is_empty() {
        return false;
    }
    if path.is_absolute() {
        // /、/tmp、/home 这类一级路径拒绝；至少两级（如 /tmp/x）才允许。
        return path.components().count() >= 3;
    }
    path.components().count() >= 2
}

fn unique_name(hint: &str, attempt: u32) -> String {
    let hint = if hint.is_empty() { "tmp" } else { hint };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos())
        .unwrap_or(0);
    format!("{hint}-{}-{nanos}-{attempt}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::super::ffmpeg::test_support::TempDir;
    use super::*;

    #[test]
    fn cleanup_removes_registered_items_only() {
        let dir = TempDir::new("cleanup-unit");
        let file = dir.path().join("a.tmp");
        std::fs::write(&file, b"a").unwrap();
        let keep = dir.path().join("keep.tmp");
        std::fs::write(&keep, b"k").unwrap();

        {
            let mut artifacts = TempArtifacts::new();
            artifacts.register_file(&file);
        }
        assert!(!file.exists());
        assert!(keep.exists());
    }

    #[test]
    fn prefix_cleanup_removes_passlog_family() {
        let dir = TempDir::new("cleanup-prefix");
        let prefix = dir.path().join("ffmpeg2pass");
        let zero = dir.path().join("ffmpeg2pass-0.log");
        let mbtree = dir.path().join("ffmpeg2pass-0.log.mbtree");
        let other = dir.path().join("other.log");
        std::fs::write(&zero, b"0").unwrap();
        std::fs::write(&mbtree, b"m").unwrap();
        std::fs::write(&other, b"o").unwrap();

        {
            let mut artifacts = TempArtifacts::new();
            artifacts.register_prefix(&prefix);
        }
        assert!(!zero.exists());
        assert!(!mbtree.exists());
        assert!(other.exists());
    }

    #[test]
    fn created_temp_files_are_unique_and_cleaned() {
        let dir = TempDir::new("cleanup-create");
        let mut artifacts = TempArtifacts::with_base_dir(dir.path());
        let first = artifacts.create_temp_file("concat").unwrap();
        let second = artifacts.create_temp_file("concat").unwrap();
        assert_ne!(first, second);
        let temp_dir = artifacts.create_temp_dir("frames").unwrap();
        assert!(first.is_file() && second.is_file() && temp_dir.is_dir());
        artifacts.cleanup();
        assert!(!first.exists() && !second.exists() && !temp_dir.exists());
    }

    /// passlog 决策证据：未显式登记的二压日志文件绝不能被清理（3FUI 不清理 passlog）。
    #[test]
    fn unregistered_passlog_files_are_kept() {
        let dir = TempDir::new("cleanup-passlog");
        let passlog = dir.path().join("ffmpegfreeui-rs-passlog-in-ab12cd.log");
        let mbtree = dir
            .path()
            .join("ffmpegfreeui-rs-passlog-in-ab12cd.log.mbtree");
        std::fs::write(&passlog, b"0").unwrap();
        std::fs::write(&mbtree, b"m").unwrap();
        {
            // 只登记其它文件：未登记的 passlog 族必须保留。
            let mut artifacts = TempArtifacts::new();
            artifacts.register_file(dir.path().join("concat.txt"));
        }
        assert!(
            passlog.exists() && mbtree.exists(),
            "未登记的 passlog 不得被删除"
        );
    }

    #[test]
    fn unsafe_targets_are_rejected_without_panic() {
        let mut report = CleanupReport::default();
        remove_path(Path::new("/"), &mut report);
        assert!(report.has_failures());
        let mut report = CleanupReport::default();
        remove_path(Path::new("relative-name"), &mut report);
        assert!(report.has_failures());
    }

    /// 便携化：默认临时根必须是 `<数据目录>/tmp`，不能是系统临时目录。
    #[test]
    fn runtime_temp_dir_is_portable_data_tmp() {
        let tmp = runtime_temp_dir();
        assert_eq!(
            tmp,
            ffmpegfreeui_rs_core::settings::runtime_tmp_dir(),
            "platform 默认临时根必须复用 core 的进程级入口"
        );
        assert!(tmp.ends_with("tmp"), "默认临时根应以 tmp 结尾：{tmp:?}");
        assert_ne!(
            tmp,
            std::env::temp_dir(),
            "默认临时根不得是系统临时目录：{tmp:?}"
        );
        // 没有环境变量覆盖时，默认根就是 `<可执行文件目录>/data/tmp`。
        use ffmpegfreeui_rs_core::settings::{DATA_DIR_ENV, DATA_DIR_ENV_LEGACY};
        if std::env::var_os(DATA_DIR_ENV).is_none()
            && std::env::var_os(DATA_DIR_ENV_LEGACY).is_none()
        {
            assert_eq!(
                tmp.parent().and_then(Path::file_name),
                Some(std::ffi::OsStr::new("data")),
                "默认临时根必须是数据目录下的 tmp：{tmp:?}"
            );
        }
    }

    /// 未显式指定 base_dir 时，`create_temp_*` 必须落在便携目录下（可注入数据根推导验证）。
    #[test]
    fn default_base_dir_matches_injected_data_root_tmp() {
        let data_root = TempDir::new("cleanup-portable-root");
        let expected = ffmpegfreeui_rs_core::settings::runtime_tmp_dir_for_root(data_root.path());
        assert_eq!(expected, data_root.path().join("tmp"));
        assert_ne!(
            expected,
            std::env::temp_dir(),
            "由数据根推导的临时目录不得是系统临时目录本身"
        );
    }

    /// 旧残留清理只删本程序前缀（平台侧入口委托 core 的纯函数），且带 24h 宽限期。
    #[test]
    fn legacy_system_temp_purge_only_touches_own_prefix() {
        use std::time::{Duration, SystemTime};

        let dir = TempDir::new("cleanup-legacy");
        let legacy = dir.path().join("ffmpegfreeui-rs-old.tmp");
        std::fs::write(&legacy, b"x").unwrap();
        let user = dir.path().join("user-file.tmp");
        std::fs::write(&user, b"u").unwrap();

        // 宽限期：刚写入的本程序前缀条目也不能删（可能是另一在跑实例的临时目录）。
        let report = ffmpegfreeui_rs_core::portable_temp::purge_legacy_temp_in(dir.path());
        assert_eq!(report.removed, 0, "宽限期内不得删除：{report:?}");
        assert!(legacy.exists() && user.exists());

        // 宽限期外：只删本程序前缀，用户文件保留。
        let later = SystemTime::now()
            + ffmpegfreeui_rs_core::portable_temp::LEGACY_TEMP_MIN_AGE
            + Duration::from_secs(1);
        let report = ffmpegfreeui_rs_core::portable_temp::purge_legacy_temp_in_at(
            dir.path(),
            ffmpegfreeui_rs_core::portable_temp::LEGACY_TEMP_MIN_AGE,
            later,
        );
        assert_eq!(report.removed, 1, "{report:?}");
        assert!(!legacy.exists());
        assert!(user.exists(), "非本程序前缀的文件不得删除");
    }
}
