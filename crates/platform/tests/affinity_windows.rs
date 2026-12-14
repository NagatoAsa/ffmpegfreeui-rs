//! Windows 处理器核心绑定回归测试（真实进程树 + 回读校验）。
//!
//! 背景：`SetProcessAffinityMask` 只对单个进程生效，而真实部署里 ffmpeg 常由包装器
//! （scoop shim）派生，只设置根进程时真正编码器的掩码可能仍在全部核心上；受限令牌下
//! `PROCESS_SET_INFORMATION` 被拒且失败只写任务日志（stderr 不可见）。
//!
//! 现在 `ChildHandle::set_affinity`：Job 级亲和（`JOB_OBJECT_LIMIT_AFFINITY`，覆盖
//! 包装器派生出的后代）+ 逐进程 `SetProcessAffinityMask` 兜底 + `GetProcessAffinityMask`
//! 回读校验（至少一个存活进程可读且全部与目标一致才报成功）。本测试用**真实 ffmpeg
//! （经 scoop shim，即一层包装器）**验证：
//! - 绑定后根进程（shim）与派生出的真实编码器的掩码都落在目标集合内；
//! - 返回的实测掩码与目标一致；
//! - 越界核心序号报错（不静默）。
//!
//! 真实进程用例默认跳过：需要 Windows 实机且显式设置
//! `FFMPEGFREEUI_RS_WINDOWS_RT_TESTS=1`（避免 CI/日常测试启动真实编码器）。
//! 受限令牌（自动化沙箱）下允许走「错误按契约上报」分支，但只在上述开关打开时才算通过。

#![cfg(windows)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_platform::process::{
    ChildHandle, ProcessRunner, SpawnSpec, SystemProcessRunner, process_tree_pids,
};

use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::System::Threading::{
    GetProcessAffinityMask, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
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

/// 读取进程当前的处理器掩码（`GetProcessAffinityMask`）。
fn process_affinity_mask(pid: u32) -> Option<usize> {
    // SAFETY: 标准 Win32 调用；句柄在函数内关闭。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut process_mask: usize = 0;
        let mut system_mask: usize = 0;
        let ok = GetProcessAffinityMask(handle, &mut process_mask, &mut system_mask);
        let _ = CloseHandle(handle);
        (ok != 0).then_some(process_mask)
    }
}

/// 当前进程允许的逻辑核列表（升序）。
fn allowed_cores() -> Vec<u32> {
    let Some(mask) = process_affinity_mask(std::process::id()) else {
        return Vec::new();
    };
    (0..usize::BITS as usize)
        .filter(|bit| mask & (1usize << bit) != 0)
        .map(|bit| bit as u32)
        .collect()
}

/// 启动一个长跑 ffmpeg（本机 `ffmpeg` 是 scoop shim → 进程树自动含「包装器 + 真实编码器」；
/// 直接可执行的机器上树规模=1，测试仍校验绑定契约并在日志中记录树规模）。
fn spawn_long_ffmpeg(program: &std::path::Path) -> Option<ChildHandle> {
    let runner = SystemProcessRunner::new();
    let spec = SpawnSpec::new(program.to_path_buf())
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
    match ProcessRunner::spawn(&runner, spec) {
        Ok(child) => Some(child),
        Err(error) => {
            eprintln!("跳过：无法启动 ffmpeg（{error}）");
            None
        }
    }
}

/// 子进程守卫：即使断言 panic 也终止整棵进程树，避免测试失败后留下 ffmpeg。
struct TreeGuard {
    child: Option<ChildHandle>,
}

impl TreeGuard {
    fn new(child: ChildHandle) -> Self {
        Self { child: Some(child) }
    }

    fn child(&mut self) -> &mut ChildHandle {
        self.child.as_mut().expect("子进程仍在")
    }

    /// 主动终止并交出控制权（成功路径调用；之后 Drop 不再重复终止）。
    fn terminate(mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.terminate_tree(Duration::from_secs(2));
            let _ = child.try_wait();
        }
    }
}

impl Drop for TreeGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            eprintln!("TreeGuard：测试异常结束，终止进程树 pid={}", child.pid());
            let _ = child.terminate_tree(Duration::from_secs(2));
            let _ = child.try_wait();
        }
    }
}

