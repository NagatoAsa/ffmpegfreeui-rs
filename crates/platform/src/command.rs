//! 子进程命令构造统一入口。
//!
//! FreeFUI 发布版是 Windows GUI 子系统（无控制台）。若直接 `Command::new` 启动
//! `ffmpeg` / `ffprobe` / `nvidia-smi` / `taskkill` 等控制台程序，Windows 会为每个
//! 子进程创建并闪现一个命令行窗口（性能监控每秒一次 nvidia-smi 时尤其明显）。
//! 统一通过本模块构造命令：Windows 加 `CREATE_NO_WINDOW`，Unix 调用方再按需设置进程组。

use std::ffi::OsStr;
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
