//! 启动/关闭/退出码/健康检查 CLI 集成测试。
//!
//! - 启动失败路径（数据锁、只读数据目录、非回环 `--web-no-auth`）可直接调用启动函数
//!   （`AppState::bootstrap_with_media_roots`）或用真实二进制验证退出码与 stderr；
//! - 绑定失败、SIGTERM 优雅关闭、`--health-check`、`--version`/`--help` 以真实二进制
//!   `env!("CARGO_BIN_EXE_ffmpegfreeui-rs-web")` 验证；
//! - 子进程固定使用独立临时数据/媒体目录与 `--web-no-auth` + 回环地址（认证生效后
//!   仍可启动；密码校验另行覆盖）。

mod support;

use std::time::Duration;

use ffmpegfreeui_rs_core::VERSION;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::{DataDirLock, LOCK_FILE_NAME};
use ffmpegfreeui_rs_web::{AppState, StartupError};
use support::*;

#[test]
fn startup_fails_when_data_lock_already_held() {
    let fixtures = Fixtures::new("lock-held", true);
    DataPaths::from_root(&fixtures.data)
        .ensure_dirs()
        .expect("创建测试数据目录");
    let held = DataDirLock::acquire(&fixtures.data).expect("测试先取得数据目录锁");

    // 启动函数：数据锁被占用 → DataDirLocked，exit_code 1；失败不泄漏锁/不启动运行时。
    let result =
        AppState::bootstrap_with_media_roots(fixtures.config(), Some(vec![fixtures.media.clone()]));
    let error = match result {
        Ok(_) => panic!("数据锁被占用时启动必须失败"),
        Err(error) => error,
    };
    let lock_path = fixtures.data.join(LOCK_FILE_NAME);
    match &error {
        StartupError::DataDirLocked { path } => assert_eq!(path, &lock_path),
        other => panic!("期望 StartupError::DataDirLocked，实际：{other:?}"),
    }
    assert_eq!(error.exit_code(), 1, "数据锁失败必须 exit 1");
    let message = error.to_string();
    assert!(
        message.contains(&lock_path.display().to_string()),
        "DataDirLocked 消息应包含锁文件路径：{message}"
    );
    drop(held);

    // 锁释放后同一数据目录应能正常启动（证明失败路径没有残留锁/未释放资源），随后清理运行时。
    let bootstrap =
        AppState::bootstrap_with_media_roots(fixtures.config(), Some(vec![fixtures.media.clone()]))
            .expect("数据锁释放后应可启动");
    assert_eq!(bootstrap.lock.path(), lock_path.as_path());
    bootstrap.state.cancel_background_services();
    let _ = bootstrap.state.shutdown_runtime();
}

#[test]
fn data_lock_failure_prints_path_and_exits_1() {
    let fixtures = Fixtures::new("lock-bin", true);
    DataPaths::from_root(&fixtures.data)
        .ensure_dirs()
        .expect("创建测试数据目录");
    let held = DataDirLock::acquire(&fixtures.data).expect("测试先取得数据目录锁");

    let output = run_command(web_command(&fixtures), Duration::from_secs(20));
    assert!(
        !output.timed_out,
        "数据锁失败应立即退出；stderr：{}",
        output.stderr
    );
    assert_eq!(
        output.code(),
        Some(1),
        "数据锁失败必须 exit 1；stderr：{}",
        output.stderr
    );
    let lock_path = fixtures.data.join(LOCK_FILE_NAME);
    assert!(
        output.stderr.contains(&lock_path.display().to_string()),
        "stderr 应包含锁文件路径：{}",
        output.stderr
    );
    drop(held);
}

