//! 数据目录独占锁（桌面与 Web 共用，防止同一数据目录被两个程序同时写入）。
//!
//! 锁文件固定为数据目录根下的隐藏文件 [`.ffmpegfreeui-rs.lock`](LOCK_FILE_NAME)，
//! 通过 [`DataDirLock::acquire`] 独占打开并加锁；锁随进程退出/崩溃自动释放。
//!
//! 实现说明：使用标准库 `std::fs::File::try_lock`（Rust 1.89+）提供跨平台非阻塞独占锁，
//! 不新增依赖、不改 `Cargo.toml`；标准库内部在 Unix 调用 `flock(LOCK_EX | LOCK_NB)`、
//! 在 Windows 调用 `LockFileEx(LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, ...)`，
//! 并保持 `File` 的 fd/handle 存活直到 `Drop`。Linux 已实机测试；Windows 运行时与交叉编译
//! **未验证**（本机无 Windows 目标）；macOS 走 Unix 路径、未实机验证。

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

/// 锁文件名（位于数据目录根，隐藏文件）。
pub const LOCK_FILE_NAME: &str = ".ffmpegfreeui-rs.lock";

/// 数据目录锁获取失败。
#[derive(Debug)]
pub enum LockError {
    /// 数据目录已被其它进程/实例锁定。
    Busy {
        /// 锁文件路径。
        path: PathBuf,
    },
    /// 打开锁文件或加锁时发生 IO 错误（含数据目录不存在）。
    Io {
        /// 锁文件路径。
        path: PathBuf,
        /// 底层 IO 错误。
        source: io::Error,
    },
}

impl std::fmt::Display for LockError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&lock_error_message(self))
    }
}

impl std::error::Error for LockError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Busy { .. } => None,
            Self::Io { source, .. } => Some(source),
        }
    }
}

/// 独占数据目录锁；持有期间锁文件 fd/handle 保持打开，`Drop` 时释放。
///
/// 平台语义由标准库文件锁提供，与设计约定一致：
/// - Unix：`flock(fd, LOCK_EX | LOCK_NB)`，`File` 持有打开的 fd；
/// - Windows：`LockFileEx(handle, LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY, ...)`，
///   `File` 持有打开的 handle。
///
/// 锁随文件描述符关闭/进程退出/崩溃自动释放（不删除锁文件，避免 unlink 造成的竞争）。
pub struct DataDirLock {
    path: PathBuf,
    file: File,
}

impl DataDirLock {
    /// 获取数据目录独占锁；不自动创建数据目录（目录缺失时返回 [`LockError::Io`]）。
    ///
    /// 锁文件以「读+写、存在则复用、不存在则创建」打开，随后非阻塞独占加锁：
    /// 已被其它进程/实例持有时立即返回 [`LockError::Busy`] 而不等待。
    pub fn acquire(data_root: &Path) -> Result<Self, LockError> {
        let path = data_root.join(LOCK_FILE_NAME);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .map_err(|source| LockError::Io {
                path: path.clone(),
                source,
            })?;
        match file.try_lock() {
            Ok(()) => Ok(Self { path, file }),
            Err(TryLockError::WouldBlock) => Err(LockError::Busy { path }),
            Err(TryLockError::Error(source)) => Err(LockError::Io { path, source }),
        }
    }

