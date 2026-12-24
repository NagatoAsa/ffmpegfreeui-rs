//! 平台窗口工作区查询。
//!
//! Windows 精确查询当前窗口所在显示器的**工作区**（`MonitorFromWindow` + `GetMonitorInfoW`
//! 的 `rcWork`，物理像素）；其它平台没有跨平台等价 API，返回 `None`，由 UI 的窗口缩放
//! 协调器改用 `viewport.monitor_size` 近似（不扣除任务栏/面板）。
//!
//! 本模块只读查询，不修改窗口；Win32 调用失败一律降级为 `None`，不 panic、不阻塞。

/// 显示器工作区（屏幕物理像素，外框矩形；右下边界为开区间）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorkArea {
    /// 左边界（物理像素）。
    pub left: i32,
    /// 上边界（物理像素）。
    pub top: i32,
    /// 右边界（物理像素，不含）。
    pub right: i32,
    /// 下边界（物理像素，不含）。
    pub bottom: i32,
}

impl WorkArea {
    /// 工作区宽度（物理像素）。
    #[must_use]
    pub const fn width(self) -> i32 {
        let width = self.right.saturating_sub(self.left);
        if width > 0 { width } else { 0 }
    }

    /// 工作区高度（物理像素）。
    #[must_use]
    pub const fn height(self) -> i32 {
        let height = self.bottom.saturating_sub(self.top);
        if height > 0 { height } else { 0 }
    }
}

/// 查询给定原生窗口句柄所在显示器的工作区（物理像素）。
///
/// - Windows：`MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)` + `GetMonitorInfoW` 的
///   `rcWork`；`window_handle` 必须是有效 HWND（如 eframe/winit 的
///   `HasWindowHandle` 取到的 `Win32WindowHandle`），空/0 句柄、查询失败或矩形无效返回 `None`。
/// - Linux/macOS 等：没有精确工作区实现，恒返回 `None`（调用方使用 `monitor_size` 近似）。
///
/// 平台工作区仅 Windows 实机可验证；其它平台的行为是「返回 None」，不声称精确工作区。
#[must_use]
pub fn work_area_physical(window_handle: Option<isize>) -> Option<WorkArea> {
    #[cfg(windows)]
    {
        windows::work_area_physical(window_handle)
    }
    #[cfg(not(windows))]
    {
        let _ = window_handle;
        None
    }
}

#[cfg(windows)]
mod windows {
    //! Win32 工作区查询。
    //!
    //! 直接声明 `user32` 导入（与 `window_drag.rs` 相同做法），不新增依赖，也不改动
    //! `windows-sys` 的 feature 集合；`MONITORINFO`/`RECT` 按 Win32 ABI 布局本地声明。

    use std::ffi::c_void;

    use super::WorkArea;

    /// `MONITOR_DEFAULTTONEAREST`：无直接相交显示器时取最近显示器。
    const MONITOR_DEFAULTTONEAREST: u32 = 2;

    /// Win32 `RECT`。
    #[repr(C)]
    struct Rect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }

    /// Win32 `MONITORINFO`（`cbSize` + `rcMonitor` + `rcWork` + `dwFlags`）。
    #[repr(C)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: Rect,
        rc_work: Rect,
        dw_flags: u32,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        /// 取得包含指定窗口的显示器句柄（`hmonitor`）。
        fn MonitorFromWindow(hwnd: *mut c_void, flags: u32) -> *mut c_void;
        /// 查询显示器信息（含工作区 `rcWork`）；成功返回非 0。
        fn GetMonitorInfoW(monitor: *mut c_void, info: *mut MonitorInfo) -> i32;
    }

    pub(super) fn work_area_physical(window_handle: Option<isize>) -> Option<WorkArea> {
        // 空/0 句柄不查询：MonitorFromWindow(NULL, ...) 会返回主显示器，无法代表当前窗口。
        let hwnd = window_handle.filter(|hwnd| *hwnd != 0)? as *mut c_void;
        // SAFETY: hwnd 为调用方提供的原生窗口句柄；该调用只读，不接管所有权。
        let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
        if monitor.is_null() {
            return None;
        }
        let mut info = MonitorInfo {
            cb_size: u32::try_from(std::mem::size_of::<MonitorInfo>()).ok()?,
            rc_monitor: Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            rc_work: Rect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            dw_flags: 0,
        };
        // SAFETY: info 已按 Win32 要求设置 cbSize 且指向可写的本地结构体。
        let ok = unsafe { GetMonitorInfoW(monitor, &mut info) };
        if ok == 0 {
            return None;
        }
        let rect = info.rc_work;
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return None;
        }
        Some(WorkArea {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_area_geometry_uses_half_open_physical_rect() {
        let area = WorkArea {
            left: -1280,
            top: 40,
            right: 0,
            bottom: 1000,
        };
        assert_eq!(area.width(), 1280);
        assert_eq!(area.height(), 960);
        // 无效倒置矩形只做饱和运算，不 panic。
        let inverted = WorkArea {
            left: 100,
            top: 100,
            right: 10,
            bottom: 10,
        };
        assert_eq!(inverted.width(), 0);
        assert_eq!(inverted.height(), 0);
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_reports_no_exact_work_area() {
        // 非 Windows 没有精确工作区 API：任何句柄（含空/非空）都返回 None，
        // 由 UI 窗口缩放协调器用 monitor_size 近似。
        assert_eq!(work_area_physical(None), None);
        assert_eq!(work_area_physical(Some(0)), None);
        assert_eq!(work_area_physical(Some(1)), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_null_handle_reports_none() {
        // 0 句柄不得回退到主显示器工作区。
        assert_eq!(work_area_physical(None), None);
        assert_eq!(work_area_physical(Some(0)), None);
    }
}
