#![cfg(unix)]

//! Task 19 契约测试：Unix 进程运行器、行读取器、临时文件清理、/proc 监控与定位文件。
//!
//! 进程相关测试使用本机 `sh`，暂停/恢复通过 `/proc/<pid>/stat` 的状态位验证；
//! 监控测试一部分注入 fixture 字符串（不依赖机器），一部分对真实 `/proc` 做 smoke test。

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_platform::cleanup::TempArtifacts;
use ffmpegfreeui_rs_platform::monitor::{
    compute_cpu_usage, disk_usage, parse_meminfo, parse_proc_pid_stat, parse_proc_stat,
    GpuSnapshot, Monitor,
};
use ffmpegfreeui_rs_platform::paths::reveal_in_file_manager;
use ffmpegfreeui_rs_platform::process::{
    ChildHandle, LineEvent, LineReader, ProcessRunner, SpawnSpec, SystemProcessRunner,
};

// ---------------------------------------------------------------------------
// 临时目录
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ffmpegfreeui-rs-process-test-{tag}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时目录失败");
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

// ---------------------------------------------------------------------------
// 行读取器：CR / LF / CRLF 都切行，CRLF 算一个分隔符，超长截断并标记
// ---------------------------------------------------------------------------

fn collect_events(reader: LineReader<Cursor<Vec<u8>>>) -> Vec<LineEvent> {
    let mut reader = reader;
    let mut events = Vec::new();
    while let Some(event) = reader.next_line().expect("行读取不应失败") {
        events.push(event);
    }
    events
}

#[test]
fn line_reader_splits_on_carriage_return_and_newline() {
    // brief 指定的核心用例：`a\rb\nc\r\n` → a / b / c。
    let events = collect_events(LineReader::new(Cursor::new(b"a\rb\nc\r\n".to_vec())));
    let lines: Vec<&str> = events.iter().map(LineEvent::text).collect();
    assert_eq!(lines, vec!["a", "b", "c"]);

    // CRLF 只切一次；连续分隔符产生空行；末尾无分隔符的最后一行也要吐出。
    let events = collect_events(LineReader::new(Cursor::new(b"x\r\ny\n\nz".to_vec())));
    let lines: Vec<&str> = events.iter().map(LineEvent::text).collect();
    assert_eq!(lines, vec!["x", "y", "", "z"]);

    // 只有 \r 的 ffmpeg 进度行（无 \n）也即时产出。
    let events = collect_events(LineReader::new(Cursor::new(b"frame=1\rframe=2\r".to_vec())));
    let lines: Vec<&str> = events.iter().map(LineEvent::text).collect();
    assert_eq!(lines, vec!["frame=1", "frame=2"]);

    // 空输入没有事件。
    let events = collect_events(LineReader::new(Cursor::new(Vec::new())));
    assert!(events.is_empty());

    // UTF-8 lossy：非法字节不会 panic。
    let events = collect_events(LineReader::new(Cursor::new(vec![0xff, 0xfe, b'\n'])));
    assert_eq!(events.len(), 1);
    assert!(!events[0].text().is_empty());
}

#[test]
fn line_reader_truncates_overlong_lines_and_marks_them() {
    let mut reader = LineReader::with_max_line_len(Cursor::new(b"abcdefgh\nok\n".to_vec()), 4);
    let first = reader.next_line().unwrap().unwrap();
    match first {
        LineEvent::Truncated {
            text,
            dropped_bytes,
        } => {
            assert_eq!(text, "abcd");
            assert_eq!(dropped_bytes, 4);
        }
        other => panic!("超长行应标记为 Truncated，实际 {other:?}"),
    }
    let second = reader.next_line().unwrap().unwrap();
    assert_eq!(second.text(), "ok");
    assert!(second.is_line());
    assert!(reader.next_line().unwrap().is_none());
}

// ---------------------------------------------------------------------------
// 进程：输出捕获 / 退出码 / 暂停恢复 / 杀进程组
// ---------------------------------------------------------------------------

