//! Windows 拖放修复：以管理员身份（High 完整性级别）运行时接收 Explorer（Medium）的拖放。
//!
//! 背景：进程提升到 High 后 UIPI 会拦截低完整性级别进程投递的窗口消息，Explorer 的拖放
//! 静默失效（winit 0.30 在 Windows 上同时依赖 OLE `RegisterDragDrop`，跨完整性级别不可用）。
//! 这里补一条 Win32 原生通道：
//!
//! 1. [`install`]：`ChangeWindowMessageFilterEx` 放行 `WM_DROPFILES`（0x0233）、
//!    `WM_COPYDATA`（0x004A）、`WM_COPYGLOBALDATA`（0x0049）；`DragAcceptFiles(TRUE)`
//!    让窗口接受 `WM_DROPFILES`；再子类化窗口过程（链式调用 winit 的原过程，其它消息不受影响）；
//! 2. 钩子把 `WM_DROPFILES` 解析成路径放进进程内队列，UI 线程每帧
//!    [`take_dropped_paths`] 取走，与 winit 的 `dropped_files` 合并处理。
//!
//! 约束：任何 Win32 调用失败都只是「维持原有 winit 拖放」并返回 `false`，不 panic、不阻塞启动；
//! 只支持 64 位 Windows（`SetWindowLongPtrW` 在 32 位上是宏别名）。

use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

/// `WM_DROPFILES`：资源管理器投递拖放文件（`winuser.h`）。
const WM_DROPFILES: u32 = 0x0233;
/// `WM_COPYDATA`：跨进程数据拷贝（部分拖放/单实例转发实现使用）。
const WM_COPYDATA: u32 = 0x004A;
/// `WM_COPYGLOBALDATA`：`WM_COPYDATA` 的内核转发消息（未公开常量，兼容旧实现）。
const WM_COPYGLOBALDATA: u32 = 0x0049;
/// `MSGFLT_ALLOW`：`ChangeWindowMessageFilterEx` 的放行动作。
const MSGFLT_ALLOW: u32 = 1;
/// `GWLP_WNDPROC`：窗口过程指针的索引（64 位）。
const GWLP_WNDPROC: i32 = -4;
/// `DragQueryFileW` 传 `0xFFFF_FFFF` 表示「取文件数量」。
const DRAG_QUERY_COUNT: u32 = u32::MAX;

/// 原窗口过程（winit 安装的），子类化后链式转发。
static PREV_WNDPROC: AtomicIsize = AtomicIsize::new(0);
/// 是否已安装（幂等：多视口/重入只装一次）。
static INSTALLED: AtomicBool = AtomicBool::new(false);
/// 钩子收到的拖放路径（UI 线程每帧取走）。
static PENDING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

#[link(name = "user32")]
unsafe extern "system" {
    /// 放行/拦截某条窗口消息（UIPI）。
    fn ChangeWindowMessageFilterEx(
        hwnd: *mut c_void,
        message: u32,
        action: u32,
        changefilter: *mut c_void,
    ) -> i32;
    /// 让窗口接受 `WM_DROPFILES`。
    fn DragAcceptFiles(hwnd: *mut c_void, accept: i32);
    /// 读写窗口属性（含窗口过程指针）。
    fn SetWindowLongPtrW(hwnd: *mut c_void, index: i32, value: isize) -> isize;
    /// 读窗口属性（含窗口过程指针）。
    fn GetWindowLongPtrW(hwnd: *mut c_void, index: i32) -> isize;
    /// 链式调用原窗口过程。
    fn CallWindowProcW(
        prev: isize,
        hwnd: *mut c_void,
        msg: u32,
        wparam: usize,
        lparam: isize,
    ) -> isize;
    /// 默认窗口过程（没有原过程时兜底）。
    fn DefWindowProcW(hwnd: *mut c_void, msg: u32, wparam: usize, lparam: isize) -> isize;
}

#[link(name = "shell32")]
unsafe extern "system" {
    /// 从 `HDROP` 取拖放文件数量/路径。
    fn DragQueryFileW(hdrop: *mut c_void, ifile: u32, file: *mut u16, chars: u32) -> u32;
    /// 释放 `WM_DROPFILES` 的 `HDROP`。
    fn DragFinish(hdrop: *mut c_void);
}

