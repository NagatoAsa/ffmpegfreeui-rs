//! 子进程命令构造统一入口。
//!
//! ffmpegfreeui-rs 发布版是 Windows GUI 子系统（无控制台）。若直接 `Command::new` 启动
//! `ffmpeg` / `ffprobe` 等控制台程序，Windows 会为每个子进程创建并闪现一个命令行窗口。
//! 统一通过本模块构造命令：Windows 加 `CREATE_NO_WINDOW`，Unix 调用方再按需设置进程组。

use std::ffi::OsStr;
use std::io;
use std::process::Command;

/// Windows `CREATE_NO_WINDOW` 进程创建标志（对 Unix 无意义）。
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 新建命令（Windows 自动加 `CREATE_NO_WINDOW`）。
pub fn new(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    configure(&mut command);
    command
}

/// 对调用方已构造好的命令应用平台创建标志（保留其 stdio/env/args 设置）。
pub fn configure(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = command.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

/// 启动失败是否属于「可执行文件正被写入」的短暂状态（Unix `ETXTBSY`）。
///
/// 典型场景：外部安装器正在替换二进制，或同一进程内并行测试 fork 出的子进程短暂
/// 继承了夹具的写入 fd（`O_CLOEXEC` 只在 exec 时关闭）。调用方可在有限期限内小间隔
/// 重试；其它启动错误（缺失、无执行权限等）应立即失败。非 Unix 恒为 `false`。
pub fn spawn_is_transiently_busy(error: &io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ETXTBSY)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn spawn_is_transiently_busy_only_matches_etxtbsy() {
        let busy = io::Error::from_raw_os_error(libc::ETXTBSY);
        assert!(spawn_is_transiently_busy(&busy), "ETXTBSY 应判定为短暂忙");
        let missing = io::Error::from_raw_os_error(libc::ENOENT);
        assert!(!spawn_is_transiently_busy(&missing), "其它启动错误不得重试");
    }
}
