#![cfg(unix)]

//! 队列调度引擎集成测试：队列调度引擎（单所有者线程、调度、阶段循环、暂停/恢复/停止
//! 临时产物清理、未处理任务缓存）。
//!
//! 测试策略：**假 planner + 真实 `sh -c` 子进程**（见 `tests/common/`），
//! 覆盖并发上限、阶段顺序、暂停/恢复/停止、停止不自动重启、清理与缓存 roundtrip。

mod common;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};

use common::{StdRunner, TempDir};
use ffmpegfreeui_rs_core::preset::{CommandStage, PresetV6};
use ffmpegfreeui_rs_core::queue::cache;
use ffmpegfreeui_rs_core::queue::{
    CommandPlan, EngineConfig, GeneratedStage, PlanProvider, QueueCommand, QueueEngine, QueueEvent,
    Task, TaskId, TaskState, TaskSummary, concurrency_limit,
};
use ffmpegfreeui_rs_core::settings::DataPaths;

// ---------------------------------------------------------------------------
// 测试工具
// ---------------------------------------------------------------------------

/// 固定阶段计划提供者（假 planner）。
struct FixedPlanner {
    stages: Vec<GeneratedStage>,
    probe: GeneratedStage,
}

impl FixedPlanner {
    fn new(stages: Vec<GeneratedStage>) -> Self {
        Self {
            stages,
            probe: sh_stage(CommandStage::ProbeDuration, "echo 5.0"),
        }
    }
}

impl PlanProvider for FixedPlanner {
    fn plan(
        &self,
        _preset: &PresetV6,
        _input: &std::path::Path,
        _output: &std::path::Path,
        media_duration_seconds: Option<f64>,
    ) -> CommandPlan {
        let mut stages = self.stages.clone();
        if media_duration_seconds.is_some() {
            stages.retain(|stage| stage.stage != CommandStage::ProbeDuration);
        }
        CommandPlan::new(stages)
    }

    fn probe_duration(&self, _input: &std::path::Path) -> GeneratedStage {
        self.probe.clone()
    }
}

/// 构造一个用 `sh -c` 执行的阶段。
fn sh_stage(stage: CommandStage, script: &str) -> GeneratedStage {
    let mut generated = GeneratedStage::new(stage, script);
    generated.program = PathBuf::from("sh");
    generated.argv = vec!["-c".to_owned(), script.to_owned()];
    generated
}

/// 事件收集器：等待满足条件的快照，并保留全部事件供后续断言。
struct EventCollector {
    rx: Receiver<QueueEvent>,
    events: Vec<QueueEvent>,
}

impl EventCollector {
    fn new(rx: Receiver<QueueEvent>) -> Self {
        Self {
            rx,
            events: Vec::new(),
        }
    }

