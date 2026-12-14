//! ffmpegfreeui-rs 可执行入口：解析命令行 → 解析启动参数 → 单实例 → 数据目录/设置 →
//! 事件总线 → 启动 UI。
//!
//! 启动参数（与 3FUI 语义一致）：
//! - `-i <文件>` + `--preset-file <预设>`：加入编码队列的预设任务；
//! - `-ffmpeg <参数...>`：独立命令行任务（去掉开头 ffmpeg 可执行名）；
//! - `--in-point` / `--out-point`：写参数面板并强制粗剪；
//! - `-test`：阻塞式信息模态「哔哔」（3FUI `MsgBox(..., Information)`）；
//! - `fullscreen`：无边框最大化启动(3FUI `FormBorderStyle.None` + `WindowState.Maximized`)。
//!
//! 队列引擎：启动时由 [`queue_wiring::QueueRuntime`] 接入 `AppBus`；
//! 启动恢复由引擎静默完成（：`QueueTasks.json` → 断开判定/旧缓存迁移，无用户提示）
//! 启动参数/单实例请求转换为队列命令，`QueueEvent` 转发为 `AppEvent`；
//! 退出时按 3FUI `FormClosing` 语义（`其他初始化.vb:135-179`）：UI 先确认并立即保存队列
//! （失败可取消退出），然后引擎 **Detach**（默认不杀运行中任务，重启后恢复为断开）。
//! 第二次启动通过单实例 socket 把参数转发给已运行实例。

#![forbid(unsafe_code)]
// 发布版 Windows 使用 GUI 子系统：双击不弹命令行窗口；CLI 输出由
// `ffmpegfreeui_rs_platform::console::prepare_stdio` 在检测到父控制台时恢复（调试版保留控制台便于开发）。
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod bus;
mod cli;
mod queue_bridge;
mod queue_wiring;
mod single_instance;
mod tool_host;
mod ui_event_sink;

use std::path::Path;
use std::process::ExitCode;

use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::ffmpeg::resolve as resolve_ffmpeg;

use bus::AppBus;
use single_instance::{AcquireOutcome, SingleInstanceListener};

