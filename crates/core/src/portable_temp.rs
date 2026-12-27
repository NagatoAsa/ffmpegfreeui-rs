//! 便携化运行时临时文件策略。
//!
//! 便携版要求「运行时产生的文件全部在软件目录下」：运行时临时文件只能落在
//! `<数据目录>/tmp`（[`crate::settings::DataPaths::tmp_dir`]），不写系统临时目录
//! （Windows `%TEMP%`、Linux `$TMPDIR`/`/tmp`、macOS `$TMPDIR`）。
//!
//! 本模块提供三件事：
//! - [`purge_legacy_temp_in`]：清理**旧版本**残留在系统临时目录里的 `ffmpegfreeui-rs*`
//!   条目（只删本程序命名前缀，其它用户文件一律不碰）；
//! - [`purge_stale_temp_in`]：清理 `<数据目录>/tmp` 里超过保留期的一级子项
//!   （进程崩溃/被杀留下的孤儿临时文件）；
//! - [`purge_at_startup`]：启动时执行一次上面两步（每进程一次），失败只记录不阻塞。
//!
//! 安全边界（绝不 panic，失败只进报告）：
//! - 只处理系统临时目录的**一级子项**，且文件名必须以 [`LEGACY_TEMP_PREFIX`] 开头；
//! - **Unix socket 一律不删**：Linux 单实例锁 `/tmp/ffmpegfreeui-rs-<uid>.sock` 与本前缀相同，
//!   删掉会导致「第二个实例认为没有实例在跑」→ 双主实例 / 转发失效（见 `is_socket`）；
//! - 旧残留只清理超过 [`LEGACY_TEMP_MIN_AGE`] 的条目：正在运行的旧实例（升级后未退出）
//!   与刚启动的进程目录不会被删；
//! - 受保护路径（数据目录本身）及其祖先目录不会被删除；
//! - 数据目录本身位于系统临时目录时跳过旧残留清理（测试/临时数据目录场景），
//!   避免删掉同一目录树下正在使用的条目；
//! - `<数据目录>/tmp` 只删超过 [`STALE_TEMP_MAX_AGE`] 的一级子项，正在运行的任务不受影响。

use crate::time::{Duration, SystemTime};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// 旧版（非便携）运行时在系统临时目录里的命名前缀。
pub const LEGACY_TEMP_PREFIX: &str = "ffmpegfreeui-rs";

/// 旧残留清理宽限期：只删超过该年龄的条目。
///
/// 目的：避免删掉「仍在运行的旧版本实例」刚写入的临时目录（升级后旧进程可能还活着），
/// 也避免误删同一时刻正在使用的同前缀目录。真实旧残留（上次崩溃/历史版本）通常以天计。
pub const LEGACY_TEMP_MIN_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// `<数据目录>/tmp` 里运行时临时项的保留期（超过即视为崩溃残留）。
pub const STALE_TEMP_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// 临时残留清理报告。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TempPurgeReport {
    /// 成功删除的条目数。
    pub removed: usize,
    /// 删除失败的条目（路径 + 中文原因）。
    pub failed: Vec<(PathBuf, String)>,
}

impl TempPurgeReport {
    /// 是否有失败项。
    pub fn has_failures(&self) -> bool {
        !self.failed.is_empty()
    }

    /// 合并另一份报告（计数相加，失败项拼接）。
    pub fn merge(&mut self, other: Self) {
        self.removed += other.removed;
        self.failed.extend(other.failed);
    }
}

/// 清理 `temp_root` 下所有以 [`LEGACY_TEMP_PREFIX`] 开头、且年龄超过
/// [`LEGACY_TEMP_MIN_AGE`] 的条目（不含受保护路径）。
///
/// 这是启动清理的纯函数版本：调用方显式给出临时目录根，便于单测与手工验证。
pub fn purge_legacy_temp_in(temp_root: &Path) -> TempPurgeReport {
    purge_legacy_temp_in_excluding_at(temp_root, &[], LEGACY_TEMP_MIN_AGE, SystemTime::now())
}