fn wait_for_proc_state(pid: u32, expected: &[char], timeout: Duration) -> Option<char> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(state) = proc_state(pid) {
            if expected.contains(&state) {
                return Some(state);
            }
        }
        if Instant::now() >= deadline {
            return proc_state(pid);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn proc_state(pid: u32) -> Option<char> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let idx = text.rfind(')')?;
    text[idx + 1..].trim_start().chars().next()
}

fn recv_all_lines(handle: &ChildHandle, timeout: Duration) -> Vec<String> {
    let mut lines = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            break;
        }
        match handle
            .stdout_lines()
            .recv_timeout(Duration::from_millis(20))
        {
            Ok(LineEvent::Line(text)) => lines.push(text),
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    lines
}

#[cfg(unix)]
#[test]
fn process_captures_stdout_stderr_lines_and_exit_code() {
    let runner = SystemProcessRunner;
    let spec = SpawnSpec::new("sh").args([
        "-c",
        "printf 'out1\\rout2\\n'; printf 'err1\\r\\nerr2' 1>&2",
    ]);
    let mut handle = runner.spawn(spec).expect("应能启动 sh");

    // 两路都按 \r / \n 切行；stderr 末尾无分隔符的最后一行也要收到。
    let mut stderr_lines = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        match handle
            .stderr_events()
            .recv_timeout(Duration::from_millis(20))
        {
            Ok(LineEvent::Line(text)) => stderr_lines.push(text),
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    let status = handle.wait().expect("等待进程失败");
    assert!(status.success(), "退出状态 {status:?}");
    let stdout_lines = recv_all_lines(&handle, Duration::from_millis(200));

    assert_eq!(stdout_lines, vec!["out1", "out2"]);
    assert_eq!(stderr_lines, vec!["err1", "err2"]);
    assert_eq!(stdout_lines.len() + stderr_lines.len(), 4);
}

#[cfg(unix)]
#[test]
fn process_reports_nonzero_exit_code() {
    let runner = SystemProcessRunner;
    let mut handle = runner
        .spawn(SpawnSpec::new("sh").args(["-c", "exit 3"]))
        .expect("应能启动 sh");
    let status = handle.wait().expect("等待进程失败");
    assert_eq!(status.code(), Some(3));
    assert!(!status.success());
}

#[cfg(unix)]
#[test]
fn process_spawn_error_is_readable_chinese() {
    let runner = SystemProcessRunner;
    let err = runner
        .spawn(SpawnSpec::new("/不存在的目录/ffmpeg"))
        .expect_err("不存在的程序应报错");
    let message = err.to_string();
    assert!(
        message.contains("启动") || message.contains("失败"),
        "错误消息: {message}"
    );
    assert!(
        message.contains("/不存在的目录/ffmpeg"),
        "错误消息应包含程序路径: {message}"
    );
}

#[cfg(unix)]
#[test]
fn process_uses_cwd_and_wait_timeout() {
    let dir = TempDir::new("cwd");
    let runner = SystemProcessRunner;
    let mut handle = runner
        .spawn(SpawnSpec::new("sh").args(["-c", "pwd"]).cwd(dir.path()))
        .expect("应能启动 sh");
    let lines = recv_all_lines(&handle, Duration::from_millis(500));
    let _ = handle.wait();
    let expected = std::fs::canonicalize(dir.path()).unwrap();
    let actual = PathBuf::from(lines.first().expect("pwd 应输出一行"));
    let actual = std::fs::canonicalize(&actual).unwrap_or(actual);
    assert_eq!(actual, expected);

    // wait_timeout：短命进程应在超时前结束。
    let mut quick = runner
        .spawn(SpawnSpec::new("sh").args(["-c", "sleep 0.05; exit 0"]))
        .expect("应能启动 sh");
    let status = quick
        .wait_timeout(Duration::from_secs(5))
        .expect("wait_timeout 不应失败")
        .expect("进程应在超时前结束");
    assert!(status.success());
}

#[cfg(unix)]
#[test]
fn process_pause_resume_and_terminate_tree() {
    let runner = SystemProcessRunner;
    let mut handle = runner
        .spawn(SpawnSpec::new("sh").args(["-c", "sleep 30"]))
        .expect("应能启动 sh");
    let pid = handle.pid();
    std::thread::sleep(Duration::from_millis(150));
    assert!(handle.is_running(), "子进程应在运行");

    // 暂停：SIGSTOP → /proc/<pid>/stat 状态 T。
    handle.suspend().expect("暂停失败");
    assert_eq!(
        wait_for_proc_state(pid, &['T'], Duration::from_secs(2)),
        Some('T'),
        "暂停后状态应为 T"
    );
    assert!(handle.is_suspended());

    // 恢复：SIGCONT → 状态回到 S/R。
    handle.resume().expect("恢复失败");
    let resumed = wait_for_proc_state(pid, &['S', 'R'], Duration::from_secs(2));
    assert!(
        matches!(resumed, Some('S') | Some('R')),
        "恢复后状态应为 S/R，实际 {resumed:?}"
    );
    assert!(!handle.is_suspended());

    // 终止：SIGTERM 后应迅速退出；wait 返回退出状态；/proc 条目被回收。
    let start = Instant::now();
    handle
        .terminate_tree(Duration::from_secs(2))
        .expect("终止进程树失败");
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "SIGTERM 应在宽限期内退出，实际耗时 {:?}",
        start.elapsed()
    );
    assert!(!handle.is_running());
    assert!(
        proc_state(pid).is_none(),
        "终止并收尸后 /proc/<pid>/stat 应不存在"
    );
}