    /// 等待快照满足条件；超时 panic（带最后快照与已收事件数）。
    fn wait_snapshot<F>(&mut self, timeout: Duration, predicate: F) -> Vec<TaskSummary>
    where
        F: Fn(&[TaskSummary]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut last_snapshot: Vec<TaskSummary> = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!(
                    "等待快照超时（已收 {} 条事件）；最后快照：{last_snapshot:?}",
                    self.events.len()
                );
            }
            match self
                .rx
                .recv_timeout(remaining.min(Duration::from_millis(100)))
            {
                Ok(QueueEvent::Snapshot(summaries)) => {
                    last_snapshot = summaries.clone();
                    self.events.push(QueueEvent::Snapshot(summaries));
                    if predicate(&last_snapshot) {
                        return last_snapshot;
                    }
                }
                Ok(event) => self.events.push(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("引擎线程提前退出；最后快照：{last_snapshot:?}")
                }
            }
        }
    }

    /// 等待引擎退出统计。
    fn wait_finished(&mut self, timeout: Duration) -> (usize, usize) {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("等待 Finished 事件超时");
            }
            match self
                .rx
                .recv_timeout(remaining.min(Duration::from_millis(100)))
            {
                Ok(QueueEvent::Finished { errors, completed }) => {
                    self.events.push(QueueEvent::Finished { errors, completed });
                    return (errors, completed);
                }
                Ok(event) => self.events.push(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    panic!("引擎线程提前退出（未收到 Finished）")
                }
            }
        }
    }

    /// 继续收集一段时间内的事件（用于验证「不会发生某事」）。
    fn recv_for(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            match self
                .rx
                .recv_timeout(remaining.min(Duration::from_millis(50)))
            {
                Ok(event) => self.events.push(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// 某任务的日志文本（合并 TaskLog 增量事件）。
    fn log_text(&self, id: &TaskId) -> String {
        self.events
            .iter()
            .filter_map(|event| match event {
                QueueEvent::TaskLog {
                    id: log_id,
                    entries,
                    ..
                } if log_id == id => Some(
                    entries
                        .iter()
                        .map(|entry| entry.text.clone())
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 某任务进度事件中的最大百分比（无事件返回 0）。
    fn max_progress_percent(&self, id: &TaskId) -> f64 {
        self.events
            .iter()
            .filter_map(|event| match event {
                QueueEvent::TaskProgress {
                    id: progress_id,
                    progress,
                } if progress_id == id => Some(progress.percent),
                _ => None,
            })
            .fold(0.0_f64, f64::max)
    }

    /// 是否收到过某任务的进度事件。
    fn saw_progress(&self, id: &TaskId) -> bool {
        self.events.iter().any(|event| {
            matches!(event, QueueEvent::TaskProgress { id: progress_id, .. } if progress_id == id)
        })
    }

    /// 收集完成事件后是否出现过运行中快照（用于「停止不自动重启」断言）。
    fn saw_running_snapshot_after(&self, id: &TaskId, after_index: usize) -> bool {
        self.events
            .iter()
            .skip(after_index)
            .any(|event| match event {
                QueueEvent::Snapshot(summaries) => summaries
                    .iter()
                    .any(|summary| &summary.id == id && summary.state == TaskState::Running),
                _ => false,
            })
    }
}

/// 启动引擎（测试默认 tick=10ms）。
fn start_engine(
    planner: Arc<dyn PlanProvider>,
    data: &DataPaths,
    concurrency_setting: u32,
) -> (Sender<QueueCommand>, EventCollector, Arc<StdRunner>) {
    let runner = Arc::new(StdRunner::new());
    let config = EngineConfig::new(runner.clone(), planner, data.clone())
        .with_tick(Duration::from_millis(10))
        .with_concurrency_setting(concurrency_setting);
    let (command_tx, event_rx) = QueueEngine::start(config);
    (command_tx, EventCollector::new(event_rx), runner)
}

/// 添加一个预设任务（默认允许自动启动）。
fn add_task(
    command_tx: &Sender<QueueCommand>,
    name: &str,
    input: &str,
    output: PathBuf,
    allow_auto_start: bool,
) {
    command_tx
        .send(QueueCommand::AddPreset {
            name: name.to_owned(),
            input: PathBuf::from(input),
            output,
            output_auto_named: false,
            preset: Box::new(PresetV6::default()),
            allow_auto_start,
        })
        .expect("发送 AddPreset");
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[test]
fn command_plan_types_convert_losslessly() {
    // 真实 `core::command::GeneratedStage`→ 引擎端口阶段。
    let command_stage = ffmpegfreeui_rs_core::command::GeneratedStage {
        stage: CommandStage::TwoPassFirst,
        program: ffmpegfreeui_rs_core::command::ProcessProgram::Ffmpeg,
        display: "-y -i input.mp4 pass1.mkv".to_owned(),
        argv: vec![
            "-y".to_owned(),
            "-i".to_owned(),
            "input.mp4".to_owned(),
            "pass1.mkv".to_owned(),
        ],
        filter_graph: "scale=1920:1080".to_owned(),
        map_args: "-map 0:v:0".to_owned(),
        output_filter_args: String::new(),
        needs_duration: true,
        note: "测试".to_owned(),
    };
    let mapped = ffmpegfreeui_rs_core::queue::GeneratedStage::from_command_stage(&command_stage);
    assert_eq!(mapped.stage, CommandStage::TwoPassFirst);
    assert_eq!(mapped.display, command_stage.display);
    assert_eq!(mapped.argv, command_stage.argv);
    assert_eq!(mapped.filter_graph, "scale=1920:1080");
    assert_eq!(mapped.map_args, "-map 0:v:0");
    assert!(mapped.needs_duration);
    assert_eq!(mapped.note, "测试");
    // program 留空 = 引擎按阶段映射到配置的 ffmpeg/ffprobe 路径。
    assert!(mapped.program.as_os_str().is_empty());
    assert!(mapped.temp_files.is_empty());

    // ffprobe 阶段转换（argv 不含程序名，参数含 format=duration）。
    let probe = ffmpegfreeui_rs_core::command::probe_duration_command(std::path::Path::new(
        "/videos/输入.mp4",
    ));
    let mapped_probe = ffmpegfreeui_rs_core::queue::GeneratedStage::from_command_stage(&probe);
    assert_eq!(mapped_probe.stage, CommandStage::ProbeDuration);
    // probe 阶段本身就是“获取时长”，needs_duration 必须为 false。
    assert!(!mapped_probe.needs_duration);
    assert!(
        mapped_probe
            .argv
            .iter()
            .any(|arg| arg.contains("format=duration"))
    );
    assert!(!mapped_probe.argv.iter().any(|arg| arg == "ffprobe"));
}

#[test]
fn concurrency_limit_matches_3fui_formula() {
    assert_eq!(concurrency_limit(0), 1);
    assert_eq!(concurrency_limit(1), 2);
    assert_eq!(concurrency_limit(8), 9);
    assert_eq!(concurrency_limit(9), 10);
    assert_eq!(concurrency_limit(99), 10);
}

#[test]
fn engine_runs_stages_in_order_and_marks_completed() {
    let dir = TempDir::new("stage-order");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![
        sh_stage(CommandStage::NormalSingle, "echo 阶段一; sleep 0.05"),
        sh_stage(CommandStage::TwoPassFirst, "echo 阶段二; sleep 0.05"),
    ]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "阶段顺序",
        "/videos/测试 输入.mp4",
        dir.path().join("out.mkv"),
        true,
    );

    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    let summary = &summaries[0];
    assert_eq!(summary.step_count, 2);
    assert_eq!(summary.current_step, 1);
    assert_eq!(summary.progress.percent, 1.0);
    assert_eq!(summary.progress.percent_text, "100%");
    assert_eq!(summary.name, "阶段顺序");

    // 两个阶段按计划顺序真实启动。
    let argv = runner.spawn_argv();
    assert_eq!(argv.len(), 2, "应执行两个阶段：{argv:?}");
    assert!(argv[0][1].contains("阶段一"));
    assert!(argv[1][1].contains("阶段二"));

    // 日志包含阶段开始/完成与任务完成；进度事件已送达。
    let log = collector.log_text(&summary.id);
    assert!(
        log.contains("[ffmpegfreeui-rs] 开始阶段：编码"),
        "日志：{log}"
    );
    assert!(log.contains("[ffmpegfreeui-rs] 任务完成"), "日志：{log}");
    assert!(collector.saw_progress(&summary.id));

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    assert_eq!(collector.wait_finished(Duration::from_secs(5)), (0, 1));
}

#[test]
fn engine_respects_concurrency_limit() {
    let dir = TempDir::new("concurrency");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "sleep 0.25",
    )]));
    // concurrency_setting=0 → 上限 1。
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    for index in 0..3 {
        add_task(
            &command_tx,
            &format!("并发任务{index}"),
            &format!("/videos/并发{index}.mp4"),
            dir.path().join(format!("out{index}.mkv")),
            true,
        );
    }

    let summaries = collector.wait_snapshot(Duration::from_secs(20), |summaries| {
        summaries.len() == 3
            && summaries
                .iter()
                .all(|task| task.state == TaskState::Completed)
    });
    assert_eq!(summaries.len(), 3);
    assert_eq!(runner.spawn_argv().len(), 3);
    assert_eq!(
        runner.max_concurrent(),
        1,
        "并发上限 clamp(0+1,1,10)=1，不应同时运行两个任务"
    );

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    assert_eq!(collector.wait_finished(Duration::from_secs(5)), (0, 3));
}

#[test]
fn engine_stop_prevents_auto_restart() {
    let dir = TempDir::new("stop-no-restart");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "i=0; while [ $i -lt 300 ]; do i=$((i+1)); sleep 0.02; done",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "停止不重启",
        "/videos/长任务.mp4",
        dir.path().join("out.mkv"),
        true,
    );

    let running = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Running
    });
    let id = running[0].id.clone();
    let stop_event_index = collector.events.len();
    command_tx
        .send(QueueCommand::Stop(vec![id.clone()]))
        .expect("发送 Stop");

    let stopped = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1
            && summaries[0].state == TaskState::Stopped
            && !summaries[0].allow_auto_start
    });
    assert_eq!(stopped[0].state, TaskState::Stopped);
    assert!(!stopped[0].allow_auto_start, "停止后必须关闭自动开始");
    assert!(runner.terminate_count() >= 1, "停止应终止子进程树");
    assert_eq!(runner.spawn_argv().len(), 1);

    // 等待一段时间，确认任务没有被自动调度重新启动（修正 3FUI 怪癖）。
    collector.recv_for(Duration::from_millis(600));
    assert_eq!(runner.spawn_argv().len(), 1, "停止后的任务不得被自动重启");
    assert!(
        !collector.saw_running_snapshot_after(&id, stop_event_index),
        "停止后不应再出现 Running 快照"
    );

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    let (errors, completed) = collector.wait_finished(Duration::from_secs(5));
    assert_eq!((errors, completed), (0, 0));
}

