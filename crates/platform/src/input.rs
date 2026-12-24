//! 平台输入设置（系统滚轮步进行数）。
//!
//! Windows 读取 `SPI_GETWHEELSCROLLLINES`（0=禁用、负值=按页、正值=行数）；
//! Linux/macOS 没有跨桌面统一的“每次滚动行数”系统设置，恒返回 [`WheelScrollLines::Unknown`]。
//! 本模块不保存状态、不依赖 UI crate；纯映射函数 [`wheel_scroll_lines_from_raw`] 便于单测。

/// 系统“每次滚动行数”设置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelScrollLines {
    /// 平台无标准设置/读取失败：UI 保持 egui 默认 40 点/格（Linux/macOS 恒为此值）。
    Unknown,
    /// 系统设置为 0：禁用滚动（`Page` 目标的固定 40 设备像素原版例外不在此列，由 UI 层决定）。
    Disabled,
    /// 系统设置为负值（Windows `-1` 等）：按目标视口高翻页。
    Page,
    /// 系统设置为正值 N：按 N 行滚动。
    Lines(u16),
}

/// 把平台原始整数值映射为 [`WheelScrollLines`]。
///
/// - `0` → [`WheelScrollLines::Disabled`]；
/// - 负值（含 `-1`、`-7` 等任意负值）→ [`WheelScrollLines::Page`]；
/// - 正值 → [`WheelScrollLines::Lines`]，超出 `u16::MAX` 的值夹到 `u16::MAX`。
#[must_use]
pub fn wheel_scroll_lines_from_raw(raw: i32) -> WheelScrollLines {
    if raw == 0 {
        WheelScrollLines::Disabled
    } else if raw < 0 {
        WheelScrollLines::Page
    } else {
        WheelScrollLines::Lines(raw.min(i32::from(u16::MAX)) as u16)
    }
}

/// 读取当前系统的“每次滚动行数”设置。
///
/// Windows 调用 `SystemParametersInfoW(SPI_GETWHEELSCROLLLINES, ...)`，失败返回
/// [`WheelScrollLines::Unknown`]；Linux/macOS 无统一标准设置，返回 `Unknown`。
#[must_use]
pub fn wheel_scroll_lines() -> WheelScrollLines {
    #[cfg(windows)]
    {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SPI_GETWHEELSCROLLLINES, SystemParametersInfoW,
        };

        // `SPI_GETWHEELSCROLLLINES` 写入一个 UINT；负值（如 -1 = 按页）以补码形式返回，
        // 转成 i32 后由纯映射函数处理。失败时返回 Unknown，不保留旧值。
        let mut raw: u32 = 0;
        let pv = std::ptr::from_mut(&mut raw).cast::<std::ffi::c_void>();
        // SAFETY: `raw` 是有效的可写 UINT，长度与系统 API 要求一致；`pvparam` 指向
        // 栈上局部变量且调用期间有效，`fWinIni` 为 0 表示只读取不写回用户配置。
        let ok = unsafe { SystemParametersInfoW(SPI_GETWHEELSCROLLLINES, 0, pv, 0) };
        if ok != 0 {
            wheel_scroll_lines_from_raw(raw as i32)
        } else {
            WheelScrollLines::Unknown
        }
    }
    #[cfg(not(windows))]
    {
        // Linux/macOS 没有跨桌面统一的“每次滚动行数”系统设置；不读取桌面私有配置。
        WheelScrollLines::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_scroll_lines_from_raw_cases() {
        assert_eq!(wheel_scroll_lines_from_raw(0), WheelScrollLines::Disabled);
        assert_eq!(wheel_scroll_lines_from_raw(-1), WheelScrollLines::Page);
        assert_eq!(wheel_scroll_lines_from_raw(-7), WheelScrollLines::Page);
        assert_eq!(wheel_scroll_lines_from_raw(1), WheelScrollLines::Lines(1));
        assert_eq!(wheel_scroll_lines_from_raw(3), WheelScrollLines::Lines(3));
        assert_eq!(
            wheel_scroll_lines_from_raw(1000),
            WheelScrollLines::Lines(1000)
        );
        assert_eq!(
            wheel_scroll_lines_from_raw(i32::from(u16::MAX)),
            WheelScrollLines::Lines(u16::MAX)
        );
        assert_eq!(
            wheel_scroll_lines_from_raw(i32::from(u16::MAX) + 1),
            WheelScrollLines::Lines(u16::MAX)
        );
        assert_eq!(
            wheel_scroll_lines_from_raw(i32::MAX),
            WheelScrollLines::Lines(u16::MAX)
        );
        assert_eq!(
            wheel_scroll_lines_from_raw(i32::MIN),
            WheelScrollLines::Page
        );
    }

    #[test]
    fn platform_reads_unknown_on_linux_macos() {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        assert_eq!(wheel_scroll_lines(), WheelScrollLines::Unknown);
        // Windows 走系统调用，其映射逻辑已由 `wheel_scroll_lines_from_raw_cases` 覆盖；
        // 真实系统读取需 Windows 实机验证（本任务仅 cross-target 编译）。
    }
}