/// 同 [`purge_legacy_temp_in`]，但 `min_age`/`now` 由调用方给出（便于单测时间边界）。
pub fn purge_legacy_temp_in_at(
    temp_root: &Path,
    min_age: Duration,
    now: SystemTime,
) -> TempPurgeReport {
    purge_legacy_temp_in_excluding_at(temp_root, &[], min_age, now)
}

/// 同 [`purge_legacy_temp_in`]，但跳过 `protected` 里的路径及其祖先。
///
/// 用途：数据目录可能被用户放在系统临时目录下，清理时必须保证不会连同数据目录一起删除。
pub fn purge_legacy_temp_in_excluding(temp_root: &Path, protected: &[PathBuf]) -> TempPurgeReport {
    purge_legacy_temp_in_excluding_at(temp_root, protected, LEGACY_TEMP_MIN_AGE, SystemTime::now())
}

/// 旧残留清理的完整实现：前缀匹配 + 受保护路径 + 宽限期。
pub fn purge_legacy_temp_in_excluding_at(
    temp_root: &Path,
    protected: &[PathBuf],
    min_age: Duration,
    now: SystemTime,
) -> TempPurgeReport {
    let mut report = TempPurgeReport::default();
    let entries = match std::fs::read_dir(temp_root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return report,
        Err(err) => {
            report.failed.push((
                temp_root.to_path_buf(),
                format!("读取系统临时目录失败：{err}"),
            ));
            return report;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        // 只处理本程序命名前缀：其它目录/文件（用户或别的软件）一律不碰。
        if !name.starts_with(LEGACY_TEMP_PREFIX) {
            continue;
        }
        let path = entry.path();
        if protected.iter().any(|keep| same_or_contains(&path, keep)) {
            continue;
        }
        // 宽限期：读取不到修改时间时保守跳过（宁可不删）。
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !older_than(&metadata, min_age, now) {
            continue;
        }
        remove_entry(&path, &mut report);
    }
    report
}

/// 清理 `dir` 下修改时间早于 `now - max_age` 的一级子项。
pub fn purge_stale_temp_in(dir: &Path, max_age: Duration) -> TempPurgeReport {
    purge_stale_temp_in_at(dir, max_age, SystemTime::now())
}

/// 同 [`purge_stale_temp_in`]，`now` 由调用方给出（便于单测时间边界）。
pub fn purge_stale_temp_in_at(dir: &Path, max_age: Duration, now: SystemTime) -> TempPurgeReport {
    let mut report = TempPurgeReport::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return report,
        Err(err) => {
            report
                .failed
                .push((dir.to_path_buf(), format!("读取临时目录失败：{err}")));
            return report;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !older_than(&metadata, max_age, now) {
            continue;
        }
        remove_entry(&path, &mut report);
    }
    report
}

/// 启动清理明细（旧残留 + 孤儿临时项；分开统计便于日志审计与单测）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupPurge {
    /// 系统临时目录里的旧残留清理结果。
    pub legacy: TempPurgeReport,
    /// `<数据目录>/tmp` 里过期孤儿临时项的清理结果。
    pub stale: TempPurgeReport,
    /// 是否因为「数据目录位于系统临时目录」跳过了旧残留清理。
    pub legacy_skipped: bool,
}

impl StartupPurge {
    /// 合并后的清理报告。
    pub fn into_report(self) -> TempPurgeReport {
        let mut report = self.legacy;
        report.merge(self.stale);
        report
    }

    /// 是否有失败项。
    pub fn has_failures(&self) -> bool {
        self.legacy.has_failures() || self.stale.has_failures()
    }

    /// 启动审计用的一行中文摘要。
    pub fn summary(&self, data_tmp: &Path) -> String {
        let mut line = format!(
            "[ffmpegfreeui-rs] 便携化临时目录：{}（旧系统 TEMP 残留清理 {} 项，过期临时项清理 {} 项",
            data_tmp.display(),
            self.legacy.removed,
            self.stale.removed
        );
        if self.legacy_skipped {
            line.push_str("，旧残留清理已跳过：数据目录位于系统临时目录");
        }
        let failed = self.legacy.failed.len() + self.stale.failed.len();
        if failed > 0 {
            line.push_str(&format!("，失败 {failed} 项"));
        }
        line.push('）');
        line
    }
}