fn main() -> ExitCode {
    // 原始参数保留一份：单实例转发时原样转给已运行实例。
    let raw_args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    let cli = cli::Cli::parse(raw_args.iter().cloned());

    // Windows GUI 子系统：只有 CLI 模式才需要接回父控制台打印输出。
    //
    // GUI 主路径若 attach 父控制台，进程会挂在该控制台名下，关闭终端窗口时
    // Windows 发 `CTRL_CLOSE_EVENT` 直接结束进程 → 跳过保存队列/Detach/释放系统状态。
    // 因此仅在 `--help`/`--version`/`--self-test`（或显式 `FFMPEGFREEUI_RS_ATTACH_CONSOLE=1`
    // 调试开关）时接回控制台。
    #[cfg(windows)]
    if cli.help
        || cli.version
        || cli.self_test.is_some()
        || std::env::var_os("FFMPEGFREEUI_RS_ATTACH_CONSOLE").is_some()
    {
        ffmpegfreeui_rs_platform::console::prepare_stdio();
    }

    if cli.help {
        cli::print_help();
        return ExitCode::SUCCESS;
    }
    if cli.version {
        cli::print_version();
        return ExitCode::SUCCESS;
    }

    // 3FUI 兼容启动参数（首启）。
    let startup = cli::parse_startup_args(&cli.startup_args);

    // --self-test：无窗口端到端自检（只使用指定目录，不读写用户数据目录/不启动 UI）。
    match cli.self_test_directory() {
        Ok(Some(work_dir)) => return run_self_test_command(work_dir),
        Ok(None) => {}
        Err(message) => {
            eprintln!("[ffmpegfreeui-rs][错误] {message}");
            return ExitCode::FAILURE;
        }
    }

    // --ffmpeg/--ffprobe/--ffplay：会话级路径覆盖（不写回设置；显式覆盖必须可用，否则启动即失败）。
    // 非法覆盖在打印前先接回父控制台：发布版 Windows 使用 GUI 子系统（无控制台），
    // 交互终端里直接 eprintln 不可见；GUI 主路径（覆盖合法）不接回控制台，
    // 避免进程挂在终端名下（关闭终端会连带结束进程）。
    // 该错误可见性仍需 Windows 交互终端实机复核（当前开发环境为 Linux，未实机验证）。
    let path_overrides = match cli.ffmpeg_path_overrides() {
        Ok(overrides) => overrides,
        Err(message) => {
            #[cfg(windows)]
            ffmpegfreeui_rs_platform::console::prepare_stdio();
            eprintln!("[ffmpegfreeui-rs][错误] {message}");
            return ExitCode::FAILURE;
        }
    };

    // 数据目录优先级：--data-dir > FFMPEGFREEUI_RS_DATA_DIR > 可执行文件目录/data。
    let paths = DataPaths::resolve(cli.data_dir.as_deref());
    if let Err(err) = paths.ensure_dirs() {
        eprintln!(
            "[ffmpegfreeui-rs][警告] 无法创建数据目录 {}：{err}",
            paths.root.display()
        );
    }
    // 便携版：把本次运行的实际数据目录登记给 core/platform 的运行时临时文件入口
    // （core 的 `runtime_tmp_dir()`）。`--data-dir`/环境变量覆盖时必须与数据目录一致，
    // 否则 core/platform 会退回 `<可执行文件目录>/data/tmp`；目录本身已由 `ensure_dirs` 创建。
    if !ffmpegfreeui_rs_core::settings::set_runtime_tmp_dir(paths.tmp_dir.clone()) {
        eprintln!("[ffmpegfreeui-rs][警告] 运行时临时目录已注册，跳过重复设置");
    }

    // 首次运行写入默认设置文件；读取失败时回退默认值（不阻塞启动）。
    let settings = paths.load_or_default();
    if !paths.settings_file.is_file() {
        match paths.save_atomic(&settings) {
            Ok(()) => {}
            Err(err) => eprintln!("[ffmpegfreeui-rs][警告] 无法保存默认设置：{err}"),
        }
    }

    // 窗口后端决定在创建任何线程之前完成：此处进程仍只有主线程，下面的
    // `acquire_single_instance` 在首实例绑定成功时会启动单实例 accept 线程，之后队列引擎、
    // 事件日志/分发线程和 UI 后台线程才会陆续创建。解析只读环境、不修改进程环境；
    // 结果传给 UI，Linux 的 X11 强制由创建事件循环时的 winit builder 完成。
    let prepared_window_backend =
        ffmpegfreeui_rs_platform::window_env::prepare_window_backend(settings.ui.linux_backend);

    // 会话级设置副本：CLI 路径覆盖优先，未覆盖项保持设置原值；原设置对象不被修改，
    // 因此在 UI 保存设置/退出兜底保存时不会把会话覆盖持久化到 Settings.json。
    let session_settings = settings_with_path_overrides(&settings, &path_overrides);
    if !path_overrides.is_empty() {
        eprintln!(
            "[ffmpegfreeui-rs] CLI 路径覆盖仅本次运行（不写入设置）：{}",
            path_overrides.summary()
        );
    }

    // 应用级事件总线：启动参数、单实例转发与后台错误都汇总到这里。
    let app_bus = AppBus::new();

    //  复审：单实例判定必须在**队列引擎启动之前**完成。
    // 否则第二实例在等待转发应答（最长 2s）期间，引擎 startup 的 500ms 去抖保存会与
    // 主实例并发写/删 `QueueTasks.json`；Forwarded 分支转发参数后立即退出、不启动引擎。
    let screenshot_mode = cli.screenshot.is_some();
    // 3FUI `ApplicationEvents.vb:52-55`：`fullscreen` 只在首启生效（无边框最大化）。
    let fullscreen = startup.fullscreen;
    let instance_enabled = should_use_single_instance(screenshot_mode);
    let single_instance = acquire_single_instance(instance_enabled, &raw_args);
    if single_instance.exit_now {
        return ExitCode::SUCCESS;
    }

    // UI 事件桥（Notice/PanelPatch/启动参数/退出请求/错误模态）：必须在队列引擎启动前安装，
    // 否则启动恢复失败(`QueueLoadFailed`)的「恢复失败」Critical 模态事件会丢失。
    let ui_sink = std::sync::Arc::new(ui_event_sink::AppUiEventSink::new());
    if ui_event_sink::install_ui_event_sink(std::sync::Arc::clone(&ui_sink)).is_err() {
        eprintln!("[ffmpegfreeui-rs][警告] UI 事件 sink 已安装，跳过重复安装");
    }

    // ffmpeg 路径（队列引擎内部也会解析一次；这里保留一份供工具宿主/日志使用）。
    let resolved_ffmpeg_paths = {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        resolve_ffmpeg(&session_settings.paths, &exe_dir).ok()
    };
    // 启动日志记录实际解析结果：从桌面启动时可在 journalctl 中确认用的是哪个 ffmpeg
    // （自动探测可能命中发行版裁剪版，如 Fedora 的 ffmpeg-free）。
    match &resolved_ffmpeg_paths {
        Some(paths) => eprintln!(
            "[ffmpegfreeui-rs] ffmpeg：{}；ffprobe：{}{}",
            paths.ffmpeg.display(),
            paths.ffprobe.display(),
            if session_settings.paths.ffmpeg.trim().is_empty() {
                "（ffmpeg 路径留空，自动探测）"
            } else {
                ""
            }
        ),
        None => eprintln!("[ffmpegfreeui-rs][警告] 未找到可用的 ffmpeg / ffprobe"),
    }

    // 队列引擎接线：ffmpeg 可用时启动单所有者引擎线程并接管 AppCommand。
    // 启动恢复由引擎 `startup` 静默完成（3FUI `FormMain_v6_Shown → 恢复持久化队列`
    // 无询问/无提示；坏文件由 `QueueLoadFailed` → UI 错误模态「恢复编码队列失败：…」）。
    let mut queue_runtime = start_queue_engine_if_allowed(
        !single_instance.exit_now,
        &session_settings,
        &paths,
        &app_bus,
    );
    if let Some(runtime) = &queue_runtime {
        eprintln!("[ffmpegfreeui-rs] 队列引擎已启动");
        // 队列页桥必须在 UI 启动前全局安装一次（ui::pages::queue 每帧读取）。
        if ffmpegfreeui_rs_ui::pages::queue::install_bridge(runtime.bridge()).is_err() {
            eprintln!("[ffmpegfreeui-rs][警告] 队列页桥已安装，跳过重复安装");
        }
        // 集成工具宿主（工具页执行/探测/加入队列）。
        if let Some(paths) = resolved_ffmpeg_paths.clone() {
            let queue_handle = runtime.queue.clone();
            let tools_host = std::sync::Arc::new(tool_host::AppToolsHost::new(
                paths,
                app_bus.clone(),
                Some(queue_handle),
            ));
            if ffmpegfreeui_rs_ui::pages::tools::install_host(tools_host).is_err() {
                eprintln!("[ffmpegfreeui-rs][警告] 工具宿主已安装，跳过重复安装");
            }
        }
    }

    // 启动参数投递进总线；单实例线程继续向同一总线上报。
    dispatch_startup_args(&app_bus, startup, "命令行");

    // 后台分发线程（持有监听器/服务，进程退出时随之结束）。
    let mut workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    // 后台事件转发线程：把 AppBus 事件推送给 UI 事件 sink 并记录精简日志；
    // 队列引擎未启动时兜底记录应用命令（便于排查启动参数）。
    workers.push(spawn_event_logger(app_bus.clone(), queue_runtime.is_none()));
    if let Some(listener) = single_instance.listener {
        workers.push(spawn_single_instance_dispatch(listener, app_bus.clone()));
    }
    // 启动 UI（既有 CLI/截图行为保持不变；新增 fullscreen 启动参数）。
    let data_root = paths.root.clone();
    let result = ffmpegfreeui_rs_ui::run_app_with_prepared_session_options(
        data_root,
        cli.screenshot,
        cli.page.clone(),
        fullscreen,
        path_overrides,
        prepared_window_backend,
    );

    // 系统休眠抑制兜底释放：UI 正常退出已在 `finish_quit` / `on_exit` 调用 shutdown；
    // 截图自动关闭或平台提前结束事件循环等路径在此再兜底一次，避免遗留
    // `systemd-inhibit` / `caffeinate` 子进程让系统一直无法休眠（幂等）。
    ffmpegfreeui_rs_platform::power::shutdown();

    // UI 退出：按 3FUI `FormClosing`（`其他初始化.vb:135-179`）语义收尾，顺序对齐源码：
    // - `:151` 立即保存队列（失败可取消退出）：由 UI 退出拦截流程调用
    //   `QueueBridge::save_queue_before_quit` → `QueueWiring::save_now`（引擎 `SaveQueueNow`）完成；
    // - `:159` 默认不停止运行中任务（`退出时清除所有任务=False`）：**统一 Detach**
    //   （停调度/停读管道/不杀子进程/立即保存；无运行任务时等价「保存后退出」），
    //   不触发 WaitRunning（旧 wait 会改写 Pending 的 allow_auto_start，3FUI FormClosing 不改任务字段）；
    // - `:161` 保存设置（UI 已保存，main 仅文件缺失兜底）；
    // - `:163` 停止调试播放器进程（ffmpeg 视频 / ffplay 音频）。
    let had_running_or_paused = queue_runtime
        .as_ref()
        .is_some_and(|runtime| runtime.queue.has_running_or_paused());
    if let Some(runtime) = queue_runtime.take() {
        let summary = runtime.shutdown_detach();
        let mode = if had_running_or_paused {
            "保留运行中任务（断开，重启后自动恢复）"
        } else {
            "队列已保存"
        };
        eprintln!(
            "[ffmpegfreeui-rs] 队列引擎已退出（{mode}；完成 {}，错误 {}，超时 {}）",
            summary.completed, summary.errors, summary.timed_out
        );
    }
    // 3FUI `其他初始化.vb:161 设置_v6.退出时保存设置`：UI 退出流程已保存设置；
    // main 只在设置文件缺失时兜底写回本次启动读到的设置，避免用旧内存副本覆盖 UI 的新设置。
    if !paths.settings_file.is_file()
        && let Err(err) = paths.save_atomic(&settings)
    {
        eprintln!("[ffmpegfreeui-rs][警告] 退出时保存设置失败：{err}");
    }
    // 3FUI `其他初始化.vb:163`：`If Form_v6_调试播放器.ffplayHandle <> IntPtr.Zero Then 停止`
    // （源码顺序在保存设置之后）：停止调试播放器进程组，避免退出后残留窗口。
    let stopped_players = stop_debug_player();
    if stopped_players > 0 {
        eprintln!("[ffmpegfreeui-rs] 已关闭调试播放器（{stopped_players} 个）");
    }
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("[ffmpegfreeui-rs][错误] 窗口运行失败：{err}");
            ExitCode::FAILURE
        }
    }
}