#[cfg(unix)]
#[test]
fn terminate_tree_kills_grandchildren_in_same_process_group() {
    let runner = SystemProcessRunner;
    // 打印后台 sleep 的 pid，再等待；kill 进程组应把 sh 和 sleep 一起终止。
    let mut handle = runner
        .spawn(SpawnSpec::new("sh").args(["-c", "sleep 30 & echo $!; wait"]))
        .expect("应能启动 sh");
    let lines = recv_all_lines(&handle, Duration::from_millis(1000));
    let sleep_pid: u32 = lines
        .first()
        .and_then(|line| line.trim().parse().ok())
        .expect("应能从 stdout 读到 sleep 的 pid");
    assert!(proc_state(sleep_pid).is_some(), "sleep 子进程应在运行");

    handle
        .terminate_tree(Duration::from_secs(2))
        .expect("终止进程树失败");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && proc_state(sleep_pid).is_some() {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        proc_state(sleep_pid).is_none(),
        "进程组内的孙进程也应被终止（sleep pid={sleep_pid}）"
    );
}

// ---------------------------------------------------------------------------
// 临时文件清理 guard
// ---------------------------------------------------------------------------

#[test]
fn temp_artifacts_cleanup_on_drop() {
    let dir = TempDir::new("artifacts");
    let single = dir.path().join("single.log");
    std::fs::write(&single, b"x").unwrap();
    let prefix = dir.path().join("ffmpeg2pass");
    let prefix_zero = dir.path().join("ffmpeg2pass-0.log");
    let prefix_mbtree = dir.path().join("ffmpeg2pass-0.log.mbtree");
    std::fs::write(&prefix_zero, b"0").unwrap();
    std::fs::write(&prefix_mbtree, b"m").unwrap();
    let frame_dir = dir.path().join("frames");
    std::fs::create_dir_all(&frame_dir).unwrap();
    std::fs::write(frame_dir.join("0001.png"), b"png").unwrap();
    let untouched = dir.path().join("keep.txt");
    std::fs::write(&untouched, b"k").unwrap();

    {
        let mut artifacts = TempArtifacts::new();
        artifacts.register_file(&single);
        artifacts.register_prefix(&prefix);
        artifacts.register_dir(&frame_dir);
    }

    assert!(!single.exists(), "登记的文件应在 Drop 时删除");
    assert!(!prefix_zero.exists(), "前缀匹配的 passlog 应被删除");
    assert!(!prefix_mbtree.exists(), "前缀匹配的 mbtree 文件应被删除");
    assert!(!frame_dir.exists(), "登记的目录应被递归删除");
    assert!(untouched.exists(), "未登记的文件不能被删除");
}