#[cfg(unix)]
#[test]
fn startup_fails_when_data_dir_not_writable() {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    /// 无论断言是否 panic，都恢复目录写权限，保证 TempDir 能清理。
    struct RestoreMode {
        path: PathBuf,
        mode: u32,
    }
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ =
                std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(self.mode));
        }
    }

    let fixtures = Fixtures::new("data-readonly", true);
    DataPaths::from_root(&fixtures.data)
        .ensure_dirs()
        .expect("创建测试数据目录");
    // 预创建锁文件：只读目录仍可打开既有锁文件（目录写权限只影响创建/删除条目），
    // 这样失败点才会落到「数据目录可写探测」而不是数据锁（exit 1）。
    drop(DataDirLock::acquire(&fixtures.data).expect("预创建锁文件"));
    let data_root = fixtures.data.clone();
    let _restore = RestoreMode {
        path: data_root.clone(),
        mode: 0o755,
    };
    std::fs::set_permissions(&data_root, std::fs::Permissions::from_mode(0o555))
        .expect("设置只读数据目录");

    let result =
        AppState::bootstrap_with_media_roots(fixtures.config(), Some(vec![fixtures.media.clone()]));
    let error = match result {
        Ok(_) => panic!("只读数据目录启动必须失败"),
        Err(error) => error,
    };
    match &error {
        StartupError::DataDirNotWritable { path } => assert_eq!(path, &data_root),
        other => panic!("期望 StartupError::DataDirNotWritable，实际：{other:?}"),
    }
    assert_eq!(error.exit_code(), 2, "数据目录不可写必须 exit 2");
    assert!(
        error.to_string().contains(&data_root.display().to_string()),
        "DataDirNotWritable 消息应包含数据目录路径：{error}"
    );
}

#[test]
fn bind_failure_exits_3() {
    let fixtures = Fixtures::new("bind-fail", true);
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("占用测试端口");
    let addr = occupied.local_addr().expect("取得占用端口地址");

    let output = run_command(
        web_command_for(&fixtures, &addr.to_string(), &[]),
        Duration::from_secs(20),
    );
    assert!(
        !output.timed_out,
        "绑定失败应立即退出；stderr：{}",
        output.stderr
    );
    assert_eq!(
        output.code(),
        Some(3),
        "绑定失败必须 exit 3；stderr：{}",
        output.stderr
    );
    assert!(
        output.stderr.contains(&addr.to_string()),
        "stderr 应包含绑定地址：{}",
        output.stderr
    );
    drop(occupied);
    // 失败路径必须干净退出并释放数据目录锁。
    let lock = DataDirLock::acquire(&fixtures.data).expect("绑定失败退出后数据目录锁应可获取");
    drop(lock);
}

#[cfg(unix)]
#[test]
fn sigterm_saves_queue_releases_lock_and_exits_0() {
    let fixtures = Fixtures::new("sigterm", true);
    let mut server = ChildServer::spawn(&fixtures);
    assert!(server.port() > 0, "应解析出实际监听端口");

    server.send_sigterm();
    let status = server
        .wait_for_exit(Duration::from_secs(20))
        .expect("SIGTERM 后 20 秒内应优雅退出");
    let log = server.stderr_text();
    assert_eq!(
        status.code(),
        Some(0),
        "SIGTERM 优雅关闭应 exit 0；日志：\n{log}"
    );

    // 关闭阶段顺序：停止接收 → 关闭 SSE → 保存队列 → 停止引擎（Detach）→ 释放锁。
    let markers = [
        "停止接收新连接",
        "关闭 SSE",
        "保存队列",
        "停止引擎（Detach）",
        "释放数据目录锁",
    ];
    let mut cursor = 0;
    for marker in markers {
        let position = log[cursor..]
            .find(marker)
            .unwrap_or_else(|| panic!("关闭日志缺少阶段「{marker}」：\n{log}"));
        cursor += position + marker.len();
    }

    // 保存队列：`save_now()` 已调用并成功返回（空队列无待写脏数据时不落盘，属引擎既有语义）；
    // `timed_out=false` 表明引擎在保存后正常应答（未走 2s 超时兜底）。
    assert!(
        log.contains("队列已保存"),
        "优雅关闭应完成 save_now 并记录结果：\n{log}"
    );
    assert!(
        log.contains("引擎已停止（Detach；errors=0 completed=0 timed_out=false）"),
        "优雅关闭应等待引擎 Detach 完成：\n{log}"
    );

    // 锁已释放：可再次获取。
    let lock = DataDirLock::acquire(&fixtures.data).expect("退出后数据目录锁应已释放");
    assert_eq!(lock.path(), fixtures.data.join(LOCK_FILE_NAME).as_path());
}