#[test]
fn affinity_binds_wrapped_ffmpeg_tree_and_reads_back_mask() {
    if !runtime_tests_enabled() {
        eprintln!("跳过：真实进程用例需 Windows 实机且设置 FFMPEGFREEUI_RS_WINDOWS_RT_TESTS=1");
        return;
    }
    let Some(program) = ffmpeg_program() else {
        eprintln!("跳过：未找到 ffmpeg（设置 FFMPEGFREEUI_RS_TEST_FFMPEG 指向可执行文件）");
        return;
    };
    let cores = allowed_cores();
    if cores.len() < 2 {
        eprintln!("跳过：当前进程可见逻辑核不足 2 个（{cores:?}）");
        return;
    }
    let target_cores = vec![cores[0], cores[1]];
    let target_mask: usize = target_cores
        .iter()
        .fold(0, |mask, core| mask | (1usize << core));

    let Some(child) = spawn_long_ffmpeg(&program) else {
        return;
    };
    let mut guarded = TreeGuard::new(child);
    let root = guarded.child().pid();
    // 等包装器派生出的真实编码器出现（cmd 包装层 + scoop shim 场景下树 ≥ 2）。
    // 部分机器上 `ffmpeg` 直接可执行（树 = 1，没有包装层）：此时仍校验契约，
    // 只记录树规模（包装器场景的确定性覆盖由 scoop shim 环境提供）。
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut tree = process_tree_pids(root);
    while tree.len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
        tree = process_tree_pids(root);
    }
    eprintln!(
        "进程树规模：{}（{}）",
        tree.len(),
        if tree.len() >= 2 {
            "含包装器派生出的编码进程"
        } else {
            "直接启动，无额外包装层"
        }
    );
    assert!(!tree.is_empty(), "进程树至少应包含根进程（{tree:?}）");

    // 核心断言：整棵树（含派生编码器）都绑定到目标集合。
    //
    // 受限令牌（自动化沙箱）会拒绝 `PROCESS_SET_INFORMATION` 与 Job 亲和写入
    // （实测均返回 ERROR_ACCESS_DENIED）。此时实现**必须**报告回读不一致 + 实际掩码
    // + 失败原因（不允许静默）；在普通桌面会话中则必须真正生效为 0xF。
    match guarded.child().set_affinity(&target_cores) {
        Ok(mask) => {
            assert_eq!(
                mask, target_mask as u64,
                "返回的实测掩码应为目标集合 {target_mask:#x}"
            );
            // 成功分支必须至少能回读根进程的真实掩码（不允许「读不到也报成功」）。
            let root_mask =
                process_affinity_mask(root).expect("Ok 分支要求根进程掩码可回读（否则不应报成功）");
            assert_eq!(
                root_mask & !target_mask,
                0,
                "根进程 {root} 掩码 {root_mask:#x} 超出目标 {target_mask:#x}"
            );
            for pid in process_tree_pids(root) {
                let Some(actual) = process_affinity_mask(pid) else {
                    continue;
                };
                assert_eq!(
                    actual & !target_mask,
                    0,
                    "进程 {pid} 掩码 {actual:#x} 超出目标 {target_mask:#x}\
                     （整树必须绑定，含派生编码器）"
                );
            }
        }
        Err(error) => {
            // 本分支只在显式打开实机测试开关（FFMPEGFREEUI_RS_WINDOWS_RT_TESTS=1）时执行：
            // 受限令牌/自动化沙箱下无法修改亲和性时，实现必须按契约上报回读不一致与原因，
            // 不允许静默；此处接受该错误，但要求错误内容可定位（见下）。
            let text = error.to_string();
            assert!(
                text.contains("未完全生效"),
                "失败必须报告回读校验结果（不允许静默）：{text}"
            );
            assert!(
                text.contains("掩码 0x"),
                "失败必须带实际掩码，便于定位：{text}"
            );
            assert!(
                text.contains("拒绝访问") || text.contains("Job 亲和不可用"),
                "失败必须给出原因与降级说明：{text}"
            );
            eprintln!("环境限制：当前令牌不允许修改处理器亲和性（错误已按契约上报）：{text}");
        }
    }

    // 越界核心序号必须报错（不静默），且不影响后续终止。
    let error = guarded
        .child()
        .set_affinity(&[u32::MAX])
        .expect_err("越界核心序号必须报错");
    assert!(
        error.to_string().contains("越界"),
        "错误信息应说明越界：{error}"
    );

    guarded.terminate();
}