    /// 锁文件路径（`<data_root>/.ffmpegfreeui-rs.lock`）。
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for DataDirLock {
    fn drop(&mut self) {
        // 显式解锁（尽力而为）；随后 `File` 关闭 fd/handle 也会释放锁。
        let _ = self.file.unlock();
    }
}

/// 面向用户的中文错误说明（含锁文件路径；Busy 附带关闭桌面/Web 程序的提示）。
pub fn lock_error_message(err: &LockError) -> String {
    match err {
        LockError::Busy { path } => format!(
            "数据目录已被占用（锁文件：{}）：请先关闭正在使用该数据目录的桌面或 Web 程序，然后重试",
            path.display()
        ),
        LockError::Io { path, source } => {
            format!("无法获取数据目录锁（锁文件：{}）：{source}", path.display())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    const HELPER_DIR_ENV: &str = "FFMPEGFREEUI_RS_LOCK_HELPER_DIR";
    const HELPER_READY_FILE: &str = ".lock-helper-ready";
    const HELPER_TEST_FILTER: &str = "data_dir_lock::tests::child_lock_helper";

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let mut path = std::env::temp_dir();
            path.push(format!(
                "ffmpegfreeui-rs-lock-test-{tag}-{}-{unique}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("创建临时目录失败");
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

    /// 子进程 helper：由父测试以测试过滤器启动；被环境变量启用时取锁并写 ready 标记后长睡。
    /// 正常 `cargo test` 运行（未设置环境变量）时直接返回。
    #[test]
    fn child_lock_helper() {
        let Ok(dir) = std::env::var(HELPER_DIR_ENV) else {
            return;
        };
        let dir = PathBuf::from(dir);
        let lock = DataDirLock::acquire(&dir).expect("子进程应能取锁");
        std::fs::write(
            dir.join(HELPER_READY_FILE),
            lock.path().to_string_lossy().as_bytes(),
        )
        .expect("写入 ready 标记失败");
        // 持有锁直至被父进程 kill。
        std::thread::sleep(Duration::from_secs(60));
    }

    fn spawn_lock_holder(dir: &Path) -> Child {
        let exe = std::env::current_exe().expect("定位测试二进制失败");
        let mut child = Command::new(exe)
            .arg(HELPER_TEST_FILTER)
            .arg("--nocapture")
            .env(HELPER_DIR_ENV, dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("启动锁持有子进程失败");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if dir.join(HELPER_READY_FILE).is_file() {
                return child;
            }
            if let Ok(Some(status)) = child.try_wait() {
                panic!("锁持有子进程提前退出：{status}");
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!("等待子进程持有锁超时");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn lock_file_is_hidden_file_in_data_root() {
        let dir = TempDir::new("hidden");
        let lock = DataDirLock::acquire(dir.path()).expect("取锁失败");
        assert_eq!(lock.path(), dir.path().join(LOCK_FILE_NAME));
        assert_eq!(lock.path().parent(), Some(dir.path()));
        let name = lock
            .path()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        assert!(name.starts_with('.'), "锁文件应为隐藏文件：{name}");
        assert_eq!(LOCK_FILE_NAME, ".ffmpegfreeui-rs.lock");
        assert!(lock.path().is_file(), "锁文件应存在于数据目录根");
    }

    #[test]
    fn second_acquire_in_same_process_fails_busy_with_path() {
        let dir = TempDir::new("busy");
        let _first = DataDirLock::acquire(dir.path()).expect("首次取锁失败");
        let expected = dir.path().join(LOCK_FILE_NAME);
        let err = match DataDirLock::acquire(dir.path()) {
            Ok(_) => panic!("同一进程第二次取锁应失败"),
            Err(err) => err,
        };
        match err {
            LockError::Busy { path } => assert_eq!(path, expected),
            other => panic!("应返回 Busy，实际 {other:?}"),
        }
    }

    #[test]
    fn drop_releases_lock() {
        let dir = TempDir::new("drop");
        let first = DataDirLock::acquire(dir.path()).expect("首次取锁失败");
        drop(first);
        let second = DataDirLock::acquire(dir.path()).expect("释放后应可再次取锁");
        assert_eq!(second.path(), dir.path().join(LOCK_FILE_NAME));
    }

    #[test]
    fn acquire_fails_when_data_dir_missing() {
        let dir = TempDir::new("missing");
        let missing_root = dir.path().join("not-created");
        let err = match DataDirLock::acquire(&missing_root) {
            Ok(_) => panic!("数据目录不存在时应取锁失败"),
            Err(err) => err,
        };
        match err {
            LockError::Io { path, source } => {
                assert_eq!(path, missing_root.join(LOCK_FILE_NAME));
                assert_eq!(source.kind(), std::io::ErrorKind::NotFound);
                assert!(!missing_root.exists(), "取锁不得自动创建数据目录");
            }
            other => panic!("应返回 Io(NotFound)，实际 {other:?}"),
        }
    }

    #[test]
    fn child_process_holding_lock_blocks_parent() {
        let dir = TempDir::new("child-busy");
        let mut child = spawn_lock_holder(dir.path());
        let err = match DataDirLock::acquire(dir.path()) {
            Ok(_) => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("子进程持锁时父进程不应取锁成功");
            }
            Err(err) => err,
        };
        let _ = child.kill();
        let _ = child.wait();
        match err {
            LockError::Busy { path } => assert_eq!(path, dir.path().join(LOCK_FILE_NAME)),
            other => panic!("应返回 Busy，实际 {other:?}"),
        }
    }

    #[test]
    fn killed_child_releases_lock() {
        let dir = TempDir::new("child-killed");
        let mut child = spawn_lock_holder(dir.path());
        assert!(
            matches!(
                DataDirLock::acquire(dir.path()),
                Err(LockError::Busy { .. })
            ),
            "子进程持锁时父进程应被阻塞"
        );
        child.kill().expect("kill 子进程失败");
        let status = child.wait().expect("等待子进程退出失败");
        assert!(!status.success(), "子进程应被强制终止");
        let deadline = Instant::now() + Duration::from_secs(5);
        let lock = loop {
            match DataDirLock::acquire(dir.path()) {
                Ok(lock) => break lock,
                Err(LockError::Busy { .. }) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(err) => panic!("子进程被 kill 后应能取锁：{err:?}"),
            }
        };
        assert_eq!(lock.path(), dir.path().join(LOCK_FILE_NAME));
    }

    #[test]
    fn lock_error_message_contains_path_and_hint() {
        let path = PathBuf::from("/tmp/example-data/.ffmpegfreeui-rs.lock");
        let busy = lock_error_message(&LockError::Busy { path: path.clone() });
        assert!(
            busy.contains(&path.display().to_string()),
            "Busy 消息应含锁路径：{busy}"
        );
        assert!(
            busy.contains("请先关闭正在使用该数据目录的桌面或 Web 程序"),
            "Busy 消息应含关闭程序提示：{busy}"
        );
        let io = lock_error_message(&LockError::Io {
            path: path.clone(),
            source: std::io::Error::new(std::io::ErrorKind::PermissionDenied, "拒绝访问"),
        });
        assert!(
            io.contains(&path.display().to_string()),
            "Io 消息应含锁路径：{io}"
        );
        assert!(io.contains("拒绝访问"), "Io 消息应含底层错误：{io}");
    }
}