#[cfg(unix)]
#[test]
fn sigterm_during_vmaf_check_terminates_validation_child_before_exit() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    struct KillOnDrop(u32);
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if Path::new(&format!("/proc/{}", self.0)).exists() {
                let _ = std::process::Command::new("kill")
                    .args(["-KILL", &format!("-{}", self.0)])
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }

    fn write_executable(path: &Path, content: &str) {
        fs::write(path, content).expect("写测试可执行文件失败");
        let mut permissions = fs::metadata(path).expect("读取元数据失败").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("设置执行权限失败");
    }

    let fixtures = Fixtures::new("sigterm-vmaf", true);
    let pid_file = fixtures.root().join("validation-child.pid");
    let tools = fixtures.root().join("fake-tools");
    fs::create_dir_all(&tools).expect("创建假工具目录失败");
    let script = format!(
        r#"#!/bin/sh
# vmaf_v0.6.1
case " $* " in
  *" -filters "*) printf 'Filters:\n ... libvmaf VV->V VMAF\n'; exit 0 ;;
  *" -version "*) echo "ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers"; exit 0 ;;
  *" -encoders "*) printf 'Encoders:\n V..... libx264 H.264\n'; exit 0 ;;
  *" -hwaccels "*) printf 'Hardware acceleration methods:\nvaapi\n'; exit 0 ;;
  *" -formats "*) printf 'Formats:\n DE matroska\n'; exit 0 ;;
  *" -filter_complex "*) echo $$ > '{}'; exec sleep 30 ;;
esac
exit 0
"#,
        pid_file.display()
    );
    write_executable(&tools.join("ffmpeg"), &script);
    write_executable(&tools.join("ffprobe"), "#!/bin/sh\nexit 0\n");

    // 启动前写好设置：Primary/Quality 指向假工具目录（校验子进程由 check 线程启动）。
    let paths = DataPaths::from_root(&fixtures.data);
    paths.ensure_dirs().expect("创建测试数据目录失败");
    let mut settings = Settings::default();
    settings.queue.auto_start = false;
    let tool_text = tools.to_string_lossy().into_owned();
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&tool_text));
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::Quality, Some(&tool_text));
    fs::write(
        &paths.settings_file,
        settings.to_json_pretty().expect("序列化设置失败"),
    )
    .expect("写设置文件失败");

    let mut server = ChildServer::spawn(&fixtures);
    let addr = server.addr();
    let login = raw_login_anonymous(addr);
    assert_eq!(login.status, 200, "匿名登录应成功：{}", login.text());
    let cookie = login
        .header("set-cookie")
        .and_then(|value| value.split(';').next())
        .expect("登录应返回会话 Cookie")
        .to_owned();
    let csrf = login.json()["csrf_token"]
        .as_str()
        .expect("登录应返回 csrf_token")
        .to_owned();
    let headers = [
        ("cookie", cookie.as_str()),
        ("x-csrf-token", csrf.as_str()),
        ("content-type", "application/json"),
    ];
    let response = raw_http_request(
        addr,
        "POST",
        "/api/v1/tools/vmaf-model-check",
        &headers,
        b"{}",
    );
    assert_eq!(
        response.status,
        202,
        "启动 VMAF 检查应返回 202：{}",
        response.text()
    );

    // 等待慢校验子进程启动并写入 pid 文件。
    let wait_start = std::time::Instant::now();
    let pid = loop {
        if let Ok(text) = fs::read_to_string(&pid_file)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(
            wait_start.elapsed() < Duration::from_secs(15),
            "等待 VMAF 校验子进程启动超时"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    let _killer = KillOnDrop(pid);
    assert!(
        Path::new(&format!("/proc/{pid}")).exists(),
        "关闭前校验子进程应存活"
    );

    // SIGTERM 触发完整优雅关闭（阶段 4 → ToolService::shutdown）；退出时子进程必须已终止。
    let shutdown_at = std::time::Instant::now();
    server.send_sigterm();
    let status = server
        .wait_for_exit(Duration::from_secs(20))
        .expect("SIGTERM 后应有界退出");
    let elapsed = shutdown_at.elapsed();
    assert_eq!(
        status.code(),
        Some(0),
        "SIGTERM 应优雅退出 0；日志：\n{}",
        server.stderr_text()
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "关闭应在合理时间内完成（实际 {elapsed:?}）；日志：\n{}",
        server.stderr_text()
    );
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "SIGTERM 退出后 VMAF 校验子进程 {pid} 不应仍存活（耗时 {elapsed:?}）；日志：\n{}",
        server.stderr_text()
    );
}