/// 启动清理的纯函数实现：显式注入系统临时目录、数据根与临时目录（便于单测）。
///
/// 数据目录位于系统临时目录内时（测试/临时数据目录场景）跳过旧残留清理，
/// 避免把同目录树下正在使用的条目删掉；`<数据目录>/tmp` 的过期清理始终执行。
/// 旧残留清理带 [`LEGACY_TEMP_MIN_AGE`] 宽限期（不删另一在跑旧实例刚写入的目录）。
pub fn purge_startup_with(
    system_temp: &Path,
    data_root: &Path,
    data_tmp: &Path,
    now: SystemTime,
) -> StartupPurge {
    let legacy_skipped = is_within(data_root, system_temp);
    let legacy = if legacy_skipped {
        TempPurgeReport::default()
    } else {
        purge_legacy_temp_in_excluding_at(
            system_temp,
            std::slice::from_ref(&data_root.to_path_buf()),
            LEGACY_TEMP_MIN_AGE,
            now,
        )
    };
    let stale = purge_stale_temp_in_at(data_tmp, STALE_TEMP_MAX_AGE, now);
    StartupPurge {
        legacy,
        stale,
        legacy_skipped,
    }
}

/// 启动清理：每进程只执行一次，返回（并缓存）本次清理报告。
///
/// - `data_root`：数据目录根（`<exe_dir>/data` 或 `--data-dir`），用于受保护判断；
/// - `data_tmp`：运行时临时目录（`<data_root>/tmp`），清理其中过期的孤儿条目。
///
/// 逻辑见 [`purge_startup_with`]；清理过程固定记录一行日志（数量 + 失败数）。
pub fn purge_at_startup(data_root: &Path, data_tmp: &Path) -> &'static TempPurgeReport {
    static REPORT: OnceLock<TempPurgeReport> = OnceLock::new();
    REPORT.get_or_init(|| {
        let outcome = purge_startup_with(
            &std::env::temp_dir(),
            data_root,
            data_tmp,
            SystemTime::now(),
        );
        // 便携化要求可审计：启动时固定记录一行（旧残留来源、清理数量、失败数量）。
        eprintln!("{}", outcome.summary(data_tmp));
        for (path, reason) in outcome
            .legacy
            .failed
            .iter()
            .chain(outcome.stale.failed.iter())
        {
            eprintln!(
                "[ffmpegfreeui-rs] 警告：临时残留清理失败 {}：{reason}",
                path.display()
            );
        }
        outcome.into_report()
    })
}

/// `path` 是否等于 `base` 或位于其下（canonicalize 失败时退回字面比较）。
fn is_within(path: &Path, base: &Path) -> bool {
    match (path.canonicalize(), base.canonicalize()) {
        (Ok(path), Ok(base)) => path.starts_with(&base),
        _ => path.starts_with(base),
    }
}

/// `candidate` 是否等于 `target` 或是 `target` 的祖先（删除它会连带删掉 `target`）。
fn same_or_contains(candidate: &Path, target: &Path) -> bool {
    match (candidate.canonicalize(), target.canonicalize()) {
        (Ok(candidate), Ok(target)) => target == candidate || target.starts_with(&candidate),
        _ => target == candidate || target.starts_with(candidate),
    }
}

/// 条目是否已「超过 `min_age` 年龄」。
///
/// 读不到修改时间（或时间在未来，例如时钟回拨）一律视为**未过期**：宁可少删，不可误删。
fn older_than(metadata: &std::fs::Metadata, min_age: Duration, now: SystemTime) -> bool {
    let Ok(modified) = metadata.modified() else {
        return false;
    };
    let modified = crate::time::from_std_system_time(modified);
    now.duration_since(modified)
        .map(|age| age >= min_age)
        .unwrap_or(false)
}

