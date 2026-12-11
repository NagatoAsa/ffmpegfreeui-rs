//! Windows 控制台辅助：GUI 子系统启动时按需连接到父控制台。
//!
//! 发布版 `ffmpegfreeui-rs.exe` 使用 `windows_subsystem = "windows"`，双击不会弹出命令行窗口；
//! 从 cmd/PowerShell 直接运行 `--version`/`--help`/`--self-test` 时，需要重新连接父控制台
//! 才能看到输出。stdout/stderr 被重定向（管道/文件）时保持原句柄，不破坏自动化采集。

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, GetFileType, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_WRITE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, FILE_TYPE_CHAR, FILE_TYPE_DISK, FILE_TYPE_PIPE, OPEN_EXISTING,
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
fn open_console_output() -> Option<HANDLE> {
    let name: Vec<u16> = "CONOUT$\0".encode_utf16().collect();
    // SAFETY: name 以 NUL 结尾且调用期间存活；其余参数为标准只写打开选项。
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

/// 当前进程是否已附加到控制台（诊断用；`FILE_TYPE_CHAR` 视为控制台）。
#[allow(dead_code)]
pub fn has_console() -> bool {
    let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
    !handle.is_null()
        && handle != INVALID_HANDLE_VALUE
        && unsafe { GetFileType(handle) } == FILE_TYPE_CHAR
}