#[test]
fn engine_pause_resume_uses_runner() {
    let dir = TempDir::new("pause-resume");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "i=0; while [ $i -lt 400 ]; do echo \"frame= 1 fps=25 time=00:00:01.00 bitrate=100kbits/s speed=1x\"; i=$((i+1)); sleep 0.02; done",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "暂停恢复",
        "/videos/暂停.mp4",
        dir.path().join("out.mkv"),
        true,
    );

    let running = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Running
    });
    let id = running[0].id.clone();

    command_tx
        .send(QueueCommand::Pause(vec![id.clone()]))
        .expect("发送 Pause");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Paused
    });
    assert_eq!(
        runner.suspend_count(),
        1,
        "暂停必须调用 ChildHandle::suspend"
    );
    assert_eq!(runner.resume_count(), 0);

    command_tx
        .send(QueueCommand::Resume(vec![id.clone()]))
        .expect("发送 Resume");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Running
    });
    assert_eq!(runner.resume_count(), 1, "恢复必须调用 ChildHandle::resume");

    command_tx
        .send(QueueCommand::Stop(vec![id]))
        .expect("发送 Stop");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Stopped
    });
    assert!(runner.terminate_count() >= 1);

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn engine_truncates_and_cleans_temp_artifacts() {
    let dir = TempDir::new("temp-cleanup");
    let data = DataPaths::from_root(dir.path());
    let temp_file = dir.path().join("passlog.log");
    let prefix = dir.path().join("passlog-");
    let script = format!(
        "touch '{}' '{}0.log' '{}1.log'; echo done",
        temp_file.display(),
        prefix.display(),
        prefix.display()
    );
    let mut stage = sh_stage(CommandStage::TwoPassSecond, &script);
    stage.temp_files = vec![temp_file.clone()];
    stage.temp_prefixes = vec![prefix.clone()];
    stage.needs_duration = false;
    let planner = Arc::new(FixedPlanner::new(vec![stage]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "清理临时产物",
        "/videos/清理.mp4",
        dir.path().join("out.mkv"),
        true,
    );

    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    let id = summaries[0].id.clone();
    assert!(!temp_file.exists(), "登记的临时文件应被清理");
    assert!(!dir.path().join("passlog-0.log").exists());
    assert!(!dir.path().join("passlog-1.log").exists());
    assert!(
        collector.log_text(&id).contains("已清理"),
        "日志应记录清理动作"
    );

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn cache_roundtrip_new_ids_and_no_auto_start() {
    let dir = TempDir::new("cache-roundtrip");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");

    let mut preset_task = Task::new_preset("/videos/输入.mp4", PresetV6::default());
    preset_task.output = PathBuf::from("/outputs/输出.mkv");
    preset_task.allow_auto_start = true;
    let mut command_task = Task::new_command_line(
        "混流任务",
        vec!["ffmpeg".to_owned(), "-i".to_owned(), "a.mp4".to_owned()],
    );
    command_task.input = PathBuf::from("/videos/a.mp4");
    command_task.output = PathBuf::from("/outputs/a.mkv");
    let mut completed = Task::new_preset("/videos/已完成.mp4", PresetV6::default());
    completed.state = TaskState::Completed;

    let saved = cache::save_pending(
        &data,
        &[preset_task.clone(), command_task.clone(), completed],
    )
    .expect("保存未处理任务");
    assert_eq!(saved, 2, "只持久化未处理任务");

    let loaded = cache::load_pending(&data).expect("加载缓存");
    assert_eq!(loaded.len(), 2);
    assert_ne!(loaded[0].id, preset_task.id, "加载时必须生成新 TaskId");
    assert_ne!(loaded[1].id, command_task.id);
    assert!(!loaded[0].allow_auto_start, "加载后禁止自动启动");
    assert!(!loaded[1].allow_auto_start);
    assert_eq!(loaded[0].input, preset_task.input);
    assert_eq!(loaded[0].output, preset_task.output);
    assert!(loaded[0].preset.is_some());
    assert_eq!(loaded[1].name, "混流任务");
    assert!(loaded[1].command_line.is_some());

    // 版本不兼容：拒绝加载。
    std::fs::write(
        cache::cache_file_path(&data),
        r#"{"version":99,"tasks":[]}"#,
    )
    .expect("写入坏缓存");
    assert!(matches!(
        cache::load_pending(&data),
        Err(cache::CacheError::VersionMismatch { .. })
    ));

    // 删除语义。
    assert!(cache::delete_pending(&data).expect("删除缓存"));
    assert!(!cache::delete_pending(&data).expect("再次删除"));

    // take：加载后删除文件。
    cache::save_pending(&data, std::slice::from_ref(&preset_task)).expect("再次保存");
    let taken = cache::take_pending(&data).expect("take 缓存");
    assert_eq!(taken.len(), 1);
    assert!(!cache::cache_file_path(&data).exists());
}

#[test]
fn engine_reports_progress_after_duration_line() {
    // 回归：无预设探时长（命令行/无 probe 阶段）时，stderr 的 Duration 行必须同步到
    // 进度解析器，否则百分比会一直为 0、UI 进度条不动。
    let dir = TempDir::new("progress-duration");
    let data = DataPaths::from_root(dir.path());
    let script = "printf '  Duration: 00:00:02.00, start: 0.000000, bitrate: 1000 kb/s\n'; \
        sleep 0.15; \
        printf 'frame=   30 fps=30 q=23.0 size=100kB time=00:00:01.00 bitrate=100.0kbits/s speed=1x\n'; \
        sleep 0.35";
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        script,
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "进度回归",
        "/videos/进度.mp4",
        dir.path().join("out.mkv"),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    let id = summaries[0].id.clone();
    let max_percent = collector.max_progress_percent(&id);
    assert!(
        max_percent > 0.4,
        "Duration 行之后进度百分比应为真实值（最大 {max_percent}）"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn engine_request_snapshot_sends_fresh_snapshot() {
    let dir = TempDir::new("request-snapshot");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo never",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.is_empty());
    command_tx
        .send(QueueCommand::RequestSnapshot)
        .expect("发送 RequestSnapshot");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.is_empty());
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn engine_shutdown_persists_pending_tasks_in_wait_mode() {
    let dir = TempDir::new("shutdown-cache");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    // allow_auto_start=false：任务保持未处理，验证退出时的缓存语义。
    add_task(
        &command_tx,
        "未执行任务",
        "/videos/未执行.mp4",
        dir.path().join("pending.mkv"),
        false,
    );
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });

    // 等待模式关闭：保存未处理任务缓存。
    command_tx
        .send(QueueCommand::Shutdown {
            stop_running: false,
        })
        .expect("发送 Shutdown(wait)");
    collector.wait_finished(Duration::from_secs(5));
    assert!(
        cache::cache_file_path(&data).is_file(),
        "等待模式退出应保存未处理任务缓存"
    );
    let loaded = cache::load_pending(&data).expect("读取退出缓存");
    assert_eq!(loaded.len(), 1);
    assert!(!loaded[0].allow_auto_start);

    // 再次启动引擎：加载缓存任务（并删除文件）；停止模式退出清除缓存。
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    let summaries =
        collector.wait_snapshot(Duration::from_secs(5), |summaries| !summaries.is_empty());
    assert_eq!(summaries[0].state, TaskState::Pending);
    assert!(!summaries[0].allow_auto_start);
    collector.recv_for(Duration::from_millis(150));
    assert!(runner.spawn_argv().is_empty(), "缓存任务不得自动启动");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown(stop)");
    collector.wait_finished(Duration::from_secs(5));
    assert!(
        !cache::cache_file_path(&data).is_file(),
        "停止模式退出应清除缓存"
    );
}

#[test]
fn engine_loads_pending_cache_on_start() {
    let dir = TempDir::new("cache-load");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let pending = Task::new_preset("/videos/缓存任务.mp4", PresetV6::default());
    cache::save_pending(&data, std::slice::from_ref(&pending)).expect("预置缓存");

    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 9);

    let summaries =
        collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.len() == 1);
    assert_eq!(summaries[0].state, TaskState::Pending);
    assert!(!summaries[0].allow_auto_start, "缓存任务加载后禁止自动启动");
    assert!(
        !cache::cache_file_path(&data).exists(),
        "引擎启动加载后应删除缓存文件"
    );
    // 缓存任务不允许自动启动 → 不应 spawn 任何进程。
    collector.recv_for(Duration::from_millis(200));
    assert!(runner.spawn_argv().is_empty());

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

// ---------------------------------------------------------------------------
// 3FUI 6.5.2 对齐：输出目录/帧服务器脚本/输出时间/空输出路径
// ---------------------------------------------------------------------------

/// 按任务输出路径写文件的假 planner（用于验证引擎启动前/完成后的文件系统行为）。
struct OutputWritingPlanner;

impl PlanProvider for OutputWritingPlanner {
    fn plan(
        &self,
        _preset: &PresetV6,
        input: &std::path::Path,
        output: &std::path::Path,
        _media_duration_seconds: Option<f64>,
    ) -> CommandPlan {
        // 运行期校验任务帧服务器脚本已生成且替换了 <FilePath>：任务结束后引擎会删除脚本
        // （`编码任务_v6.vb:541,922-928`），不能等 Completed 后再检查内容。
        let input_dir = input.parent().expect("输入目录").display();
        let expected = format!("FFVideoSource(\"{}\")", input.display());
        let script = format!(
            "count=0; for script in '{input_dir}'/*.avs; do \
             [ -f \"$script\" ] || continue; \
             grep -qF '{expected}' \"$script\" || exit 9; \
             count=$((count+1)); done; \
             [ \"$count\" -ge 1 ] || exit 8; \
             printf done > '{}'",
            output.display()
        );
        CommandPlan::new(vec![sh_stage(CommandStage::NormalSingle, &script)])
    }

    fn probe_duration(&self, _input: &std::path::Path) -> GeneratedStage {
        sh_stage(CommandStage::ProbeDuration, "echo 5.0")
    }
}

#[test]
fn engine_creates_output_dir_generates_frameserver_script_and_applies_times() {
    let dir = TempDir::new("aligned-output");
    let data = DataPaths::from_root(dir.path());
    let input_root = dir.path().join("input-root");
    let out_root = dir.path().join("out-root");
    std::fs::create_dir_all(&input_root).expect("输入根目录");
    std::fs::create_dir_all(&out_root).expect("输出根目录");
    let input = input_root.join("sub").join("in.mp4");
    std::fs::create_dir_all(input.parent().expect("输入父目录")).expect("输入子目录");
    std::fs::write(&input, b"input").expect("写输入");
    let template = dir.path().join("template.avs");
    std::fs::write(&template, "FFVideoSource(\"<FilePath>\")").expect("写模板");
    // 输出位置 + 保留子文件夹结构：out-root/sub 在任务开始前不存在，应由引擎创建。
    // 输出路径由引擎按预设自动计算（3FUI 才会在计算时创建输出目录）。
    let output = out_root.join("sub").join("in.mkv");

    let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&input)
        .expect("打开输入");
    file.set_times(std::fs::FileTimes::new().set_modified(modified))
        .expect("设置输入修改时间");

    let preset = PresetV6 {
        frameserver_use_avisynth: true,
        frameserver_avs_script: template.to_string_lossy().into_owned(),
        naming_keep_modification_time: true,
        output_location: out_root.to_string_lossy().into_owned(),
        output_location_structure_root: input_root.to_string_lossy().into_owned(),
        output_container: ".mkv".to_owned(),
        auto_naming_option: ffmpegfreeui_rs_core::preset::AutoNamingOption::Disabled,
        ..PresetV6::default()
    };

    let planner = Arc::new(OutputWritingPlanner);
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    command_tx
        .send(QueueCommand::AddPreset {
            name: "对齐输出".to_owned(),
            input: input.clone(),
            output: PathBuf::new(),
            output_auto_named: false,
            preset: Box::new(preset),
            allow_auto_start: true,
        })
        .expect("发送 AddPreset");

    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    let summary = &summaries[0];
    assert_eq!(summary.output, output);
    // 输出目录（含保留子文件夹结构）在任务开始前创建，阶段成功写出。
    assert!(output.is_file(), "输出文件应存在");
    // 任务专属帧服务器脚本在运行期已生成且内容替换 <FilePath>
    // （由上面的假 ffmpeg 命令校验，失败会让任务变成 Error 从而等不到 Completed）；
    // 任务完成后引擎必须删除脚本，不得残留。
    let script = input_root
        .join("sub")
        .join(format!("in.{}.avs", summary.id.as_str()));
    assert!(
        !script.exists(),
        "任务结束后应删除帧服务器脚本：{}",
        script.display()
    );
    // 完成后把输入修改时间复制到输出。
    let output_modified = std::fs::metadata(&output)
        .expect("输出元数据")
        .modified()
        .expect("输出修改时间");
    assert_eq!(output_modified, modified);

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn engine_silently_accepts_empty_output_path_for_no_attach() {
    let dir = TempDir::new("empty-output");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    let preset = PresetV6 {
        output_file_param_usage: ffmpegfreeui_rs_core::preset::OutputFileParamUsage::NoAttach,
        ..PresetV6::default()
    };
    command_tx
        .send(QueueCommand::AddPreset {
            name: "不附加输出".to_owned(),
            input: PathBuf::from("/videos/in.mp4"),
            output: PathBuf::new(),
            output_auto_named: false,
            preset: Box::new(preset),
            allow_auto_start: true,
        })
        .expect("发送 AddPreset");

    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    let summary = &summaries[0];
    assert!(summary.output.as_os_str().is_empty());
    let log = collector.log_text(&summary.id);
    // 不再写自造日志「未能计算输出路径」。
    assert!(!log.contains("未能计算输出路径"), "日志：{log}");

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

// ---------------------------------------------------------------------------
// 3FUI 6.5.2 既有实现对齐（.. 队列批次）
// ---------------------------------------------------------------------------

/// 引擎 `Rename` 直接写回任务名称；空名允许并回退到输入文件名展示。
#[test]
fn engine_rename_applies_and_allows_empty_name() {
    let dir = TempDir::new("rename");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    command_tx
        .send(QueueCommand::AddCommandLine {
            name: "旧名称".to_owned(),
            input: PathBuf::from("/videos/输入 文件.mp4"),
            output: PathBuf::new(),
            argv: vec!["-version".to_owned()],
            allow_auto_start: false,
        })
        .expect("发送 AddCommandLine");
    let summaries = collector.wait_snapshot(Duration::from_secs(3), |summaries| {
        summaries.len() == 1 && summaries[0].name == "旧名称"
    });
    let id = summaries[0].id.clone();
    command_tx
        .send(QueueCommand::Rename {
            id: id.clone(),
            name: "新名称".to_owned(),
        })
        .expect("发送 Rename");
    let summaries = collector.wait_snapshot(Duration::from_secs(3), |summaries| {
        summaries.len() == 1 && summaries[0].name == "新名称"
    });
    assert_eq!(summaries[0].name, "新名称");
    // 3FUI `AfterLabelEdit` 允许空标签；展示层回退到输入文件名。
    command_tx
        .send(QueueCommand::Rename {
            id: id.clone(),
            name: String::new(),
        })
        .expect("发送空名 Rename");
    let summaries = collector.wait_snapshot(Duration::from_secs(3), |summaries| {
        summaries.len() == 1 && summaries[0].name == "输入 文件.mp4"
    });
    assert_eq!(summaries[0].name, "输入 文件.mp4");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// 自动开始可重新启用；`SetAutoStart` 按 3FUI 批量应用到未处理/已停止任务。
#[test]
fn auto_start_can_be_reenabled_and_applies_to_pending_tasks() {
    let dir = TempDir::new("auto-start");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    let runner = Arc::new(StdRunner::new());
    let mut config = EngineConfig::new(runner, planner, data.clone())
        .with_tick(Duration::from_millis(10))
        .with_concurrency_setting(0);
    // 全局自动开始关闭：验证单任务开关与批量应用语义，不触发实际调度。
    config.auto_start = false;
    let (command_tx, event_rx) = QueueEngine::start(config);
    let mut collector = EventCollector::new(event_rx);
    add_task(
        &command_tx,
        "自动开始",
        "/videos/in.mp4",
        dir.path().join("out.mkv"),
        false,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(3), |summaries| {
        summaries.len() == 1 && !summaries[0].allow_auto_start
    });
    let id = summaries[0].id.clone();
    // 单任务重新启用（此前桥只能关闭自动开始）。
    command_tx
        .send(QueueCommand::SetTaskAutoStart {
            id: id.clone(),
            enabled: true,
        })
        .expect("发送 SetTaskAutoStart");
    collector.wait_snapshot(Duration::from_secs(3), |summaries| {
        summaries.len() == 1 && summaries[0].allow_auto_start
    });
    // 批量应用（3FUI 应用自动开始任务设置）：关闭 → 未处理任务被关闭。
    command_tx
        .send(QueueCommand::SetAutoStart(false))
        .expect("发送 SetAutoStart(false)");
    collector.wait_snapshot(Duration::from_secs(3), |summaries| {
        summaries.len() == 1 && !summaries[0].allow_auto_start
    });
    // 批量应用：开启 → 未处理任务被开启；同时全局打开，任务会被自动调度执行。
    command_tx
        .send(QueueCommand::SetAutoStart(true))
        .expect("发送 SetAutoStart(true)");
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    assert!(summaries[0].allow_auto_start);
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// 重排必须保持运行中任务的既有位置（3FUI `重新排序`）。
#[test]
fn reorder_rejects_moving_running_task_positions() {
    let dir = TempDir::new("reorder-guard");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "sleep 1",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    // 三个任务：A 运行中，B/C 未处理。
    add_task(
        &command_tx,
        "A 运行",
        "/videos/a.mp4",
        dir.path().join("a.mkv"),
        true,
    );
    add_task(
        &command_tx,
        "B",
        "/videos/b.mp4",
        dir.path().join("b.mkv"),
        false,
    );
    add_task(
        &command_tx,
        "C",
        "/videos/c.mp4",
        dir.path().join("c.mkv"),
        false,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 3 && summaries[0].state == TaskState::Running
    });
    let ids: Vec<TaskId> = summaries.iter().map(|task| task.id.clone()).collect();
    // 试图把运行中的 A 移到末尾 → 拒绝，顺序保持。
    command_tx
        .send(QueueCommand::Reorder(vec![
            ids[1].clone(),
            ids[2].clone(),
            ids[0].clone(),
        ]))
        .expect("发送 Reorder");
    command_tx
        .send(QueueCommand::RequestSnapshot)
        .expect("请求快照");
    let summaries = collector.wait_snapshot(Duration::from_secs(3), |summaries| {
        summaries.len() == 3 && summaries[0].id == ids[0]
    });
    assert_eq!(summaries[0].id, ids[0], "运行中任务位置不得变化");
    // 只交换未处理任务 B/C → 允许。
    command_tx
        .send(QueueCommand::Reorder(vec![
            ids[0].clone(),
            ids[2].clone(),
            ids[1].clone(),
        ]))
        .expect("发送合法 Reorder");
    let summaries = collector.wait_snapshot(Duration::from_secs(3), |summaries| {
        summaries.len() == 3 && summaries[1].id == ids[2]
    });
    assert_eq!(summaries[1].id, ids[2]);
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// 失败清理只处理 `.mp4`；三态 = 永久删除。
#[test]
fn failed_output_cleanup_only_mp4_and_honours_tristate() {
    use ffmpegfreeui_rs_core::settings::FailedOutputDelete;

    struct FailingPlanner {
        script: String,
    }
    impl PlanProvider for FailingPlanner {
        fn plan(
            &self,
            _preset: &PresetV6,
            _input: &std::path::Path,
            _output: &std::path::Path,
            _media_duration_seconds: Option<f64>,
        ) -> CommandPlan {
            let mut stage = GeneratedStage::new(CommandStage::NormalSingle, &self.script);
            stage.program = PathBuf::from("sh");
            stage.argv = vec!["-c".to_owned(), self.script.clone()];
            CommandPlan::new(vec![stage])
        }

        fn probe_duration(&self, _input: &std::path::Path) -> GeneratedStage {
            sh_stage(CommandStage::ProbeDuration, "echo 5.0")
        }
    }

    let dir = TempDir::new("failed-output");
    let data = DataPaths::from_root(dir.path());
    let mp4 = dir.path().join("失败输出.mp4");
    let mkv = dir.path().join("失败输出.mkv");
    let script = format!("touch '{}' '{}'; exit 1", mp4.display(), mkv.display());
    let planner = Arc::new(FailingPlanner { script });
    let runner = Arc::new(StdRunner::new());
    let mut config = EngineConfig::new(runner, planner, data.clone())
        .with_tick(Duration::from_millis(10))
        .with_concurrency_setting(0);
    config.failed_output_delete = FailedOutputDelete::Permanently;
    let (command_tx, event_rx) = QueueEngine::start(config);
    let mut collector = EventCollector::new(event_rx);
    command_tx
        .send(QueueCommand::AddPreset {
            name: "失败清理".to_owned(),
            input: PathBuf::from("/videos/in.mkv"),
            output: mp4.clone(),
            output_auto_named: false,
            preset: Box::new(PresetV6::default()),
            allow_auto_start: true,
        })
        .expect("发送 AddPreset");
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    assert!(!mp4.is_file(), "失败后应删除本次创建的 .mp4 输出");
    assert!(mkv.is_file(), "3FUI 只清理 .mp4，不得删除其它扩展名");
    let log = collector.log_text(&summaries[0].id);
    assert!(
        log.contains("失败后已永久删除报废 MP4 输出文件"),
        "日志：{log}"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// 任务重跑清空日志时 `TaskLog.reset=true`（桥据此重建缓冲）。
#[test]
fn log_events_flag_structure_reset_on_rerun() {
    let dir = TempDir::new("log-reset");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "重跑日志",
        "/videos/in.mp4",
        dir.path().join("out.mkv"),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    let id = summaries[0].id.clone();
    command_tx
        .send(QueueCommand::Reset(vec![id.clone()]))
        .expect("发送 Reset");
    command_tx
        .send(QueueCommand::Start(vec![id.clone()]))
        .expect("发送 Start");
    collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    let resets = collector
        .events
        .iter()
        .filter(|event| {
            matches!(event, QueueEvent::TaskLog { id: log_id, reset: true, .. } if log_id == &id)
        })
        .count();
    assert!(
        resets >= 2,
        "每次开始任务的清空都应发送 reset 快照，实际 {resets}"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// 整批任务结束后发一次 `BatchCompleted`，错误批次带 has_error。
#[test]
fn batch_completed_event_reports_errors() {
    let dir = TempDir::new("batch-completed");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "批次完成",
        "/videos/in.mp4",
        dir.path().join("out.mkv"),
        true,
    );
    collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    let batch = collector
        .events
        .iter()
        .find_map(|event| match event {
            QueueEvent::BatchCompleted { has_error } => Some(*has_error),
            _ => None,
        })
        .expect("整批结束后应发送 BatchCompleted");
    assert!(!batch, "成功批次不应报告错误");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}
