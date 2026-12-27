//! `platform-wasm` 不支持操作的显式错误/空数据契约。
//!
//! 这些测试在 native 目标上编译运行（平台 shim 本身不依赖 wasm32 运行时），验证浏览器端
//! 不会伪造本机文件/进程/监控/窗口成功；真实的浏览器行为由 wasm 构建与端到端及容器验证覆盖。

use std::path::Path;

use ffmpegfreeui_rs_platform_wasm::process::ProcessRunner;
use ffmpegfreeui_rs_platform_wasm::{fs, gpu, monitor, paths, process, window_drag, window_env};

#[test]
fn unsupported_fs_ops_return_explicit_error() {
    let path = Path::new("/tmp/webui-should-not-touch");
    let checks: Vec<Result<(), String>> = vec![
        fs::read(path).map(|_| ()),
        fs::read_to_string(path).map(|_| ()),
        fs::write(path, b"data"),
        fs::read_dir(path).map(|_| ()),
        fs::create_dir_all(path),
        fs::remove_file(path),
        fs::rename(path, Path::new("/tmp/webui-other")),
    ];
    for result in checks {
        let error = result.expect_err("浏览器端文件/目录操作必须显式失败");
        assert!(
            error.contains("Web 端不支持"),
            "错误文案应明确说明 Web 端不支持：{error}"
        );
    }
    assert!(!fs::exists(path), "exists 不探测本机文件，恒为 false");
    assert!(paths::open_file(path).is_err());
    let reveal = paths::reveal_many(&[path.to_path_buf()]);
    assert!(!reveal.is_success());
    assert_eq!(reveal.failed_files(), 1);
    assert!(reveal.failures[0].error.contains("Web 端不支持"));
}

#[test]
fn unsupported_process_spawn_returns_error() {
    let runner = process::SystemProcessRunner::new();
    let spec = process::SpawnSpec::new("ffmpeg")
        .arg("-version")
        .extra_redirect_progress(true);
    let error = runner
        .spawn(spec)
        .expect_err("浏览器端不得伪造进程启动成功");
    let message = error.to_string();
    assert!(
        message.contains("Web 端不支持"),
        "进程错误文案应明确：{message}"
    );
    assert!(
        process::ProcessError::new("x").to_string().contains('x'),
        "ProcessError 保留错误文本"
    );
}

#[test]
fn unsupported_monitor_sample_returns_empty_not_fake() {
    let mut monitor = monitor::Monitor::new();
    let sample = monitor.sample();
    assert!(sample.cpu.per_core.is_empty(), "不得伪造每核占用");
    assert_eq!(sample.cpu.total, 0.0);
    assert_eq!(sample.mem.total_bytes, 0);
    assert_eq!(sample.mem.free_bytes, 0);
    assert_eq!(sample.mem.used_bytes(), 0);
    assert_eq!(sample.mem.usage_percent(), 0.0);
    assert_eq!(sample.gpu, monitor::GpuSnapshot::Unavailable);
    assert!(sample.gpus.is_empty());
    assert!(sample.gpu_engines.is_empty());
    assert!(monitor.sample_process(1234).is_none());
    assert_eq!(monitor.gpu_backend(), &monitor::GpuBackend::Unavailable);
    assert!(monitor::detect_cpu_groups().is_empty());
    assert!(monitor::detect_gpus().is_empty());
    assert!(gpu::enumerate_adapters().is_empty());
    assert!(
        monitor::disk_usage("/").is_err(),
        "磁盘容量只能来自服务端，不得读取本机 statvfs"
    );
    // 新补齐的数据类型保持与原生 platform 相同的“空/不可用”语义。
    let unavailable = monitor::GpuSnapshot::Unavailable;
    assert!(!unavailable.is_available());
    let empty = monitor::GpuSnapshot::sample(&monitor::GpuBackend::Unavailable);
    assert_eq!(empty, monitor::GpuSnapshot::Unavailable);
    assert_eq!(
        gpu::EngineKind::from_engtype("Pixel"),
        gpu::EngineKind::Other
    );
    assert_eq!(gpu::GpuVendor::Other.label(), "其它");
}

#[test]
fn unsupported_window_and_host_integrations_are_explicit() {
    assert!(window_drag::take_dropped_paths().is_empty());
    assert_eq!(
        window_env::WindowBackendHost::current(),
        window_env::WindowBackendHost::Other
    );
    assert!(!window_env::window_backend_setting_available_here());
    assert!(window_env::window_backend_setting_available(
        window_env::WindowBackendHost::Linux
    ));
}

#[test]
fn gpu_samplers_are_unavailable_on_wasm() {
    // 浏览器端没有本机 GPU 采样器：构造恒返回 None、采样为空（不伪造读数）。
    // 系统文件选择器的不可用契约在 `crates/ui/src/native_picker.rs` 的
    // `native_picker_unavailable_on_wasm`（真实策略/错误行为）与
    // `crates/ui/tests/wasm_source_policy.rs` 中测试。
    assert!(gpu::GpuSampler::new().is_none());
    assert!(gpu::ProcessGpuSampler::new(1).is_none());
    let mut sampler = gpu::GpuSampler;
    assert!(sampler.sample().is_empty());
    let mut process = gpu::ProcessGpuSampler;
    assert!(process.sample().is_none());
}
