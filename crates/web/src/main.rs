//! `ffmpegfreeui-rs-web` 入口：解析参数/env（含 `--help`/`--version` 提前退出）→
//! `--health-check` 模式（不取锁/不启动）→ 构造 tokio 运行时 → [`run`] → 退出码/错误打印。
//!
//! 退出码：`--help`/`--version`/正常优雅关闭/健康检查 200 → 0；健康检查失败 →
//! 1；数据目录锁 → 1；配置/认证/媒体根/数据目录不可写 → 2；绑定失败 → 3。
//! 认证校验（缺密码、`--web-no-auth` 非回环、`web-auth.json`/密码文件 IO 失败）在
//! `AppState::bootstrap` 内完成并映射为退出码 2。

#![forbid(unsafe_code)]

use std::process::ExitCode;

use ffmpegfreeui_rs_web::{WebConfig, run, run_health_check};

fn main() -> ExitCode {
    let config = match WebConfig::from_args_env(std::env::args_os().skip(1)) {
        Ok(config) => config,
        Err(error) => {
            eprintln!("[ffmpegfreeui-rs-web][错误] {error}");
            return ExitCode::from(error.exit_code());
        }
    };

    // --health-check：只做 HTTP GET 并退出（200 → 0，否则 1）；不取数据锁、不启动服务。
    if let Some(url) = config.health_check.as_deref() {
        return match run_health_check(url) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("[ffmpegfreeui-rs-web][错误] 健康检查失败：{error}");
                ExitCode::from(1)
            }
        };
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("[ffmpegfreeui-rs-web][错误] 创建异步运行时失败：{error}");
            return ExitCode::from(1);
        }
    };

    match runtime.block_on(run(config)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("[ffmpegfreeui-rs-web][错误] {error}");
            ExitCode::from(error.exit_code())
        }
    }
}