#[cfg(unix)]
#[test]
fn shutdown_times_out_inflight_request_and_releases_lock() {
    use std::io::{Read, Write};

    let fixtures = Fixtures::new("shutdown-timeout", true);
    let mut server = ChildServer::spawn(&fixtures);
    let addr = server.addr();

    // 制造一个在途请求：POST 声明大请求体但只发送一部分，handler 等待请求体 → 连接处于处理中，
    // 若关闭无界等待，serve 会一直等该请求完成（长流/慢客户端场景）。
    let mut slow = std::net::TcpStream::connect(addr).expect("连接在途请求");
    slow.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("设置读超时");
    slow.set_write_timeout(Some(Duration::from_secs(2)))
        .expect("设置写超时");
    let partial = format!(
        "POST /api/v1/auth/login HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: 1000000\r\nConnection: keep-alive\r\n\r\n{{\"password\":\""
    );
    slow.write_all(partial.as_bytes()).expect("发送部分请求");
    slow.flush().expect("刷新部分请求");
    // 轮询无法直接观测服务端进入 handler；留出接受/解析头并开始等待请求体的时间。
    std::thread::sleep(Duration::from_millis(500));

    let started = std::time::Instant::now();
    server.send_sigterm();
    let status = server
        .wait_for_exit(Duration::from_secs(15))
        .expect("有界优雅关闭应在超时后退出（不等待在途请求完成）");
    let elapsed = started.elapsed();
    let log = server.stderr_text();
    assert_eq!(
        status.code(),
        Some(0),
        "在途请求超时后仍应优雅退出 0；日志：\n{log}"
    );
    assert!(
        elapsed >= Duration::from_secs(4),
        "应先给在途请求约 5s 宽限期再超时退出，实际 {elapsed:?}；日志：\n{log}"
    );
    assert!(
        elapsed < Duration::from_secs(14),
        "关闭必须有界（宽限 + 保存 + 引擎 < 20s），实际 {elapsed:?}；日志：\n{log}"
    );
    assert!(
        log.contains("等待在途请求超时"),
        "日志应记录在途请求超时：\n{log}"
    );
    assert!(
        log.contains("丢弃剩余连接"),
        "日志应说明超时后丢弃剩余连接：\n{log}"
    );

    // 超时后仍必须按序完成保存队列/停止引擎/释放锁（不被在途请求阻塞）。
    let markers = [
        "停止接收新连接",
        "关闭 SSE",
        "等待在途请求超时",
        "保存队列",
        "停止引擎（Detach）",
        "释放数据目录锁",
    ];
    let mut cursor = 0;
    for marker in markers {
        let position = log[cursor..]
            .find(marker)
            .unwrap_or_else(|| panic!("关闭日志缺少阶段「{marker}」：\n{log}"));
        cursor += position + marker.len();
    }

    // 被丢弃的连接在进程退出后关闭（读 EOF/连接重置；不得继续悬挂）。
    let mut buffer = [0u8; 64];
    match slow.read(&mut buffer) {
        Ok(0) => {}
        Ok(read) => panic!("在途请求不应收到响应数据（收到 {read} 字节）"),
        Err(error) => assert!(
            matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::UnexpectedEof
            ),
            "超时后连接应被关闭，实际读取错误：{error}"
        ),
    }
    drop(slow);

    let lock = DataDirLock::acquire(&fixtures.data).expect("超时关闭后数据目录锁应已释放");
    assert_eq!(lock.path(), fixtures.data.join(LOCK_FILE_NAME).as_path());
}

#[test]
fn health_check_cli_succeeds_against_running_server() {
    let fixtures = Fixtures::new("health-check", true);
    let mut server = ChildServer::spawn(&fixtures);
    let url = format!("http://{}/healthz", server.addr());
    let orphan = fixtures.root().join("health-check-data");
    let mut command = clean_web_command();
    command
        .arg("--data-dir")
        .arg(&orphan)
        .arg("--health-check")
        .arg(&url);
    let output = run_command(command, Duration::from_secs(15));
    assert!(
        output.success(),
        "健康检查应对 200 响应 exit 0；stderr：{}",
        output.stderr
    );
    assert!(!output.timed_out);
    assert!(
        !orphan.exists(),
        "健康检查模式不得创建数据目录/取锁/启动服务"
    );

    // 健康检查不取锁、不影响运行中的服务（服务仍持有数据目录锁、保持运行）。
    let still_running = server.wait_for_exit(Duration::from_millis(100));
    assert!(still_running.is_none(), "健康检查不得导致服务退出");
    let lock_error = match DataDirLock::acquire(&fixtures.data) {
        Ok(_) => panic!("运行中的服务应仍持有数据目录锁"),
        Err(error) => error,
    };
    assert!(
        matches!(
            lock_error,
            ffmpegfreeui_rs_platform::data_dir_lock::LockError::Busy { .. }
        ),
        "运行中的服务应保持数据锁占用：{lock_error}"
    );

    let status = server
        .stop(Duration::from_secs(20))
        .expect("SIGTERM 后服务应退出");
    #[cfg(unix)]
    assert_eq!(
        status.code(),
        Some(0),
        "服务优雅退出应 exit 0；stderr：{}",
        server.stderr_text()
    );
    #[cfg(not(unix))]
    let _ = status;
}