#[test]
fn temp_artifacts_cleanup_is_idempotent_and_can_be_kept() {
    let dir = TempDir::new("artifacts2");
    let file = dir.path().join("a.tmp");
    std::fs::write(&file, b"a").unwrap();

    let mut artifacts = TempArtifacts::new();
    artifacts.register_file(&file);
    let report = artifacts.cleanup();
    assert_eq!(report.removed, 1);
    assert!(!file.exists());
    let second = artifacts.cleanup();
    assert_eq!(second.removed, 0, "重复清理不应报错");

    // keep() 后 Drop 不删除（任务失败需保留诊断文件时使用）。
    let keep_file = dir.path().join("keep.tmp");
    std::fs::write(&keep_file, b"k").unwrap();
    let mut artifacts = TempArtifacts::new();
    artifacts.register_file(&keep_file);
    artifacts.keep();
    drop(artifacts);
    assert!(keep_file.exists(), "keep() 后不应删除");
    std::fs::remove_file(&keep_file).unwrap();
}

// ---------------------------------------------------------------------------
// /proc 系统监控
// ---------------------------------------------------------------------------

#[test]
fn parse_proc_stat_uses_per_core_deltas() {
    let before = "\
cpu  100 0 50 1000 10 5 2 3 0 0
cpu0 60 0 30 500 5 3 1 1 0 0
cpu1 40 0 20 500 5 2 1 2 0 0
intr 12345 0 0
";
    let after = "\
cpu  160 0 70 1040 10 5 2 3 0 0
cpu0 110 0 40 540 5 3 1 1 0 0
cpu1 40 0 20 500 5 2 1 2 0 0
";
    let previous = parse_proc_stat(before);
    assert_eq!(previous.cores.len(), 2);
    assert_eq!(previous.cores[0].total_ticks, 600);
    assert_eq!(previous.cores[0].idle_ticks, 505);
    assert_eq!(previous.total.total_ticks, 1170);
    assert_eq!(previous.total.idle_ticks, 1010);

    let current = parse_proc_stat(after);
    let snapshot = compute_cpu_usage(&previous, &current);
    assert_eq!(snapshot.per_core.len(), 2);
    // core0: Δtotal=100、Δidle=40 → 60%；core1 无变化 → 0%。
    assert!((snapshot.per_core[0].usage_percent - 60.0).abs() < 1e-6);
    assert!((snapshot.per_core[1].usage_percent - 0.0).abs() < 1e-6);
    // 总：Δtotal=120、Δidle=40 → 100*(120-40)/120 ≈ 66.67%。
    assert!((snapshot.total - 100.0 * 80.0 / 120.0).abs() < 1e-6);
    assert!(snapshot.total.is_finite());

    // 空输入不 panic。
    let empty = parse_proc_stat("");
    assert!(empty.cores.is_empty());
}

#[test]
fn parse_meminfo_converts_kilobytes() {
    let text = "\
MemTotal:       16384000 kB
MemFree:         2000000 kB
MemAvailable:    8000000 kB
Buffers:          100000 kB
Cached:          4000000 kB
SReclaimable:     200000 kB
Shmem:            50000 kB
Dirty:               100 kB
Writeback:             0 kB
SwapTotal:       4096000 kB
SwapFree:        4096000 kB
Committed_AS:    9000000 kB
CommitLimit:    18000000 kB
";
    let mem = parse_meminfo(text);
    assert_eq!(mem.total_bytes, 16_384_000 * 1024);
    assert_eq!(mem.available_bytes, 8_000_000 * 1024);
    assert_eq!(mem.used_bytes(), 16_384_000 * 1024 - 8_000_000 * 1024);
    let expected_percent = (16_384_000u64 - 8_000_000) as f64 / 16_384_000.0 * 100.0;
    assert!((mem.usage_percent() - expected_percent).abs() < 1e-6);
    assert_eq!(mem.swap_used_bytes(), 0);
    assert_eq!(mem.committed_bytes, 9_000_000 * 1024);
    assert_eq!(mem.commit_limit_bytes, 18_000_000 * 1024);
}

