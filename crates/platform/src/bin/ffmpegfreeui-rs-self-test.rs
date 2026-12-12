//! ffmpegfreeui-rs 无窗口端到端自检（Task 37）。
//!
//! 薄入口：真正的自检逻辑在 `ffmpegfreeui_rs_platform::self_test`（app `--self-test` 共用）。
//!
//! 用法：
//! ```bash
//! scripts/cargo.sh run -p ffmpegfreeui-rs-platform --bin ffmpegfreeui-rs-self-test -- artifacts/self-test
//! ```

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let work_dir = std::env::args_os()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("artifacts/self-test"));
    let report = ffmpegfreeui_rs_platform::self_test::run_self_test(&work_dir);
    for line in &report.summary_lines {
        println!("{line}");
    }
    if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