/// 条目是否是 Unix domain socket。
///
/// Unix socket **一律不删**：
/// - Linux 单实例锁就是 `/tmp/ffmpegfreeui-rs-<uid>.sock`（`crates/app/src/single_instance.rs`），
///   文件名与本模块的旧残留前缀 `ffmpegfreeui-rs` 相同；删掉它会让第二个实例误判
///   「没有实例在运行」→ 双主实例 / 参数转发失效；
/// - 删除 socket 文件也收不回已 bind 的监听，只会破坏后续连接；
/// - 陈旧 socket 由 app 自己清理（`single_instance` 在转发失败时删文件重试一次）。
///
/// Windows 单实例走回环 TCP（无 socket 文件），恒为 `false`。
#[cfg(unix)]
fn is_socket(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::FileTypeExt as _;
    metadata.file_type().is_socket()
}

/// 非 Unix 平台没有 Unix socket（Windows 单实例走回环 TCP），恒为 `false`。
#[cfg(not(unix))]
fn is_socket(_metadata: &std::fs::Metadata) -> bool {
    false
}

/// 删除单个条目（目录递归；符号链接只删链接本身；Unix socket 一律保留）。
fn remove_entry(path: &Path, report: &mut TempPurgeReport) {
    remove_entry_with(path, report, is_socket);
}