#[test]
fn parse_proc_pid_stat_reads_ticks_and_rss() {
    // 真实 /proc/<pid>/stat 形态：comm 里可以带空格和括号。
    let text = "1234 (my proc) S 1 1234 1234 0 -1 4194560 100 0 0 0 12 34 0 0 20 0 3 0 5678 12345678 2500 18446744073709551615 0 0 0 0 0 0 0 0 0 0 0 0 17 2 0 0 0 0 0";
    let stat = parse_proc_pid_stat(text).expect("应解析 stat");
    assert_eq!(stat.pid, 1234);
    assert_eq!(stat.state, 'S');
    assert_eq!(stat.utime_ticks, 12);
    assert_eq!(stat.stime_ticks, 34);
    assert_eq!(stat.start_time_ticks, 5678);
    assert_eq!(stat.rss_pages, 2500);
    assert_eq!(stat.vsize_bytes, 12_345_678);
    assert!(parse_proc_pid_stat("垃圾").is_none());
}

#[test]
fn monitor_smoke_on_real_proc() {
    let mut monitor = Monitor::new();
    let first = monitor.sample();
    std::thread::sleep(Duration::from_millis(80));
    let second = monitor.sample();

    assert!(!second.cpu.per_core.is_empty(), "至少应有一个逻辑核心");
    assert!(second.cpu.total >= 0.0 && second.cpu.total <= 100.0);
    assert_eq!(first.cpu.per_core.len(), second.cpu.per_core.len());
    assert!(second.mem.total_bytes > 0, "应读到真实内存总量");
    assert!(second.mem.used_bytes() <= second.mem.total_bytes);
    assert!(
        second.mem.usage_percent() >= 0.0 && second.mem.usage_percent() <= 100.0,
        "内存占用百分比应在 0..=100"
    );
    // GPU 是 best-effort：不可用时必须是 Unavailable，绝不 panic。
    let _ = second.gpu.is_available();
    eprintln!(
        "[真实监控] cpu={:.1}% cores={} mem={:.1}% gpu={:?}",
        second.cpu.total,
        second.cpu.per_core.len(),
        second.mem.usage_percent(),
        second.gpu
    );
}

#[test]
fn monitor_process_snapshot_on_self() {
    let mut monitor = Monitor::new();
    let pid = std::process::id();
    let first = monitor.sample_process(pid).expect("应能采样本进程");
    assert_eq!(first.pid, pid);
    assert!(first.rss_bytes > 0, "本进程 RSS 应大于 0");
    assert!(first.commit_bytes > 0, "本进程虚拟内存应大于 0");
    assert!(first.cpu_percent >= 0.0 && first.cpu_percent.is_finite());

    std::thread::sleep(Duration::from_millis(80));
    let second = monitor.sample_process(pid).expect("第二次采样应成功");
    assert!(second.cpu_percent >= 0.0 && second.cpu_percent.is_finite());

    // 不存在的 PID → None。
    assert!(monitor.sample_process(0x7FFF_FFFF).is_none());
}

#[test]
fn gpu_detect_never_panics() {
    let backend = GpuSnapshot::detect();
    let snapshot = GpuSnapshot::sample(&backend);
    match snapshot {
        GpuSnapshot::Unavailable => {}
        GpuSnapshot::Nvidia {
            ref name,
            utilization_percent,
            memory_total_bytes,
            ..
        } => {
            assert!(!name.is_empty());
            assert!(utilization_percent >= 0.0);
            assert!(memory_total_bytes > 0);
        }
        GpuSnapshot::Amd {
            ref name,
            busy_percent,
            ..
        } => {
            assert!(!name.is_empty());
            assert!((0.0..=100.0).contains(&busy_percent));
        }
        GpuSnapshot::Intel {
            ref name,
            utilization_percent,
            ..
        } => {
            assert!(!name.is_empty());
            assert!((0.0..=100.0).contains(&utilization_percent));
        }
    }
    eprintln!("[GPU] 检测结果：{snapshot:?}");
}