/// 单实例启动结果（复审：`Forwarded` 必须在启动队列引擎前退出）。
struct SingleInstanceStartup {
    /// 首实例的监听器（第二实例转发路径为 `None`）。
    listener: Option<SingleInstanceListener>,
    /// `true`：参数已转发给已运行实例，本进程立即退出（**不启动队列引擎/不写队列文件**）。
    exit_now: bool,
}

/// 单实例判定：`Forwarded`（参数已转发给已运行实例）→ 本进程必须立即退出，不得启动队列引擎。
///
///  复审问题：若先启动引擎，第二实例等待转发应答（最长 2s）期间引擎 startup 的
/// 500ms 去抖保存会与主实列并发写/删 `QueueTasks.json`；因此 acquire 必须在引擎之前。
fn single_instance_exit_now(outcome: &AcquireOutcome) -> bool {
    matches!(outcome, AcquireOutcome::Forwarded)
}

/// 抢单实例：首实例启动监听；已运行实例转发参数后标记退出；失败允许多开。
///
/// 必须在 [`queue_wiring::QueueRuntime::start`] **之前**调用（见 [`single_instance_exit_now`]）。
fn acquire_single_instance(instance_enabled: bool, raw_args: &[String]) -> SingleInstanceStartup {
    if !instance_enabled {
        return SingleInstanceStartup {
            listener: None,
            exit_now: false,
        };
    }
    let socket_path = single_instance::default_socket_path();
    let outcome = single_instance::acquire(&socket_path, raw_args);
    if single_instance_exit_now(&outcome) {
        eprintln!("[ffmpegfreeui-rs] 已向正在运行的实例转发启动参数，本进程退出");
        return SingleInstanceStartup {
            listener: None,
            exit_now: true,
        };
    }
    match outcome {
        AcquireOutcome::Primary(listener) => {
            eprintln!(
                "[ffmpegfreeui-rs] 单实例监听：{}（第二次启动的参数会转发到本实例）",
                listener.path().display()
            );
            SingleInstanceStartup {
                listener: Some(listener),
                exit_now: false,
            }
        }
        AcquireOutcome::Unavailable { reason } => {
            eprintln!("[ffmpegfreeui-rs][警告] 单实例不可用，允许多开：{reason}");
            SingleInstanceStartup {
                listener: None,
                exit_now: false,
            }
        }
        // `Forwarded` 已在上方提前返回；此分支仅为穷尽匹配。
        AcquireOutcome::Forwarded => SingleInstanceStartup {
            listener: None,
            exit_now: true,
        },
    }
}