/// 安装拖放钩子（`hwnd` 为主窗口句柄）；返回是否已接管 `WM_DROPFILES`。
///
/// 幂等：重复调用直接返回首次结果。`hwnd` 为 0（拿不到窗口句柄）时返回 `false`。
pub fn install(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    if INSTALLED.load(Ordering::Acquire) {
        return PREV_WNDPROC.load(Ordering::Acquire) != 0;
    }
    INSTALLED.store(true, Ordering::Release);
    let window = hwnd as *mut c_void;
    // 1) UIPI 放行：管理员窗口接收 Medium 进程（Explorer/单实例转发）的消息。
    let mut allowed = false;
    for message in [WM_DROPFILES, WM_COPYDATA, WM_COPYGLOBALDATA] {
        // SAFETY: ChangeWindowMessageFilterEx 只读取 window/message/action，`changefilter` 允许为空。
        let ok = unsafe {
            ChangeWindowMessageFilterEx(window, message, MSGFLT_ALLOW, std::ptr::null_mut())
        };
        allowed |= ok != 0;
    }
    // 2) 接受 WM_DROPFILES（winit 只注册了 OLE 拖放，跨完整性级别不可用）。
    // SAFETY: hwnd 是有效主窗口句柄，DragAcceptFiles 无其它前置条件。
    unsafe { DragAcceptFiles(window, 1) };
    // 3) 子类化窗口过程：拿到 WM_DROPFILES 并链式转发其余消息。
    // SAFETY: 读写 GWLP_WNDPROC 是 Win32 常规子类化手序；prev 为 winit 安装的原过程。
    let prev = unsafe { GetWindowLongPtrW(window, GWLP_WNDPROC) };
    if prev == 0 {
        return allowed;
    }
    PREV_WNDPROC.store(prev, Ordering::Release);
    // SAFETY: window_proc 的签名与 WNDPROC 一致，且在进程生命周期内一直有效。
    let installed =
        unsafe { SetWindowLongPtrW(window, GWLP_WNDPROC, window_proc as *const () as isize) } != 0
            || allowed;
    if !installed {
        PREV_WNDPROC.store(0, Ordering::Release);
    }
    installed
}

/// 取走钩子收到的拖放路径（UI 线程每帧调用；无新文件时返回空 `Vec`）。
#[must_use]
pub fn take_dropped_paths() -> Vec<PathBuf> {
    let mut pending = PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if pending.is_empty() {
        return Vec::new();
    }
    std::mem::take(&mut *pending)
}

/// 子类化后的窗口过程：`WM_DROPFILES` 转存路径，其余消息交给 winit 的原过程。
///
/// # Safety
///
/// Win32 回调：`hwnd` 必须是有效窗口句柄，`wparam`/`lparam` 语义由 `msg` 决定。
unsafe extern "system" fn window_proc(
    hwnd: isize,
    msg: u32,
    wparam: usize,
    lparam: isize,
) -> isize {
    if msg == WM_DROPFILES {
        // SAFETY: WM_DROPFILES 的 wparam 就是 HDROP（由系统创建，DragFinish 释放）。
        unsafe {
            collect_paths(wparam as *mut c_void);
            DragFinish(wparam as *mut c_void);
        }
        return 0;
    }
    let prev = PREV_WNDPROC.load(Ordering::Acquire);
    // SAFETY: 原过程指针来自同一窗口的 GWLP_WNDPROC，签名与 WNDPROC 一致。
    unsafe {
        if prev == 0 {
            DefWindowProcW(hwnd as *mut c_void, msg, wparam, lparam)
        } else {
            CallWindowProcW(prev, hwnd as *mut c_void, msg, wparam, lparam)
        }
    }
}

/// 解析 `HDROP` 中的文件路径并追加到 [`PENDING`]。
///
/// # Safety
///
/// `hdrop` 必须是 `WM_DROPFILES` 提供的有效 `HDROP`。
unsafe fn collect_paths(hdrop: *mut c_void) {
    // SAFETY: 调用方保证 hdrop 有效；`DRAG_QUERY_COUNT` + 空缓冲表示「问数量」。
    let count = unsafe { DragQueryFileW(hdrop, DRAG_QUERY_COUNT, std::ptr::null_mut(), 0) };
    let mut paths = Vec::new();
    for index in 0..count {
        // SAFETY: 先问长度（不含结尾 NUL），再按长度 + 1 分配缓冲写入。
        let len = unsafe { DragQueryFileW(hdrop, index, std::ptr::null_mut(), 0) };
        if len == 0 {
            continue;
        }
        let mut buffer = vec![0u16; len as usize + 1];
        // SAFETY: buffer 至少有 len + 1 个 u16，写入范围由 Win32 保证不超过该长度。
        let written =
            unsafe { DragQueryFileW(hdrop, index, buffer.as_mut_ptr(), buffer.len() as u32) };
        if written == 0 {
            continue;
        }
        buffer.truncate(written as usize);
        paths.push(PathBuf::from(String::from_utf16_lossy(&buffer)));
    }
    if paths.is_empty() {
        return;
    }
    let mut pending = PENDING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    pending.extend(paths);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_without_drops_is_empty() {
        // 队列为空时返回空 Vec（不阻塞、不 panic）。
        let _ = take_dropped_paths();
        assert!(take_dropped_paths().is_empty());
    }

    #[test]
    fn install_rejects_null_hwnd() {
        assert!(!install(0), "拿不到 HWND 时必须安全降级为 false");
    }
}