/// 删除实现；socket 判定可注入，便于在非 Unix 平台验证「socket 不删」分支已接线
/// （真正的 `is_socket` 检测由 `#[cfg(unix)]` 测试覆盖）。
fn remove_entry_with(
    path: &Path,
    report: &mut TempPurgeReport,
    socket: impl Fn(&std::fs::Metadata) -> bool,
) {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            report
                .failed
                .push((path.to_path_buf(), format!("读取元数据失败：{err}")));
            return;
        }
    };
    if socket(&metadata) {
        // 见 is_socket：单实例锁（Unix socket）绝不删除。
        return;
    }
    let result = if metadata.file_type().is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    };
    match result {
        Ok(()) => report.removed += 1,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => report
            .failed
            .push((path.to_path_buf(), format!("删除失败：{err}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 测试临时目录（系统 TEMP 下，Drop 时递归删除；测试代码允许用系统临时目录）。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-portable-temp-{tag}-{}-{unique}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("创建测试临时目录");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn legacy_purge_removes_only_own_prefix() {
        let dir = TempDir::new("legacy-prefix");
        let legacy_file = dir.path().join("ffmpegfreeui-rs-legacy.txt");
        std::fs::write(&legacy_file, b"x").expect("写旧残留文件");
        let legacy_dir = dir.path().join("ffmpegfreeui-rs-legacy-batch");
        std::fs::create_dir_all(&legacy_dir).expect("建旧残留目录");
        std::fs::write(legacy_dir.join("script.avs"), b"x").expect("写旧目录内文件");
        // 噪声：用户的其它文件、别的软件的前缀、以及不带前缀的临时目录。
        let user_file = dir.path().join("user-notes.txt");
        std::fs::write(&user_file, "用户文件").expect("写用户文件");
        let user_dir = dir.path().join("other-app-cache");
        std::fs::create_dir_all(&user_dir).expect("建用户目录");
        std::fs::write(user_dir.join("data.bin"), b"x").expect("写用户目录内文件");

        // 宽限期为零：只验证「前缀」这一条规则。
        let report = purge_legacy_temp_in_at(dir.path(), Duration::ZERO, SystemTime::now());

        assert_eq!(report.removed, 2, "只删两个本程序前缀条目：{report:?}");
        assert!(!report.has_failures(), "不应有失败项：{report:?}");
        assert!(!legacy_file.exists(), "旧残留文件应被删除");
        assert!(!legacy_dir.exists(), "旧残留目录应被递归删除");
        assert!(user_file.exists(), "用户文件不得删除");
        assert!(user_dir.join("data.bin").exists(), "其它软件的目录不得删除");
    }

    /// 宽限期：真实启动清理只删 24h 前的旧残留（不删另一在跑旧实例刚写入的目录）。
    #[test]
    fn legacy_purge_respects_grace_period() {
        let dir = TempDir::new("legacy-grace");
        let legacy = dir.path().join("ffmpegfreeui-rs-fresh.tmp");
        std::fs::write(&legacy, b"x").expect("写刚创建的旧前缀条目");

        // 默认入口带 24h 宽限期：刚写入的条目必须保留。
        let report = purge_legacy_temp_in(dir.path());
        assert_eq!(report.removed, 0, "宽限期内不得删除：{report:?}");
        assert!(legacy.exists(), "刚写入的条目（可能属于在跑实例）不得删除");

        // 把 now 推到宽限期之后：同一条目才允许清理。
        let later = SystemTime::now() + LEGACY_TEMP_MIN_AGE + Duration::from_secs(1);
        let report = purge_legacy_temp_in_at(dir.path(), LEGACY_TEMP_MIN_AGE, later);
        assert_eq!(report.removed, 1, "{report:?}");
        assert!(!legacy.exists(), "超过宽限期的旧残留应被删除");
    }

    /// Unix socket 不删分支的接线验证（Windows 上也能跑；判定函数由 `is_socket` 注入）。
    ///
    /// 真正的 socket 文件检测见 `#[cfg(unix)] legacy_purge_never_removes_unix_socket`。
    #[test]
    fn socket_guard_skips_removal_when_detected() {
        let dir = TempDir::new("socket-guard");
        let entry = dir.path().join("ffmpegfreeui-rs-socklike.tmp");
        std::fs::write(&entry, b"x").expect("写条目");

        // 判定为 socket → 不删。
        let mut report = TempPurgeReport::default();
        remove_entry_with(&entry, &mut report, |_| true);
        assert_eq!(report.removed, 0, "{report:?}");
        assert!(entry.exists(), "判定为 socket 的条目不得删除");

        // 判定为非 socket → 正常删除（证明守卫不会把所有条目都跳过）。
        let mut report = TempPurgeReport::default();
        remove_entry_with(&entry, &mut report, |_| false);
        assert_eq!(report.removed, 1, "{report:?}");
        assert!(!entry.exists());
    }

    /// Linux 单实例锁 `/tmp/ffmpegfreeui-rs-<uid>.sock` 与旧残留前缀相同，**绝不能被清理**。
    ///
    /// 回归防线：`main` 里 `ensure_dirs()`（触发启动清理）早于 `acquire_single_instance`，
    /// 若 socket 被删，第二个实例会误判「没有实例在跑」→ 双主实例 / 转发失效。
    #[cfg(unix)]
    #[test]
    fn legacy_purge_never_removes_unix_socket() {
        use std::os::unix::net::UnixListener;

        let dir = TempDir::new("legacy-socket");
        let socket_path = dir.path().join("ffmpegfreeui-rs-4321.sock");
        let listener = UnixListener::bind(&socket_path).expect("绑定测试 socket");
        let stale = dir.path().join("ffmpegfreeui-rs-old.tmp");
        std::fs::write(&stale, b"x").expect("写旧条目");

        // 宽限期为零：普通本前缀条目会被删，socket 必须保留。
        let report = purge_legacy_temp_in_at(dir.path(), Duration::ZERO, SystemTime::now());
        assert_eq!(report.removed, 1, "只删普通旧条目：{report:?}");
        assert!(!stale.exists(), "普通旧条目应被删除");
        assert!(
            socket_path.exists(),
            "Unix socket 不得删除（Linux 单实例锁）"
        );

        // 宽限期外（真实启动路径的时间窗）：socket 仍不得被删。
        let later = SystemTime::now() + LEGACY_TEMP_MIN_AGE + Duration::from_secs(1);
        let report = purge_legacy_temp_in_at(dir.path(), LEGACY_TEMP_MIN_AGE, later);
        assert_eq!(report.removed, 0, "过宽限期也不得删 socket：{report:?}");
        assert!(socket_path.exists(), "超过宽限期的 Unix socket 也不得删除");

        // `<数据目录>/tmp` 的过期清理同样不删 socket（统一走 remove_entry）。
        let report = purge_stale_temp_in_at(dir.path(), Duration::ZERO, later);
        assert_eq!(report.removed, 0, "{report:?}");
        assert!(socket_path.exists(), "过期清理也不得删除 Unix socket");
        drop(listener);
    }

    #[test]
    fn legacy_purge_skips_protected_data_root() {
        let dir = TempDir::new("legacy-protected");
        // 数据目录本身也带本程序前缀（用户把 --data-dir 指到 TEMP 下时可能发生）。
        let data_root = dir.path().join("ffmpegfreeui-rs-data");
        std::fs::create_dir_all(data_root.join("tmp")).expect("建数据目录");
        let settings = data_root.join("Settings.json");
        std::fs::write(&settings, b"{}").expect("写设置文件");
        let unprotected = dir.path().join("ffmpegfreeui-rs-old");
        std::fs::create_dir_all(&unprotected).expect("建旧残留目录");

        let report = purge_legacy_temp_in_excluding_at(
            dir.path(),
            std::slice::from_ref(&data_root),
            Duration::ZERO,
            SystemTime::now(),
        );

        assert_eq!(report.removed, 1, "只删未受保护的旧残留：{report:?}");
        assert!(settings.exists(), "数据目录必须保留");
        assert!(!unprotected.exists(), "未受保护的旧目录应被删除");
    }

    #[test]
    fn legacy_purge_is_noop_for_missing_temp_root() {
        let dir = TempDir::new("legacy-missing");
        let missing = dir.path().join("does-not-exist");
        let report = purge_legacy_temp_in(&missing);
        assert_eq!(report, TempPurgeReport::default());
        assert!(!report.has_failures());
    }

    #[test]
    fn stale_purge_respects_retention_window() {
        let dir = TempDir::new("stale-window");
        let fresh = dir.path().join("ffmpegfreeui-rs-fresh.tmp");
        std::fs::write(&fresh, b"f").expect("写新文件");
        let stale = dir.path().join("ffmpegfreeui-rs-stale.tmp");
        std::fs::write(&stale, b"s").expect("写旧文件");

        // now = 真实时间；把 fresh 的年龄视为 1 秒内，stale 用「now + 25h」判为过期。
        let report = purge_stale_temp_in(dir.path(), STALE_TEMP_MAX_AGE);
        assert_eq!(report.removed, 0, "保留期内不清理：{report:?}");
        assert!(fresh.exists() && stale.exists());

        let later = SystemTime::now() + STALE_TEMP_MAX_AGE + Duration::from_secs(1);
        let report = purge_stale_temp_in_at(dir.path(), STALE_TEMP_MAX_AGE, later);
        assert_eq!(report.removed, 2, "超出保留期应清理：{report:?}");
        assert!(!fresh.exists() && !stale.exists());
        assert!(dir.path().is_dir(), "只删子项，不删临时根目录本身");
    }

    #[test]
    fn stale_purge_keeps_directory_itself_and_handles_missing_dir() {
        let dir = TempDir::new("stale-self");
        let nested = dir.path().join("ffmpegfreeui-rs-batch");
        std::fs::create_dir_all(nested.join("frames")).expect("建嵌套目录");

        let later = SystemTime::now() + STALE_TEMP_MAX_AGE + Duration::from_secs(1);
        let report = purge_stale_temp_in_at(dir.path(), STALE_TEMP_MAX_AGE, later);
        assert_eq!(report.removed, 1, "嵌套目录整棵删除：{report:?}");
        assert!(!nested.exists());
        assert!(dir.path().is_dir(), "临时根目录本身必须保留");

        let missing = dir.path().join("missing");
        assert_eq!(
            purge_stale_temp_in(&missing, STALE_TEMP_MAX_AGE),
            TempPurgeReport::default()
        );
    }

    #[test]
    fn report_merge_accumulates_counts_and_failures() {
        let mut report = TempPurgeReport {
            removed: 2,
            failed: vec![(PathBuf::from("/tmp/a"), "x".to_owned())],
        };
        report.merge(TempPurgeReport {
            removed: 3,
            failed: vec![(PathBuf::from("/tmp/b"), "y".to_owned())],
        });
        assert_eq!(report.removed, 5);
        assert_eq!(report.failed.len(), 2);
        assert!(report.has_failures());
    }

    /// 便携数据目录（在软件目录下，不在系统 TEMP）：启动清理两步都执行。
    #[test]
    fn startup_purge_cleans_legacy_and_stale_when_data_root_is_outside_temp() {
        let system_temp = TempDir::new("startup-sys");
        let data_root = TempDir::new("startup-data");
        let data_tmp = data_root.path().join("tmp");
        std::fs::create_dir_all(&data_tmp).expect("建数据 tmp");

        let legacy = system_temp.path().join("ffmpegfreeui-rs-legacy.tmp");
        std::fs::write(&legacy, b"x").expect("写旧残留");
        let user = system_temp.path().join("user-notes.txt");
        std::fs::write(&user, "用户文件").expect("写用户文件");
        let orphan = data_tmp.join("ffmpegfreeui-rs-orphan.tmp");
        std::fs::write(&orphan, b"o").expect("写孤儿临时文件");

        // now 往后推过保留期：孤儿临时项视为过期残留。
        let now = SystemTime::now() + STALE_TEMP_MAX_AGE + Duration::from_secs(1);
        let outcome = purge_startup_with(system_temp.path(), data_root.path(), &data_tmp, now);

        assert!(
            !outcome.legacy_skipped,
            "数据目录不在系统 TEMP：{outcome:?}"
        );
        assert_eq!(outcome.legacy.removed, 1, "{outcome:?}");
        assert_eq!(outcome.stale.removed, 1, "{outcome:?}");
        assert!(!outcome.has_failures(), "{outcome:?}");
        assert!(!legacy.exists(), "旧系统 TEMP 残留应被删除");
        assert!(user.exists(), "系统 TEMP 里的用户文件不得删除");
        assert!(!orphan.exists(), "数据 tmp 里的过期孤儿应被删除");
        assert!(data_tmp.is_dir(), "临时根目录本身必须保留");

        let summary = outcome.summary(&data_tmp);
        assert!(summary.contains("旧系统 TEMP 残留清理 1 项"), "{summary}");
        assert!(summary.contains("过期临时项清理 1 项"), "{summary}");
        assert!(!summary.contains("已跳过"), "{summary}");
        assert_eq!(outcome.into_report().removed, 2);
    }

    /// 数据目录本身位于系统 TEMP（测试/临时场景）：跳过旧残留清理，避免误删正在使用的条目。
    #[test]
    fn startup_purge_skips_legacy_cleanup_when_data_root_inside_temp() {
        let system_temp = TempDir::new("startup-inside");
        let data_root = system_temp.path().join("ffmpegfreeui-rs-data");
        let data_tmp = data_root.join("tmp");
        std::fs::create_dir_all(&data_tmp).expect("建数据目录");
        let settings = data_root.join("Settings.json");
        std::fs::write(&settings, b"{}").expect("写设置文件");
        let legacy = system_temp.path().join("ffmpegfreeui-rs-legacy.tmp");
        std::fs::write(&legacy, b"x").expect("写旧残留");

        let outcome =
            purge_startup_with(system_temp.path(), &data_root, &data_tmp, SystemTime::now());

        assert!(
            outcome.legacy_skipped,
            "数据目录在系统 TEMP 内：{outcome:?}"
        );
        assert_eq!(outcome.legacy.removed, 0);
        assert!(legacy.exists(), "跳过时任何旧残留都不得删除");
        assert!(settings.exists(), "数据目录必须保留");
        assert!(outcome.summary(&data_tmp).contains("已跳过"));
        assert!(!outcome.has_failures(), "{outcome:?}");
    }
}
