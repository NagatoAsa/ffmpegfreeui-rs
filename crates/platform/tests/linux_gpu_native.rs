#![cfg(target_os = "linux")]

//! Linux 原生 GPU provider 的产品路径契约测试。
//!
//! 本文件作为独立集成测试编译 `ffmpegfreeui-rs-platform` 时**不会启用 `cfg(test)`**，因此
//! 验证的是真实产品代码：Linux 监控已不再通过 PATH 查找/启动 `nvidia-smi`。
//! 无 GPU/容器环境下同样应安全降级（`GpuSnapshot::Unavailable`），不 panic。

use std::path::{Path, PathBuf};
use std::time::Duration;

use ffmpegfreeui_rs_platform::gpu;
use ffmpegfreeui_rs_platform::monitor::{Monitor, detect_gpus};

/// 子进程标记：由父测试通过 `Command.env` 注入，只在独立子进程内运行采样断言。
const GPU_CHILD_ENV: &str = "FFMPEGFREEUI_RS_LINUX_GPU_TEST_CHILD";
/// 子进程用于断言假 `nvidia-smi` 未被触发的标记文件路径。
const GPU_MARKER_ENV: &str = "FFMPEGFREEUI_RS_LINUX_GPU_MARKER";
/// 子进程仅运行该测试。
const GPU_TEST_NAME: &str = "monitor_product_path_does_not_spawn_nvidia_smi";

/// 带自动清理的临时目录。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-linux-gpu-contract-{tag}-{}-{stamp}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时目录");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 产品路径绝不能再 spawn `nvidia-smi`：把 PATH 换成一个只会留下标记文件的假
/// `nvidia-smi`，连续采样监控后断言标记不存在。
#[test]
fn monitor_product_path_does_not_spawn_nvidia_smi() {
    // 子进程继承父测试通过 Command.env 设置的初始 PATH；本测试自身不修改进程环境。
    if std::env::var_os(GPU_CHILD_ENV).is_some() {
        let marker = PathBuf::from(
            std::env::var_os(GPU_MARKER_ENV).expect("子进程缺少假 nvidia-smi 标记文件路径"),
        );
        let mut monitor = Monitor::new();
        // 采样约 1 秒，便于外部 `ps` 观察本进程是否有 nvidia-smi 子进程。
        let mut samples = Vec::with_capacity(25);
        for _ in 0..25 {
            let sample = monitor.sample();
            assert_eq!(
                sample.gpus.len(),
                sample.gpu_engines.len(),
                "gpus 与 gpu_engines 必须一一对应"
            );
            samples.push(sample);
            std::thread::sleep(Duration::from_millis(40));
        }
        // UI 每次刷新数据源也会探测 GPU 列表，同样不能 spawn。
        let devices = detect_gpus();
        let spawned = marker.exists();
        assert!(
            !spawned,
            "Linux 监控产品路径不应 spawn nvidia-smi（发现标记文件 {}）",
            marker.display()
        );
        eprintln!(
            "[Linux GPU 契约] 5 次采样 + detect_gpus 无 nvidia-smi；devices={} gpu={:?}",
            devices.len(),
            samples.last().map(|sample| &sample.gpu)
        );
        return;
    }

    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    let root = TempDir::new("no-nvidia-smi");
    let marker = root.path().join("spawned");
    let fake = root.path().join("nvidia-smi");
    std::fs::write(
        &fake,
        format!("#!/bin/sh\n: > '{}'\nexit 0\n", marker.display()),
    )
    .expect("写入假 nvidia-smi");
    let mut permissions = std::fs::metadata(&fake)
        .expect("读取假 nvidia-smi 权限")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&fake, permissions).expect("设置可执行权限");

    let exe = std::env::current_exe().expect("定位当前测试程序");
    let output = Command::new(&exe)
        .args([GPU_TEST_NAME, "--nocapture", "--test-threads=1"])
        .env("PATH", root.path())
        .env(GPU_CHILD_ENV, "1")
        .env(GPU_MARKER_ENV, &marker)
        .output()
        .expect("启动 Linux GPU 隔离测试子进程");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "Linux GPU 隔离测试子进程失败\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("1 passed; 0 failed"),
        "Linux GPU 隔离子进程未恰好执行 1 个目标用例\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !marker.exists(),
        "Linux 监控产品路径不应 spawn nvidia-smi（发现标记文件 {}）",
        marker.display()
    );
}

/// 真实 Monitor 采样应保持 `gpus`/`gpu_engines` 对齐，数值/枚举不 panic。
#[test]
fn monitor_gpu_rows_are_aligned_and_bounded() {
    let mut monitor = Monitor::new();
    let first = monitor.sample();
    std::thread::sleep(Duration::from_millis(150));
    let second = monitor.sample();

    for sample in [&first, &second] {
        assert_eq!(sample.gpus.len(), sample.gpu_engines.len());
        assert_eq!(sample.gpus.first(), Some(&sample.gpu));
        for engines in &sample.gpu_engines {
            for engine in engines {
                assert!(
                    (0.0..=100.0).contains(&engine.utilization_percent),
                    "引擎占用应在 0..=100：{engine:?}"
                );
            }
        }
    }

    let adapters = gpu::enumerate_adapters();
    if adapters.is_empty() {
        eprintln!(
            "[Linux GPU 契约] 本机无 DRM GPU/容器环境：降级为 {:?}",
            second.gpus
        );
        return;
    }
    assert_eq!(
        second.gpus.len(),
        adapters.len(),
        "原生采样器应覆盖全部枚举适配器"
    );
    eprintln!(
        "[Linux GPU 契约] adapters={adapters:#?} second.gpus={:#?} second.engines={:#?}",
        second.gpus, second.gpu_engines
    );
}

/// 适配器枚举的静态契约：序号连续、名称为空/非空都不 panic。
#[test]
fn native_adapter_enumeration_contract() {
    let adapters = gpu::enumerate_adapters();
    for (index, adapter) in adapters.iter().enumerate() {
        assert_eq!(adapter.index, index, "枚举序号必须连续");
        assert!(!adapter.name.is_empty(), "适配器名称不应为空");
        assert!(
            adapter.name.len() < 512,
            "适配器名称异常长：{}",
            adapter.name
        );
    }
    eprintln!("[Linux GPU 契约] enumerate_adapters = {adapters:#?}");
}