/// 会话级设置副本：应用 CLI 路径覆盖（不修改原设置 → 不会被保存设置持久化）。
///
/// 覆盖优先于设置路径；未覆盖项保持原值（含工作目录）。
fn settings_with_path_overrides(
    settings: &Settings,
    overrides: &ffmpegfreeui_rs_ui::FfmpegPathOverrides,
) -> Settings {
    let mut session = settings.clone();
    session.paths = overrides.merged(&settings.paths);
    session
}

/// 按单实例判定启动队列引擎；`allowed=false`（第二实例转发路径）时**不启动引擎**。
fn start_queue_engine_if_allowed(
    allowed: bool,
    settings: &Settings,
    paths: &DataPaths,
    app_bus: &AppBus,
) -> Option<queue_wiring::QueueRuntime> {
    if allowed {
        queue_wiring::QueueRuntime::start(settings, paths, app_bus)
    } else {
        None
    }
}

/// 3FUI `其他初始化.vb:163`：退出时停止调试播放器（幂等）。
///
/// 播放器进程句柄由 `ffmpegfreeui_rs_ui::pages::player` 静态持有（UI 侧
/// `shutdown_player_process`：停止读管道、`terminate_tree(1s)` 终止进程组）；
/// 返回实际停止的播放器数量（没有调试播放器时为 0）。
fn stop_debug_player() -> usize {
    ffmpegfreeui_rs_ui::pages::player::shutdown_player_process()
}