#[test]
fn disk_usage_reports_bytes() {
    let usage = disk_usage("/").expect("读取根分区 statvfs 失败");
    assert!(usage.total_bytes > 0);
    assert!(usage.available_bytes <= usage.total_bytes);
    assert!(usage.used_bytes() <= usage.total_bytes);
}

#[test]
fn reveal_in_file_manager_rejects_empty_path() {
    let err = reveal_in_file_manager("").expect_err("空路径应报错");
    assert!(
        err.to_string().contains("路径"),
        "错误消息应为中文可读: {err}"
    );
}

// ---------------------------------------------------------------------------
// detach（W3-7）：停读管道/转发、不 killpg、不 wait；Drop 语义保持不变
// ---------------------------------------------------------------------------

/// 向进程组发送 SIGKILL（detach 测试尾部显式清理）。
#[cfg(unix)]
fn kill_process_group(pid: u32) {
    // SAFETY: kill(2) 异步信号安全；负 pid 表示进程组，SIGKILL 恒有效。
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

/// 等待进程消失或变僵尸（detach 后无句柄收尸，killpg 后通常保留僵尸直到退出）。
#[cfg(unix)]
fn wait_proc_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match proc_state(pid) {
            None => return true,
            Some('Z') => return true,
            Some(_) => {}
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 进程仍存在且不是僵尸/消亡态。
///
/// detach 测试只关心「没有被子进程信号/终止逻辑杀死」；CI 负载下 `sleep`/`sh`
/// 可能短暂处于不可中断睡眠 `D`，不能把 `D` 当作死亡（只有 `Z`/`X` 才是）。
#[cfg(unix)]
fn is_alive_non_zombie(pid: u32) -> bool {
    matches!(proc_state(pid), Some(state) if !matches!(state, 'Z' | 'X' | 'x'))
}

#[cfg(unix)]
#[test]
fn process_detach_stops_reader_threads_keeps_child_alive_and_drop_is_safe() {
    let runner = SystemProcessRunner;
    let mut handle = runner
        .spawn(SpawnSpec::new("sh").args(["-c", "sleep 5"]))
        .expect("应能启动 sh");
    let pid = handle.pid();
    std::thread::sleep(Duration::from_millis(100));
    assert!(handle.is_running(), "detach 前应在运行");

    // 安静子进程不产生任何输出：detach 必须能停掉阻塞的读取线程（非阻塞+poll 实现）。
    handle.detach();
    assert!(handle.is_detached(), "应标记 detached");
    assert!(
        matches!(
            handle
                .stdout_lines()
                .recv_timeout(Duration::from_millis(300)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ),
        "detach 后 stdout 读取线程应退出（通道断开）"
    );
    assert!(
        matches!(
            handle
                .stderr_events()
                .recv_timeout(Duration::from_millis(300)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ),
        "detach 后 stderr 读取线程应退出（通道断开）"
    );

    // 未发送 SIGTERM/SIGKILL：sleep 仍存活且未被暂停。
    assert!(
        is_alive_non_zombie(pid),
        "detach 后子进程应继续存活，实际状态 {:?}",
        proc_state(pid)
    );

    // detach 后 Drop 不得 terminate_tree（否则 sleep 会被 TERM 杀死）。
    drop(handle);
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        is_alive_non_zombie(pid),
        "detach 后 Drop 不应终止子进程（无 TERM/KILL），实际状态 {:?}",
        proc_state(pid)
    );

    kill_process_group(pid);
    assert!(
        wait_proc_dead(pid, Duration::from_secs(2)),
        "测试清理：killpg 后进程应退出/僵尸"
    );
}

#[cfg(unix)]
#[test]
fn process_detach_stops_streaming_events_after_drain() {
    // 子进程先输出若干行，然后进入长 sleep 保活：detach 后读取线程停止，清掉缓冲后
    // 不再产生新事件；且存活断言必须针对**非僵尸**进程（忽略 SIGPIPE，避免 detach 关
    // 读端后下一次 write 被 SIGPIPE 杀死导致 `/proc` 变 Z 使 `is_some()` 空转）。
    let runner = SystemProcessRunner;
    let mut handle = runner
        .spawn(SpawnSpec::new("sh").args([
            "-c",
            "trap '' PIPE; i=0; while [ $i -lt 5 ]; do echo line$i; i=$((i+1)); sleep 0.02; done; sleep 30",
        ]))
        .expect("应能启动 sh");
    let pid = handle.pid();
    let first = handle
        .stdout_lines()
        .recv_timeout(Duration::from_secs(2))
        .expect("应收到首行");
    assert!(first.is_line(), "首事件应为行：{first:?}");

    handle.detach();
    // 清掉 detach 前已缓冲/在途的行。
    while handle.stdout_lines().try_recv().is_ok() {}
    // 之后再观察一段窗口：读取线程已退出，不应有任何新事件。
    let deadline = Instant::now() + Duration::from_millis(400);
    let mut extra = 0usize;
    while Instant::now() < deadline {
        match handle
            .stdout_lines()
            .recv_timeout(Duration::from_millis(20))
        {
            Ok(_) => extra += 1,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert_eq!(extra, 0, "detach 后不应再产生 stdout 事件");
    // 排空后应进入 `sleep 30`：状态为 S/R 且**非僵尸**（Z 说明被 SIGPIPE/信号杀死）。
    let state = proc_state(pid);
    assert!(
        is_alive_non_zombie(pid),
        "detach 后子进程应真实存活（非僵尸），实际状态 {state:?}"
    );

    drop(handle);
    std::thread::sleep(Duration::from_millis(200));
    let state = proc_state(pid);
    assert!(
        is_alive_non_zombie(pid),
        "detach 后 Drop 不应杀子进程（非僵尸），实际状态 {state:?}"
    );
    kill_process_group(pid);
    assert!(wait_proc_dead(pid, Duration::from_secs(2)));
}

#[cfg(unix)]
#[test]
fn process_drop_without_detach_terminates_child_tree() {
    // 未 detach 的常规 Drop 行为不变：SIGTERM→SIGKILL 终止进程组并收尸。
    let runner = SystemProcessRunner;
    let handle = runner
        .spawn(SpawnSpec::new("sh").args(["-c", "sleep 30"]))
        .expect("应能启动 sh");
    let pid = handle.pid();
    std::thread::sleep(Duration::from_millis(100));
    assert!(proc_state(pid).is_some(), "启动后应存活");
    drop(handle);
    assert!(
        wait_proc_dead(pid, Duration::from_secs(3)),
        "未 detach 的 Drop 应终止并收尸子进程"
    );
}

#[cfg(unix)]
#[test]
fn process_detach_is_idempotent() {
    // 平台层 detach 幂等：重复调用不 panic、不重复 kill/收尸，进程仍存活。
    let runner = SystemProcessRunner;
    let mut handle = runner
        .spawn(SpawnSpec::new("sh").args(["-c", "sleep 5"]))
        .expect("应能启动 sh");
    let pid = handle.pid();
    std::thread::sleep(Duration::from_millis(100));
    handle.detach();
    handle.detach();
    assert!(handle.is_detached());
    assert!(
        is_alive_non_zombie(pid),
        "重复 detach 后子进程仍应存活，实际状态 {:?}",
        proc_state(pid)
    );
    assert!(
        matches!(
            handle
                .stdout_lines()
                .recv_timeout(Duration::from_millis(200)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        ),
        "重复 detach 后通道仍应为断开状态"
    );
    drop(handle);
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        is_alive_non_zombie(pid),
        "重复 detach 后 Drop 不应杀进程，实际状态 {:?}",
        proc_state(pid)
    );
    kill_process_group(pid);
    assert!(wait_proc_dead(pid, Duration::from_secs(2)));
}
