//! wasm-safe wall/monotonic time.
//!
//! `std::time::Instant::now()` / `SystemTime::now()` panic on
//! `wasm32-unknown-unknown` ("time not implemented on this platform"). The time entry lives
//! in `ffmpegfreeui-rs-core::time` (native keeps `std::time`; wasm uses `web-time`), and UI
//! code re-exports it from here so `crate::time` and `core::time` are always the same types
//! across crate boundaries. UI code should import `Instant`/`SystemTime`/`UNIX_EPOCH`/
//! `Duration` from here instead of `std::time` (the wasm source audit in
//! `scripts/check-webui-constraints.py` rejects `std::time` in wasm-compiled modules).

pub use ffmpegfreeui_rs_core::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_entry_exports_instant_system_time_unix_epoch_and_duration() {
        let started = Instant::now();
        assert!(started.elapsed() >= Duration::ZERO);
        assert_eq!(Duration::from_millis(1_500).as_secs(), 1);
        let since_epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("当前系统时间应晚于 UNIX_EPOCH");
        assert!(since_epoch.as_secs() > 0);
    }

    #[test]
    fn ui_time_entry_is_the_core_time_entry() {
        // UI 的 crate::time 直接复用 core::time：wasm 上同为 web_time 类型，
        // 原生上同为 std::time 类型（跨 crate 传递无需转换）。
        let _: ffmpegfreeui_rs_core::time::Instant = Instant::now();
        let _: ffmpegfreeui_rs_core::time::SystemTime = SystemTime::now();
        let _: ffmpegfreeui_rs_core::time::Duration = Duration::from_millis(1);
        assert_eq!(ffmpegfreeui_rs_core::time::UNIX_EPOCH, UNIX_EPOCH);
    }

    #[test]
    fn time_entry_reexports_std_time_types_on_native() {
        let duration: Duration = std::time::Duration::from_millis(250);
        assert_eq!(duration, Duration::from_millis(250));
        let started: Instant = std::time::Instant::now();
        assert!(started.elapsed() >= Duration::ZERO);
        let now: SystemTime = std::time::SystemTime::now();
        assert!(now.duration_since(UNIX_EPOCH).is_ok());
    }
}
