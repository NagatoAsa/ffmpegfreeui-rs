//! Windows 进程级 suspend/resume 回归测试（真实进程树）。
//!
//! 背景：Windows 上点「暂停」后任务曾仍显示「正在处理」、输出与 CPU 继续增长。
//! 两个成因：
//!
//! 1. 旧实现只对**根进程**暂停，而真实部署里 `ffmpeg` 常由包装器启动
//!    （scoop shim → `apps\ffmpeg\…\ffmpeg.exe`），真正的编码进程不会被冻结；
//! 2. `OpenProcess(PROCESS_SUSPEND_RESUME)` 在受限令牌/沙箱下会被拒绝
//!    （`STATUS_ACCESS_DENIED`），暂停完全失败。
//!
//! 现在 `ChildHandle::suspend/resume` 走「按线程挂起整棵进程树」（`SuspendThread`），
//! 并在根挂起后重新枚举至稳定、聚合后代失败。本测试用**真实 ffmpeg 进程**验证：
//!
//! - 暂停后整棵进程树的 CPU 时间冻结；
//! - 恢复后 CPU 时间重新推进；
//! - 终止后整棵树消失（无残留进程）。
//!
//! 真实进程用例默认跳过：需要 Windows 实机且显式设置
//! `FFMPEGFREEUI_RS_WINDOWS_RT_TESTS=1`（避免 CI/日常测试启动真实编码器）。

#![cfg(windows)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_platform::process::{
    process_tree_pids, ProcessRunner, SpawnSpec, SystemProcessRunner,
};

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
use windows_sys::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// 实机（真实 ffmpeg 进程）用例开关：默认跳过，避免 CI/日常测试产生真实副作用。
fn runtime_tests_enabled() -> bool {
    std::env::var("FFMPEGFREEUI_RS_WINDOWS_RT_TESTS").as_deref() == Ok("1")
}

/// 找到可用的 ffmpeg（`FFMPEGFREEUI_RS_TEST_FFMPEG` 优先，否则 PATH 上的 `ffmpeg`）。
fn ffmpeg_program() -> Option<PathBuf> {
    if let Ok(value) = std::env::var("FFMPEGFREEUI_RS_TEST_FFMPEG") {
        let path = PathBuf::from(value);
        if path.is_file() {
            return Some(path);
        }
    }
    let program = PathBuf::from("ffmpeg");
    let ready = std::process::Command::new(&program)
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    ready.then_some(program)
}

/// 单个进程的 CPU 时间（内核 + 用户，毫秒）；进程不存在/无权限返回 0。
fn process_cpu_millis(pid: u32) -> u64 {
    // SAFETY: 标准 Win32 调用；句柄在函数内关闭。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return 0;
        }
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user);
        let _ = CloseHandle(handle);
        if ok == 0 {
            return 0;
        }
        let to_ms = |time: FILETIME| -> u64 {
            let ticks = ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64;
            ticks / 10_000
        };
        to_ms(kernel) + to_ms(user)
    }
}

/// 整棵进程树的 CPU 时间合计（毫秒）。
fn tree_cpu_millis(root: u32) -> u64 {
    process_tree_pids(root)
        .iter()
        .map(|pid| process_cpu_millis(*pid))
        .sum()
}

/// 等 CPU 时间出现增长（说明编码真的在跑）；超时返回 false。
fn wait_cpu_growth(root: u32, baseline: u64, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if tree_cpu_millis(root) > baseline {
            return true;
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    false
}

#[test]
fn suspend_freezes_whole_process_tree_and_resume_restarts_it() {
    if !runtime_tests_enabled() {
        eprintln!("跳过：真实进程用例需 Windows 实机且设置 FFMPEGFREEUI_RS_WINDOWS_RT_TESTS=1");
        return;
    }
    let Some(program) = ffmpeg_program() else {
        eprintln!("跳过：未找到 ffmpeg（设置 FFMPEGFREEUI_RS_TEST_FFMPEG 指向 ffmpeg 可执行文件）");
        return;
    };
    let runner = SystemProcessRunner::new();
    let spec = SpawnSpec::new(program)
        .args([
            "-hide_banner",
            "-nostdin",
            "-y",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=30:duration=20",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-f",
            "null",
            "NUL",
        ])
        .extra_redirect_progress(false);
    let mut child = match runner.spawn(spec) {
        Ok(child) => child,
        Err(error) => {
            eprintln!("跳过：无法启动 ffmpeg（{error}）");
            return;
        }
    };
    let root = child.pid();

    // 1) 等编码真的开始（CPU 增长 + 进程树至少 1 个进程）。
    let baseline = tree_cpu_millis(root);
    assert!(
        wait_cpu_growth(root, baseline, Duration::from_secs(10)),
        "ffmpeg 启动后 CPU 时间应增长（pid={root}）"
    );
    let tree = process_tree_pids(root);
    assert!(tree.contains(&root), "进程树必须包含根进程：{tree:?}");

    // 2) 暂停整棵树 → CPU 时间必须冻结。
    child.suspend().expect("暂停整棵进程树失败");
    std::thread::sleep(Duration::from_millis(250));
    let frozen_from = tree_cpu_millis(root);
    std::thread::sleep(Duration::from_millis(500));
    let frozen_to = tree_cpu_millis(root);
    assert!(
        frozen_to <= frozen_from + 40,
        "暂停后整棵进程树应冻结（含包装器子进程）：{frozen_from}ms → {frozen_to}ms（树 {tree:?}）"
    );

    // 3) 恢复 → CPU 时间必须重新推进。
    child.resume().expect("恢复整棵进程树失败");
    assert!(
        wait_cpu_growth(root, frozen_to, Duration::from_secs(10)),
        "恢复后整棵进程树应重新消耗 CPU"
    );

    // 4) 终止 → 整棵树消失（无残留进程）。
    child
        .terminate_tree(Duration::from_secs(2))
        .expect("终止进程树失败");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        // 根进程用句柄确认已退出（进程对象在句柄关闭前仍可 OpenProcess，不能用
        // `OpenProcess` 判断根进程是否存活）。
        let reaped = child.try_wait().expect("try_wait 失败").is_some();
        let alive: Vec<u32> = process_tree_pids(root)
            .into_iter()
            .filter(|pid| *pid != root)
            .filter(|pid| process_exists(*pid))
            .collect();
        if reaped && alive.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "终止后仍有残留进程：根 {root}（已退出 {reaped}）后代 {alive:?}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 进程是否仍存在（能打开查询句柄即视为存在）。
fn process_exists(pid: u32) -> bool {
    // SAFETY: 标准 Win32 调用；失败即表示进程不存在或无权限（两者都视为已结束）。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let _ = CloseHandle(handle);
        true
    }
}
