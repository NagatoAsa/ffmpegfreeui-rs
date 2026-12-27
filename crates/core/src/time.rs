//! wasm-safe wall/monotonic time for the shared core.
//!
//! `std::time::Instant::now()` / `SystemTime::now()` panic on
//! `wasm32-unknown-unknown` ("time not implemented on this platform"). Native builds keep
//! `std::time`; wasm builds use `web-time` (Performance.now / Date.now), which is a
//! wasm-target dependency of this crate. Core and UI code should import
//! `Instant`/`SystemTime`/`UNIX_EPOCH`/`Duration` from here (UI re-exports this module as
//! `crate::time`) instead of `std::time`.

#[cfg(not(target_arch = "wasm32"))]
pub use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
#[cfg(target_arch = "wasm32")]
pub use web_time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 把标准库文件元数据返回的 `std::time::SystemTime`（如 `Metadata::modified()`）转换为
/// core 时间入口类型。wasm 上两者是不同的 newtype，只能经 UNIX_EPOCH 之后的 Duration 转换
/// （纯算术，不读取时钟）；原生上为恒等转换。
///
/// 浏览器端本机 FS 不可用，此转换只是让既有文件元数据比较代码（迁移前）在 wasm 编译
/// 目标上类型一致；不会在本机 FS 之外读取宿主时间。
#[must_use]
pub fn from_std_system_time(time: std::time::SystemTime) -> SystemTime {
    #[cfg(target_arch = "wasm32")]
    {
        let since_epoch = time
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or(Duration::ZERO);
        UNIX_EPOCH + since_epoch
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        time
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_time_entry_exports_wall_and_monotonic_time() {
        let started = Instant::now();
        assert!(started.elapsed() >= Duration::ZERO);
        assert_eq!(Duration::from_millis(1_500).as_secs(), 1);
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("当前系统时间应晚于 UNIX_EPOCH");
        assert!(since_epoch.as_secs() > 0);
    }

    #[test]
    fn from_std_system_time_keeps_wall_clock_value() {
        let std_time = std::time::SystemTime::now();
        let converted = from_std_system_time(std_time);
        let before = std_time
            .duration_since(std::time::UNIX_EPOCH)
            .expect("当前时间应晚于 UNIX_EPOCH");
        let after = converted
            .duration_since(UNIX_EPOCH)
            .expect("转换后的时间应晚于 UNIX_EPOCH");
        assert!(after.as_secs().abs_diff(before.as_secs()) <= 1);
    }
}