#[test]
fn health_check_cli_fails_with_exit_1_on_non_200() {
    // 假健康端点：接受连接后返回 503。
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定假健康端点");
    let addr = listener.local_addr().expect("取得假健康端点地址");
    listener.set_nonblocking(true).expect("设置非阻塞");
    let handle = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut request = [0u8; 1024];
                    let _ = std::io::Read::read(&mut stream, &mut request);
                    let _ = std::io::Write::write_all(
                        &mut stream,
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    return;
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return,
            }
        }
    });
    let mut command = clean_web_command();
    command
        .arg("--health-check")
        .arg(format!("http://{addr}/healthz"));
    let output = run_command(command, Duration::from_secs(15));
    assert_eq!(
        output.code(),
        Some(1),
        "非 200 响应必须 exit 1；stderr：{}",
        output.stderr
    );
    assert!(!output.timed_out);
    assert!(
        output.stderr.contains("503"),
        "失败信息应包含状态码 503：{}",
        output.stderr
    );
    handle.join().expect("假健康端点线程");
}

#[test]
fn no_auth_rejected_on_non_loopback_bind() {
    let fixtures = Fixtures::new("no-auth-non-loopback", true);
    let output = run_command(
        web_command_for(&fixtures, "0.0.0.0:0", &[]),
        Duration::from_secs(20),
    );
    assert!(
        !output.timed_out,
        "非回环 --web-no-auth 应立即失败退出；stderr：{}",
        output.stderr
    );
    assert_eq!(
        output.code(),
        Some(2),
        "非回环 --web-no-auth 必须 exit 2；stderr：{}",
        output.stderr
    );
    assert!(
        output.stderr.contains("--web-no-auth"),
        "stderr 应说明 --web-no-auth 约束：{}",
        output.stderr
    );
    assert!(
        output.stderr.contains("回环"),
        "stderr 应说明仅允许回环地址：{}",
        output.stderr
    );
    // 启动失败路径必须释放数据目录锁。
    let lock = DataDirLock::acquire(&fixtures.data).expect("启动失败后数据目录锁应可获取");
    drop(lock);
}

#[test]
fn version_flag_prints_binary_and_core_version_without_startup() {
    let fixtures = Fixtures::new("version", true);
    let orphan = fixtures.root().join("orphan-data");
    let mut command = clean_web_command();
    command.arg("--data-dir").arg(&orphan).arg("--version");
    let output = run_command(command, Duration::from_secs(15));
    assert!(output.success(), "stderr：{}", output.stderr);
    assert_eq!(output.stdout, format!("ffmpegfreeui-rs-web {VERSION}\n"));
    assert!(!orphan.exists(), "--version 不得创建数据目录/取锁/启动服务");
}

#[test]
fn help_flag_prints_options_and_env_without_startup() {
    let fixtures = Fixtures::new("help", true);
    let orphan = fixtures.root().join("orphan-data");
    let mut command = clean_web_command();
    command.arg("--data-dir").arg(&orphan).arg("--help");
    let output = run_command(command, Duration::from_secs(15));
    assert!(output.success(), "stderr：{}", output.stderr);
    for needle in [
        "--data-dir",
        "--bind",
        "--static-dir",
        "--web-no-auth",
        "--health-check",
        "--version",
        "--help",
        "FFMPEGFREEUI_RS_WEB_BIND",
        "FFMPEGFREEUI_RS_WEB_STATIC_DIR",
        "FFMPEGFREEUI_RS_WEB_COOKIE_SECURE",
        "FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS",
        "FFMPEGFREEUI_RS_WEB_PASSWORD_FILE",
        "FFMPEGFREEUI_RS_WEB_PASSWORD",
        "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS",
    ] {
        assert!(
            output.stdout.contains(needle),
            "帮助缺少 {needle}：\n{}",
            output.stdout
        );
    }
    assert!(!orphan.exists(), "--help 不得创建数据目录/取锁/启动服务");
}
