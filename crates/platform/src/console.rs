//! Windows 控制台辅助：GUI 子系统启动时按需连接到父控制台。
//!
//! 发布版 `ffmpegfreeui-rs.exe` 使用 `windows_subsystem = "windows"`，双击不会弹出命令行窗口；
//! 从 cmd/PowerShell 直接运行 `--version`/`--help`/`--self-test` 时，需要重新连接父控制台
//! 才能看到输出。stdout/stderr 被重定向（管道/文件）时保持原句柄，不破坏自动化采集。

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetFileType, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_CHAR, FILE_TYPE_DISK, FILE_TYPE_PIPE,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::{
    AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
    STD_OUTPUT_HANDLE,
};

/// 在 `main` 最开头调用：有父控制台时连接它并重开 CONOUT$；
/// 输出已重定向或没有父控制台时保持原状（GUI 双击场景不会创建控制台）。
pub fn prepare_stdio() {
    // SAFETY: 标准 Win32 调用；句柄/返回值均按 Win32 契约检查，失败时保持原状。
    unsafe {
        let stdout = GetStdHandle(STD_OUTPUT_HANDLE);
        let stderr = GetStdHandle(STD_ERROR_HANDLE);
        let stdout_redirected = is_redirected(stdout);
        let stderr_redirected = is_redirected(stderr);
        // 两个输出都被重定向（自动化/管道）时无需控制台，避免多开窗口或改写句柄。
        if stdout_redirected && stderr_redirected {
            return;
        }
        // 已附加控制台时 AttachConsole 失败（ERROR_ACCESS_DENIED），同样无需再处理；
        // 双击启动（无父控制台）时也失败，直接返回，不会弹出新窗口。
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        if !stdout_redirected {
            if let Some(handle) = open_console_output() {
                SetStdHandle(STD_OUTPUT_HANDLE, handle);
            }
        }
        if !stderr_redirected {
            if let Some(handle) = open_console_output() {
                SetStdHandle(STD_ERROR_HANDLE, handle);
            }
        }
    }
}

/// 句柄是否为管道/文件重定向（而不是控制台字符设备）。
fn is_redirected(handle: HANDLE) -> bool {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return false;
    }
    // SAFETY: 句柄来自 GetStdHandle，可能无效；GetFileType 对无效句柄返回 FILE_TYPE_UNKNOWN。
    let kind = unsafe { GetFileType(handle) };
    kind == FILE_TYPE_PIPE || kind == FILE_TYPE_DISK
}

/// 打开当前控制台的输出设备（`CONOUT$`）。
///
/// **访问权限必须同时包含读权限**（`FILE_GENERIC_READ`）：Rust 标准库判断
/// “这个句柄是不是控制台”用的是 `GetConsoleMode`，而该 API 要求句柄带
/// `GENERIC_READ`。实测只给 `FILE_GENERIC_WRITE` 时 `GetConsoleMode` 返回
/// `ERROR_ACCESS_DENIED`，标准库据此把 stdout/stderr 当**非控制台**处理，
/// 直接把 UTF-8 字节写进控制台；默认 CP936 的 cmd 因此把中文错误显示成乱码
/// （F3-1：`--ffmpeg <非法路径>` 的中文提示在真实控制台不可读，`chcp 65001`
/// 才正好“碰对”）。带上读权限后标准库走 `WriteConsoleW`，控制台按自己的
/// 代码页正确显示。
fn open_console_output() -> Option<HANDLE> {
    let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
    // SAFETY: name 以 NUL 结尾且调用期间存活；其余参数为标准读写打开选项。
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        None
    } else {
        Some(handle)
    }
}

/// 当前进程是否已附加到控制台（诊断用；`FILE_TYPE_CHAR` 视为控制台）。
#[allow(dead_code)]
pub fn has_console() -> bool {
    let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    !handle.is_null()
        && handle != INVALID_HANDLE_VALUE
        && unsafe { GetFileType(handle) } == FILE_TYPE_CHAR
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Console::{AllocConsole, FreeConsole, GetConsoleMode};

    /// 句柄能否通过 `GetConsoleMode`（Rust 标准库正是用它判定“是不是控制台”）。
    fn console_mode_readable(handle: HANDLE) -> bool {
        let mut mode = 0u32;
        // SAFETY: handle 可为任意值；GetConsoleMode 失败返回 0，不会写坏内存。
        (unsafe { GetConsoleMode(handle, &mut mode) }) != 0
    }

    /// 按只写权限打开 `CONOUT$`（= 修复前的旧实现），用于给本用例做判别力对照。
    fn open_console_write_only() -> Option<HANDLE> {
        let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
        // SAFETY: name 以 NUL 结尾且调用期间存活；参数与修复前完全一致。
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                FILE_GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(handle)
        }
    }

    /// 只为测试自己分配的控制台善后（不碰调用方已有的控制台）。
    struct AllocatedConsole {
        allocated: bool,
    }

    impl Drop for AllocatedConsole {
        fn drop(&mut self) {
            if self.allocated {
                // SAFETY: 与下面的 AllocConsole 成对；只释放本用例自己分配的控制台。
                unsafe { FreeConsole() };
            }
        }
    }

    /// F3-1 回归：`open_console_output()` 返回的 `CONOUT$` 句柄必须支持 `GetConsoleMode`。
    ///
    /// 只带 `FILE_GENERIC_WRITE` 时该调用失败（需要 `GENERIC_READ`），Rust 标准库随即把
    /// stdout/stderr 当非控制台按 UTF-8 字节直写 → 默认 CP936 的 cmd 控制台中文乱码。
    ///
    /// 前置条件：测试进程需有控制台。自动化管线（`cargo test` 带重定向、无窗口）里
    /// 进程可能没有控制台，此时用 `AllocConsole()` 临时分配一个并在结束时 `FreeConsole()`；
    /// 连分配都失败时打印原因并跳过（而不是假装通过）。
    #[test]
    fn console_output_handle_supports_get_console_mode() {
        let mut handle = open_console_output();
        let mut guard = AllocatedConsole { allocated: false };
        if handle.is_none() {
            // SAFETY: 标准 Win32 调用；失败表示进程已有控制台或系统拒绝分配。
            guard.allocated = (unsafe { AllocConsole() }) != 0;
            handle = open_console_output();
        }
        let Some(handle) = handle else {
            eprintln!(
                "跳过：本进程既没有可用的控制台，也无法 AllocConsole（无法在本机验证 CONOUT$ 读权限）"
            );
            return;
        };
        let readable = console_mode_readable(handle);
        // SAFETY: 句柄由 open_console_output 产生，用例内关闭（SetStdHandle 未被调用）。
        unsafe { CloseHandle(handle) };
        assert!(
            readable,
            "CONOUT$ 句柄必须支持 GetConsoleMode（否则 Rust 标准库按非控制台处理 → 控制台中文乱码）"
        );

        // 判别力对照：修复前的“只写句柄”必须通不过同一个判定，否则本用例无法证明读权限是必要的。
        if let Some(write_only) = open_console_write_only() {
            let write_only_readable = console_mode_readable(write_only);
            // SAFETY: 同上，用例内关闭。
            unsafe { CloseHandle(write_only) };
            assert!(
                !write_only_readable,
                "只写 CONOUT$ 句柄不应通过 GetConsoleMode；若通过则本用例失去判别力（请复核 Windows 行为变化）"
            );
        }
        drop(guard);
    }
}