/// 运行无窗口端到端自检并输出中文摘要；返回进程退出码（全通过 0，否则 1）。
fn run_self_test_command(work_dir: &Path) -> ExitCode {
    eprintln!(
        "[ffmpegfreeui-rs] 无窗口端到端自检开始：{}（不读写用户数据目录）",
        work_dir.display()
    );
    let report = ffmpegfreeui_rs_platform::self_test::run_self_test(work_dir);
    for line in &report.summary_lines {
        println!("{line}");
    }
    if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// 是否启用单实例：截图模式（自动化）与 `FFMPEGFREEUI_RS_NO_SINGLE_INSTANCE` 下禁用。
fn should_use_single_instance(screenshot_mode: bool) -> bool {
    !screenshot_mode && !env_flag("FFMPEGFREEUI_RS_NO_SINGLE_INSTANCE")
}

fn env_flag(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

/// 把启动参数投递到应用总线（由队列接线的命令消费线程处理），并记录中文日志。
fn dispatch_startup_args(app_bus: &AppBus, startup: cli::StartupArgs, source: &str) {
    if startup.is_empty() {
        return;
    }
    eprintln!(
        "[ffmpegfreeui-rs][启动参数] 来源：{source}；{}",
        startup.summary()
    );
    if startup.test_dialog {
        // 3FUI `功能/启动参数响应_v6.vb:43-44`：`MsgBox（"哔哔", MsgBoxStyle.Information）` 是
        // 阻塞式信息框；这里投递信息模态事件（UI 启动后显示，单「确定」）。
        eprintln!("[ffmpegfreeui-rs][启动参数] -test：哔哔（信息模态）");
        app_bus.send_event(bus::AppEvent::ShowInfoDialog {
            title: ffmpegfreeui_rs_core::PRODUCT_NAME.to_owned(),
            message: "哔哔".to_owned(),
        });
    }
    if app_bus.submit_startup_args(startup) {
        eprintln!("[ffmpegfreeui-rs][调试] 启动参数已进入 app 总线（由队列引擎消费）");
    }
}

/// 由原始命令行参数（例如单实例转发）解析出启动参数。
fn startup_from_argv(argv: Vec<String>) -> cli::StartupArgs {
    let received = cli::Cli::parse(argv);
    cli::parse_startup_args(&received.startup_args)
}

/// 后台事件转发线程：把总线事件推送给 UI 事件 sink 并记录日志（不阻塞通道，避免长时间运行内存增长）。
///
/// `log_commands=true`（队列引擎未启动时）同时记录命令，便于排查启动参数。
fn spawn_event_logger(app_bus: AppBus, log_commands: bool) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("ffmpegfreeui-rs-event-logger".to_string())
        .spawn(move || {
            let events = app_bus.event_receiver();
            if !log_commands {
                while let Ok(event) = events.recv() {
                    if let Some(sink) = ui_event_sink::ui_event_sink() {
                        sink.push_app_event(&event);
                    }
                    log_app_event(&event);
                }
                return;
            }
            let commands = app_bus.command_receiver();
            loop {
                crossbeam_channel::select! {
                    recv(commands) -> message => match message {
                        Ok(command) => eprintln!("[ffmpegfreeui-rs][调试] 应用命令（队列引擎未启动）：{command:?}"),
                        Err(_) => break,
                    },
                    recv(events) -> message => match message {
                        Ok(event) => {
                            if let Some(sink) = ui_event_sink::ui_event_sink() {
                                sink.push_app_event(&event);
                            }
                            log_app_event(&event);
                        }
                        Err(_) => break,
                    },
                }
            }
        })
        .expect("创建应用事件日志线程失败")
}

/// 精简记录应用事件（进度/日志类事件忽略，避免刷屏与内存增长）。
fn log_app_event(event: &bus::AppEvent) {
    match event {
        bus::AppEvent::Notice { level, message } => {
            eprintln!("[ffmpegfreeui-rs][通知:{level:?}] {message}");
        }
        bus::AppEvent::StartupArgsReceived(startup) => {
            eprintln!("[ffmpegfreeui-rs][启动参数] {}", startup.summary());
        }
        bus::AppEvent::PanelPatch(patch) => {
            eprintln!(
                "[ffmpegfreeui-rs][面板补丁] 入点={:?} 出点={:?}",
                patch.in_point, patch.out_point
            );
        }
        bus::AppEvent::Queue(queue_event) => match queue_event {
            ffmpegfreeui_rs_core::queue::QueueEvent::Snapshot(tasks) => {
                eprintln!("[ffmpegfreeui-rs][队列] 快照：{} 个任务", tasks.len());
            }
            ffmpegfreeui_rs_core::queue::QueueEvent::QueueChanged => {
                eprintln!("[ffmpegfreeui-rs][队列] 队列已变化");
            }
            ffmpegfreeui_rs_core::queue::QueueEvent::Finished { errors, completed } => {
                eprintln!("[ffmpegfreeui-rs][队列] 引擎结束：完成 {completed}，错误 {errors}");
            }
            _ => {}
        },
        bus::AppEvent::ShowInfoDialog { title, message } => {
            eprintln!("[ffmpegfreeui-rs][信息模态] {title}：{message}");
        }
        bus::AppEvent::ShutdownRequested => {
            eprintln!("[ffmpegfreeui-rs][调试] 收到退出请求事件");
        }
    }
}

/// 单实例分发线程：把转发来的参数解析后投递到总线。
fn spawn_single_instance_dispatch(
    listener: SingleInstanceListener,
    app_bus: AppBus,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("ffmpegfreeui-rs-instance-dispatch".to_string())
        .spawn(move || {
            while let Ok(argv) = listener.receiver().recv() {
                let startup = startup_from_argv(argv);
                dispatch_startup_args(&app_bus, startup, "单实例转发");
            }
        })
        .expect("创建单实例分发线程失败")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::StartupRequest;
    use bus::AppEvent;

    /// 测试用唯一临时数据目录（Drop 时递归删除）。
    struct TempDataDir {
        path: std::path::PathBuf,
    }

    impl TempDataDir {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("系统时间")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-main-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("创建测试临时目录");
            Self { path }
        }
    }

    impl Drop for TempDataDir {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.path).ok();
        }
    }

    #[test]
    fn startup_from_argv_parses_preset_task() {
        let startup = startup_from_argv(vec![
            "ffmpegfreeui-rs".to_string(),
            "-i".to_string(),
            "视频.mkv".to_string(),
            "--preset-file".to_string(),
            "预设A".to_string(),
        ]);
        // 注意：第一项 `ffmpegfreeui-rs` 会被当作未知启动参数忽略。
        assert_eq!(startup.input.as_deref(), Some(Path::new("视频.mkv")));
        assert_eq!(startup.preset.as_deref(), Some("预设A"));
        assert!(matches!(
            startup.queue_request(),
            Some(StartupRequest::PresetTask { .. })
        ));
    }

    #[test]
    fn startup_from_argv_ignores_gui_flags() {
        let startup = startup_from_argv(vec![
            "--page".to_string(),
            "queue".to_string(),
            "-ffmpeg".to_string(),
            "ffmpeg".to_string(),
            "-i".to_string(),
            "a.mkv".to_string(),
            "out.mkv".to_string(),
        ]);
        assert!(matches!(
            startup.queue_request(),
            Some(StartupRequest::CommandLine { .. })
        ));
    }

    #[test]
    fn mode_flags_gate_single_instance() {
        // 截图模式永远不抢单实例。
        assert!(!should_use_single_instance(true));
        // 非截图模式受环境变量控制（env 未设置时启用）。
        if std::env::var_os("FFMPEGFREEUI_RS_NO_SINGLE_INSTANCE").is_none() {
            assert!(should_use_single_instance(false));
        }
    }

    #[test]
    fn dispatch_startup_args_feeds_bus() {
        let app_bus = AppBus::new();
        let startup = cli::parse_startup_args(&[
            "-i".to_string(),
            "a.mkv".to_string(),
            "--preset-file".to_string(),
            "p".to_string(),
            "-test".to_string(),
        ]);
        dispatch_startup_args(&app_bus, startup.clone(), "测试");
        assert!(matches!(
            app_bus.try_recv_command(),
            Some(bus::AppCommand::HandleStartupArgs(_))
        ));
        // -test 会额外产生一条信息模态事件(3FUI MsgBox Information)，随后是启动参数事件。
        let mut saw_info_dialog = false;
        let mut saw_startup = false;
        while let Some(event) = app_bus.try_recv_event() {
            match event {
                AppEvent::ShowInfoDialog { title, message } => {
                    assert_eq!(title, ffmpegfreeui_rs_core::PRODUCT_NAME);
                    assert_eq!(message, "哔哔");
                    saw_info_dialog = true;
                }
                AppEvent::StartupArgsReceived(args) => {
                    assert_eq!(args, startup);
                    saw_startup = true;
                }
                _ => {}
            }
        }
        assert!(
            saw_info_dialog && saw_startup,
            "-test 应产生阻塞式信息模态事件而不是通知"
        );
    }

    #[test]
    fn dispatch_ignores_empty_startup_args() {
        let app_bus = AppBus::new();
        dispatch_startup_args(&app_bus, cli::StartupArgs::default(), "测试");
        assert!(app_bus.try_recv_command().is_none());
        assert!(app_bus.try_recv_event().is_none());
    }

    ///  复审(Important 1)：第二实例 `Forwarded` 路径转发参数后立即退出
    /// **不启动队列引擎、不写/不删 `QueueTasks.json`**（否则与主实例并发覆盖）。
    #[test]
    fn forwarded_second_instance_does_not_start_engine_or_write_queue() {
        assert!(single_instance_exit_now(&AcquireOutcome::Forwarded));
        assert!(!single_instance_exit_now(&AcquireOutcome::Unavailable {
            reason: "测试".to_owned()
        }));

        let root = TempDataDir::new("forwarded");
        let paths = DataPaths::from_root(&root.path);
        let app_bus = AppBus::new();
        // `allowed=false` 对应 Forwarded 路径：主流程在引擎启动前已 return。
        let runtime = start_queue_engine_if_allowed(false, &Settings::default(), &paths, &app_bus);
        assert!(runtime.is_none(), "第二实例不得启动队列引擎");
        assert!(
            !ffmpegfreeui_rs_core::queue::persistence::queue_file_path(&paths).exists(),
            "第二实例不得写 QueueTasks.json"
        );
    }

    ///  复审(Important 3)：app 退出路径不得再有 `Shutdown{stop_running:true}` 杀任务映射。
    #[test]
    fn no_kill_tasks_shutdown_path_left_in_app() {
        // 动态拼接 needle，避免本断言源码自身命中。
        let kill_needle = concat!("stop_running", ": true");
        let app_shutdown_needle = concat!("AppCommand::", "Shutdown");
        for (name, source) in [
            ("main.rs", include_str!("main.rs")),
            ("queue_wiring.rs", include_str!("queue_wiring.rs")),
            ("queue_bridge.rs", include_str!("queue_bridge.rs")),
        ] {
            assert!(
                !source.contains(kill_needle),
                "{name} 不得残留停任务退出路径"
            );
        }
        assert!(
            !include_str!("main.rs").contains(app_shutdown_needle),
            "main 不得再发送 AppCommand 的 Shutdown 命令（退出统一 Detach）"
        );
    }

    ///  / 3FUI `其他初始化.vb:163`：退出时停止调试播放器；无播放器时返回 0 且幂等、不 panic。
    #[test]
    fn stop_debug_player_returns_zero_without_player_and_is_idempotent() {
        assert_eq!(stop_debug_player(), 0, "无调试播放器时应返回 0");
        assert_eq!(
            stop_debug_player(),
            0,
            "重复调用必须幂等（未持有播放器进程时不 panic）"
        );
    }

    /// CLI 路径覆盖只作用于会话设置副本，不修改原设置（保存设置不会持久化覆盖）。
    #[test]
    fn session_settings_apply_cli_overrides_without_mutating_settings() {
        let mut settings = Settings::default();
        settings.paths.ffmpeg = "/settings/ffmpeg".to_owned();
        settings.paths.ffprobe = "/settings/ffprobe".to_owned();
        settings.paths.work_dir = "/work".to_owned();
        let overrides = ffmpegfreeui_rs_ui::FfmpegPathOverrides::new(
            Some(std::path::PathBuf::from("/cli/ffmpeg")),
            None,
            Some(std::path::PathBuf::from("/cli/ffplay")),
        );

        let session = settings_with_path_overrides(&settings, &overrides);
        assert_eq!(session.paths.ffmpeg, "/cli/ffmpeg", "覆盖优先于设置路径");
        assert_eq!(
            session.paths.ffprobe, "/settings/ffprobe",
            "未覆盖项保持设置原值"
        );
        assert_eq!(session.paths.ffplay, "/cli/ffplay");
        assert_eq!(session.paths.work_dir, "/work", "工作目录不受覆盖影响");

        // 原设置对象完全不变（会话级；保存设置不会持久化覆盖）。
        assert_eq!(settings.paths.ffmpeg, "/settings/ffmpeg");
        assert_eq!(settings.paths.ffprobe, "/settings/ffprobe");
        assert!(settings.paths.ffplay.is_empty());

        // 空覆盖等价于原设置。
        let empty = ffmpegfreeui_rs_ui::FfmpegPathOverrides::default();
        assert_eq!(
            settings_with_path_overrides(&settings, &empty).paths,
            settings.paths
        );
    }
}
