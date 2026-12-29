#![cfg(unix)]

//! 队列调度引擎集成测试：队列调度引擎（单所有者线程、调度、阶段循环、暂停/恢复/停止
//! 临时产物清理、v3 队列持久化/恢复）。
//!
//! 测试策略：**假 planner + 真实 `sh -c` 子进程**（见 `tests/common/`），
//! 覆盖并发上限、阶段顺序、暂停/恢复/停止、停止不自动重启、清理与 v3 持久化恢复。

mod common;

use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};

use common::{StdRunner, TempDir};
use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::preset::{
    AutoNamingOption, CommandStage, OutputFileParamUsage, PresetV6, QualityControlMode,
    VideoEncoderType,
};
use ffmpegfreeui_rs_core::queue::diagnostics;
use ffmpegfreeui_rs_core::queue::log::{LogCategory, LogEntry};
use ffmpegfreeui_rs_core::queue::segment::{SegmentIo, SegmentIoHandle, ThreadSegmentIo};
use ffmpegfreeui_rs_core::queue::{
    BeginWrite, ChildHandle, CommandPlan, EngineConfig, ExitInfo, GeneratedStage,
    JOURNAL_FORMAT_LINE, JournalLoad, JournalWriter, JournalWriterEvent, LineEvent, PlanProvider,
    ProcessControl, ProcessError, ProcessIdentity, ProcessRunner, ProcessSignal, QueueCommand,
    QueueEngine, QueueEvent, RecycleFn, RestoredProcess, SnapshotResponse, SpawnSpec, StepState,
    SystemProcessControl, Task, TaskFailureSummary, TaskId, TaskSnapshot, TaskState, TaskSummary,
    WriteKind, WriterSeed, concurrency_limit, legacy_pending_cache_paths, load_journal,
    queue_backup_path, queue_file_path,
};
use ffmpegfreeui_rs_core::segment::{
    CheckpointKeyInputs, ScanAccumulator, SegmentError, SegmentIndex, ValidateAccumulator,
    checkpoint_dir, checkpoint_key, path_abs_lexical,
};
use ffmpegfreeui_rs_core::settings::{DataPaths, FailedOutputDelete};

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

    /// 等待满足条件的事件；超时 panic。
    fn wait_event<F>(&mut self, timeout: Duration, predicate: F) -> QueueEvent
    where
        F: Fn(&QueueEvent) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("等待事件超时（已收 {} 条事件）", self.events.len());
            }
            match self
                .rx
                .recv_timeout(remaining.min(Duration::from_millis(100)))
            {
                Ok(event) => {
                    if predicate(&event) {
                        return event;
                    }
                    self.events.push(event);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => panic!("引擎线程提前退出"),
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

    /// 某任务从事件下标 `from` 之后的日志文本（多轮 Reset 场景只看本轮）。
    fn log_text_since(&self, id: &TaskId, from: usize) -> String {
        self.events
            .iter()
            .skip(from)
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

    /// 某任务的日志条目（合并 TaskLog 增量事件；`reset` 时重建缓冲）。
    fn log_entries(&self, id: &TaskId) -> Vec<LogEntry> {
        let mut entries: Vec<LogEntry> = Vec::new();
        for event in &self.events {
            let QueueEvent::TaskLog {
                id: log_id,
                entries: batch,
                reset,
                ..
            } = event
            else {
                continue;
            };
            if log_id != id {
                continue;
            }
            if *reset {
                entries.clear();
            }
            entries.extend(batch.iter().cloned());
        }
        entries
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
    start_engine_with(planner, data, concurrency_setting, |_| {})
}

/// 启动引擎并允许测试调整 `EngineConfig`（如失败输出清理三态/回收站端口）。
fn start_engine_with<F>(
    planner: Arc<dyn PlanProvider>,
    data: &DataPaths,
    concurrency_setting: u32,
    configure: F,
) -> (Sender<QueueCommand>, EventCollector, Arc<StdRunner>)
where
    F: FnOnce(&mut EngineConfig),
{
    let runner = Arc::new(StdRunner::new());
    let mut config = EngineConfig::new(runner.clone(), planner, data.clone())
        .with_tick(Duration::from_millis(10))
        .with_concurrency_setting(concurrency_setting);
    configure(&mut config);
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

/// 添加预设任务（可控制自动命名标记、预设与自动开始）。
fn add_preset_cmd(
    command_tx: &Sender<QueueCommand>,
    name: &str,
    input: &std::path::Path,
    output: PathBuf,
    output_auto_named: bool,
    preset: PresetV6,
    allow_auto_start: bool,
) {
    command_tx
        .send(QueueCommand::AddPreset {
            name: name.to_owned(),
            input: input.to_path_buf(),
            output,
            output_auto_named,
            preset: Box::new(preset),
            allow_auto_start,
        })
        .expect("发送 AddPreset");
}

/// 确定性自动命名预设：`[词干]~N.mp4`（递增数字，冲突时继续递增）。
fn auto_named_preset() -> PresetV6 {
    PresetV6 {
        output_container: ".mp4".to_owned(),
        auto_naming_option: AutoNamingOption::AppendIncrementNumber,
        ..PresetV6::default()
    }
}

/// 轮询等待条件成立（脚本阶段产物/文件出现）。
fn wait_until<F>(timeout: Duration, predicate: F) -> bool
where
    F: Fn() -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if predicate() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 只读目录权限守卫（模拟归档/写入失败；Drop 恢复权限便于清理临时目录）。
struct ReadonlyDir {
    path: PathBuf,
    original: std::fs::Permissions,
}

impl ReadonlyDir {
    fn new(path: &std::path::Path) -> Self {
        let original = std::fs::metadata(path).expect("读取目录权限").permissions();
        let mut readonly = original.clone();
        readonly.set_mode(0o555);
        std::fs::set_permissions(path, readonly).expect("设置只读目录");
        Self {
            path: path.to_path_buf(),
            original,
        }
    }
}

impl Drop for ReadonlyDir {
    fn drop(&mut self) {
        std::fs::set_permissions(&self.path, self.original.clone()).ok();
    }
}

/// 用 v3 `JournalWriter` 写一份检查点（测试预置 v3 队列文件用）。
fn write_v3_checkpoint_at(path: &std::path::Path, tasks: &[Task]) {
    let snapshots: Vec<TaskSnapshot> = tasks.iter().map(TaskSnapshot::from_task).collect();
    let writer = JournalWriter::spawn(path, WriterSeed::default()).expect("启动写入线程");
    writer.begin_write(BeginWrite {
        additions: Vec::new(),
        pending_ids: Vec::new(),
        order_changed: false,
        repair: true,
        queue_len: tasks.len(),
        refresh_running: false,
    });
    let mut responded = false;
    loop {
        match writer
            .recv_event_timeout(Duration::from_secs(5))
            .expect("等待 writer 事件")
        {
            JournalWriterEvent::SnapshotRequest(request) => {
                assert_eq!(request.kind, WriteKind::Checkpoint);
                writer.respond(SnapshotResponse::new(request.token, snapshots.clone()));
                responded = true;
            }
            JournalWriterEvent::WriteFinished(finished) => {
                finished.result.expect("写入 v3 检查点");
                break;
            }
            other => panic!("意外的 writer 事件：{other:?}"),
        }
    }
    assert!(responded, "writer 必须请求快照");
    writer.shutdown();
}

/// 预置 v3 检查点（写入 `<data.root>/QueueTasks.json` 与 `.bak`）。
fn write_v3_checkpoint(data: &DataPaths, tasks: &[Task]) {
    write_v3_checkpoint_at(&queue_file_path(data), tasks);
}

/// 读取 v3 队列文件；无可用快照时 panic。
fn load_v3_tasks(data: &DataPaths) -> Vec<Task> {
    match load_journal(&queue_file_path(data)) {
        JournalLoad::Loaded(loaded) => loaded.file.to_tasks(),
        other => panic!("期望有效 v3 快照，实际 {other:?}"),
    }
}

fn read_file_lines(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .expect("读取队列文件")
        .lines()
        .map(str::to_owned)
        .collect()
}

fn file_line_count(path: &std::path::Path) -> usize {
    std::fs::read_to_string(path)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

/// 标准 RFC 4648 base64 解码（测试独立实现，验证压缩行内容）。
fn b64_decode(text: &str) -> Vec<u8> {
    fn value(byte: u8) -> u32 {
        match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a') + 26,
            b'0'..=b'9' => u32::from(byte - b'0') + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => 0,
            other => panic!("非法 base64 字符：{other}"),
        }
    }
    let bytes = text.as_bytes();
    assert!(bytes.len().is_multiple_of(4), "base64 长度非法");
    let mut out = Vec::new();
    for chunk in bytes.chunks(4) {
        let a = value(chunk[0]);
        let b = value(chunk[1]);
        let c = value(chunk[2]);
        let d = value(chunk[3]);
        let triple = (a << 18) | (b << 12) | (c << 6) | d;
        out.push((triple >> 16) as u8);
        if chunk[2] != b'=' {
            out.push((triple >> 8) as u8);
        }
        if chunk[3] != b'=' {
            out.push(triple as u8);
        }
    }
    out
}

/// 解码一条压缩行（`base64(gzip(JSON))`）。
fn decode_compressed_line(line: &str) -> serde_json::Value {
    let compressed = b64_decode(line);
    let mut decoder = flate2::read::MultiGzDecoder::new(compressed.as_slice());
    let mut text = String::new();
    decoder.read_to_string(&mut text).expect("解压压缩行");
    serde_json::from_str(&text).expect("解析压缩行 JSON")
}

/// 检查文件是否为「任务数=0」的空检查点（主/备存在且非空，只有头 + 空任务数组行）。
fn assert_empty_checkpoint(path: &std::path::Path) {
    let lines = read_file_lines(path);
    assert_eq!(lines.first().map(String::as_str), Some(JOURNAL_FORMAT_LINE));
    let header: serde_json::Value =
        serde_json::from_str(lines.get(1).expect("检查点头")).expect("解析检查点头");
    assert_eq!(header["任务数"], 0, "空检查点任务数必须为 0：{header}");
    assert_eq!(header["预设数据表"], serde_json::json!({}));
    assert_eq!(lines.len(), 3, "空检查点只有首行/头/空任务数组行");
    assert_eq!(
        decode_compressed_line(&lines[2]),
        serde_json::json!([]),
        "任务数组必须为空"
    );
    let backup = queue_backup_path(path);
    assert!(backup.is_file(), "空检查点必须写备份");
    assert!(!std::fs::read(path).expect("读主文件").is_empty());
    assert_eq!(
        std::fs::read(path).expect("读主文件"),
        std::fs::read(&backup).expect("读备份"),
        "修复/空检查点后主备内容一致"
    );
}

/// 主备文件当前均可读且字节完全一致。
///
/// Writer 先原子替换主文件、再原子替换备份；只等待主文件就绪时，备份可能仍是旧内容。
/// 需要在等待后断言主备一致的测试应把本谓词一并纳入等待条件，避免负载下读到旧备份。
fn main_backup_bytes_match(path: &std::path::Path) -> bool {
    let Ok(main) = std::fs::read(path) else {
        return false;
    };
    matches!(
        std::fs::read(queue_backup_path(path)),
        Ok(backup) if backup == main
    )
}

/// 按输入文件映射阶段计划（同一队列中不同任务运行不同脚本）。
struct ByInputPlanner {
    stages: HashMap<PathBuf, Vec<GeneratedStage>>,
}

impl ByInputPlanner {
    fn new(entries: Vec<(PathBuf, Vec<GeneratedStage>)>) -> Self {
        Self {
            stages: entries.into_iter().collect(),
        }
    }
}

impl PlanProvider for ByInputPlanner {
    fn plan(
        &self,
        _preset: &PresetV6,
        input: &std::path::Path,
        _output: &std::path::Path,
        _media_duration_seconds: Option<f64>,
    ) -> CommandPlan {
        let stages = self
            .stages
            .get(input)
            .cloned()
            .unwrap_or_else(|| vec![sh_stage(CommandStage::NormalSingle, "true")]);
        CommandPlan::new(stages)
    }

    fn probe_duration(&self, _input: &std::path::Path) -> GeneratedStage {
        sh_stage(CommandStage::ProbeDuration, "echo 5.0")
    }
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

// ---------------------------------------------------------------------------
// 引擎诊断接入、失败瞬态与日志分类
// ---------------------------------------------------------------------------

/// 规则表建议文案（按规则编号断言，不复制硬编码文本）。
fn rule_advice(rule_id: &str) -> &'static str {
    diagnostics::rules::RULES
        .iter()
        .find(|rule| rule.id == rule_id)
        .unwrap_or_else(|| panic!("缺少诊断规则 {rule_id}"))
        .advice
}

/// 失败阶段非零退出：三条系统错误日志（退出码/关键日志/处理建议）、失败摘要与错误分类。
#[test]
fn stage_exit_writes_exit_keylog_advice_as_errors() {
    let dir = TempDir::new("diag-stage-exit");
    let data = DataPaths::from_root(dir.path());
    let script = "printf '%s\\n' 'Invalid argument' >&2; sleep 0.05; exit 3";
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        script,
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "诊断失败",
        "/videos/in.mp4",
        dir.path().join("out.mkv"),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    let summary = &summaries[0];
    let id = summary.id.clone();
    let advice = rule_advice("R156").to_owned();
    assert_eq!(summary.step_state, StepState::Error);
    assert_eq!(
        summary.failure,
        Some(TaskFailureSummary::StageExit {
            exit_code: Some(3),
            advice: advice.clone(),
            key_log: Some("Invalid argument".to_owned()),
            stage_display: "编码".to_owned(),
            is_probe: false,
        })
    );

    let entries = collector.log_entries(&id);
    let exit_text = "[ffmpegfreeui-rs] 阶段 编码 退出码 3";
    let key_text = "[ffmpegfreeui-rs] 关键日志：Invalid argument";
    let advice_text = format!("[ffmpegfreeui-rs] 处理建议：{advice}");
    let position = |needle: &str| -> usize {
        entries
            .iter()
            .position(|entry| entry.text == needle)
            .unwrap_or_else(|| panic!("缺少日志行 {needle:?}：{entries:?}"))
    };
    let raw_index = position("Invalid argument");
    let exit_index = position(exit_text);
    let key_index = position(key_text);
    let advice_index = position(&advice_text);
    assert!(raw_index < exit_index, "原始错误行应保留在退出码行之前");
    assert!(exit_index < key_index, "退出码行应先于关键日志行");
    assert!(key_index < advice_index, "关键日志行应先于处理建议行");
    for index in [raw_index, exit_index, key_index, advice_index] {
        assert!(
            entries[index].is_error,
            "诊断命中的进程行与三条系统错误行都必须标错：{:?}",
            entries[index]
        );
        assert_eq!(
            entries[index].category,
            LogCategory::Error,
            "类别应为错误：{:?}",
            entries[index]
        );
    }
    let error_texts: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.is_error)
        .map(|entry| entry.text.as_str())
        .collect();
    assert_eq!(
        error_texts,
        vec!["Invalid argument", exit_text, key_text, &advice_text],
        "仅原始错误行与三条系统错误行应为错误"
    );
    let errors_only: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.is_error || entry.category == LogCategory::Error)
        .map(|entry| entry.text.as_str())
        .collect();
    assert_eq!(errors_only, error_texts);

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// 关键日志行按 512 字符截断（前 511 + `…`，中文/emoji 不切坏字符）；`failure.key_log` 保留原文。
#[test]
fn stage_exit_key_log_truncates_to_512_chars_with_unicode() {
    let dir = TempDir::new("diag-keylog-truncate");
    let data = DataPaths::from_root(dir.path());
    let raw = format!("Invalid argument {}{}", "中".repeat(560), "😀");
    assert!(raw.chars().count() > 512);
    let script = format!("printf '%s\\n' '{raw}' >&2; sleep 0.05; exit 1");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        &script,
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "关键日志截断",
        "/videos/in.mp4",
        dir.path().join("out.mkv"),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    let summary = &summaries[0];
    let id = summary.id.clone();
    let advice = rule_advice("R156").to_owned();
    let Some(TaskFailureSummary::StageExit {
        advice: failure_advice,
        key_log,
        exit_code,
        stage_display,
        is_probe,
    }) = &summary.failure
    else {
        panic!("应记录 StageExit 失败摘要：{:?}", summary.failure);
    };
    assert_eq!(*exit_code, Some(1));
    assert_eq!(failure_advice, &advice);
    assert_eq!(
        key_log.as_deref(),
        Some(raw.as_str()),
        "摘要保留原始关键日志"
    );
    assert_eq!(stage_display, "编码");
    assert!(!is_probe);

    let prefix = "[ffmpegfreeui-rs] 关键日志：";
    let expected = format!("{prefix}{}", diagnostics::truncate_key_log(&raw));
    let key_text_suffix = &expected[prefix.len()..];
    assert_eq!(key_text_suffix.chars().count(), 512);
    assert!(key_text_suffix.ends_with('…'));
    let entries = collector.log_entries(&id);
    let key_entry = entries
        .iter()
        .find(|entry| entry.text.starts_with(prefix))
        .unwrap_or_else(|| panic!("缺少关键日志行：{entries:?}"));
    assert_eq!(key_entry.text, expected);
    assert!(key_entry.is_error && key_entry.category == LogCategory::Error);

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// 诊断会话每阶段重置：上一阶段的命中不得串入下一阶段失败的关键日志/建议。
#[test]
fn per_stage_diagnostic_session_resets() {
    let dir = TempDir::new("diag-stage-reset");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![
        sh_stage(
            CommandStage::TwoPassFirst,
            "printf '%s\\n' 'Invalid argument' >&2; sleep 0.05; exit 0",
        ),
        sh_stage(CommandStage::TwoPassSecond, "exit 1"),
    ]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "每阶段重置",
        "/videos/in.mp4",
        dir.path().join("out.mkv"),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    let summary = &summaries[0];
    let id = summary.id.clone();
    assert_eq!(
        summary.failure,
        Some(TaskFailureSummary::StageExit {
            exit_code: Some(1),
            advice: diagnostics::advice::UNKNOWN_ADVICE.to_owned(),
            key_log: None,
            stage_display: "二次编码 2/2".to_owned(),
            is_probe: false,
        }),
        "第二阶段的失败摘要不得沿用第一阶段命中的 R156 关键日志/建议"
    );
    let entries = collector.log_entries(&id);
    let first_stage_error = entries
        .iter()
        .find(|entry| entry.text == "Invalid argument")
        .unwrap_or_else(|| panic!("第一阶段原始错误行应保留：{entries:?}"));
    assert_eq!(first_stage_error.stage, "二次编码 1/2");
    assert!(first_stage_error.is_error);
    assert!(
        entries
            .iter()
            .all(|entry| !entry.text.starts_with("[ffmpegfreeui-rs] 关键日志：")),
        "第二阶段无命中不得写关键日志行：{entries:?}"
    );
    let advice_text = format!(
        "[ffmpegfreeui-rs] 处理建议：{}",
        diagnostics::advice::UNKNOWN_ADVICE
    );
    let advice_entry = entries
        .iter()
        .find(|entry| entry.text == advice_text)
        .unwrap_or_else(|| panic!("应写未知处理建议行：{entries:?}"));
    assert!(advice_entry.is_error && advice_entry.category == LogCategory::Error);
    assert!(
        entries.iter().any(|entry| {
            entry.text == "[ffmpegfreeui-rs] 阶段 二次编码 2/2 退出码 1"
                && entry.is_error
                && entry.category == LogCategory::Error
        }),
        "第二阶段退出码行应为错误：{entries:?}"
    );

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// handle_output 使用会话权威分类（延迟确认的 Link 行是错误）；进度行不送入诊断且仍归进度。
#[test]
fn handle_output_uses_authoritative_session_and_skips_progress() {
    let dir = TempDir::new("diag-authoritative");
    let data = DataPaths::from_root(dir.path());
    let script = concat!(
        "printf '%s\\n' \"fps=25 Invalid argument\" >&2; ",
        "printf '%s\\n' \"Input #0, mov,mp4, from 'Invalid argument.mp4':\" >&2; ",
        "printf '%s\\n' \"[warning] Invalid argument\" >&2; ",
        "printf '%s\\n' \"Impossible to convert between the formats supported by the filter 'Parsed_null_0' and the filter 'auto_scale_0'\" >&2; ",
        "sleep 0.05; ",
        "printf '%s\\n' \"Link 'Parsed_scale_cuda_0' 1920x1080\" >&2; ",
        "sleep 0.05; exit 0"
    );
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        script,
    )]));
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.progress_log_keep = 10;
    });
    add_task(
        &command_tx,
        "权威分类",
        "/videos/in.mp4",
        dir.path().join("out.mkv"),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    let summary = &summaries[0];
    let id = summary.id.clone();
    assert_eq!(summary.failure, None, "退出码 0 不产生失败摘要");
    let entries = collector.log_entries(&id);
    let find = |text: &str| -> &LogEntry {
        entries
            .iter()
            .find(|entry| entry.text == text)
            .unwrap_or_else(|| panic!("缺少日志行 {text:?}：{entries:?}"))
    };

    let progress = find("fps=25 Invalid argument");
    assert_eq!(progress.category, LogCategory::Progress);
    assert!(!progress.is_error, "进度行不得进入诊断，也不得标错");

    let metadata = find("Input #0, mov,mp4, from 'Invalid argument.mp4':");
    assert_eq!(metadata.category, LogCategory::Output);
    assert!(!metadata.is_error);

    let warning = find("[warning] Invalid argument");
    assert_eq!(warning.category, LogCategory::Output);
    assert!(!warning.is_error);

    let first = find(
        "Impossible to convert between the formats supported by the filter 'Parsed_null_0' and the filter 'auto_scale_0'",
    );
    assert_eq!(first.category, LogCategory::Error);
    assert!(first.is_error);

    let link = "Link 'Parsed_scale_cuda_0' 1920x1080";
    assert!(
        !diagnostics::is_error_output(link),
        "Link 行单独看不是错误（无状态分类）"
    );
    let link_entry = find(link);
    assert_eq!(
        link_entry.category,
        LogCategory::Error,
        "会话延迟确认后的 Link 行必须按权威错误结论写入"
    );
    assert!(link_entry.is_error);

    let error_texts: Vec<&str> = entries
        .iter()
        .filter(|entry| entry.is_error)
        .map(|entry| entry.text.as_str())
        .collect();
    assert_eq!(error_texts, vec![first.text.as_str(), link]);

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// ffprobe 非零退出：三条日志 + `StageExit { is_probe: true }`；
/// ffprobe 退出码 0 但无时长：扩展固定错误、步骤/任务错误、无关键日志/建议、`failure=None`。
#[test]
fn ffprobe_failure_marks_is_probe_and_no_popup_failure() {
    // 非零退出：仍是 StageExit（供 app 抑制弹窗），is_probe=true。
    let dir = TempDir::new("diag-ffprobe-exit");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![
        sh_stage(
            CommandStage::ProbeDuration,
            "printf '%s\\n' 'Invalid argument' >&2; sleep 0.05; exit 5",
        ),
        sh_stage(CommandStage::NormalSingle, "true"),
    ]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "ffprobe 失败",
        "/videos/in.mp4",
        dir.path().join("out.mkv"),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    let summary = &summaries[0];
    let id = summary.id.clone();
    let advice = rule_advice("R156").to_owned();
    assert_eq!(summary.step_state, StepState::Error);
    assert_eq!(
        summary.failure,
        Some(TaskFailureSummary::StageExit {
            exit_code: Some(5),
            advice: advice.clone(),
            key_log: Some("Invalid argument".to_owned()),
            stage_display: "ffprobe 获取时长".to_owned(),
            is_probe: true,
        }),
        "ffprobe 非零退出应标记 is_probe=true（app 不弹编码失败弹窗）"
    );
    let entries = collector.log_entries(&id);
    for text in [
        "[ffmpegfreeui-rs] 阶段 ffprobe 获取时长 退出码 5".to_owned(),
        "[ffmpegfreeui-rs] 关键日志：Invalid argument".to_owned(),
        format!("[ffmpegfreeui-rs] 处理建议：{advice}"),
    ] {
        let entry = entries
            .iter()
            .find(|entry| entry.text == text)
            .unwrap_or_else(|| panic!("缺少 ffprobe 失败日志行 {text:?}：{entries:?}"));
        assert!(entry.is_error && entry.category == LogCategory::Error);
    }
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));

    // 退出码 0 但无时长：扩展固定错误，不写关键日志/建议，failure=None。
    let dir = TempDir::new("diag-ffprobe-empty");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![
        sh_stage(CommandStage::ProbeDuration, "true"),
        sh_stage(CommandStage::NormalSingle, "true"),
    ]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "ffprobe 空时长",
        "/videos/in.mp4",
        dir.path().join("out.mkv"),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    let summary = &summaries[0];
    let id = summary.id.clone();
    assert_eq!(summary.step_state, StepState::Error);
    assert_eq!(summary.failure, None, "ffprobe 空时长不产生弹窗失败摘要");
    let entries = collector.log_entries(&id);
    let fixed = "[ffmpegfreeui-rs] ffprobe 未能获取媒体总时长。请确认文件完好；如果素材是直播流或本身没有时长信息，请换用不依赖总时长的预设。";
    let fixed_entry = entries
        .iter()
        .find(|entry| entry.text == fixed)
        .unwrap_or_else(|| panic!("缺少扩展固定错误消息：{entries:?}"));
    assert!(fixed_entry.is_error && fixed_entry.category == LogCategory::Error);
    assert!(
        entries
            .iter()
            .all(|entry| !entry.text.starts_with("[ffmpegfreeui-rs] 关键日志：")),
        "空时长不得写关键日志行：{entries:?}"
    );
    assert!(
        entries
            .iter()
            .all(|entry| !entry.text.starts_with("[ffmpegfreeui-rs] 处理建议：")),
        "空时长不得写处理建议行：{entries:?}"
    );
    assert!(
        entries.iter().all(|entry| !entry
            .text
            .starts_with("[ffmpegfreeui-rs] 阶段 ffprobe 获取时长 退出码")),
        "退出码 0 不得写退出码行：{entries:?}"
    );
    assert!(
        entries
            .iter()
            .all(|entry| entry.text != "[ffmpegfreeui-rs] 完成阶段：ffprobe 获取时长"),
        "空时长的步骤必须为错误而非已完成：{entries:?}"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// 启动失败（spawn Err，普通阶段与 ffprobe 阶段）：记录 `SpawnFailed`，不写退出码/关键日志/建议。
#[test]
fn spawn_failure_sets_spawnfailed() {
    for (tag, probe) in [("normal", false), ("probe", true)] {
        let dir = TempDir::new(&format!("diag-spawn-{tag}"));
        let data = DataPaths::from_root(dir.path());
        let missing = dir.path().join("missing-ffmpeg");
        let mut stage = if probe {
            GeneratedStage::new(CommandStage::ProbeDuration, "missing probe")
        } else {
            GeneratedStage::new(CommandStage::NormalSingle, "missing encode")
        };
        stage.program = missing;
        stage.argv = vec!["-version".to_owned()];
        let mut stages = vec![stage];
        if probe {
            stages.push(sh_stage(CommandStage::NormalSingle, "true"));
        }
        let planner = Arc::new(FixedPlanner::new(stages));
        let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
        add_task(
            &command_tx,
            &format!("启动失败-{tag}"),
            "/videos/in.mp4",
            dir.path().join("out.mkv"),
            true,
        );
        let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Error
        });
        let summary = &summaries[0];
        let id = summary.id.clone();
        assert_eq!(summary.step_state, StepState::Error, "{tag}");
        assert_eq!(
            summary.failure,
            Some(TaskFailureSummary::SpawnFailed),
            "{tag}：spawn 失败应记录 SpawnFailed"
        );
        let log = collector.log_text(&id);
        assert!(log.contains("启动进程失败"), "{tag} 日志：{log}");
        assert!(!log.contains("退出码"), "{tag} 不得写退出码行：{log}");
        assert!(!log.contains("关键日志："), "{tag} 不得写关键日志行：{log}");
        assert!(!log.contains("处理建议："), "{tag} 不得写处理建议行：{log}");
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
    }
}

/// 其它失败路径（启动准备失败、等待进程失败）不产生弹窗失败摘要（`failure=None`）。
#[test]
fn other_failures_keep_failure_none() {
    // 启动准备失败（输出 == 输入，预留拒绝）。
    let dir = TempDir::new("diag-other-startup");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("in.mkv");
    std::fs::write(&input, b"source").expect("写输入");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    add_preset_cmd(
        &command_tx,
        "启动准备失败",
        &input,
        input.clone(),
        false,
        PresetV6::default(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    assert_eq!(summaries[0].failure, None);
    let log = collector.log_text(&summaries[0].id);
    assert!(
        log.contains("输出文件不能与输入文件相同"),
        "启动准备失败日志：{log}"
    );
    assert!(!log.contains("关键日志："), "日志：{log}");
    assert!(!log.contains("处理建议："), "日志：{log}");
    assert_eq!(runner.spawn_argv().len(), 0, "启动准备失败不得启动子进程");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));

    // 等待进程失败（try_wait 返回错误）。
    struct WaitFailChild {
        stdout_rx: Receiver<LineEvent>,
        stderr_rx: Receiver<LineEvent>,
    }
    impl ChildHandle for WaitFailChild {
        fn pid(&self) -> u32 {
            4242
        }
        fn stdout_lines(&self) -> &Receiver<LineEvent> {
            &self.stdout_rx
        }
        fn stderr_lines(&self) -> &Receiver<LineEvent> {
            &self.stderr_rx
        }
        fn try_wait(&mut self) -> Result<Option<ExitInfo>, ProcessError> {
            Err(ProcessError::Wait("模拟等待失败".to_owned()))
        }
        fn wait(&mut self) -> Result<ExitInfo, ProcessError> {
            Err(ProcessError::Wait("模拟等待失败".to_owned()))
        }
        fn suspend(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
        fn resume(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
        fn terminate_tree(&mut self, _grace: Duration) -> Result<(), ProcessError> {
            Ok(())
        }
    }
    struct WaitFailRunner;
    impl ProcessRunner for WaitFailRunner {
        fn spawn(&self, _spec: SpawnSpec) -> Result<Box<dyn ChildHandle>, ProcessError> {
            let (stdout_tx, stdout_rx) = crossbeam_channel::unbounded();
            let (stderr_tx, stderr_rx) = crossbeam_channel::unbounded();
            drop(stdout_tx);
            drop(stderr_tx);
            Ok(Box::new(WaitFailChild {
                stdout_rx,
                stderr_rx,
            }))
        }
    }
    let dir = TempDir::new("diag-other-wait");
    let data = DataPaths::from_root(dir.path());
    let runner = Arc::new(WaitFailRunner);
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    let config = EngineConfig::new(runner, planner, data.clone())
        .with_tick(Duration::from_millis(10))
        .with_concurrency_setting(0);
    let (command_tx, event_rx) = QueueEngine::start(config);
    let mut collector = EventCollector::new(event_rx);
    add_task(
        &command_tx,
        "等待进程失败",
        "/videos/wait.mp4",
        dir.path().join("out.mkv"),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    assert_eq!(summaries[0].failure, None);
    let log = collector.log_text(&summaries[0].id);
    assert!(log.contains("等待进程失败：模拟等待失败"), "日志：{log}");
    assert!(!log.contains("关键日志："), "日志：{log}");
    assert!(!log.contains("处理建议："), "日志：{log}");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// failure 是瞬态：可映射到摘要、不进入 v3 持久化；重置/成功/停止后为空。
#[test]
fn failure_is_transient_and_not_serialized() {
    let dir = TempDir::new("diag-transient");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let fail_input = dir.path().join("fail_in.mp4");
    let ok_input = dir.path().join("ok_in.mp4");
    let stop_input = dir.path().join("stop_in.mp4");
    for input in [&fail_input, &ok_input, &stop_input] {
        std::fs::write(input, b"x").expect("写输入");
    }
    let planner = Arc::new(ByInputPlanner::new(vec![
        (
            fail_input.clone(),
            vec![sh_stage(
                CommandStage::NormalSingle,
                "printf '%s\\n' 'Invalid argument' >&2; sleep 0.05; exit 1",
            )],
        ),
        (
            ok_input.clone(),
            vec![sh_stage(CommandStage::NormalSingle, "true")],
        ),
        (
            stop_input.clone(),
            vec![sh_stage(CommandStage::NormalSingle, "sleep 5")],
        ),
    ]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    let fail_output = dir.path().join("fail_out.mkv");
    let ok_output = dir.path().join("ok_out.mkv");
    let stop_output = dir.path().join("stop_out.mkv");
    for (name, input, output) in [
        ("失败任务", &fail_input, &fail_output),
        ("成功任务", &ok_input, &ok_output),
        ("停止任务", &stop_input, &stop_output),
    ] {
        add_preset_cmd(
            &command_tx,
            name,
            input,
            output.clone(),
            false,
            PresetV6::default(),
            false,
        );
    }
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 3
            && summaries
                .iter()
                .all(|task| task.state == TaskState::Pending)
    });
    let id_for = |name: &str| -> TaskId {
        summaries
            .iter()
            .find(|task| task.name == name)
            .unwrap_or_else(|| panic!("缺少任务 {name}：{summaries:?}"))
            .id
            .clone()
    };
    let fail_id = id_for("失败任务");
    let ok_id = id_for("成功任务");
    let stop_id = id_for("停止任务");

    command_tx
        .send(QueueCommand::Start(vec![fail_id.clone()]))
        .expect("发送 Start 失败任务");
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries
            .iter()
            .any(|task| task.id == fail_id && task.state == TaskState::Error)
    });
    let failed = summaries
        .iter()
        .find(|task| task.id == fail_id)
        .expect("失败任务存在");
    let advice = rule_advice("R156").to_owned();
    assert_eq!(
        failed.failure,
        Some(TaskFailureSummary::StageExit {
            exit_code: Some(1),
            advice: advice.clone(),
            key_log: Some("Invalid argument".to_owned()),
            stage_display: "编码".to_owned(),
            is_probe: false,
        })
    );

    // 立即保存 v3：任务行/检查点不得写出 failure/建议/关键日志。
    command_tx
        .send(QueueCommand::SaveQueueNow)
        .expect("发送 SaveQueueNow");
    let saved = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::QueueSaved { .. })
    });
    let QueueEvent::QueueSaved { error, .. } = saved else {
        unreachable!("谓词已限定 QueueSaved")
    };
    assert!(error.is_none(), "保存队列应成功：{error:?}");
    let path = queue_file_path(&data);
    let lines = read_file_lines(&path);
    assert_eq!(lines[0], JOURNAL_FORMAT_LINE);
    for line in lines.iter().skip(2) {
        if line.trim().is_empty() {
            continue;
        }
        let decoded = decode_compressed_line(line);
        let text = serde_json::to_string(&decoded).expect("序列化解码行");
        assert!(!text.contains("failure"), "failure 不得进入 v3：{text}");
        assert!(!text.contains("advice"), "advice 不得进入 v3：{text}");
        assert!(!text.contains("key_log"), "key_log 不得进入 v3：{text}");
        assert!(!text.contains(&advice), "建议文案不得进入 v3：{text}");
        assert!(
            !text.contains("关键日志") && !text.contains("处理建议") && !text.contains("失败信息"),
            "关键日志不得进入 v3：{text}"
        );
    }
    let loaded = load_v3_tasks(&data);
    let restored = loaded
        .iter()
        .find(|task| task.id == fail_id)
        .expect("恢复队列含失败任务");
    assert_eq!(restored.failure, None, "恢复后 failure 为空");

    // 重置清空瞬态 failure。
    command_tx
        .send(QueueCommand::Reset(vec![fail_id.clone()]))
        .expect("发送 Reset");
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries
            .iter()
            .any(|task| task.id == fail_id && task.state == TaskState::Pending)
    });
    assert_eq!(
        summaries
            .iter()
            .find(|task| task.id == fail_id)
            .expect("失败任务存在")
            .failure,
        None,
        "重置后 failure 为空"
    );

    // 成功任务与停止任务的 failure 均为空。
    command_tx
        .send(QueueCommand::Start(vec![ok_id.clone()]))
        .expect("发送 Start 成功任务");
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries
            .iter()
            .any(|task| task.id == ok_id && task.state == TaskState::Completed)
    });
    assert_eq!(
        summaries
            .iter()
            .find(|task| task.id == ok_id)
            .expect("成功任务存在")
            .failure,
        None,
        "成功任务 failure 为空"
    );
    command_tx
        .send(QueueCommand::Start(vec![stop_id.clone()]))
        .expect("发送 Start 停止任务");
    collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries
            .iter()
            .any(|task| task.id == stop_id && task.state == TaskState::Running)
    });
    command_tx
        .send(QueueCommand::Stop(vec![stop_id.clone()]))
        .expect("发送 Stop");
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries
            .iter()
            .any(|task| task.id == stop_id && task.state == TaskState::Stopped)
    });
    assert_eq!(
        summaries
            .iter()
            .find(|task| task.id == stop_id)
            .expect("停止任务存在")
            .failure,
        None,
        "停止任务 failure 为空"
    );

    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// 清理顺序：失败阶段先清理报废输出，再写关键日志与处理建议（均在退出码行之后）。
#[test]
fn cleanup_order_before_keylog_and_advice() {
    let dir = TempDir::new("diag-cleanup-order");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("in.mkv");
    std::fs::write(&input, b"x").expect("写输入");
    let output = dir.path().join("out.mp4");
    let script = format!(
        "touch '{}'; printf '%s\\n' 'Invalid argument' >&2; sleep 0.05; exit 1",
        output.display()
    );
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        &script,
    )]));
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.failed_output_delete = FailedOutputDelete::Permanently;
    });
    add_preset_cmd(
        &command_tx,
        "清理顺序",
        &input,
        output.clone(),
        false,
        PresetV6::default(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    let summary = &summaries[0];
    let id = summary.id.clone();
    assert!(!output.exists(), "失败后应删除本次创建的 .mp4 输出");
    let advice = rule_advice("R156").to_owned();
    assert_eq!(
        summary.failure,
        Some(TaskFailureSummary::StageExit {
            exit_code: Some(1),
            advice: advice.clone(),
            key_log: Some("Invalid argument".to_owned()),
            stage_display: "编码".to_owned(),
            is_probe: false,
        })
    );
    let entries = collector.log_entries(&id);
    let position = |needle: &str| -> usize {
        entries
            .iter()
            .position(|entry| entry.text.contains(needle))
            .unwrap_or_else(|| panic!("缺少日志 {needle:?}：{entries:?}"))
    };
    let exit_pos = position("[ffmpegfreeui-rs] 阶段 编码 退出码 1");
    let cleanup_pos = position("失败后已永久删除报废 MP4 输出文件");
    let key_pos = position("[ffmpegfreeui-rs] 关键日志：Invalid argument");
    let advice_pos = position(&format!("[ffmpegfreeui-rs] 处理建议：{advice}"));
    assert!(
        exit_pos < cleanup_pos,
        "退出码行应先于清理日志：{entries:?}"
    );
    assert!(cleanup_pos < key_pos, "清理必须先于关键日志：{entries:?}");
    assert!(key_pos < advice_pos, "关键日志应先于处理建议：{entries:?}");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

// ---------------------------------------------------------------------------
// 输出预留、同输出互斥、自动命名避让、失败清理安全与调度推进
// ---------------------------------------------------------------------------

#[test]
fn output_equal_input_rejects_start_and_leaves_input_untouched() {
    let dir = TempDir::new("output-equals-input");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("input.mp4");
    std::fs::write(&input, b"original").expect("写输入");
    let sub = dir.path().join("sub");
    std::fs::create_dir_all(&sub).expect("创建子目录");
    let output = sub.join("..").join("input.mp4");
    let marker = dir.path().join("should-not-run");
    let script = format!("touch '{}'", marker.display());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        &script,
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    add_preset_cmd(
        &command_tx,
        "输出等于输入",
        &input,
        output.clone(),
        false,
        PresetV6::default(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    assert_eq!(summaries[0].output, output, "拒绝时不得改写输出路径");
    assert!(
        !summaries[0].output_auto_named,
        "手动输出不得被标记为自动命名"
    );
    let log = collector.log_text(&summaries[0].id);
    assert!(
        log.contains("输出文件不能与输入文件相同，请修改输出位置或自动命名方式"),
        "日志：{log}"
    );
    assert!(runner.spawn_argv().is_empty(), "拒绝时不得启动子进程");
    assert_eq!(std::fs::read(&input).expect("输入仍存在"), b"original");
    assert!(!marker.exists(), "拒绝时不得执行阶段脚本");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn manual_output_conflict_rejects_second_running_task() {
    let dir = TempDir::new("manual-conflict");
    let data = DataPaths::from_root(dir.path());
    let input_a = dir.path().join("a.mkv");
    let input_b = dir.path().join("b.mkv");
    std::fs::write(&input_a, b"a").expect("写输入 A");
    std::fs::write(&input_b, b"b").expect("写输入 B");
    let output = dir.path().join("out.mp4");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "sleep 5",
    )]));
    // 并发上限 2：A 运行中，B 手动尝试启动但必须被同输出互斥拒绝。
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 1);
    add_preset_cmd(
        &command_tx,
        "A",
        &input_a,
        output.clone(),
        false,
        PresetV6::default(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].name == "A" && summaries[0].state == TaskState::Running
    });
    let a_id = summaries[0].id.clone();
    add_preset_cmd(
        &command_tx,
        "B",
        &input_b,
        output.clone(),
        false,
        PresetV6::default(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 2
            && summaries
                .iter()
                .any(|task| task.name == "B" && task.state == TaskState::Pending)
    });
    let b_id = summaries
        .iter()
        .find(|task| task.name == "B")
        .expect("B 存在")
        .id
        .clone();
    command_tx
        .send(QueueCommand::Start(vec![b_id.clone()]))
        .expect("发送 Start B");
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 2
            && summaries
                .iter()
                .any(|task| task.name == "A" && task.state == TaskState::Running)
            && summaries
                .iter()
                .any(|task| task.name == "B" && task.state == TaskState::Error)
    });
    assert_eq!(summaries[0].id, a_id, "A 仍应保持运行");
    let log_b = collector.log_text(&b_id);
    assert!(
        log_b.contains("另一个任务正在写入同一输出文件：")
            && log_b.contains(&output.display().to_string()),
        "日志：{log_b}"
    );
    assert_eq!(runner.spawn_argv().len(), 1, "只应启动 A 的子进程");
    assert_eq!(runner.max_concurrent(), 1);
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn manual_output_same_as_completed_task_is_allowed() {
    let dir = TempDir::new("manual-completed-output");
    let data = DataPaths::from_root(dir.path());
    let input_a = dir.path().join("a.mkv");
    let input_b = dir.path().join("b.mkv");
    std::fs::write(&input_a, b"a").expect("写输入 A");
    std::fs::write(&input_b, b"b").expect("写输入 B");
    let output = dir.path().join("out.mp4");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    add_preset_cmd(
        &command_tx,
        "A",
        &input_a,
        output.clone(),
        false,
        PresetV6::default(),
        true,
    );
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    // 已完成任务不占据输出：后续手动/自动任务可复用同一输出路径（显式输出可覆盖）。
    add_preset_cmd(
        &command_tx,
        "B",
        &input_b,
        output.clone(),
        false,
        PresetV6::default(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 2
            && summaries
                .iter()
                .all(|task| task.state == TaskState::Completed)
    });
    assert_eq!(summaries[0].output, output);
    assert_eq!(summaries[1].output, output);
    assert_eq!(runner.spawn_argv().len(), 2);
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn auto_naming_avoids_running_reserved_and_directory_occupied_outputs() {
    let dir = TempDir::new("auto-naming-avoid");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("in.mp4");
    std::fs::write(&input, b"x").expect("写输入");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "sleep 5",
    )]));
    // 并发上限 2：A 运行中，C/E 由测试手动启动。
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 1);
    // A：自动命名 → in~1.mp4，运行中占用。
    add_preset_cmd(
        &command_tx,
        "A",
        &input,
        PathBuf::new(),
        false,
        auto_named_preset(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].name == "A" && summaries[0].state == TaskState::Running
    });
    assert_eq!(summaries[0].output, dir.path().join("in~1.mp4"));
    // B：未处理且可自动开始，显式输出 in~2.mp4 → 自动命名必须预留。
    let input_b = dir.path().join("b.mp4");
    add_preset_cmd(
        &command_tx,
        "B",
        &input_b,
        dir.path().join("in~2.mp4"),
        false,
        PresetV6::default(),
        true,
    );
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 2
            && summaries
                .iter()
                .any(|task| task.name == "B" && task.state == TaskState::Pending)
    });
    // 目录占用 in~3.mp4 → 自动命名必须避开。
    std::fs::create_dir_all(dir.path().join("in~3.mp4")).expect("创建占位目录");
    // C：与 A 同输入的自动命名任务，手动启动 → 避开 in~1/2/3，选中 in~4。
    add_preset_cmd(
        &command_tx,
        "C",
        &input,
        PathBuf::new(),
        false,
        auto_named_preset(),
        false,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 3
            && summaries
                .iter()
                .any(|task| task.name == "C" && task.state == TaskState::Pending)
    });
    let c_id = summaries
        .iter()
        .find(|task| task.name == "C")
        .expect("C 存在")
        .id
        .clone();
    command_tx
        .send(QueueCommand::Start(vec![c_id]))
        .expect("发送 Start C");
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 3
            && summaries
                .iter()
                .any(|task| task.name == "C" && task.state == TaskState::Running)
    });
    assert_eq!(
        summaries
            .iter()
            .find(|task| task.name == "C")
            .expect("C 存在")
            .output,
        dir.path().join("in~4.mp4"),
        "自动命名必须避开运行中任务、待自动开始任务与已存在目录"
    );
    // D：未处理但不可自动开始，显式输出 in~5.mp4 → 不参与预留。
    let input_d = dir.path().join("d.mp4");
    add_preset_cmd(
        &command_tx,
        "D",
        &input_d,
        dir.path().join("in~5.mp4"),
        false,
        PresetV6::default(),
        false,
    );
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 4
            && summaries
                .iter()
                .any(|task| task.name == "D" && task.state == TaskState::Pending)
    });
    // E：自动命名，手动启动 → 占用 in~1/4、预留 in~2、目录 in~3；D 不预留 → 选中 in~5。
    add_preset_cmd(
        &command_tx,
        "E",
        &input,
        PathBuf::new(),
        false,
        auto_named_preset(),
        false,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 5
            && summaries
                .iter()
                .any(|task| task.name == "E" && task.state == TaskState::Pending)
    });
    let e_id = summaries
        .iter()
        .find(|task| task.name == "E")
        .expect("E 存在")
        .id
        .clone();
    command_tx
        .send(QueueCommand::Start(vec![e_id]))
        .expect("发送 Start E");
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 5
            && summaries
                .iter()
                .any(|task| task.name == "E" && task.state == TaskState::Running)
    });
    assert_eq!(
        summaries
            .iter()
            .find(|task| task.name == "E")
            .expect("E 存在")
            .output,
        dir.path().join("in~5.mp4"),
        "不可自动开始任务的输出不参与自动命名预留"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn auto_naming_avoids_directory_occupied_candidate() {
    let dir = TempDir::new("auto-naming-directory");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("in.mp4");
    std::fs::write(&input, b"x").expect("写输入");
    std::fs::create_dir_all(dir.path().join("in~1.mp4")).expect("创建占位目录");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_preset_cmd(
        &command_tx,
        "目录占用",
        &input,
        PathBuf::new(),
        false,
        auto_named_preset(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    assert_eq!(summaries[0].output, dir.path().join("in~2.mp4"));
    assert!(
        dir.path().join("in~1.mp4").is_dir(),
        "同名目录不得被当作输出文件覆盖"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn auto_named_output_is_recomputed_on_every_start() {
    let dir = TempDir::new("auto-recompute");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("in.mp4");
    std::fs::write(&input, b"x").expect("写输入");
    let old_auto = dir.path().join("in~1.mp4");
    std::fs::write(&old_auto, b"keep").expect("占用旧自动命名输出");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    // 输出已由自动命名生成（例如从队列恢复）：每次启动都要按当前占用重新计算。
    add_preset_cmd(
        &command_tx,
        "自动命名重算",
        &input,
        old_auto.clone(),
        true,
        auto_named_preset(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    assert_eq!(summaries[0].output, dir.path().join("in~2.mp4"));
    assert!(summaries[0].output_auto_named);
    assert_eq!(
        std::fs::read(&old_auto).expect("旧输出仍在"),
        b"keep",
        "重算不得改写旧输出文件"
    );
    // 手动输出（非自动命名）即使已存在也保持不变。
    let manual = dir.path().join("manual.mp4");
    std::fs::write(&manual, b"manual").expect("写手动输出");
    add_preset_cmd(
        &command_tx,
        "手动输出保留",
        &input,
        manual.clone(),
        false,
        auto_named_preset(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 2
            && summaries
                .iter()
                .all(|task| task.state == TaskState::Completed)
    });
    let manual_summary = summaries
        .iter()
        .find(|task| task.name == "手动输出保留")
        .expect("手动输出任务存在");
    assert_eq!(manual_summary.output, manual);
    assert!(!manual_summary.output_auto_named);
    assert_eq!(std::fs::read(&manual).expect("手动输出仍在"), b"manual");
    assert_eq!(runner.spawn_argv().len(), 2);
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn missing_output_container_fails_only_for_normal_preset_output() {
    let dir = TempDir::new("no-container");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("in.mp4");
    std::fs::write(&input, b"x").expect("写输入");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    // 命令行任务按功能表启动 `ffmpeg`；这里让命令行任务用系统 `sh` 执行 `-c true`。
    let (command_tx, mut collector, runner) = start_engine_with(planner, &data, 0, |config| {
        config.feature_programs =
            ffmpegfreeui_rs_core::ffmpeg::FeatureProgramsTable::all_same("sh", "sh");
    });
    // 常规输出 + 无容器 + 空输出 → 启动失败，不启动子进程。
    add_preset_cmd(
        &command_tx,
        "无容器",
        &input,
        PathBuf::new(),
        false,
        PresetV6::default(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    assert!(runner.spawn_argv().is_empty(), "无容器失败时不得启动子进程");
    let log = collector.log_text(&summaries[0].id);
    assert!(
        log.contains("未指定输出文件或输出容器，无法开始任务"),
        "日志：{log}"
    );
    // 非正常输出用法（不附加输出 / 声明丢弃输出）→ 不失败、不预留。
    for (name, usage) in [
        ("不附加输出", OutputFileParamUsage::NoAttach),
        ("声明丢弃输出", OutputFileParamUsage::DeclareDiscardOutput),
    ] {
        add_preset_cmd(
            &command_tx,
            name,
            &input,
            PathBuf::new(),
            false,
            PresetV6 {
                output_file_param_usage: usage,
                ..PresetV6::default()
            },
            true,
        );
        let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
            summaries
                .iter()
                .any(|task| task.name == name && task.state == TaskState::Completed)
        });
        let task = summaries
            .iter()
            .find(|task| task.name == name)
            .expect("任务存在");
        assert!(task.output.as_os_str().is_empty());
    }
    // 完全自己写（无容器/空输出）→ 不失败。
    add_preset_cmd(
        &command_tx,
        "完全自己写",
        &input,
        PathBuf::new(),
        false,
        PresetV6 {
            custom_full_command: "-c copy".to_owned(),
            ..PresetV6::default()
        },
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries
            .iter()
            .any(|task| task.name == "完全自己写" && task.state == TaskState::Completed)
    });
    assert!(
        summaries
            .iter()
            .find(|task| task.name == "完全自己写")
            .expect("完全自己写任务存在")
            .output
            .as_os_str()
            .is_empty()
    );
    // 命令行任务（无预设、空输出）→ 不失败。
    command_tx
        .send(QueueCommand::AddCommandLineTask {
            name: "命令行空输出".to_owned(),
            input: input.clone(),
            output: PathBuf::new(),
            argv: vec!["-c".to_owned(), "true".to_owned()],
            feature: FfmpegFeature::PrimaryEncode,
            allow_auto_start: true,
            schedule_after_completion: true,
        })
        .expect("发送 AddCommandLineTask");
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries
            .iter()
            .any(|task| task.name == "命令行空输出" && task.state == TaskState::Completed)
    });
    assert!(
        summaries
            .iter()
            .find(|task| task.name == "命令行空输出")
            .expect("命令行任务存在")
            .output
            .as_os_str()
            .is_empty()
    );
    assert_eq!(runner.spawn_argv().len(), 4, "四个可运行任务各启动一次");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn cleanup_stage_candidates_only_cover_single_and_second_pass_new_output() {
    for (tag, stage_kind, expect_cleaned) in [
        ("probe", "probe", false),
        ("first-pass", "first", false),
        ("second-pass", "second", true),
        ("normal-single", "single", true),
    ] {
        let dir = TempDir::new(&format!("cleanup-stage-{tag}"));
        let data = DataPaths::from_root(dir.path());
        let input = dir.path().join("in.mkv");
        std::fs::write(&input, b"x").expect("写输入");
        let output = dir.path().join("out.mp4");
        let touch_fail = format!("touch '{}'; exit 1", output.display());
        let stages = match stage_kind {
            "probe" => vec![sh_stage(CommandStage::ProbeDuration, &touch_fail)],
            "first" => vec![sh_stage(CommandStage::TwoPassFirst, &touch_fail)],
            "second" => vec![
                sh_stage(CommandStage::TwoPassFirst, "true"),
                sh_stage(CommandStage::TwoPassSecond, &touch_fail),
            ],
            "single" => vec![sh_stage(CommandStage::NormalSingle, &touch_fail)],
            _ => unreachable!(),
        };
        let planner = Arc::new(FixedPlanner::new(stages));
        let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
            config.failed_output_delete = FailedOutputDelete::Permanently;
        });
        add_preset_cmd(
            &command_tx,
            tag,
            &input,
            output.clone(),
            false,
            PresetV6::default(),
            true,
        );
        let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Error
        });
        let log = collector.log_text(&summaries[0].id);
        if expect_cleaned {
            assert!(!output.exists(), "{tag}：应清理本阶段新建输出");
            assert!(
                log.contains("失败后已永久删除报废 MP4 输出文件"),
                "{tag} 日志：{log}"
            );
        } else {
            assert!(output.is_file(), "{tag}：不得清理该阶段输出");
            assert!(!log.contains("报废 MP4"), "{tag} 日志：{log}");
        }
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
    }

    // 阶段开始前已存在输出 → 不是本阶段新建，不得清理。
    let dir = TempDir::new("cleanup-preexisting");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("in.mkv");
    std::fs::write(&input, b"x").expect("写输入");
    let output = dir.path().join("out.mp4");
    std::fs::write(&output, b"old").expect("预置输出");
    let touch_fail = format!("touch '{}'; exit 1", output.display());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        &touch_fail,
    )]));
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.failed_output_delete = FailedOutputDelete::Permanently;
    });
    add_preset_cmd(
        &command_tx,
        "预置输出",
        &input,
        output.clone(),
        false,
        PresetV6::default(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    let log = collector.log_text(&summaries[0].id);
    assert_eq!(
        std::fs::read(&output).expect("预置输出仍在"),
        b"old",
        "阶段开始前已存在的输出不得清理"
    );
    assert!(!log.contains("报废 MP4"), "日志：{log}");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn manual_stop_uses_current_stage_cleanup_candidate() {
    for (tag, stage_kind, expect_cleaned) in [
        ("normal-single", "single", true),
        ("first-pass", "first", false),
        ("second-pass", "second", true),
    ] {
        let dir = TempDir::new(&format!("cleanup-stop-{tag}"));
        let data = DataPaths::from_root(dir.path());
        let input = dir.path().join("in.mkv");
        std::fs::write(&input, b"x").expect("写输入");
        let output = dir.path().join("out.mp4");
        let touch_sleep = format!("touch '{}'; sleep 5", output.display());
        let stages = match stage_kind {
            "single" => vec![sh_stage(CommandStage::NormalSingle, &touch_sleep)],
            "first" => vec![sh_stage(CommandStage::TwoPassFirst, &touch_sleep)],
            "second" => vec![
                sh_stage(CommandStage::TwoPassFirst, "true"),
                sh_stage(CommandStage::TwoPassSecond, &touch_sleep),
            ],
            _ => unreachable!(),
        };
        let planner = Arc::new(FixedPlanner::new(stages));
        let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
            config.failed_output_delete = FailedOutputDelete::Permanently;
        });
        add_preset_cmd(
            &command_tx,
            tag,
            &input,
            output.clone(),
            false,
            PresetV6::default(),
            true,
        );
        let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Running
        });
        let id = summaries[0].id.clone();
        assert!(
            wait_until(Duration::from_secs(5), || output.is_file()),
            "{tag}：阶段脚本应创建输出"
        );
        command_tx
            .send(QueueCommand::Stop(vec![id.clone()]))
            .expect("发送 Stop");
        let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Stopped
        });
        let log = collector.log_text(&id);
        if expect_cleaned {
            assert!(!output.exists(), "{tag}：手动停止应清理当前阶段候选");
            assert!(
                log.contains("手动停止后已永久删除报废 MP4 输出文件"),
                "{tag} 日志：{log}"
            );
        } else {
            assert!(
                output.is_file(),
                "{tag}：第一遍没有清理候选，停止不得删除输出"
            );
            assert!(!log.contains("报废 MP4"), "{tag} 日志：{log}");
        }
        assert_eq!(summaries[0].state, TaskState::Stopped);
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
    }
}

#[test]
fn cleanup_tristate_recycle_and_do_nothing_at_engine_level() {
    // RecycleBin：注入回收站端口（记录调用并返回成功）；不得再走永久删除。
    let dir = TempDir::new("cleanup-recycle-engine");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("in.mkv");
    std::fs::write(&input, b"x").expect("写输入");
    let output = dir.path().join("out.mp4");
    let touch_fail = format!("touch '{}'; exit 1", output.display());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        &touch_fail,
    )]));
    let recycle_calls = Arc::new(Mutex::new(Vec::<PathBuf>::new()));
    let recorder = Arc::clone(&recycle_calls);
    let (command_tx, mut collector, _runner) =
        start_engine_with(planner, &data, 0, move |config| {
            config.failed_output_delete = FailedOutputDelete::RecycleBin;
            let recycle: RecycleFn = Arc::new(move |path: &std::path::Path| {
                recorder
                    .lock()
                    .expect("回收站记录锁")
                    .push(path.to_path_buf());
                true
            });
            config.recycle = Some(recycle);
        });
    add_preset_cmd(
        &command_tx,
        "回收站",
        &input,
        output.clone(),
        false,
        PresetV6::default(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    let log = collector.log_text(&summaries[0].id);
    assert_eq!(
        *recycle_calls.lock().expect("回收站记录锁"),
        vec![output.clone()],
        "回收站端口应收到候选输出路径"
    );
    assert!(output.is_file(), "假回收站未移动文件：不得再走永久删除");
    assert!(log.contains("删除到回收站"), "日志：{log}");
    assert!(!log.contains("永久删除"), "日志：{log}");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));

    // DoNothing：不删、不记录清理日志。
    let dir = TempDir::new("cleanup-donothing-engine");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("in.mkv");
    std::fs::write(&input, b"x").expect("写输入");
    let output = dir.path().join("out.mp4");
    let touch_fail = format!("touch '{}'; exit 1", output.display());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        &touch_fail,
    )]));
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.failed_output_delete = FailedOutputDelete::DoNothing;
    });
    add_preset_cmd(
        &command_tx,
        "什么都不做",
        &input,
        output.clone(),
        false,
        PresetV6::default(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Error
    });
    let log = collector.log_text(&summaries[0].id);
    assert!(output.is_file(), "什么都不做模式不得删除输出");
    assert!(!log.contains("报废 MP4"), "日志：{log}");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn cleanup_skips_when_completed_task_uses_output() {
    let dir = TempDir::new("cleanup-other-completed");
    let data = DataPaths::from_root(dir.path());
    let a_input = dir.path().join("a_in.mkv");
    let b_input = dir.path().join("b_in.mkv");
    std::fs::write(&a_input, b"a").expect("写输入 A");
    std::fs::write(&b_input, b"b").expect("写输入 B");
    let output = dir.path().join("out.mp4");
    let touch_fail = format!("touch '{}'; exit 1", output.display());
    let planner = Arc::new(ByInputPlanner::new(vec![
        (
            a_input.clone(),
            vec![sh_stage(CommandStage::NormalSingle, "true")],
        ),
        (
            b_input.clone(),
            vec![sh_stage(CommandStage::NormalSingle, &touch_fail)],
        ),
    ]));
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.failed_output_delete = FailedOutputDelete::Permanently;
    });
    // A 已完成且输出路径为 out.mp4（其本身未创建文件）。
    add_preset_cmd(
        &command_tx,
        "A 已完成",
        &a_input,
        output.clone(),
        false,
        PresetV6::default(),
        true,
    );
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Completed
    });
    // B 失败后候选为 out.mp4，但已完成任务仍在使用该输出 → 跳过清理。
    add_preset_cmd(
        &command_tx,
        "B 使用同一输出",
        &b_input,
        output.clone(),
        false,
        PresetV6::default(),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 2
            && summaries
                .iter()
                .any(|task| task.name == "B 使用同一输出" && task.state == TaskState::Error)
    });
    let b = summaries
        .iter()
        .find(|task| task.name == "B 使用同一输出")
        .expect("B 存在");
    let log = collector.log_text(&b.id);
    assert!(output.is_file(), "已完成任务仍在使用输出：必须跳过清理");
    assert!(!log.contains("报废 MP4"), "日志：{log}");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn cleanup_allows_when_other_task_is_stopped_or_error() {
    for (tag, first_script, stop_first) in
        [("error", "exit 1", false), ("stopped", "sleep 5", true)]
    {
        let dir = TempDir::new(&format!("cleanup-other-{tag}"));
        let data = DataPaths::from_root(dir.path());
        let a_input = dir.path().join("a_in.mkv");
        let b_input = dir.path().join("b_in.mkv");
        std::fs::write(&a_input, b"a").expect("写输入 A");
        std::fs::write(&b_input, b"b").expect("写输入 B");
        let output = dir.path().join("out.mp4");
        let touch_fail = format!("touch '{}'; exit 1", output.display());
        let planner = Arc::new(ByInputPlanner::new(vec![
            (
                a_input.clone(),
                vec![sh_stage(CommandStage::NormalSingle, first_script)],
            ),
            (
                b_input.clone(),
                vec![sh_stage(CommandStage::NormalSingle, &touch_fail)],
            ),
        ]));
        let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
            config.failed_output_delete = FailedOutputDelete::Permanently;
        });
        add_preset_cmd(
            &command_tx,
            "A",
            &a_input,
            output.clone(),
            false,
            PresetV6::default(),
            true,
        );
        if stop_first {
            let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
                summaries.len() == 1 && summaries[0].state == TaskState::Running
            });
            command_tx
                .send(QueueCommand::Stop(vec![summaries[0].id.clone()]))
                .expect("发送 Stop A");
            collector.wait_snapshot(Duration::from_secs(5), |summaries| {
                summaries.len() == 1 && summaries[0].state == TaskState::Stopped
            });
        } else {
            collector.wait_snapshot(Duration::from_secs(5), |summaries| {
                summaries.len() == 1 && summaries[0].state == TaskState::Error
            });
        }
        add_preset_cmd(
            &command_tx,
            "B",
            &b_input,
            output.clone(),
            false,
            PresetV6::default(),
            true,
        );
        let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
            summaries.len() == 2
                && summaries
                    .iter()
                    .any(|task| task.name == "B" && task.state == TaskState::Error)
        });
        let b = summaries
            .iter()
            .find(|task| task.name == "B")
            .expect("B 存在");
        let log = collector.log_text(&b.id);
        assert!(!output.exists(), "{tag}：其它已停止/错误任务不得阻止清理");
        assert!(
            log.contains("失败后已永久删除报废 MP4 输出文件"),
            "{tag} 日志：{log}"
        );
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
    }
}

#[test]
fn fail_to_start_advances_auto_scheduling() {
    let dir = TempDir::new("fail-to-start-schedule");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("in.mp4");
    std::fs::write(&input, b"source").expect("写输入");
    let other_input = dir.path().join("other.mp4");
    std::fs::write(&other_input, b"other").expect("写 B 输入");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "true",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    // A：输出等于输入（常规输出、无完全自己写）→ 启动前预留失败；不参与自动开始。
    add_preset_cmd(
        &command_tx,
        "A 失败",
        &input,
        input.clone(),
        false,
        PresetV6::default(),
        false,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });
    let a_id = summaries[0].id.clone();
    // B：可自动开始但此刻尚未开启；先入队，不触发自动调度。
    add_preset_cmd(
        &command_tx,
        "B 后续",
        &other_input,
        dir.path().join("out.mkv"),
        false,
        PresetV6::default(),
        false,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 2 && summaries[1].state == TaskState::Pending
    });
    let b_id = summaries[1].id.clone();
    command_tx
        .send(QueueCommand::SetTaskAutoStart {
            id: b_id,
            enabled: true,
        })
        .expect("发送 SetTaskAutoStart");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 2 && summaries[1].allow_auto_start
    });
    // 手动启动 A 失败：预留失败收尾必须推进自动调度，让待启动的 B 开始并完成，不能卡住队列。
    command_tx
        .send(QueueCommand::Start(vec![a_id.clone()]))
        .expect("发送 Start A");
    let summaries = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
        summaries.len() == 2
            && summaries[0].state == TaskState::Error
            && summaries[1].state == TaskState::Completed
    });
    let log_a = collector.log_text(&a_id);
    assert!(
        log_a.contains("输出文件不能与输入文件相同，请修改输出位置或自动命名方式"),
        "日志：{log_a}"
    );
    assert_eq!(runner.spawn_argv().len(), 1, "只应启动 B 的子进程");
    assert_eq!(std::fs::read(&input).expect("输入未被触碰"), b"source");
    assert_eq!(summaries[0].state, TaskState::Error);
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
fn empty_queue_save_writes_empty_checkpoint_and_keeps_files() {
    let dir = TempDir::new("empty-checkpoint");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let path = queue_file_path(&data);
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "将移除",
        "/videos/empty.mp4",
        dir.path().join("out.mkv"),
        false,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });
    let id = summaries[0].id.clone();
    assert!(
        wait_until(Duration::from_secs(5), || {
            matches!(
                load_journal(&path),
                JournalLoad::Loaded(ref loaded) if loaded.file.tasks.len() == 1
            )
        }),
        "初始保存应写出含 1 个任务的检查点"
    );

    command_tx
        .send(QueueCommand::Remove(vec![id]))
        .expect("发送 Remove");
    let summaries =
        collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.is_empty());
    assert!(summaries.is_empty());
    assert!(
        wait_until(Duration::from_secs(5), || {
            matches!(
                load_journal(&path),
                JournalLoad::Loaded(ref loaded) if loaded.file.tasks.is_empty()
            ) && main_backup_bytes_match(&path)
        }),
        "移除最后一个任务后应写空检查点"
    );
    assert_empty_checkpoint(&path);
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
    assert!(path.is_file(), "空队列不再删除队列文件");
    assert_empty_checkpoint(&path);
}

#[test]
fn v3_engine_writes_incremental_delta_for_changed_tasks_only() {
    let dir = TempDir::new("v3-incremental");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let path = queue_file_path(&data);
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "任务A",
        "/videos/a.mp4",
        dir.path().join("a.mkv"),
        false,
    );
    add_task(
        &command_tx,
        "任务B",
        "/videos/b.mp4",
        dir.path().join("b.mkv"),
        false,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 2
            && summaries
                .iter()
                .all(|task| task.state == TaskState::Pending)
    });
    let id_a = summaries[0].id.clone();
    let id_b = summaries[1].id.clone();
    assert!(
        wait_until(Duration::from_secs(5), || { file_line_count(&path) == 3 }),
        "首次保存应写检查点（首行 + 头 + 2 个任务行）"
    );
    let lines = read_file_lines(&path);
    assert_eq!(lines[0], JOURNAL_FORMAT_LINE);
    let header: serde_json::Value = serde_json::from_str(&lines[1]).expect("解析检查点头");
    assert_eq!(header["任务数"], 2);
    assert_eq!(
        header["预设数据表"].as_object().map(|table| table.len()),
        Some(1),
        "两个任务的默认预设内容相同，预设表必须去重为 1 项：{header}"
    );

    // 只改 A：增量只写 A，不重写检查点，不重复写预设表。
    command_tx
        .send(QueueCommand::Rename {
            id: id_a.clone(),
            name: "任务A改名".to_owned(),
        })
        .expect("发送 Rename");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries
            .iter()
            .any(|task| task.id == id_a && task.name == "任务A改名")
    });
    assert!(
        wait_until(Duration::from_secs(5), || { file_line_count(&path) == 4 }),
        "单任务变化应追加一条增量"
    );
    let lines = read_file_lines(&path);
    let delta = decode_compressed_line(&lines[3]);
    let updates = delta["更新"].as_array().expect("增量更新数组");
    assert_eq!(updates.len(), 1, "增量只包含变化的 A：{delta}");
    assert_eq!(updates[0]["ID"], id_a.as_str());
    assert_eq!(
        delta["预设数据表"],
        serde_json::json!({}),
        "已有预设不得在增量重复写"
    );
    assert!(delta.get("删除").is_none(), "未删除不应写删除列表");
    assert!(delta.get("顺序").is_none(), "未排序不应写顺序");

    // 连续修改 A、B：500ms 合并为一条增量，不因每次请求重置。
    command_tx
        .send(QueueCommand::Rename {
            id: id_a.clone(),
            name: "任务A2".to_owned(),
        })
        .expect("发送 Rename A");
    command_tx
        .send(QueueCommand::Rename {
            id: id_b.clone(),
            name: "任务B2".to_owned(),
        })
        .expect("发送 Rename B");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries
            .iter()
            .any(|task| task.id == id_a && task.name == "任务A2")
            && summaries
                .iter()
                .any(|task| task.id == id_b && task.name == "任务B2")
    });
    assert!(
        wait_until(Duration::from_secs(5), || { file_line_count(&path) == 5 }),
        "两次快速修改应合并为一条增量"
    );
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(
        read_file_lines(&path).len(),
        5,
        "合并后的下一次保存不应再追加额外增量"
    );
    let lines = read_file_lines(&path);
    let delta = decode_compressed_line(&lines[4]);
    let mut updated_ids: Vec<&str> = delta["更新"]
        .as_array()
        .expect("增量更新数组")
        .iter()
        .filter_map(|task| task["ID"].as_str())
        .collect();
    updated_ids.sort_unstable();
    let mut expected = vec![id_a.as_str(), id_b.as_str()];
    expected.sort_unstable();
    assert_eq!(updated_ids, expected);

    // 排序变化：增量写完整顺序。
    command_tx
        .send(QueueCommand::Reorder(vec![id_b.clone(), id_a.clone()]))
        .expect("发送 Reorder");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 2 && summaries[0].id == id_b && summaries[1].id == id_a
    });
    assert!(
        wait_until(Duration::from_secs(5), || { file_line_count(&path) == 6 }),
        "排序变化应追加增量"
    );
    let lines = read_file_lines(&path);
    let delta = decode_compressed_line(&lines[5]);
    assert_eq!(
        delta["顺序"],
        serde_json::json!([id_b.as_str(), id_a.as_str()])
    );

    // 删除任务：增量写删除 ID。
    command_tx
        .send(QueueCommand::Remove(vec![id_a.clone()]))
        .expect("发送 Remove");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].id == id_b
    });
    assert!(
        wait_until(Duration::from_secs(5), || { file_line_count(&path) == 7 }),
        "删除任务应追加增量"
    );
    let lines = read_file_lines(&path);
    let delta = decode_compressed_line(&lines[6]);
    assert_eq!(delta["删除"], serde_json::json!([id_a.as_str()]));
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
    let loaded = load_v3_tasks(&data);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].id, id_b);
    assert_eq!(loaded[0].name, "任务B2");
}

#[test]
fn v3_engine_restores_tasks_with_ids_and_deletes_legacy_pending_without_auto_write() {
    let dir = TempDir::new("v3-restore");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let mut pending = Task::new_preset("/videos/待处理.mp4", PresetV6::default());
    pending.name = "待处理".to_owned();
    pending.output = dir.path().join("pending.mkv");
    pending.allow_auto_start = false;
    let mut completed = Task::new_preset("/videos/已完成.mp4", PresetV6::default());
    completed.name = "已完成".to_owned();
    completed.output = dir.path().join("completed.mkv");
    completed.state = TaskState::Completed;
    completed.allow_auto_start = false;
    let tasks = vec![pending, completed];
    let expected_ids: Vec<TaskId> = tasks.iter().map(|task| task.id.clone()).collect();
    write_v3_checkpoint(&data, &tasks);
    let path = queue_file_path(&data);
    let before = std::fs::read(&path).expect("记录初始 v3 文件");
    let pending_paths = legacy_pending_cache_paths(&path);
    for pending_path in &pending_paths {
        std::fs::create_dir_all(pending_path.parent().expect("父目录")).expect("创建旧缓存目录");
        std::fs::write(pending_path, b"{ \"legacy\": true }").expect("写旧 pending 缓存");
    }

    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    let summaries =
        collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.len() == 2);
    for (index, expected_id) in expected_ids.iter().enumerate() {
        assert_eq!(&summaries[index].id, expected_id, "恢复必须保留原 TaskId");
    }
    assert_eq!(summaries[0].state, TaskState::Pending);
    assert_eq!(summaries[1].state, TaskState::Completed);
    assert!(collector.events.iter().any(|event| matches!(
        event,
        QueueEvent::Restored {
            tasks: 2,
            disconnected: 0
        }
    )));
    for pending_path in &pending_paths {
        assert!(
            !pending_path.exists(),
            "成功恢复 v3 后必须删除旧 pending 缓存：{}",
            pending_path.display()
        );
    }
    // 无修复、无恢复后结束进程 → 不自动写盘（启动不无条件保存）。
    collector.recv_for(Duration::from_millis(800));
    assert!(runner.spawn_argv().is_empty(), "恢复不得自动开始任务");
    assert_eq!(
        std::fs::read(&path).expect("读取队列文件"),
        before,
        "启动恢复无变化时不得写盘"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
    assert_eq!(
        std::fs::read(&path).expect("读取队列文件"),
        before,
        "无变化的退出也不得写盘"
    );
}

#[test]
fn startup_ignores_legacy_formats_without_error_archive_or_pending_migration() {
    type LegacyCase = (&'static str, Vec<u8>, Option<Vec<u8>>);
    let cases: Vec<LegacyCase> = vec![
        (
            "v1-suffix-marker",
            b"OldBrand Queue Journal v1\n{\"version\":1,\"seq\":1,\"task_count\":0}\n".to_vec(),
            None,
        ),
        (
            "v2-journal",
            b"FFMPEGFREEUI-RS Queue Journal v1\n{\"version\":1,\"seq\":1,\"task_count\":0}\n"
                .to_vec(),
            Some(
                b"FFMPEGFREEUI-RS Queue Journal v1\n{\"version\":1,\"seq\":1,\"task_count\":0}\n"
                    .to_vec(),
            ),
        ),
        (
            "full-json",
            r#"{"version":1,"saved_at_utc":"","tasks":[{"id":"old","name":"旧全量任务","state":0}]}"#
                .as_bytes()
                .to_vec(),
            None,
        ),
        (
            "random-first-line",
            b"Some random first line\nnot a v3 journal\n".to_vec(),
            None,
        ),
    ];
    for (tag, main, backup) in cases {
        let dir = TempDir::new(&format!("legacy-{tag}"));
        let data = DataPaths::from_root(dir.path());
        data.ensure_dirs().expect("创建数据目录");
        let path = queue_file_path(&data);
        std::fs::write(&path, &main).expect("写旧格式主文件");
        if let Some(backup_bytes) = &backup {
            std::fs::write(queue_backup_path(&path), backup_bytes).expect("写旧格式备份");
        }
        let pending_paths = legacy_pending_cache_paths(&path);
        for pending_path in &pending_paths {
            std::fs::create_dir_all(pending_path.parent().expect("父目录"))
                .expect("创建旧缓存目录");
            std::fs::write(pending_path, b"legacy pending").expect("写旧 pending");
        }
        let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
            CommandStage::NormalSingle,
            "echo should-not-run",
        )]));
        let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
        collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.is_empty());
        collector.recv_for(Duration::from_millis(800));
        assert!(
            !collector
                .events
                .iter()
                .any(|event| matches!(event, QueueEvent::QueueLoadFailed { .. })),
            "{tag}: 旧格式不得报加载错误"
        );
        assert!(
            runner.spawn_argv().is_empty(),
            "{tag}: 旧格式任务不得自动开始"
        );
        assert_eq!(
            std::fs::read(&path).expect("读取旧主文件"),
            main,
            "{tag}: 旧格式主文件不得被读取/改写/归档"
        );
        if let Some(backup_bytes) = &backup {
            assert_eq!(
                std::fs::read(queue_backup_path(&path)).expect("读取旧备份"),
                *backup_bytes,
                "{tag}: 旧备份不得被改写"
            );
        }
        for pending_path in &pending_paths {
            assert!(pending_path.is_file(), "{tag}: 旧 pending 不得被删除/迁移");
        }
        let has_corrupt_archive = std::fs::read_dir(dir.path())
            .expect("读取数据目录")
            .flatten()
            .any(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"));
        assert!(!has_corrupt_archive, "{tag}: 旧格式不得被归档为 .corrupt-*");
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
        assert_eq!(
            std::fs::read(&path).expect("退出后读取旧主文件"),
            main,
            "{tag}: 无变化退出不得覆盖旧文件"
        );
        for pending_path in &pending_paths {
            assert!(pending_path.is_file(), "{tag}: 退出不得删除旧 pending");
        }
    }
}

#[test]
fn legacy_files_are_overwritten_by_first_v3_save() {
    let dir = TempDir::new("legacy-overwritten");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let path = queue_file_path(&data);
    let backup = queue_backup_path(&path);
    let old_main =
        b"FFMPEGFREEUI-RS Queue Journal v1\n{\"version\":1,\"seq\":1,\"task_count\":0}\n".to_vec();
    let old_backup = br#"{"version":1,"saved_at_utc":"","tasks":[]}"#.to_vec();
    std::fs::write(&path, &old_main).expect("写旧主文件");
    std::fs::write(&backup, &old_backup).expect("写旧备份");
    let pending_paths = legacy_pending_cache_paths(&path);
    for pending_path in &pending_paths {
        std::fs::create_dir_all(pending_path.parent().expect("父目录")).expect("创建旧缓存目录");
        std::fs::write(pending_path, b"legacy pending").expect("写旧 pending");
    }

    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.is_empty());
    assert_eq!(
        std::fs::read(&path).expect("启动后旧主文件"),
        old_main,
        "启动不得改写旧主文件"
    );
    add_task(
        &command_tx,
        "覆盖旧格式任务",
        "/videos/new.mp4",
        dir.path().join("new.mkv"),
        false,
    );
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].name == "覆盖旧格式任务"
    });
    assert!(
        wait_until(Duration::from_secs(5), || {
            matches!(
                load_journal(&path),
                JournalLoad::Loaded(ref loaded)
                    if loaded.file.tasks.len() == 1
                        && loaded.file.tasks[0].name == "覆盖旧格式任务"
            ) && main_backup_bytes_match(&path)
        }),
        "首次 v3 保存应覆盖旧主文件与旧备份"
    );
    let main_bytes = std::fs::read(&path).expect("读主文件");
    let backup_bytes = std::fs::read(&backup).expect("读备份");
    assert!(
        main_bytes.starts_with(JOURNAL_FORMAT_LINE.as_bytes()),
        "旧主文件应被 v3 检查点替换"
    );
    assert!(
        backup_bytes.starts_with(JOURNAL_FORMAT_LINE.as_bytes()),
        "旧备份应被 v3 检查点替换"
    );
    assert_eq!(main_bytes, backup_bytes);
    for pending_path in &pending_paths {
        assert!(
            pending_path.is_file(),
            "首次 v3 保存不得删除旧 pending（仅成功恢复 v3 或关闭开关时删除）"
        );
    }
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn startup_empty_v3_checkpoint_reports_zero_and_deletes_legacy_pending() {
    let dir = TempDir::new("v3-empty-restore");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    write_v3_checkpoint(&data, &[]);
    let path = queue_file_path(&data);
    assert_empty_checkpoint(&path);
    let before = std::fs::read(&path).expect("记录空检查点");
    let pending_paths = legacy_pending_cache_paths(&path);
    for pending_path in &pending_paths {
        std::fs::create_dir_all(pending_path.parent().expect("父目录")).expect("创建旧缓存目录");
        std::fs::write(pending_path, b"legacy pending").expect("写旧 pending");
    }
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.is_empty());
    assert!(
        collector.events.iter().any(|event| matches!(
            event,
            QueueEvent::Restored {
                tasks: 0,
                disconnected: 0
            }
        )),
        "有效空检查点也必须发 Restored(0,0)"
    );
    for pending_path in &pending_paths {
        assert!(
            !pending_path.exists(),
            "空检查点恢复也属于成功恢复，必须删除旧 pending"
        );
    }
    collector.recv_for(Duration::from_millis(800));
    assert_eq!(
        std::fs::read(&path).expect("读取队列文件"),
        before,
        "空检查点无修复/无变化时不得重写"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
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
fn wait_shutdown_saves_v3_queue_without_legacy_pending_write() {
    let dir = TempDir::new("shutdown-v3");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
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
    command_tx
        .send(QueueCommand::Shutdown {
            stop_running: false,
        })
        .expect("发送 Shutdown(wait)");
    collector.wait_finished(Duration::from_secs(5));
    let path = queue_file_path(&data);
    for pending_path in legacy_pending_cache_paths(&path) {
        assert!(
            !pending_path.exists(),
            "WaitRunning 退出不得写旧 pending：{}",
            pending_path.display()
        );
    }
    let loaded = load_v3_tasks(&data);
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded[0].name, "未执行任务");
    assert_eq!(loaded[0].state, TaskState::Pending);

    // 再次启动：从 v3 恢复任务，不加载/不写旧 pending，不自动开始。
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    let summaries =
        collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.len() == 1);
    assert_eq!(summaries[0].state, TaskState::Pending);
    assert!(!summaries[0].allow_auto_start, "恢复的任务不得自动开始");
    collector.recv_for(Duration::from_millis(200));
    assert!(runner.spawn_argv().is_empty(), "恢复任务不得自动启动");
    for pending_path in legacy_pending_cache_paths(&path) {
        assert!(!pending_path.exists(), "重启不得写旧 pending");
    }
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown(stop)");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn startup_does_not_load_or_delete_legacy_pending_cache() {
    let dir = TempDir::new("legacy-pending-ignored");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let path = queue_file_path(&data);
    let old_pending = r#"{"version":1,"saved_at_secs":0,"tasks":[{"name":"旧缓存任务","input":"/videos/旧.mp4","output":"","output_auto_named":false,"preset":null,"command_line":["-version"],"allow_auto_start":true}]}"#.as_bytes();
    let pending_paths = legacy_pending_cache_paths(&path);
    for pending_path in &pending_paths {
        std::fs::create_dir_all(pending_path.parent().expect("父目录")).expect("创建旧缓存目录");
        std::fs::write(pending_path, old_pending).expect("写旧 pending");
    }

    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 9);
    collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.is_empty());
    collector.recv_for(Duration::from_millis(800));
    assert!(runner.spawn_argv().is_empty(), "旧 pending 不得被加载/启动");
    assert!(
        !collector
            .events
            .iter()
            .any(|event| matches!(event, QueueEvent::QueueLoadFailed { .. })),
        "旧 pending 不读取也不报错"
    );
    for pending_path in &pending_paths {
        assert_eq!(
            std::fs::read(pending_path).expect("读取旧 pending"),
            old_pending,
            "旧 pending 不得被删除/改写"
        );
    }
    assert!(!path.exists(), "无 v3 文件且无变化时不得写队列文件");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
    for pending_path in &pending_paths {
        assert!(
            pending_path.is_file(),
            "退出也不得删除未成功恢复 v3 的旧 pending"
        );
    }
    assert!(!path.exists(), "无变化退出不得创建队列文件");
}

#[test]
fn startup_corrupt_v3_main_recovers_from_backup_and_rebuilds_without_dialog() {
    let dir = TempDir::new("v3-corrupt-main");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let mut task = Task::new_preset("/videos/备份恢复.mp4", PresetV6::default());
    task.name = "备份恢复".to_owned();
    task.output = dir.path().join("backup.mkv");
    task.allow_auto_start = false;
    write_v3_checkpoint(&data, std::slice::from_ref(&task));
    let path = queue_file_path(&data);
    let corrupt = b"3FUI Queue Journal v3\n{ broken header\n".to_vec();
    std::fs::write(&path, &corrupt).expect("损坏主文件");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    let summaries =
        collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.len() == 1);
    assert_eq!(summaries[0].name, "备份恢复");
    assert!(
        !collector
            .events
            .iter()
            .any(|event| matches!(event, QueueEvent::QueueLoadFailed { .. })),
        "主坏备好自动恢复，不弹恢复失败"
    );
    let archive = std::fs::read_dir(dir.path())
        .expect("读取数据目录")
        .flatten()
        .map(|entry| entry.path())
        .find(|path| path.to_string_lossy().contains(".corrupt-"))
        .expect("损坏主文件应归档");
    assert_eq!(std::fs::read(&archive).expect("读取归档"), corrupt);
    assert!(
        wait_until(Duration::from_secs(5), || {
            matches!(
                load_journal(&path),
                JournalLoad::Loaded(ref loaded)
                    if !loaded.needs_repair && loaded.file.tasks.len() == 1
            ) && main_backup_bytes_match(&path)
        }),
        "从备份恢复后应自动重建主备（修复）"
    );
    assert_eq!(
        std::fs::read(&path).expect("读重建主文件"),
        std::fs::read(queue_backup_path(&path)).expect("读备份"),
        "修复后主备内容一致"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn startup_repairs_truncated_main_tail_and_missing_backup() {
    // 1) 主文件尾部未提交（无 LF）：恢复完整前缀并重建主备。
    let dir = TempDir::new("v3-truncated-tail");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let mut first = Task::new_preset("/videos/尾部一.mp4", PresetV6::default());
    first.name = "尾部一".to_owned();
    first.output = dir.path().join("one.mkv");
    first.allow_auto_start = false;
    let mut second = Task::new_preset("/videos/尾部二.mp4", PresetV6::default());
    second.name = "尾部二".to_owned();
    second.output = dir.path().join("two.mkv");
    second.allow_auto_start = false;
    write_v3_checkpoint(&data, &[first, second]);
    let path = queue_file_path(&data);
    let mut bytes = std::fs::read(&path).expect("读取检查点");
    bytes.extend_from_slice(b"partial-tail-without-newline");
    std::fs::write(&path, &bytes).expect("制造未提交尾行");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    let summaries =
        collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.len() == 2);
    assert_eq!(summaries[0].name, "尾部一");
    assert_eq!(summaries[1].name, "尾部二");
    assert!(
        !collector
            .events
            .iter()
            .any(|event| matches!(event, QueueEvent::QueueLoadFailed { .. })),
        "尾截断不应弹恢复失败"
    );
    assert!(
        wait_until(Duration::from_secs(5), || {
            matches!(
                load_journal(&path),
                JournalLoad::Loaded(ref loaded)
                    if !loaded.needs_repair && loaded.file.tasks.len() == 2
            ) && !std::fs::read(&path)
                .expect("读主文件")
                .windows(b"partial-tail".len())
                .any(|window| window == b"partial-tail")
                && main_backup_bytes_match(&path)
        }),
        "尾截断恢复后应重建检查点并清除未提交尾行"
    );
    assert_eq!(
        std::fs::read(&path).expect("读主文件"),
        std::fs::read(queue_backup_path(&path)).expect("读备份")
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));

    // 2) 主文件有效、备份缺失：恢复并重建备份。
    let dir = TempDir::new("v3-missing-backup");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let mut task = Task::new_preset("/videos/缺备份.mp4", PresetV6::default());
    task.name = "缺备份".to_owned();
    task.output = dir.path().join("backup.mkv");
    task.allow_auto_start = false;
    write_v3_checkpoint(&data, std::slice::from_ref(&task));
    let path = queue_file_path(&data);
    std::fs::remove_file(queue_backup_path(&path)).expect("移除备份");
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.len() == 1);
    assert!(
        wait_until(Duration::from_secs(5), || {
            matches!(
                load_journal(&path),
                JournalLoad::Loaded(ref loaded)
                    if !loaded.needs_repair && loaded.file.tasks.len() == 1
            ) && main_backup_bytes_match(&path)
        }),
        "备份缺失属于需修复，应重建主备"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn startup_archive_failure_pauses_saving_and_preserves_original() {
    let dir = TempDir::new("v3-archive-fail");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let path = queue_file_path(&data);
    let corrupt = b"3FUI Queue Journal v3\n{ broken header\n".to_vec();
    std::fs::write(&path, &corrupt).expect("写损坏 v3 主文件");
    let pending_paths = legacy_pending_cache_paths(&path);
    for pending_path in &pending_paths {
        std::fs::create_dir_all(pending_path.parent().expect("父目录")).expect("创建旧缓存目录");
        std::fs::write(pending_path, b"legacy pending").expect("写旧 pending");
    }
    let guard = ReadonlyDir::new(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    let event = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::QueueLoadFailed { .. })
    });
    let QueueEvent::QueueLoadFailed {
        path: event_path,
        error,
    } = event
    else {
        unreachable!("谓词已限定 QueueLoadFailed")
    };
    assert_eq!(event_path, path);
    assert!(error.contains("无法归档"), "错误应说明归档失败：{error}");
    assert_eq!(
        std::fs::read(&path).expect("原文件必须保留"),
        corrupt,
        "归档失败不得移走/改写原文件"
    );
    command_tx
        .send(QueueCommand::SaveQueueNow)
        .expect("发送 SaveQueueNow");
    let saved = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::QueueSaved { .. })
    });
    let QueueEvent::QueueSaved { error, .. } = saved else {
        unreachable!("谓词已限定 QueueSaved")
    };
    assert!(
        matches!(
            error,
            Some(ref message) if message.contains("暂停保存") && message.contains("原文件已保留")
        ),
        "归档失败后立即保存必须失败并说明暂停保存：{error:?}"
    );
    assert_eq!(
        std::fs::read(&path).expect("原文件必须保留"),
        corrupt,
        "暂停保存期间不得覆盖原文件"
    );
    for pending_path in &pending_paths {
        assert!(pending_path.is_file(), "失败加载不得删除旧 pending");
    }
    drop(guard);
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
    assert_eq!(
        std::fs::read(&path).expect("退出后原文件必须保留"),
        corrupt,
        "退出保存也不得覆盖未归档的损坏文件"
    );
}

#[test]
fn startup_both_corrupt_archived_reports_load_failed_and_allows_rebuild() {
    let dir = TempDir::new("v3-both-corrupt");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let path = queue_file_path(&data);
    let backup = queue_backup_path(&path);
    let corrupt_main = b"3FUI Queue Journal v3\n{ broken main\n".to_vec();
    let corrupt_backup = b"3FUI Queue Journal v3\n{ broken backup\n".to_vec();
    std::fs::write(&path, &corrupt_main).expect("写坏主文件");
    std::fs::write(&backup, &corrupt_backup).expect("写坏备份");
    let pending_paths = legacy_pending_cache_paths(&path);
    for pending_path in &pending_paths {
        std::fs::create_dir_all(pending_path.parent().expect("父目录")).expect("创建旧缓存目录");
        std::fs::write(pending_path, b"legacy pending").expect("写旧 pending");
    }
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    let event = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::QueueLoadFailed { .. })
    });
    let QueueEvent::QueueLoadFailed {
        path: event_path,
        error,
    } = event
    else {
        unreachable!("谓词已限定 QueueLoadFailed")
    };
    assert_eq!(event_path, path);
    assert!(
        error.contains("原文件已保留在"),
        "错误应给出归档路径：{error}"
    );
    assert!(!path.exists(), "坏主文件应已归档移走");
    assert!(!backup.exists(), "坏备份应已归档移走");
    let mut archived: Vec<Vec<u8>> = std::fs::read_dir(dir.path())
        .expect("读取数据目录")
        .flatten()
        .map(|entry| entry.path())
        .filter(|candidate| candidate.to_string_lossy().contains(".corrupt-"))
        .map(|candidate| std::fs::read(candidate).expect("读取归档"))
        .collect();
    archived.sort();
    let mut expected = vec![corrupt_main.clone(), corrupt_backup.clone()];
    expected.sort();
    assert_eq!(archived, expected, "两份坏文件都必须归档保留原字节");

    // 归档成功（无原位数据）→ 允许后续保存重建；旧 pending 仍不删除。
    add_task(
        &command_tx,
        "归档后任务",
        "/videos/rebuild.mp4",
        dir.path().join("rebuild.mkv"),
        false,
    );
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].name == "归档后任务"
    });
    assert!(
        wait_until(Duration::from_secs(5), || {
            matches!(
                load_journal(&path),
                JournalLoad::Loaded(ref loaded) if loaded.file.tasks.len() == 1
            )
        }),
        "归档成功后应可重建 v3 队列文件"
    );
    for pending_path in &pending_paths {
        assert!(
            pending_path.is_file(),
            "加载失败后的首次保存不得删除旧 pending"
        );
    }
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn legacy_persistence_api_removed() {
    let sources = [
        (
            "core persistence.rs",
            include_str!("../src/queue/persistence.rs"),
        ),
        (
            "core persistence/journal_v3.rs",
            include_str!("../src/queue/persistence/journal_v3.rs"),
        ),
        ("core queue/mod.rs", include_str!("../src/queue/mod.rs")),
        ("core queue/cache.rs", include_str!("../src/queue/cache.rs")),
        (
            "core queue/engine.rs",
            include_str!("../src/queue/engine.rs"),
        ),
        (
            "service queue/wiring.rs",
            include_str!("../../service/src/queue/wiring.rs"),
        ),
        (
            "service queue/command.rs",
            include_str!("../../service/src/queue/command.rs"),
        ),
        (
            "service runtime.rs",
            include_str!("../../service/src/runtime.rs"),
        ),
        ("app startup.rs", include_str!("../../app/src/startup.rs")),
        (
            "app ui_queue_bridge.rs",
            include_str!("../../app/src/ui_queue_bridge.rs"),
        ),
        (
            "service queue/bridge.rs",
            include_str!("../../service/src/queue/bridge.rs"),
        ),
        ("app main.rs", include_str!("../../app/src/main.rs")),
        (
            "platform self_test.rs",
            include_str!("../../platform/src/self_test.rs"),
        ),
    ];
    let forbidden = [
        concat!("fn load", "_queue("),
        concat!("fn save", "_queue("),
        concat!("migrate_from_", "pending_cache"),
        concat!("load_legacy_", "pending_cache"),
        concat!("PendingTask", "Cache"),
        concat!("cache::save_", "pending"),
        concat!("cache::load_", "pending"),
        concat!("cache::take_", "pending"),
        concat!("cache::delete_", "pending"),
        concat!("cache_file_", "path"),
        concat!("Cache", "Error"),
        concat!("LEGACY_V2_JOURNAL_", "FORMAT_LINE"),
        concat!("JOURNAL_MARKER_", "SUFFIX"),
        concat!("JOURNAL_SCHEMA_", "VERSION"),
        concat!("persistence::load_", "queue"),
        concat!("persistence::save_", "queue"),
        concat!("queue::load_", "queue"),
        concat!("queue::save_", "queue"),
    ];
    for (name, source) in sources {
        for needle in forbidden {
            assert!(
                !source.contains(needle),
                "{name} 仍包含旧 v2 持久化/旧 pending 符号：{needle}"
            );
        }
    }
    assert!(
        sources[1].1.contains("pub fn load_journal"),
        "journal_v3.rs 必须保留 v3 load_journal"
    );
    assert!(
        sources[0].1.contains("load_journal"),
        "persistence.rs 必须导出 v3 load_journal"
    );
    assert!(
        sources[2].1.contains("load_journal"),
        "queue 根模块必须导出 v3 load_journal"
    );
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
            feature: FfmpegFeature::PrimaryEncode,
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

// ---------------------------------------------------------------------------
// 队列自恢复开关
// ---------------------------------------------------------------------------

/// 自恢复默认开启（旧配置/默认 EngineConfig 保持 v3 行为）。
#[test]
fn self_recovery_default_true() {
    let dir = TempDir::new("self-recovery-default");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let config = EngineConfig::new(Arc::new(StdRunner::new()), planner, data);
    assert!(
        config.self_recovery_enabled,
        "自恢复开关默认必须为 true（与 3FUI 设置默认一致）"
    );
}

/// 关闭开关：停写、清待写/修复、删除主/备/旧 pending、保留内存队列；
/// 之后的任务变化、立即保存与退出都不再写盘。
#[test]
fn self_recovery_disable_stops_writes_and_deletes_caches() {
    let dir = TempDir::new("self-recovery-disable");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let path = queue_file_path(&data);
    let backup = queue_backup_path(&path);
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "保留在内存的任务",
        "/videos/keep.mp4",
        dir.path().join("keep.mkv"),
        false,
    );
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });
    command_tx
        .send(QueueCommand::SaveQueueNow)
        .expect("发送 SaveQueueNow");
    let saved = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::QueueSaved { .. })
    });
    let QueueEvent::QueueSaved { error, .. } = saved else {
        unreachable!("谓词已限定 QueueSaved")
    };
    assert!(error.is_none(), "初始保存应成功：{error:?}");
    assert!(path.is_file() && backup.is_file(), "初始保存应写主备");

    let pending_paths = legacy_pending_cache_paths(&path);
    for pending_path in &pending_paths {
        std::fs::create_dir_all(pending_path.parent().expect("父目录")).expect("创建旧缓存目录");
        std::fs::write(pending_path, b"legacy pending").expect("写旧 pending");
    }

    command_tx
        .send(QueueCommand::SetSelfRecovery(false))
        .expect("发送 SetSelfRecovery(false)");
    let applied = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(
            event,
            QueueEvent::SelfRecoveryApplied { enabled: false, .. }
        )
    });
    let QueueEvent::SelfRecoveryApplied { enabled, error } = applied else {
        unreachable!("谓词已限定 SelfRecoveryApplied")
    };
    assert!(!enabled);
    assert!(error.is_none(), "关闭并删除缓存应成功：{error:?}");
    assert!(!path.exists(), "关闭后必须删除主队列文件");
    assert!(!backup.exists(), "关闭后必须删除备份文件");
    for pending_path in &pending_paths {
        assert!(
            !pending_path.exists(),
            "关闭后必须删除旧 pending 缓存：{}",
            pending_path.display()
        );
    }

    // 内存队列保留，任务仍可变更/继续执行（不因关闭持久化而丢任务）。
    let summaries =
        collector.wait_snapshot(Duration::from_secs(3), |summaries| summaries.len() == 1);
    let id = summaries[0].id.clone();
    assert_eq!(summaries[0].state, TaskState::Pending);
    command_tx
        .send(QueueCommand::Rename {
            id: id.clone(),
            name: "改名后仍在内存".to_owned(),
        })
        .expect("发送 Rename");
    command_tx
        .send(QueueCommand::SetTaskAutoStart {
            id: id.clone(),
            enabled: true,
        })
        .expect("发送 SetTaskAutoStart");
    collector.wait_snapshot(Duration::from_secs(3), |summaries| {
        summaries.len() == 1
            && summaries[0].name == "改名后仍在内存"
            && summaries[0].allow_auto_start
    });
    collector.recv_for(Duration::from_millis(800));
    assert!(
        !path.exists() && !backup.exists(),
        "关闭后 500ms 自动保存不得写盘"
    );
    assert!(
        runner.spawn_argv().is_empty(),
        "开关只影响持久化，不得自动开始任务"
    );

    // 立即保存/退出保存直接返回成功且不创建文件。
    command_tx
        .send(QueueCommand::SaveQueueNow)
        .expect("发送 SaveQueueNow");
    let saved = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::QueueSaved { .. })
    });
    let QueueEvent::QueueSaved { error, .. } = saved else {
        unreachable!("谓词已限定 QueueSaved")
    };
    assert!(error.is_none(), "关闭状态下立即保存应直接成功：{error:?}");
    assert!(
        !path.exists() && !backup.exists(),
        "关闭状态下立即保存不得写盘"
    );
    command_tx
        .send(QueueCommand::Shutdown {
            stop_running: false,
        })
        .expect("发送 Shutdown(wait)");
    collector.wait_finished(Duration::from_secs(5));
    assert!(!path.exists() && !backup.exists(), "关闭状态下退出不得写盘");
    for pending_path in &pending_paths {
        assert!(!pending_path.exists(), "退出不得重建旧 pending 缓存");
    }
}

/// 重新启用：从当前内存队列 0ms 重建完整检查点（保留序号只增不减）；
/// 空队列也写空检查点。
#[test]
fn self_recovery_reenable_rebuilds_checkpoint() {
    let dir = TempDir::new("self-recovery-reenable");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let path = queue_file_path(&data);
    let backup = queue_backup_path(&path);
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "任务A",
        "/videos/a.mp4",
        dir.path().join("a.mkv"),
        false,
    );
    add_task(
        &command_tx,
        "任务B",
        "/videos/b.mp4",
        dir.path().join("b.mkv"),
        false,
    );
    let summaries =
        collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.len() == 2);
    let id_a = summaries[0].id.clone();
    command_tx
        .send(QueueCommand::SaveQueueNow)
        .expect("发送 SaveQueueNow");
    let saved = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::QueueSaved { .. })
    });
    let QueueEvent::QueueSaved { error, .. } = saved else {
        unreachable!("谓词已限定 QueueSaved");
    };
    assert!(error.is_none());
    let header: serde_json::Value =
        serde_json::from_str(&read_file_lines(&path)[1]).expect("解析检查点头");
    let seq_before = header["序号"].as_u64().expect("检查点头序号");

    command_tx
        .send(QueueCommand::SetSelfRecovery(false))
        .expect("发送 SetSelfRecovery(false)");
    collector.wait_event(Duration::from_secs(5), |event| {
        matches!(
            event,
            QueueEvent::SelfRecoveryApplied { enabled: false, .. }
        )
    });
    assert!(!path.exists(), "禁用后主队列缓存已删除");
    add_task(
        &command_tx,
        "任务C（禁用期间加入）",
        "/videos/c.mp4",
        dir.path().join("c.mkv"),
        false,
    );
    command_tx
        .send(QueueCommand::Rename {
            id: id_a.clone(),
            name: "任务A（禁用期间改名）".to_owned(),
        })
        .expect("发送 Rename");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 3
            && summaries[0].name == "任务A（禁用期间改名）"
            && summaries[2].name == "任务C（禁用期间加入）"
    });
    collector.recv_for(Duration::from_millis(700));
    assert!(!path.exists() && !backup.exists(), "禁用期间变化不得写盘");

    command_tx
        .send(QueueCommand::SetSelfRecovery(true))
        .expect("发送 SetSelfRecovery(true)");
    let applied = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::SelfRecoveryApplied { enabled: true, .. })
    });
    let QueueEvent::SelfRecoveryApplied { enabled, error } = applied else {
        unreachable!("谓词已限定 SelfRecoveryApplied")
    };
    assert!(enabled);
    assert!(error.is_none(), "重新启用应成功：{error:?}");
    assert!(
        wait_until(Duration::from_secs(5), || {
            matches!(
                load_journal(&path),
                JournalLoad::Loaded(ref loaded)
                    if !loaded.needs_repair
                        && loaded.file.tasks.len() == 3
                        && loaded.file.tasks[0].name == "任务A（禁用期间改名）"
                        && loaded.file.tasks[1].name == "任务B"
                        && loaded.file.tasks[2].name == "任务C（禁用期间加入）"
            ) && main_backup_bytes_match(&path)
        }),
        "重新启用应 0ms 从当前内存队列重建完整检查点"
    );
    let rebuilt = std::fs::read(&path).expect("读重建主文件");
    assert_eq!(
        rebuilt,
        std::fs::read(&backup).expect("读重建备份"),
        "重建后主备内容一致"
    );
    let lines = read_file_lines(&path);
    assert_eq!(lines[0], JOURNAL_FORMAT_LINE);
    let header: serde_json::Value = serde_json::from_str(&lines[1]).expect("解析重建检查点头");
    assert_eq!(header["任务数"], 3);
    assert_eq!(
        header["预设数据表"].as_object().map(|table| table.len()),
        Some(1),
        "重建检查点仍按预设去重（3 个同预设任务只写 1 项预设表）：{header}"
    );
    let seq_after = header["序号"].as_u64().expect("重建检查点序号");
    assert!(
        seq_after > seq_before,
        "重新启用后序号必须只增不减（before={seq_before}, after={seq_after}）"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));

    // 空队列：禁用后重新启用必须写空检查点。
    let dir = TempDir::new("self-recovery-reenable-empty");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let path = queue_file_path(&data);
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    command_tx
        .send(QueueCommand::SetSelfRecovery(false))
        .expect("发送 SetSelfRecovery(false)");
    collector.wait_event(Duration::from_secs(5), |event| {
        matches!(
            event,
            QueueEvent::SelfRecoveryApplied { enabled: false, .. }
        )
    });
    assert!(!path.exists());
    command_tx
        .send(QueueCommand::SetSelfRecovery(true))
        .expect("发送 SetSelfRecovery(true)");
    collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::SelfRecoveryApplied { enabled: true, .. })
    });
    assert!(
        wait_until(Duration::from_secs(5), || {
            path.is_file() && main_backup_bytes_match(&path)
        }),
        "空队列重新启用也应写空检查点"
    );
    assert_empty_checkpoint(&path);
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// 启动时开关关闭：不读取 v3、不恢复任务、不归档；删除主/备/旧 pending；
/// 立即保存/退出仍不写盘。
#[test]
fn startup_disabled_deletes_cache_without_restore() {
    let dir = TempDir::new("self-recovery-startup-disabled");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let mut task = Task::new_preset("/videos/不应恢复.mp4", PresetV6::default());
    task.name = "不应恢复".to_owned();
    task.output = dir.path().join("should-not-restore.mkv");
    task.allow_auto_start = true;
    write_v3_checkpoint(&data, std::slice::from_ref(&task));
    let path = queue_file_path(&data);
    let backup = queue_backup_path(&path);
    assert!(path.is_file() && backup.is_file());
    let pending_paths = legacy_pending_cache_paths(&path);
    for pending_path in &pending_paths {
        std::fs::create_dir_all(pending_path.parent().expect("父目录")).expect("创建旧缓存目录");
        std::fs::write(pending_path, b"legacy pending").expect("写旧 pending");
    }
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, runner) = start_engine_with(planner, &data, 0, |config| {
        config.self_recovery_enabled = false;
    });
    collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.is_empty());
    collector.recv_for(Duration::from_millis(700));
    assert!(
        !collector.events.iter().any(|event| matches!(
            event,
            QueueEvent::Restored { tasks, .. } if *tasks > 0
        )),
        "关闭状态下启动不得恢复任何任务"
    );
    assert!(
        !collector
            .events
            .iter()
            .any(|event| matches!(event, QueueEvent::QueueLoadFailed { .. })),
        "关闭状态下正常删除缓存不得报恢复失败"
    );
    assert!(runner.spawn_argv().is_empty(), "不得自动开始任何任务");
    assert!(!path.exists(), "启动关闭必须删除主队列缓存");
    assert!(!backup.exists(), "启动关闭必须删除备份缓存");
    for pending_path in &pending_paths {
        assert!(!pending_path.exists(), "启动关闭必须删除旧 pending 缓存");
    }
    let has_archive = std::fs::read_dir(dir.path())
        .expect("读取数据目录")
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().contains(".corrupt-"));
    assert!(!has_archive, "关闭状态下启动不得归档 v3 文件");

    command_tx
        .send(QueueCommand::SaveQueueNow)
        .expect("发送 SaveQueueNow");
    let saved = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::QueueSaved { .. })
    });
    let QueueEvent::QueueSaved { error, .. } = saved else {
        unreachable!("谓词已限定 QueueSaved")
    };
    assert!(error.is_none(), "关闭状态立即保存应直接成功：{error:?}");
    assert!(
        !path.exists() && !backup.exists(),
        "关闭状态立即保存不得写盘"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
    assert!(!path.exists() && !backup.exists(), "关闭状态退出不得写盘");
}

/// 启动时开关关闭且缓存删除失败：发失败事件（供 app 以“删除编码队列缓存失败：”前缀提示）、
/// 不恢复任务、不写盘。
#[test]
fn startup_disabled_cleanup_failure_reports_load_failed() {
    let dir = TempDir::new("self-recovery-startup-cleanup-fail");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let mut task = Task::new_preset("/videos/不应恢复.mp4", PresetV6::default());
    task.name = "不应恢复".to_owned();
    task.output = dir.path().join("should-not-restore.mkv");
    task.allow_auto_start = false;
    write_v3_checkpoint(&data, std::slice::from_ref(&task));
    let path = queue_file_path(&data);
    let backup = queue_backup_path(&path);
    let guard = ReadonlyDir::new(dir.path());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, runner) = start_engine_with(planner, &data, 0, |config| {
        config.self_recovery_enabled = false;
    });
    let event = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::QueueLoadFailed { .. })
    });
    let QueueEvent::QueueLoadFailed {
        path: event_path,
        error,
    } = event
    else {
        unreachable!("谓词已限定 QueueLoadFailed")
    };
    assert_eq!(event_path, path);
    assert!(
        error.contains("无法删除") || error.contains("读写失败"),
        "错误应说明缓存删除失败：{error}"
    );
    collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.is_empty());
    collector.recv_for(Duration::from_millis(300));
    assert!(
        runner.spawn_argv().is_empty(),
        "删除失败也不得恢复/开始任务"
    );
    assert!(path.is_file() && backup.is_file(), "只读目录下文件保留");
    drop(guard);
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

/// 关闭状态保留断开任务监视：旧进程退出仍改变任务状态并通知 UI，但不写盘。
#[test]
fn self_recovery_disabled_keeps_disconnect_monitor_without_writes() {
    /// v3 只持久化 `进程启动时间Utc`：测试端口为存活进程提供固定绝对启动时刻。
    struct FixedStartControl {
        start_time_utc_ms: i64,
    }

    impl ProcessControl for FixedStartControl {
        fn identity(&self, pid: u32) -> Option<ProcessIdentity> {
            SystemProcessControl::new().identity(pid)
        }

        fn identity_start_utc(&self, identity: &ProcessIdentity) -> Option<i64> {
            self.identity(identity.pid).map(|_| self.start_time_utc_ms)
        }

        fn signal_group(&self, pgid: u32, signal: ProcessSignal) -> Result<(), ProcessError> {
            SystemProcessControl::new().signal_group(pgid, signal)
        }

        fn supported(&self) -> bool {
            SystemProcessControl::new().supported()
        }
    }

    let dir = TempDir::new("self-recovery-disconnect-monitor");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("启动 sleep");
    let pid = child.id();
    let start_time_utc_ms = 1_700_000_123_456_i64;
    let mut task = Task::new_command_line("断开任务", vec!["-c".to_owned(), "sleep 30".to_owned()]);
    task.name = "断开任务".to_owned();
    task.state = TaskState::Running;
    task.saved_process = Some(RestoredProcess {
        pid,
        start_ticks: 0,
        boot_id: String::new(),
        start_time_utc_ms: Some(start_time_utc_ms),
        saved_output_kb: 64,
    });
    task.allow_auto_start = false;
    write_v3_checkpoint(&data, std::slice::from_ref(&task));
    let path = queue_file_path(&data);
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let control = Arc::new(FixedStartControl { start_time_utc_ms });
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.disconnect_poll_initial_delay = Duration::from_millis(50);
        config.disconnect_poll_interval = Duration::from_millis(50);
        config.process_control = control;
    });
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].disconnected
    });
    command_tx
        .send(QueueCommand::SetSelfRecovery(false))
        .expect("发送 SetSelfRecovery(false)");
    collector.wait_event(Duration::from_secs(5), |event| {
        matches!(
            event,
            QueueEvent::SelfRecoveryApplied { enabled: false, .. }
        )
    });
    assert!(!path.exists(), "关闭后主缓存已删除");

    child.kill().ok();
    child.wait().ok();
    let summaries = collector.wait_snapshot(Duration::from_secs(8), |summaries| {
        summaries.len() == 1
            && summaries[0].state == TaskState::Stopped
            && !summaries[0].disconnected
    });
    assert_eq!(summaries[0].pid, None, "旧进程结束后应清 PID");
    assert!(
        collector
            .events
            .iter()
            .any(|event| matches!(event, QueueEvent::TaskDisconnected { .. })),
        "关闭持久化不影响断开任务状态通知 UI"
    );
    collector.recv_for(Duration::from_millis(700));
    assert!(
        !path.exists() && !queue_backup_path(&path).exists(),
        "关闭状态下的断开状态变化不得写盘"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
    assert!(!path.exists(), "退出仍不得写盘");
}

/// 开关切换的 Writer 生命周期：连续切换不产生卡死/重复应答，关闭退出可 join Writer。
#[test]
fn switch_writer_lifecycle_no_orphan() {
    let dir = TempDir::new("self-recovery-switch-lifecycle");
    let data = DataPaths::from_root(dir.path());
    data.ensure_dirs().expect("创建数据目录");
    let path = queue_file_path(&data);
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        "echo should-not-run",
    )]));
    let (command_tx, mut collector, _runner) = start_engine(planner, &data, 0);
    add_task(
        &command_tx,
        "切换生命周期",
        "/videos/switch.mp4",
        dir.path().join("switch.mkv"),
        false,
    );
    collector.wait_snapshot(Duration::from_secs(5), |summaries| summaries.len() == 1);
    for (index, enabled) in [false, true, false, true, false].into_iter().enumerate() {
        command_tx
            .send(QueueCommand::SetSelfRecovery(enabled))
            .expect("发送 SetSelfRecovery");
        let applied = collector.wait_event(Duration::from_secs(5), |event| {
            matches!(
                event,
                QueueEvent::SelfRecoveryApplied {
                    enabled: applied,
                    ..
                } if *applied == enabled
            )
        });
        let QueueEvent::SelfRecoveryApplied {
            enabled: got,
            error,
        } = applied
        else {
            unreachable!("谓词已限定 SelfRecoveryApplied")
        };
        assert_eq!(got, enabled, "第 {index} 次切换状态应一致");
        assert!(error.is_none(), "第 {index} 次切换不应报错：{error:?}");
        if enabled {
            assert!(
                wait_until(Duration::from_secs(5), || path.is_file()),
                "第 {index} 次开启后应重建检查点"
            );
        } else {
            assert!(!path.exists(), "第 {index} 次关闭后缓存应已删除");
        }
    }
    // 最后处于关闭状态：再开启并立即保存，随后退出必须正常 join Writer（不超时/不残留）。
    command_tx
        .send(QueueCommand::SetSelfRecovery(true))
        .expect("发送 SetSelfRecovery(true)");
    collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::SelfRecoveryApplied { enabled: true, .. })
    });
    assert!(
        wait_until(Duration::from_secs(5), || {
            matches!(
                load_journal(&path),
                JournalLoad::Loaded(ref loaded) if loaded.file.tasks.len() == 1
            )
        }),
        "重新启用后应立即重建检查点"
    );
    command_tx
        .send(QueueCommand::SaveQueueNow)
        .expect("发送 SaveQueueNow");
    let saved = collector.wait_event(Duration::from_secs(5), |event| {
        matches!(event, QueueEvent::QueueSaved { .. })
    });
    let QueueEvent::QueueSaved { error, .. } = saved else {
        unreachable!("谓词已限定 QueueSaved")
    };
    assert!(error.is_none());
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

// ---------------------------------------------------------------------------
// 分段引擎运行时测试
// ---------------------------------------------------------------------------

/// 1fps、1 分钟分段的扫描输出：61 帧/61 秒 → 2 段（0–60 帧、60–61 帧）。
const SEGMENT_TOTAL_FRAMES: u64 = 61;
const SEGMENT_TOTAL_SECONDS: f64 = 61.0;

/// 合法的分段预设（通过 `segment::conflict`；1fps 扫描由假工具提供）。
fn segment_preset(minutes: i32, min_minutes: i32) -> PresetV6 {
    PresetV6 {
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_codec: "libx264".to_owned(),
        video_encoder_category: "H.264/AVC".to_owned(),
        video_encoder_preset: "medium".to_owned(),
        video_quality_control_mode: QualityControlMode::Crf,
        video_quality_param_name: "crf".to_owned(),
        video_quality_value: "23".to_owned(),
        audio_encoder_id: "aac.native".to_owned(),
        audio_bitrate: "192k".to_owned(),
        video_segment_minutes: minutes,
        video_segment_min_minutes: min_minutes,
        ..PresetV6::default()
    }
}

/// 假 ffmpeg/ffprobe 工具集：真实子进程脚本，按参数模拟扫描/校验/时长/分段编码/合并。
struct FakeSegmentTools {
    dir: PathBuf,
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
}

impl FakeSegmentTools {
    fn new(root: &std::path::Path) -> Self {
        let dir = root.join("tools");
        fs::create_dir_all(&dir).expect("创建工具目录");
        let ffmpeg = dir.join("fake-ffmpeg");
        let ffprobe = dir.join("fake-ffprobe");
        fs::write(
            &ffmpeg,
            r#"#!/bin/sh
dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
printf '%s\n' "$*" >> "$dir/ffmpeg.calls"
out=""
frames=""
prev=""
merge=0
for a in "$@"; do
  if [ "$prev" = "-frames:v" ]; then frames="$a"; fi
  if [ "$a" = "concat" ]; then merge=1; fi
  out="$a"
  prev="$a"
done
if [ "$merge" = "0" ]; then
  seq=0
  if [ -f "$dir/encode.seq" ]; then seq=$(cat "$dir/encode.seq"); fi
  seq=$((seq+1))
  printf '%s' "$seq" > "$dir/encode.seq"
  if [ -f "$dir/fail_encode_at" ] && [ "$seq" = "$(cat "$dir/fail_encode_at")" ]; then
    printf 'Error while encoding: Invalid argument\n' >&2
    exit 1
  fi
fi
if [ -f "$dir/ffmpeg_slow" ]; then
  : > "$dir/ffmpeg_started"
  sleep "$(cat "$dir/ffmpeg_slow")"
fi
if [ "$merge" = "0" ] && [ -f "$dir/encode_progress" ]; then
  printf 'frame=  1 fps=1 q=20.0 size=    8kB time=00:00:00.50 bitrate= 128.0kbits/s speed=1x\r\n' >&2
  sleep 0.35
fi
if [ "$merge" = "1" ] && [ -f "$dir/merge_progress" ]; then
  printf 'frame=  1 fps=1 q=-1.0 size=    8kB time=00:00:00.10 bitrate= 128.0kbits/s speed=1x\r\n' >&2
  sleep 0.35
fi
if [ "$merge" = "1" ] && [ -f "$dir/fail_merge" ]; then
  printf 'Error opening output files: Invalid argument\n' >&2
  if [ ! -f "$dir/fail_merge_no_write" ]; then
    printf 'partial\n' > "$out"
  fi
  exit 1
fi
if [ "$merge" = "0" ] && [ -f "$dir/fail_encode" ]; then
  printf 'Error while encoding: Invalid argument\n' >&2
  exit 1
fi
if [ "$merge" = "1" ]; then
  printf 'merged\n' > "$out"
  exit 0
fi
printf 'frames=%s\n' "$frames" > "$out"
exit 0
"#,
        )
        .expect("写入假 ffmpeg");
        fs::write(
            &ffprobe,
            r#"#!/bin/sh
dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
printf '%s\n' "$*" >> "$dir/ffprobe.calls"
case "$*" in
  *packet=pts_time*)
    if [ -f "$dir/fail_scan" ]; then
      printf 'Error opening input: Invalid data found when processing input\n' >&2
      exit 1
    fi
    cat "$dir/scan.txt"
    exit 0
    ;;
  *-show_data_hash*)
    if [ -f "$dir/fail_validate_exit" ]; then
      printf 'Error reading segment: Invalid data found when processing input\n' >&2
      exit 1
    fi
    target=""
    for a in "$@"; do target="$a"; done
    if [ -f "$dir/fail_validate_output" ]; then
      printf 'time_base=1/1\nextradata_hash=sha256:deadbeef\npts=0\n'
      exit 0
    fi
    frames=0
    if [ -f "$target" ]; then
      frames=$(sed -n 's/^frames=//p' "$target" | head -n 1)
    fi
    [ -n "$frames" ] || frames=0
    printf 'time_base=1/1\nextradata_hash=sha256:0123456789abcdef\n'
    i=0
    while [ "$i" -lt "$frames" ]; do
      printf 'pts=%s\n' "$i"
      i=$((i+1))
    done
    exit 0
    ;;
  *format=duration*)
    if [ -f "$dir/fail_duration" ]; then
      printf 'Error opening input: Invalid data found when processing input\n' >&2
      exit 1
    fi
    cat "$dir/duration.txt"
    exit 0
    ;;
esac
printf 'unknown ffprobe args: %s\n' "$*" >&2
exit 2
"#,
        )
        .expect("写入假 ffprobe");
        let mut perms = fs::metadata(&ffmpeg).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&ffmpeg, perms).expect("chmod ffmpeg");
        let mut perms = fs::metadata(&ffprobe).expect("metadata").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&ffprobe, perms).expect("chmod ffprobe");
        let tools = Self {
            dir,
            ffmpeg,
            ffprobe,
        };
        tools.set_scan(SEGMENT_TOTAL_FRAMES, SEGMENT_TOTAL_SECONDS);
        tools.write_config("duration.txt", "61.0\n");
        tools
    }

    fn write_config(&self, name: &str, content: &str) {
        fs::write(self.dir.join(name), content).expect("写入假工具配置");
    }

    fn flag(&self, name: &str) {
        fs::write(self.dir.join(name), b"").expect("写入假工具标志");
    }

    fn unflag(&self, name: &str) {
        let _ = fs::remove_file(self.dir.join(name));
    }

    fn set_scan(&self, frames: u64, duration: f64) {
        let mut text = format!("duration={duration:.6}\nstart_time=0.000000\nr_frame_rate=1/1\n");
        for index in 0..frames {
            text.push_str(&format!("pts_time={index}.000000\n"));
        }
        self.write_config("scan.txt", &text);
    }

    fn ffmpeg_calls(&self) -> Vec<String> {
        read_lines(&self.dir.join("ffmpeg.calls"))
    }

    fn ffprobe_calls(&self) -> Vec<String> {
        read_lines(&self.dir.join("ffprobe.calls"))
    }

    fn encode_calls(&self) -> Vec<String> {
        self.ffmpeg_calls()
            .into_iter()
            .filter(|line| line.contains("-frames:v"))
            .collect()
    }

    fn merge_calls(&self) -> Vec<String> {
        self.ffmpeg_calls()
            .into_iter()
            .filter(|line| line.contains("concat"))
            .collect()
    }

    fn scan_calls(&self) -> Vec<String> {
        self.ffprobe_calls()
            .into_iter()
            .filter(|line| line.contains("packet=pts_time"))
            .collect()
    }

    fn validate_calls(&self) -> Vec<String> {
        self.ffprobe_calls()
            .into_iter()
            .filter(|line| line.contains("-show_data_hash"))
            .collect()
    }

    fn duration_calls(&self) -> Vec<String> {
        self.ffprobe_calls()
            .into_iter()
            .filter(|line| line.contains("format=duration"))
            .collect()
    }

    fn clear_calls(&self) {
        let _ = fs::remove_file(self.dir.join("ffmpeg.calls"));
        let _ = fs::remove_file(self.dir.join("ffprobe.calls"));
        let _ = fs::remove_file(self.dir.join("encode.seq"));
        let _ = fs::remove_file(self.dir.join("ffmpeg_started"));
    }

    fn clear_run_state(&self) {
        let _ = fs::remove_file(self.dir.join("encode.seq"));
        let _ = fs::remove_file(self.dir.join("ffmpeg_started"));
    }
}

fn read_lines(path: &std::path::Path) -> Vec<String> {
    fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn read_text(path: &std::path::Path) -> String {
    fs::read_to_string(path).unwrap_or_default()
}

fn checkpoint_dirs(parent: &std::path::Path) -> Vec<PathBuf> {
    fs::read_dir(parent)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .filter(|path| {
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with(".3fui-"))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn unix_ns(time: std::time::SystemTime) -> i128 {
    time.duration_since(std::time::UNIX_EPOCH)
        .expect("系统时间早于 UNIX_EPOCH")
        .as_nanos() as i128
}

/// 由测试侧独立复算检查点目录（与引擎同一纯函数/键输入）。
fn segment_checkpoint_dir(
    task_id: &TaskId,
    input: &std::path::Path,
    preset: &PresetV6,
    ffmpeg: &std::path::Path,
    output: &std::path::Path,
) -> PathBuf {
    let input_abs = path_abs_lexical(input).expect("输入绝对路径");
    let input_meta = fs::metadata(&input_abs).expect("输入元数据");
    let ffmpeg_meta = fs::metadata(ffmpeg).expect("ffmpeg 元数据");
    let key = checkpoint_key(&CheckpointKeyInputs {
        version: 1,
        task_id: task_id.as_str(),
        input_path: input_abs.to_str().expect("输入路径文本"),
        input_size: input_meta.len(),
        input_mtime_utc_ns: unix_ns(input_meta.modified().expect("输入 mtime")),
        preset,
        ffmpeg_path: ffmpeg.to_str().expect("ffmpeg 路径文本"),
        ffmpeg_mtime_utc_ns: unix_ns(ffmpeg_meta.modified().expect("ffmpeg mtime")),
    });
    let output_abs = path_abs_lexical(output).expect("输出绝对路径");
    checkpoint_dir(&output_abs, &key)
}

/// 启动分段测试引擎（假工具 + tick 10ms + 并发 1）。
fn start_segment_engine(
    planner: Arc<dyn PlanProvider>,
    data: &DataPaths,
    tools: &FakeSegmentTools,
) -> (Sender<QueueCommand>, EventCollector, Arc<StdRunner>) {
    start_engine_with(planner, data, 0, |config| {
        config.feature_programs =
            FeatureProgramsTable::all_same(tools.ffmpeg.clone(), tools.ffprobe.clone());
    })
}

fn add_segment_task(
    command_tx: &Sender<QueueCommand>,
    name: &str,
    input: &std::path::Path,
    output: PathBuf,
    preset: PresetV6,
    allow_auto_start: bool,
) {
    add_preset_cmd(
        command_tx,
        name,
        input,
        output,
        false,
        preset,
        allow_auto_start,
    );
}

fn wait_task_state(
    collector: &mut EventCollector,
    timeout: Duration,
    state: TaskState,
) -> Vec<TaskSummary> {
    collector.wait_snapshot(timeout, |summaries| {
        !summaries.is_empty() && summaries.iter().all(|summary| summary.state == state)
    })
}

#[test]
fn runner_reports_exit_only_after_reader_threads_drain_output() {
    let dir = TempDir::new("runner-reader-drain");
    let script = dir.path().join("emit");
    fs::write(
        &script,
        "#!/bin/sh\nprintf 'time_base=1/1\\nextradata_hash=sha256:abc\\npts=0\\n'\nprintf 'stderr-line\\n' >&2\n",
    )
    .expect("写入输出脚本");
    let mut perms = fs::metadata(&script).expect("脚本元数据").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).expect("设置脚本可执行");

    // 读取线程延迟 500ms 启动：子进程会先退出，旧实现会立即报告退出并丢失输出。
    let runner = StdRunner::with_reader_delay(Duration::from_millis(500));
    let mut child = runner.spawn(SpawnSpec::new(&script)).expect("启动输出脚本");
    let deadline = Instant::now() + Duration::from_secs(5);
    let exit = loop {
        match child.try_wait().expect("try_wait") {
            Some(exit) => break exit,
            None => {
                assert!(
                    Instant::now() < deadline,
                    "读取线程完成后 try_wait 应报告退出"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    };
    assert!(exit.success, "脚本应成功退出");
    let mut stdout = Vec::new();
    while let Ok(event) = child.stdout_lines().try_recv() {
        stdout.push(event.text().to_owned());
    }
    assert_eq!(
        stdout,
        ["time_base=1/1", "extradata_hash=sha256:abc", "pts=0"],
        "try_wait 报告退出时 stdout 必须已全部送达"
    );
    let mut stderr = Vec::new();
    while let Ok(event) = child.stderr_lines().try_recv() {
        stderr.push(event.text().to_owned());
    }
    assert_eq!(
        stderr,
        ["stderr-line"],
        "try_wait 报告退出时 stderr 必须已全部送达"
    );
}

#[test]
fn runner_retries_while_fake_executable_is_being_written() {
    let dir = TempDir::new("runner-etxtbsy");
    let script = dir.path().join("emit");
    fs::write(&script, "#!/bin/sh\nprintf 'ok\\n'\n").expect("写入输出脚本");
    let mut perms = fs::metadata(&script).expect("脚本元数据").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script, perms).expect("设置脚本可执行");

    // 持有可写句柄：此时 exec 该脚本会返回 ETXTBSY；稍后释放，模拟并行测试 fork
    // 时继承假夹具写入 fd。
    let busy = fs::OpenOptions::new()
        .write(true)
        .open(&script)
        .expect("打开脚本写句柄");
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        drop(busy);
    });

    let runner = StdRunner::new();
    let mut child = runner
        .spawn(SpawnSpec::new(&script))
        .expect("短暂 ETXTBSY 应在预算内重试成功");
    release.join().expect("释放写句柄线程不应 panic");
    let exit = child.wait().expect("等待输出脚本");
    assert!(exit.success, "脚本应成功退出");
    let lines: Vec<String> = child
        .stdout_lines()
        .try_recv()
        .into_iter()
        .map(|event| event.text().to_owned())
        .collect();
    assert_eq!(lines, ["ok"], "重试成功后应拿到脚本输出");
}

#[test]
fn segment_engine_prepares_and_merges() {
    let dir = TempDir::new("segment-engine-basic");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
    add_segment_task(
        &command_tx,
        "分段基础",
        &input,
        output.clone(),
        segment_preset(1, 0),
        true,
    );

    let summaries = wait_task_state(
        &mut collector,
        Duration::from_secs(20),
        TaskState::Completed,
    );
    let summary = &summaries[0];
    let id = summary.id.clone();
    assert_eq!(summary.progress.percent, 1.0);
    assert_eq!(summary.progress.percent_text, "100%");
    assert!(summary.failure.is_none());
    assert_eq!(summary.step_count, 1, "成功后只保留合并步骤");
    assert_eq!(summary.current_step, 0);
    assert_eq!(summary.step_display, "合并视频并处理音频");
    assert_eq!(summary.step_commands.len(), 1);
    assert!(summary.step_commands[0].contains("concat"));
    assert_eq!(read_text(&output), "merged\n");
    assert!(
        checkpoint_dirs(dir.path()).is_empty(),
        "成功且无残留文件时应删除空检查点目录"
    );
    assert_eq!(tools.scan_calls().len(), 1, "应扫描一次原片");
    assert_eq!(tools.validate_calls().len(), 2, "每段校验一次");
    assert_eq!(tools.duration_calls().len(), 0, "min=0 不做最短时长探测");
    let encodes = tools.encode_calls();
    assert_eq!(encodes.len(), 2, "61 帧/1fps/1 分钟应分 2 段");
    assert_eq!(tools.merge_calls().len(), 1, "只合并一次");

    let log = collector.log_text(&id);
    assert!(log.contains("任务完成"), "日志应包含任务完成：{log}");
    assert!(
        log.contains("完成阶段：检查原片帧时间戳"),
        "扫描阶段日志：{log}"
    );
    assert!(
        log.contains("完成阶段：核对分段帧数和时间戳"),
        "校验阶段日志：{log}"
    );
    assert!(
        log.contains("视频分段 1（帧 1–60）"),
        "第 1 段步骤显示名：{log}"
    );
    assert!(
        log.contains("视频分段 2（帧 61–61）"),
        "第 2 段步骤显示名：{log}"
    );
    assert!(
        log.contains("完成阶段：合并视频并处理音频"),
        "合并阶段日志：{log}"
    );
    assert!(!log.contains("pts_time="), "扫描 stdout 不得进入日志");

    // 第一段写入 writing.mp4 后校验并移动为 000000.mp4；第二段 frames=1。
    assert!(encodes[0].contains("-frames:v 60"));
    assert!(encodes[1].contains("-frames:v 1"));
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_precheck_rejects_conflict_without_dir_or_frameserver() {
    let dir = TempDir::new("segment-precheck-conflict");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let mut preset = segment_preset(1, 0);
    preset.custom_full_command = "-y -i \"<InputFile>\" \"<OutputFile>\"".to_owned();
    let expected = ffmpegfreeui_rs_core::segment::conflict(&preset)
        .expect("构造的预设应触发冲突")
        .message();
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
    add_segment_task(&command_tx, "冲突", &input, output.clone(), preset, true);

    let summaries = wait_task_state(&mut collector, Duration::from_secs(10), TaskState::Error);
    let id = summaries[0].id.clone();
    assert!(
        summaries[0].failure.is_none(),
        "启动前置失败不产生失败弹窗摘要"
    );
    assert!(!output.exists(), "不得写出输出文件");
    assert!(checkpoint_dirs(dir.path()).is_empty(), "不得创建检查点目录");
    assert!(tools.ffmpeg_calls().is_empty(), "不得启动 ffmpeg");
    assert!(tools.ffprobe_calls().is_empty(), "不得启动 ffprobe");
    let log = collector.log_text(&id);
    assert!(log.contains(&expected), "日志应包含冲突语义：{log}");
    assert!(
        !log.contains("处理建议："),
        "启动前置失败不得写处理建议行：{log}"
    );
    assert!(
        !log.contains("关键日志："),
        "启动前置失败不得写关键日志行：{log}"
    );
    assert!(
        !log.contains("报废 MP4"),
        "启动前置失败不得触发失败输出清理：{log}"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_min_duration_fallback_normal() {
    let dir = TempDir::new("segment-min-fallback");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.write_config("duration.txt", "30.0\n");
    let input = dir.path().join("short.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let script = format!("printf 'normal\\n' > '{}'", output.display());
    let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
        CommandStage::NormalSingle,
        &script,
    )]));
    let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
    add_segment_task(
        &command_tx,
        "短片回退",
        &input,
        output.clone(),
        segment_preset(1, 10),
        true,
    );

    let summaries = wait_task_state(
        &mut collector,
        Duration::from_secs(15),
        TaskState::Completed,
    );
    let id = summaries[0].id.clone();
    assert_eq!(read_text(&output), "normal\n", "回退后应执行普通计划");
    assert!(
        checkpoint_dirs(dir.path()).is_empty(),
        "回退普通不创建检查点目录"
    );
    assert_eq!(tools.duration_calls().len(), 1, "min>0 应先探测最短时长");
    assert!(tools.scan_calls().is_empty(), "探测短片后不得扫描原片");
    assert!(tools.ffmpeg_calls().is_empty(), "分段 ffmpeg 不得启动");
    let log = collector.log_text(&id);
    assert!(
        log.contains("未达到分段时长要求，改用普通编码"),
        "回退日志：{log}"
    );
    assert!(
        log.contains("已获取媒体总时长：30.000s"),
        "探测到的时长应记录：{log}"
    );
    assert!(!log.contains("视频分段"), "不应进入分段编码：{log}");
    assert!(!log.contains("检查原片帧时间戳"), "不应扫描原片：{log}");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_progress_offset_and_merge_reset() {
    let dir = TempDir::new("segment-progress-offset");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.flag("encode_progress");
    tools.flag("merge_progress");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
    add_segment_task(
        &command_tx,
        "进度偏移",
        &input,
        output.clone(),
        segment_preset(1, 0),
        true,
    );

    let summaries = wait_task_state(
        &mut collector,
        Duration::from_secs(20),
        TaskState::Completed,
    );
    let id = summaries[0].id.clone();
    assert_eq!(summaries[0].progress.percent, 1.0);

    let progress_events: Vec<&ffmpegfreeui_rs_core::queue::progress::Progress> = collector
        .events
        .iter()
        .filter_map(|event| match event {
            QueueEvent::TaskProgress {
                id: event_id,
                progress,
            } if event_id == &id => Some(progress.as_ref()),
            _ => None,
        })
        .collect();
    let segment1 = progress_events
        .iter()
        .find(|progress| progress.stage == "视频分段 1（帧 1–60）")
        .unwrap_or_else(|| panic!("缺少第 1 段进度事件：{progress_events:?}"));
    assert!(
        (segment1.total_seconds - 61.0).abs() < 1e-6,
        "总时长=原片时长"
    );
    assert!(
        (segment1.current_seconds - 0.5).abs() < 1e-6,
        "第 1 段当前=起点 0+解析 0.5，实际 {}",
        segment1.current_seconds
    );
    let segment2 = progress_events
        .iter()
        .find(|progress| progress.stage == "视频分段 2（帧 61–61）")
        .unwrap_or_else(|| panic!("缺少第 2 段进度事件：{progress_events:?}"));
    assert!(
        (segment2.current_seconds - 60.5).abs() < 1e-6,
        "第 2 段当前=起点 60+解析 0.5，实际 {}",
        segment2.current_seconds
    );
    assert!(
        (segment2.percent - 60.5 / 61.0).abs() < 1e-3,
        "百分比应按偏移后当前时间计算，实际 {}",
        segment2.percent
    );
    let merge = progress_events
        .iter()
        .find(|progress| progress.stage == "合并视频并处理音频")
        .unwrap_or_else(|| panic!("缺少合并进度事件：{progress_events:?}"));
    assert!(
        (merge.current_seconds - 0.1).abs() < 1e-6,
        "合并进度应从 0 起算（实际 {}）",
        merge.current_seconds
    );
    assert!(
        merge.current_seconds < 1.0,
        "合并不得继承分段起点偏移：{}",
        merge.current_seconds
    );
    assert!((merge.total_seconds - 61.0).abs() < 1e-6);
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_success_cleans_referenced_only() {
    let dir = TempDir::new("segment-cleanup-referenced");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let preset = segment_preset(1, 0);
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
    add_segment_task(
        &command_tx,
        "清理引用",
        &input,
        output.clone(),
        preset.clone(),
        false,
    );
    let pending = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });
    let id = pending[0].id.clone();
    let folder = segment_checkpoint_dir(&id, &input, &preset, &tools.ffmpeg, &output);
    fs::create_dir_all(&folder).expect("预建检查点目录");
    fs::write(folder.join("keep.txt"), b"user").expect("写入用户文件");
    fs::write(folder.join("000009.mp4"), b"orphan").expect("写入未引用旧段");
    command_tx
        .send(QueueCommand::Start(vec![id.clone()]))
        .expect("发送 Start");

    let summaries = wait_task_state(
        &mut collector,
        Duration::from_secs(20),
        TaskState::Completed,
    );
    assert_eq!(summaries[0].progress.percent, 1.0);
    assert_eq!(read_text(&output), "merged\n");
    assert!(!folder.join("000000.mp4").exists(), "已引用段应删除");
    assert!(!folder.join("000001.mp4").exists(), "已引用段应删除");
    assert!(!folder.join("video.ffconcat").exists(), "清单应删除");
    assert!(!folder.join("index.json").exists(), "索引应删除");
    assert_eq!(
        read_text(&folder.join("keep.txt")),
        "user",
        "用户文件不得删除"
    );
    assert_eq!(
        read_text(&folder.join("000009.mp4")),
        "orphan",
        "未引用旧段不得删除"
    );
    assert!(folder.is_dir(), "目录非空时不得递归删除");
    let log = collector.log_text(&id);
    assert!(
        log.contains("无法清理分段缓存"),
        "清理失败应记录日志：{log}"
    );
    assert!(log.contains("任务完成"), "清理失败任务仍完成：{log}");
    assert!(
        !log.contains("已清理 1 个临时产物"),
        "检查点目录不登记 TempCleanup"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_merge_failure_normal_path() {
    let dir = TempDir::new("segment-merge-fail");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.flag("fail_merge");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let preset = segment_preset(1, 0);
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.failed_output_delete = FailedOutputDelete::Permanently;
        config.feature_programs =
            FeatureProgramsTable::all_same(tools.ffmpeg.clone(), tools.ffprobe.clone());
    });
    add_segment_task(
        &command_tx,
        "合并失败",
        &input,
        output.clone(),
        preset,
        true,
    );

    let summaries = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
    let summary = &summaries[0];
    let id = summary.id.clone();
    let Some(TaskFailureSummary::StageExit {
        exit_code,
        stage_display,
        is_probe,
        key_log,
        ..
    }) = summary.failure.clone()
    else {
        panic!("合并失败必须产生 StageExit 失败摘要：{:?}", summary.failure);
    };
    assert_eq!(exit_code, Some(1));
    assert_eq!(stage_display, "合并视频并处理音频");
    assert!(!is_probe, "合并阶段不是 ffprobe 阶段");
    assert!(key_log.is_some(), "诊断应捕获关键日志");
    assert!(!output.exists(), "应清理合并阶段新建的报废输出");
    let folders = checkpoint_dirs(dir.path());
    assert_eq!(folders.len(), 1, "分段检查点应保留");
    let folder = &folders[0];
    for name in ["000000.mp4", "000001.mp4", "video.ffconcat", "index.json"] {
        assert!(folder.join(name).is_file(), "失败后应保留 {name}");
    }
    let log = collector.log_text(&id);
    let exit_pos = log
        .find("阶段 合并视频并处理音频 退出码 1")
        .expect("退出码行");
    let cleanup_pos = log
        .find("失败后已永久删除报废 MP4 输出文件")
        .expect("清理行");
    let key_pos = log.find("关键日志：").expect("关键日志行");
    let advice_pos = log.find("处理建议：").expect("处理建议行");
    assert!(
        exit_pos < cleanup_pos && cleanup_pos < key_pos && key_pos < advice_pos,
        "顺序应为 退出码→清理→关键日志→处理建议：\n{log}"
    );
    assert!(
        !log.contains("无法清理分段缓存"),
        "失败不执行成功清理：{log}"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_prepare_failure_no_popup_or_cleanup() {
    let dir = TempDir::new("segment-prepare-fail");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.flag("fail_scan");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    fs::write(&output, b"precious").expect("预存输出");
    let preset = segment_preset(1, 0);
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.failed_output_delete = FailedOutputDelete::Permanently;
        config.feature_programs =
            FeatureProgramsTable::all_same(tools.ffmpeg.clone(), tools.ffprobe.clone());
    });
    add_segment_task(
        &command_tx,
        "准备失败",
        &input,
        output.clone(),
        preset.clone(),
        false,
    );
    let pending = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });
    let id = pending[0].id.clone();
    let folder = segment_checkpoint_dir(&id, &input, &preset, &tools.ffmpeg, &output);
    fs::create_dir_all(&folder).expect("预建检查点目录");
    fs::write(folder.join("keep.txt"), b"keep").expect("写入检查点文件");
    command_tx
        .send(QueueCommand::Start(vec![id.clone()]))
        .expect("发送 Start");

    let summaries = wait_task_state(&mut collector, Duration::from_secs(15), TaskState::Error);
    assert!(
        summaries[0].failure.is_none(),
        "准备失败不得产生失败弹窗摘要"
    );
    assert_eq!(read_text(&output), "precious", "准备失败不得清理输出");
    assert!(
        folder.join("keep.txt").is_file(),
        "准备失败不得删除检查点目录/文件"
    );
    assert!(tools.ffmpeg_calls().is_empty(), "扫描失败不得启动 ffmpeg");
    assert_eq!(tools.scan_calls().len(), 1);
    let log = collector.log_text(&id);
    assert!(
        log.contains("检查原片帧时间戳"),
        "错误消息应带阶段名：{log}"
    );
    assert!(
        log.contains("失败，退出码 1"),
        "准备失败应记录退出码语义：{log}"
    );
    assert!(!log.contains("关键日志："), "准备失败不写关键日志行：{log}");
    assert!(!log.contains("处理建议："), "准备失败不写处理建议行：{log}");
    assert!(
        !log.contains("报废 MP4"),
        "准备失败不触发失败输出清理：{log}"
    );
    assert!(!log.contains("已清理"), "检查点不登记 TempCleanup：{log}");
    assert!(!folder.join("index.json").exists(), "扫描失败不得写索引");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_checkpoint_not_in_temp_cleanup() {
    let dir = TempDir::new("segment-checkpoint-no-temp");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.flag("fail_encode");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let preset = segment_preset(1, 0);
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
    add_segment_task(
        &command_tx,
        "编码失败",
        &input,
        output.clone(),
        preset,
        true,
    );

    let summaries = wait_task_state(&mut collector, Duration::from_secs(15), TaskState::Error);
    let id = summaries[0].id.clone();
    assert!(
        summaries[0].failure.is_none(),
        "分段步骤失败不弹普通失败弹窗"
    );
    let folders = checkpoint_dirs(dir.path());
    assert_eq!(folders.len(), 1, "分段编码失败后应保留检查点目录");
    let folder = &folders[0];
    assert!(folder.join("index.json").is_file(), "已保存的空索引应保留");
    assert_eq!(tools.scan_calls().len(), 1, "扫描成功过");
    let log = collector.log_text(&id);
    assert!(
        log.contains("失败，退出码 1"),
        "分段步骤失败应记录退出码：{log}"
    );
    assert!(
        !log.contains("关键日志："),
        "分段步骤失败不写关键日志行：{log}"
    );
    assert!(
        !log.contains("处理建议："),
        "分段步骤失败不写处理建议行：{log}"
    );
    assert!(
        !log.contains("报废 MP4"),
        "分段编码失败不触发输出清理：{log}"
    );
    assert!(!log.contains("已清理"), "检查点不登记 TempCleanup：{log}");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

// ---------------------------------------------------------------------------
// 后台 SegmentIo/取消/退出/原子写
// ---------------------------------------------------------------------------

/// IO 阻塞门：jobs 进入时发 `entered_tx`，等待 `release_rx` 后才真正执行。
struct Gate {
    entered_tx: Sender<()>,
    release_rx: Receiver<()>,
}

/// 可阻塞的假 SegmentIo：默认委托真实线程实现；按操作类型可安装一个一次性阻塞门。
struct GatedSegmentIo {
    inner: ThreadSegmentIo,
    hash_gate: Mutex<Option<Gate>>,
    scan_gate: Mutex<Option<Gate>>,
    validate_gate: Mutex<Option<Gate>>,
    save_gate: Mutex<Option<Gate>>,
    last_hash_cancel: Mutex<Option<Arc<AtomicBool>>>,
}

impl GatedSegmentIo {
    fn new() -> Self {
        Self {
            inner: ThreadSegmentIo::new(),
            hash_gate: Mutex::new(None),
            scan_gate: Mutex::new(None),
            validate_gate: Mutex::new(None),
            save_gate: Mutex::new(None),
            last_hash_cancel: Mutex::new(None),
        }
    }

    fn set_hash_gate(&self, gate: Gate) {
        *self.hash_gate.lock().expect("锁") = Some(gate);
    }

    fn set_scan_gate(&self, gate: Gate) {
        *self.scan_gate.lock().expect("锁") = Some(gate);
    }

    fn set_validate_gate(&self, gate: Gate) {
        *self.validate_gate.lock().expect("锁") = Some(gate);
    }

    fn last_hash_cancel_set(&self) -> bool {
        self.last_hash_cancel
            .lock()
            .expect("锁")
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::SeqCst))
    }
}

fn wait_io<T>(handle: SegmentIoHandle<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(value) = handle.try_take() {
            return value;
        }
        assert!(Instant::now() < deadline, "等待假后台 IO 结果超时");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn gated_handle<T, F>(gate: Option<Gate>, job: F) -> SegmentIoHandle<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if gate.is_none() {
        let (tx, handle) = SegmentIoHandle::channel();
        std::thread::spawn(move || {
            let _ = tx.send(job());
        });
        return handle;
    }
    let (tx, handle) = SegmentIoHandle::channel();
    std::thread::spawn(move || {
        if let Some(gate) = gate {
            let _ = gate.entered_tx.send(());
            let _ = gate.release_rx.recv();
        }
        let _ = tx.send(job());
    });
    handle
}

impl SegmentIo for GatedSegmentIo {
    fn load_index(
        &self,
        path: &std::path::Path,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<Option<Vec<u8>>, String>> {
        self.inner.load_index(path, cancel)
    }

    fn save_index(
        &self,
        path: &std::path::Path,
        bytes: Vec<u8>,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<(), String>> {
        let gate = self.save_gate.lock().expect("锁").take();
        let inner = self.inner;
        let path = path.to_path_buf();
        gated_handle(gate, move || {
            wait_io(inner.save_index(&path, bytes, cancel))
        })
    }

    fn write_manifest(
        &self,
        path: &std::path::Path,
        bytes: Vec<u8>,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<(), String>> {
        self.inner.write_manifest(path, bytes, cancel)
    }

    fn hash_file(
        &self,
        path: &std::path::Path,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<String, String>> {
        *self.last_hash_cancel.lock().expect("锁") = Some(Arc::clone(&cancel));
        let gate = self.hash_gate.lock().expect("锁").take();
        if gate.is_none() {
            return self.inner.hash_file(path, cancel);
        }
        let inner = self.inner;
        let path = path.to_path_buf();
        gated_handle(gate, move || wait_io(inner.hash_file(&path, cancel)))
    }

    fn finish_scan(
        &self,
        accumulator: ScanAccumulator,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<SegmentIndex, SegmentError>> {
        let gate = self.scan_gate.lock().expect("锁").take();
        let inner = self.inner;
        gated_handle(gate, move || {
            wait_io(inner.finish_scan(accumulator, cancel))
        })
    }

    fn finish_validate(
        &self,
        accumulator: ValidateAccumulator,
        frames: u64,
        index: SegmentIndex,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<String, SegmentError>> {
        let gate = self.validate_gate.lock().expect("锁").take();
        let inner = self.inner;
        gated_handle(gate, move || {
            wait_io(inner.finish_validate(accumulator, frames, index, cancel))
        })
    }
}

fn gate_pair() -> (Gate, Receiver<()>, Sender<()>) {
    let (entered_tx, entered_rx) = unbounded();
    let (release_tx, release_rx) = unbounded();
    (
        Gate {
            entered_tx,
            release_rx,
        },
        entered_rx,
        release_tx,
    )
}

#[test]
fn segment_hash_io_blocks_fake_io_but_engine_processes_stop() {
    let dir = TempDir::new("segment-hash-block");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.flag("fail_merge");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let preset = segment_preset(1, 0);
    let gated = Arc::new(GatedSegmentIo::new());
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.feature_programs =
            FeatureProgramsTable::all_same(tools.ffmpeg.clone(), tools.ffprobe.clone());
        config.segment_io = gated.clone();
    });
    add_segment_task(
        &command_tx,
        "哈希阻塞",
        &input,
        output.clone(),
        preset,
        true,
    );
    // 第一轮：合并失败 → 保留两段 + 索引 + 清单（均校验成功）。
    let first = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
    let id = first[0].id.clone();
    let folder = checkpoint_dirs(dir.path())
        .into_iter()
        .next()
        .expect("第一轮应保留检查点目录");
    let index_before = fs::read(folder.join("index.json")).expect("读取索引");
    assert_eq!(
        index_before.iter().filter(|byte| **byte == b'"').count() % 2,
        0
    );
    tools.unflag("fail_merge");
    tools.clear_calls();
    tools.clear_run_state();
    command_tx
        .send(QueueCommand::Reset(vec![id.clone()]))
        .expect("发送 Reset");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });

    // 第二轮：复用哈希被假 IO 阻塞。
    let (gate, entered_rx, release_tx) = gate_pair();
    gated.set_hash_gate(gate);
    command_tx
        .send(QueueCommand::Start(vec![id.clone()]))
        .expect("发送 Start");
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("复用哈希应进入假 IO 阻塞门");

    // 后台哈希阻塞期间引擎仍处理命令/事件（RequestSnapshot 立即得到快照）。
    command_tx
        .send(QueueCommand::RequestSnapshot)
        .expect("发送 RequestSnapshot");
    collector.wait_event(Duration::from_secs(2), |event| {
        matches!(event, QueueEvent::Snapshot(_))
    });

    // 阻塞期间停止：立即完成，不等待后台 IO，不清理检查点。
    let stop_started = Instant::now();
    command_tx
        .send(QueueCommand::Stop(vec![id.clone()]))
        .expect("发送 Stop");
    let stopped = collector.wait_snapshot(Duration::from_secs(3), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Stopped
    });
    assert_eq!(stopped[0].state, TaskState::Stopped);
    assert!(
        stop_started.elapsed() < Duration::from_secs(2),
        "后台哈希阻塞时停止不得等待哈希完成"
    );
    assert!(
        tools.encode_calls().is_empty() && tools.merge_calls().is_empty(),
        "哈希未完成前不得推进编码/合并"
    );

    // 放行已取消的后台哈希：结果必须被丢弃，不推进、不清理、不改索引。
    release_tx.send(()).expect("放行哈希门");
    collector.recv_for(Duration::from_millis(400));
    assert!(
        tools.encode_calls().is_empty() && tools.merge_calls().is_empty(),
        "停止后到达的哈希结果必须丢弃"
    );
    assert_eq!(
        fs::read(folder.join("index.json")).expect("读取索引"),
        index_before,
        "停止/取消后索引不得被改写"
    );
    assert!(folder.join("000000.mp4").is_file());
    assert!(folder.join("000001.mp4").is_file());
    assert!(folder.join("video.ffconcat").is_file());
    assert!(!output.exists(), "停止后不得产生输出");
    let log = collector.log_text(&id);
    assert!(
        log.contains("已停止，保留已校验的分段"),
        "停止保留日志：{log}"
    );
    assert!(
        !log.contains("复用检查点"),
        "取消后的哈希结果不得产生复用日志：{log}"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_scan_validate_async_results_discarded_after_cancel() {
    // 场景 1：扫描解析（finish_scan）阻塞时停止 → 结果丢弃、不建目录/索引/编码。
    {
        let dir = TempDir::new("segment-cancel-scan");
        let data = DataPaths::from_root(dir.path());
        let tools = FakeSegmentTools::new(dir.path());
        let input = dir.path().join("input.mp4");
        fs::write(&input, b"source").expect("写入输入");
        let output = dir.path().join("out.mp4");
        let gated = Arc::new(GatedSegmentIo::new());
        let (gate, entered_rx, release_tx) = gate_pair();
        gated.set_scan_gate(gate);
        let planner = Arc::new(FixedPlanner::new(Vec::new()));
        let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
            config.feature_programs =
                FeatureProgramsTable::all_same(tools.ffmpeg.clone(), tools.ffprobe.clone());
            config.segment_io = gated.clone();
        });
        add_segment_task(
            &command_tx,
            "取消扫描",
            &input,
            output.clone(),
            segment_preset(1, 0),
            true,
        );
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("finish_scan 应进入阻塞门");
        assert!(
            checkpoint_dirs(dir.path()).is_empty(),
            "扫描解析未完成前不得创建检查点目录"
        );
        command_tx
            .send(QueueCommand::Stop(vec![
                collector
                    .wait_snapshot(Duration::from_secs(2), |summaries| summaries.len() == 1)
                    .first()
                    .expect("任务摘要")
                    .id
                    .clone(),
            ]))
            .expect("发送 Stop");
        let stopped = wait_task_state(&mut collector, Duration::from_secs(3), TaskState::Stopped);
        let id = stopped[0].id.clone();
        release_tx.send(()).expect("放行扫描门");
        collector.recv_for(Duration::from_millis(400));
        assert!(
            checkpoint_dirs(dir.path()).is_empty(),
            "扫描解析结果被取消后不得创建检查点目录/索引"
        );
        assert!(
            tools.encode_calls().is_empty() && tools.merge_calls().is_empty(),
            "取消后不得继续编码/合并"
        );
        assert_eq!(tools.scan_calls().len(), 1);
        let log = collector.log_text(&id);
        assert!(
            log.contains("已停止，保留已校验的分段"),
            "停止保留日志：{log}"
        );
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
    }

    // 场景 2：校验解析（finish_validate）阻塞时停止 → 结果丢弃、不移动临时段、不更新索引。
    {
        let dir = TempDir::new("segment-cancel-validate");
        let data = DataPaths::from_root(dir.path());
        let tools = FakeSegmentTools::new(dir.path());
        let input = dir.path().join("input.mp4");
        fs::write(&input, b"source").expect("写入输入");
        let output = dir.path().join("out.mp4");
        let gated = Arc::new(GatedSegmentIo::new());
        let (gate, entered_rx, release_tx) = gate_pair();
        gated.set_validate_gate(gate);
        let planner = Arc::new(FixedPlanner::new(Vec::new()));
        let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
            config.feature_programs =
                FeatureProgramsTable::all_same(tools.ffmpeg.clone(), tools.ffprobe.clone());
            config.segment_io = gated.clone();
        });
        add_segment_task(
            &command_tx,
            "取消校验",
            &input,
            output.clone(),
            segment_preset(1, 0),
            true,
        );
        let running = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Running
        });
        let id = running[0].id.clone();
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("finish_validate 应进入阻塞门");
        let folder = checkpoint_dirs(dir.path())
            .into_iter()
            .next()
            .expect("编码前应创建检查点目录");
        assert!(folder.join("writing.mp4").is_file(), "校验期间临时段应保留");
        assert!(
            !folder.join("000000.mp4").exists(),
            "校验未完成不得移动正式段"
        );
        command_tx
            .send(QueueCommand::Stop(vec![id.clone()]))
            .expect("发送 Stop");
        wait_task_state(&mut collector, Duration::from_secs(3), TaskState::Stopped);
        release_tx.send(()).expect("放行校验门");
        collector.recv_for(Duration::from_millis(400));
        assert!(
            !folder.join("000000.mp4").exists(),
            "取消后的校验结果不得移动分段"
        );
        let index: SegmentIndex =
            serde_json::from_slice(&fs::read(folder.join("index.json")).expect("读取索引"))
                .expect("索引应保持有效 JSON");
        assert!(index.checksums.is_empty(), "取消后的校验结果不得写入校验和");
        assert!(
            index.codec_header.is_none(),
            "取消后的校验结果不得写入编码头"
        );
        assert!(folder.join("writing.mp4").is_file(), "停止保留临时段");
        assert!(
            tools.merge_calls().is_empty() && !output.exists(),
            "取消后不得合并"
        );
        let log = collector.log_text(&id);
        assert!(
            log.contains("已停止，保留已校验的分段"),
            "停止保留日志：{log}"
        );
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
    }
}

#[test]
fn segment_index_manifest_atomic_write() {
    let dir = TempDir::new("segment-atomic-write");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.write_config("fail_encode_at", "2");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
    add_segment_task(
        &command_tx,
        "原子写",
        &input,
        output.clone(),
        segment_preset(1, 0),
        true,
    );
    let summaries = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
    let id = summaries[0].id.clone();
    let folder = checkpoint_dirs(dir.path())
        .into_iter()
        .next()
        .expect("第 2 段失败后应保留检查点");
    // 第 1 段已校验/移动/哈希/保存索引；第 2 段编码失败 → 索引仍是有效 JSON（仅第 1 段）。
    let index: SegmentIndex =
        serde_json::from_slice(&fs::read(folder.join("index.json")).expect("读取索引"))
            .expect("索引必须是完整有效 JSON（原子替换，不截断）");
    assert_eq!(index.checksums.len(), 1, "只保存已完成校验的第 1 段校验和");
    let checksum = &index.checksums[0];
    assert_eq!(checksum.len(), 64);
    assert!(
        checksum
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase()),
        "校验和应为大写十六进制：{checksum}"
    );
    assert!(index.codec_header.is_some(), "校验成功应写入编码头");
    assert!(folder.join("000000.mp4").is_file());
    assert!(!folder.join("000001.mp4").exists());
    assert!(
        !folder.join("index.json.tmp").exists(),
        "不得残留索引临时文件"
    );
    assert!(
        !folder.join("video.ffconcat.tmp").exists(),
        "不得残留清单临时文件"
    );
    assert!(
        !folder.join("video.ffconcat").exists(),
        "未完成全部段不得写清单"
    );
    assert!(!output.exists(), "第 2 段失败不得产生输出");
    let log = collector.log_text(&id);
    assert!(log.contains("失败，退出码 1"), "分段失败日志：{log}");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_stop_exit_during_hash_no_corrupt_index() {
    let dir = TempDir::new("segment-exit-hash");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.flag("fail_merge");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let preset = segment_preset(1, 0);
    let gated = Arc::new(GatedSegmentIo::new());
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.feature_programs =
            FeatureProgramsTable::all_same(tools.ffmpeg.clone(), tools.ffprobe.clone());
        config.segment_io = gated.clone();
    });
    add_segment_task(
        &command_tx,
        "退出哈希",
        &input,
        output.clone(),
        preset,
        true,
    );
    let first = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
    let id = first[0].id.clone();
    let folder = checkpoint_dirs(dir.path())
        .into_iter()
        .next()
        .expect("第一轮应保留检查点");
    let index_before = fs::read(folder.join("index.json")).expect("读取索引");
    tools.unflag("fail_merge");
    tools.clear_calls();
    tools.clear_run_state();
    command_tx
        .send(QueueCommand::Reset(vec![id.clone()]))
        .expect("发送 Reset");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });
    let (gate, entered_rx, release_tx) = gate_pair();
    gated.set_hash_gate(gate);
    command_tx
        .send(QueueCommand::Start(vec![id.clone()]))
        .expect("发送 Start");
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("复用哈希应进入阻塞门");
    // 后台哈希阻塞期间退出（StopRunning）：立即结束，不等哈希；索引保持原样。
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
    assert!(
        gated.last_hash_cancel_set(),
        "退出时必须置取消标志，后台哈希尽快结束"
    );
    assert_eq!(
        fs::read(folder.join("index.json")).expect("读取索引"),
        index_before,
        "退出期间不得破坏/截断索引"
    );
    assert!(folder.join("000000.mp4").is_file());
    assert!(folder.join("000001.mp4").is_file());
    assert!(folder.join("video.ffconcat").is_file());
    assert!(!folder.join("index.json.tmp").exists());
    assert!(!output.exists(), "退出不得产生输出");
    release_tx.send(()).expect("放行哈希门");
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        fs::read(folder.join("index.json")).expect("读取索引"),
        index_before,
        "放行已取消的后台哈希后索引仍不得被改写"
    );
    assert!(!output.exists());
}

// ---------------------------------------------------------------------------
// 恢复/回退/复用/清理/前置组合
// ---------------------------------------------------------------------------

#[test]
fn segment_reuses_validated_segments() {
    let dir = TempDir::new("segment-reuse");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.flag("fail_merge");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
    add_segment_task(
        &command_tx,
        "复用",
        &input,
        output.clone(),
        segment_preset(1, 0),
        true,
    );
    let first = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
    let id = first[0].id.clone();
    tools.unflag("fail_merge");
    tools.clear_calls();
    tools.clear_run_state();
    command_tx
        .send(QueueCommand::Reset(vec![id.clone()]))
        .expect("发送 Reset");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });
    let mark = collector.events.len();
    command_tx
        .send(QueueCommand::Start(vec![id.clone()]))
        .expect("发送 Start");
    let completed = wait_task_state(
        &mut collector,
        Duration::from_secs(20),
        TaskState::Completed,
    );
    assert_eq!(completed[0].progress.percent, 1.0);
    assert_eq!(
        completed[0].step_count, 1,
        "全复用期间无步骤，最终只保留合并步"
    );
    assert_eq!(completed[0].step_display, "合并视频并处理音频");
    assert_eq!(read_text(&output), "merged\n");
    assert!(
        tools.encode_calls().is_empty(),
        "全部段可复用：不得重编码：{:?}",
        tools.encode_calls()
    );
    assert!(
        tools.ffprobe_calls().is_empty(),
        "全部段可复用：不得扫描/校验/探测：{:?}",
        tools.ffprobe_calls()
    );
    assert_eq!(tools.merge_calls().len(), 1, "只执行合并");
    assert!(checkpoint_dirs(dir.path()).is_empty(), "成功后清理检查点");
    let log = collector.log_text_since(&id, mark);
    assert!(
        log.contains("复用检查点 1，已完成 60 帧"),
        "复用日志 1：{log}"
    );
    assert!(
        log.contains("复用检查点 2，已完成 61 帧"),
        "复用日志 2：{log}"
    );
    assert!(!log.contains("视频分段"), "复用段不产生编码步骤：{log}");
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_hash_mismatch_reencodes_from_segment() {
    let dir = TempDir::new("segment-hash-mismatch");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.flag("fail_merge");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
    add_segment_task(
        &command_tx,
        "哈希不符",
        &input,
        output.clone(),
        segment_preset(1, 0),
        true,
    );
    let first = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
    let id = first[0].id.clone();
    let folder = checkpoint_dirs(dir.path())
        .into_iter()
        .next()
        .expect("检查点目录");
    // 篡改第 2 段（段 1）→ 哈希不符；第 1 段（段 0）仍有效可复用。
    fs::write(folder.join("000001.mp4"), b"tampered frames=1\n").expect("篡改第 2 段");
    tools.unflag("fail_merge");
    tools.clear_calls();
    tools.clear_run_state();
    command_tx
        .send(QueueCommand::Reset(vec![id.clone()]))
        .expect("发送 Reset");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });
    command_tx
        .send(QueueCommand::Start(vec![id.clone()]))
        .expect("发送 Start");
    let completed = wait_task_state(
        &mut collector,
        Duration::from_secs(20),
        TaskState::Completed,
    );
    assert_eq!(completed[0].progress.percent, 1.0);
    assert_eq!(read_text(&output), "merged\n");
    assert_eq!(
        tools.encode_calls().len(),
        1,
        "只应重编码哈希不符的第 2 段：{:?}",
        tools.encode_calls()
    );
    assert_eq!(
        tools.validate_calls().len(),
        1,
        "只应校验重编码的段：{:?}",
        tools.validate_calls()
    );
    assert!(tools.scan_calls().is_empty(), "不应重扫原片");
    assert_eq!(tools.merge_calls().len(), 1);
    assert!(checkpoint_dirs(dir.path()).is_empty());
    let log = collector.log_text(&id);
    assert!(
        log.contains("复用检查点 1，已完成 60 帧"),
        "复用日志：{log}"
    );
    assert!(
        !log.contains("复用检查点 2"),
        "哈希不符不得复用第 2 段：{log}"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_missing_or_corrupt_index_rescans() {
    // 子场景 1：索引缺失 → min=0 直接重扫（不探测）。
    {
        let dir = TempDir::new("segment-index-missing");
        let data = DataPaths::from_root(dir.path());
        let tools = FakeSegmentTools::new(dir.path());
        tools.flag("fail_merge");
        let input = dir.path().join("input.mp4");
        fs::write(&input, b"source").expect("写入输入");
        let output = dir.path().join("out.mp4");
        let planner = Arc::new(FixedPlanner::new(Vec::new()));
        let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
        add_segment_task(
            &command_tx,
            "索引缺失",
            &input,
            output.clone(),
            segment_preset(1, 0),
            true,
        );
        let first = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
        let id = first[0].id.clone();
        let folder = checkpoint_dirs(dir.path())
            .into_iter()
            .next()
            .expect("检查点目录");
        fs::remove_file(folder.join("index.json")).expect("删除索引");
        tools.unflag("fail_merge");
        tools.clear_calls();
        tools.clear_run_state();
        command_tx
            .send(QueueCommand::Reset(vec![id.clone()]))
            .expect("发送 Reset");
        collector.wait_snapshot(Duration::from_secs(5), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Pending
        });
        command_tx
            .send(QueueCommand::Start(vec![id.clone()]))
            .expect("发送 Start");
        wait_task_state(
            &mut collector,
            Duration::from_secs(20),
            TaskState::Completed,
        );
        assert_eq!(tools.scan_calls().len(), 1, "索引缺失应重扫原片");
        assert_eq!(tools.duration_calls().len(), 0, "min=0 不探测");
        assert_eq!(
            tools.encode_calls().len(),
            2,
            "旧段无校验信息必须全部重编码"
        );
        assert_eq!(tools.merge_calls().len(), 1);
        assert_eq!(read_text(&output), "merged\n");
        assert!(checkpoint_dirs(dir.path()).is_empty());
    }

    // 子场景 2：索引 JSON 损坏 → 记录语义并重扫（保留旧文件直到覆盖/清理）。
    {
        let dir = TempDir::new("segment-index-corrupt");
        let data = DataPaths::from_root(dir.path());
        let tools = FakeSegmentTools::new(dir.path());
        tools.flag("fail_merge");
        let input = dir.path().join("input.mp4");
        fs::write(&input, b"source").expect("写入输入");
        let output = dir.path().join("out.mp4");
        let planner = Arc::new(FixedPlanner::new(Vec::new()));
        let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
        add_segment_task(
            &command_tx,
            "索引损坏",
            &input,
            output.clone(),
            segment_preset(1, 0),
            true,
        );
        let first = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
        let id = first[0].id.clone();
        let folder = checkpoint_dirs(dir.path())
            .into_iter()
            .next()
            .expect("检查点目录");
        fs::write(folder.join("index.json"), b"{not-json").expect("写坏索引");
        tools.unflag("fail_merge");
        tools.clear_calls();
        tools.clear_run_state();
        command_tx
            .send(QueueCommand::Reset(vec![id.clone()]))
            .expect("发送 Reset");
        collector.wait_snapshot(Duration::from_secs(5), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Pending
        });
        command_tx
            .send(QueueCommand::Start(vec![id.clone()]))
            .expect("发送 Start");
        wait_task_state(
            &mut collector,
            Duration::from_secs(20),
            TaskState::Completed,
        );
        assert_eq!(tools.scan_calls().len(), 1, "索引损坏应重扫");
        assert_eq!(tools.encode_calls().len(), 2);
        assert_eq!(tools.merge_calls().len(), 1);
        let log = collector.log_text(&id);
        assert!(
            log.contains("检查点索引损坏，将重新扫描原片"),
            "损坏重扫日志：{log}"
        );
        assert!(checkpoint_dirs(dir.path()).is_empty());
    }

    // 子场景 3：索引不可复用（校验非空但编码头缺失）→ 记录原因并重扫。
    {
        let dir = TempDir::new("segment-index-unusable");
        let data = DataPaths::from_root(dir.path());
        let tools = FakeSegmentTools::new(dir.path());
        tools.flag("fail_merge");
        let input = dir.path().join("input.mp4");
        fs::write(&input, b"source").expect("写入输入");
        let output = dir.path().join("out.mp4");
        let planner = Arc::new(FixedPlanner::new(Vec::new()));
        let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
        add_segment_task(
            &command_tx,
            "索引不可复用",
            &input,
            output.clone(),
            segment_preset(1, 0),
            true,
        );
        let first = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
        let id = first[0].id.clone();
        let folder = checkpoint_dirs(dir.path())
            .into_iter()
            .next()
            .expect("检查点目录");
        let mut index: SegmentIndex =
            serde_json::from_slice(&fs::read(folder.join("index.json")).expect("读取索引"))
                .expect("解析索引");
        index.codec_header = None;
        fs::write(
            folder.join("index.json"),
            serde_json::to_vec(&index).expect("序列化"),
        )
        .expect("写回不可复用索引");
        tools.unflag("fail_merge");
        tools.clear_calls();
        tools.clear_run_state();
        command_tx
            .send(QueueCommand::Reset(vec![id.clone()]))
            .expect("发送 Reset");
        collector.wait_snapshot(Duration::from_secs(5), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Pending
        });
        command_tx
            .send(QueueCommand::Start(vec![id.clone()]))
            .expect("发送 Start");
        wait_task_state(
            &mut collector,
            Duration::from_secs(20),
            TaskState::Completed,
        );
        assert_eq!(tools.scan_calls().len(), 1, "不可复用索引应重扫");
        assert_eq!(tools.encode_calls().len(), 2);
        assert_eq!(tools.merge_calls().len(), 1);
        let log = collector.log_text(&id);
        assert!(
            log.contains("缺少有效帧率、时长或校验信息，将重新扫描"),
            "不可复用重扫日志：{log}"
        );
        assert!(checkpoint_dirs(dir.path()).is_empty());
    }
}

#[test]
fn segment_codec_header_mismatch_fails_preserving_checkpoint() {
    let dir = TempDir::new("segment-header-mismatch");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.flag("fail_merge");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
    add_segment_task(
        &command_tx,
        "编码头不一致",
        &input,
        output.clone(),
        segment_preset(1, 0),
        true,
    );
    let first = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
    let id = first[0].id.clone();
    let folder = checkpoint_dirs(dir.path())
        .into_iter()
        .next()
        .expect("检查点目录");
    // 预置索引编码头与假校验输出不一致；篡改第 2 段使其被重编码并重新校验。
    let mut index: SegmentIndex =
        serde_json::from_slice(&fs::read(folder.join("index.json")).expect("读取索引"))
            .expect("解析索引");
    index.codec_header = Some("extradata_hash=sha256:deadbeef".to_owned());
    fs::write(
        folder.join("index.json"),
        serde_json::to_vec(&index).expect("序列化"),
    )
    .expect("写回索引");
    fs::write(folder.join("000001.mp4"), b"tampered frames=1\n").expect("篡改第 2 段");
    tools.unflag("fail_merge");
    tools.clear_calls();
    tools.clear_run_state();
    command_tx
        .send(QueueCommand::Reset(vec![id.clone()]))
        .expect("发送 Reset");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });
    let mark = collector.events.len();
    command_tx
        .send(QueueCommand::Start(vec![id.clone()]))
        .expect("发送 Start");
    let failed = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
    assert!(failed[0].failure.is_none(), "校验失败不弹普通失败弹窗");
    assert_eq!(tools.encode_calls().len(), 1, "仅重编码第 2 段");
    assert_eq!(
        tools.validate_calls().len(),
        1,
        "第 2 段校验检测到编码头不一致"
    );
    assert!(tools.merge_calls().is_empty(), "编码头不一致不得合并");
    assert!(!output.exists());
    assert!(!folder.join("000001.mp4").exists() || folder.join("000001.mp4").is_file());
    assert!(
        read_text(&folder.join("000001.mp4")) == "tampered frames=1\n",
        "失败保留现场：旧段文件不动"
    );
    assert!(
        folder.join("writing.mp4").is_file(),
        "校验失败保留临时 writing.mp4（不移动）"
    );
    let index_after: SegmentIndex =
        serde_json::from_slice(&fs::read(folder.join("index.json")).expect("读取索引"))
            .expect("索引仍有效");
    assert_eq!(
        index_after.codec_header.as_deref(),
        Some("extradata_hash=sha256:deadbeef")
    );
    assert_eq!(index_after.checksums.len(), 2, "失败不保存被截断的索引");
    let log = collector.log_text_since(&id, mark);
    assert!(log.contains("分段校验失败"), "校验失败日志：{log}");
    assert!(log.contains("编码头"), "校验失败原因：{log}");
    assert!(
        !log.contains("关键日志："),
        "分段准备失败不写关键日志行：{log}"
    );
    assert!(
        !log.contains("处理建议："),
        "分段准备失败不写处理建议行：{log}"
    );
    assert!(
        !log.contains("无法清理分段缓存"),
        "失败不执行成功清理：{log}"
    );
    assert!(
        !log.contains("报废 MP4"),
        "分段准备失败不触发输出清理：{log}"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_resume_stop_pause_detach() {
    // 场景 A：编码中暂停/恢复/停止 → 保留检查点；重置后重跑完成（无已校验段可复用）。
    {
        let dir = TempDir::new("segment-pause-stop");
        let data = DataPaths::from_root(dir.path());
        let tools = FakeSegmentTools::new(dir.path());
        tools.write_config("ffmpeg_slow", "0.4");
        let input = dir.path().join("input.mp4");
        fs::write(&input, b"source").expect("写入输入");
        let output = dir.path().join("out.mp4");
        let planner = Arc::new(FixedPlanner::new(Vec::new()));
        let (command_tx, mut collector, runner) = start_segment_engine(planner, &data, &tools);
        add_segment_task(
            &command_tx,
            "暂停停止",
            &input,
            output.clone(),
            segment_preset(1, 0),
            true,
        );
        let running = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Running
        });
        let id = running[0].id.clone();
        assert!(
            wait_until(Duration::from_secs(5), || {
                tools.dir.join("ffmpeg_started").is_file()
            }),
            "等待分段编码子进程启动"
        );
        command_tx
            .send(QueueCommand::Pause(vec![id.clone()]))
            .expect("发送 Pause");
        collector.wait_snapshot(Duration::from_secs(5), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Paused
        });
        assert!(runner.suspend_count() >= 1, "暂停应调用子进程挂起");
        command_tx
            .send(QueueCommand::Resume(vec![id.clone()]))
            .expect("发送 Resume");
        collector.wait_snapshot(Duration::from_secs(5), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Running
        });
        assert!(runner.resume_count() >= 1, "恢复应调用子进程继续");
        command_tx
            .send(QueueCommand::Stop(vec![id.clone()]))
            .expect("发送 Stop");
        let stopped = wait_task_state(&mut collector, Duration::from_secs(5), TaskState::Stopped);
        assert_eq!(stopped[0].state, TaskState::Stopped);
        let folders = checkpoint_dirs(dir.path());
        assert_eq!(folders.len(), 1, "停止必须保留检查点目录");
        assert!(folders[0].join("index.json").is_file(), "停止保留索引");
        assert!(!output.exists(), "停止不得产生输出");
        let log = collector.log_text(&id);
        assert!(
            log.contains("已停止，保留已校验的分段"),
            "停止保留日志：{log}"
        );
        assert!(
            !log.contains("无法清理分段缓存"),
            "停止不执行成功清理：{log}"
        );
        assert!(!log.contains("报废 MP4"), "编码停止不触发输出清理：{log}");

        // 重置后重跑（慢速关闭）：从第 0 段重新编码并成功完成，成功清理。
        tools.unflag("ffmpeg_slow");
        tools.clear_calls();
        tools.clear_run_state();
        command_tx
            .send(QueueCommand::Reset(vec![id.clone()]))
            .expect("发送 Reset");
        collector.wait_snapshot(Duration::from_secs(5), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Pending
        });
        command_tx
            .send(QueueCommand::Start(vec![id.clone()]))
            .expect("发送 Start");
        let completed = wait_task_state(
            &mut collector,
            Duration::from_secs(20),
            TaskState::Completed,
        );
        assert_eq!(completed[0].progress.percent, 1.0);
        assert_eq!(read_text(&output), "merged\n");
        assert_eq!(
            tools.encode_calls().len(),
            2,
            "中断的段未校验，须重新编码两段"
        );
        assert_eq!(tools.merge_calls().len(), 1);
        assert!(checkpoint_dirs(dir.path()).is_empty());
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
    }

    // 场景 B：编码中 Detach → 不杀进程、不清理检查点、退出后状态保持 Running。
    {
        let dir = TempDir::new("segment-detach");
        let data = DataPaths::from_root(dir.path());
        let tools = FakeSegmentTools::new(dir.path());
        tools.write_config("ffmpeg_slow", "0.4");
        let input = dir.path().join("input.mp4");
        fs::write(&input, b"source").expect("写入输入");
        let output = dir.path().join("out.mp4");
        let planner = Arc::new(FixedPlanner::new(Vec::new()));
        let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
        add_segment_task(
            &command_tx,
            "断开",
            &input,
            output.clone(),
            segment_preset(1, 0),
            true,
        );
        let running = collector.wait_snapshot(Duration::from_secs(10), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Running
        });
        let id = running[0].id.clone();
        assert!(
            wait_until(Duration::from_secs(5), || {
                tools.dir.join("ffmpeg_started").is_file()
            }),
            "等待分段编码子进程启动"
        );
        command_tx.send(QueueCommand::Detach).expect("发送 Detach");
        collector.wait_finished(Duration::from_secs(5));
        let folders = checkpoint_dirs(dir.path());
        assert_eq!(folders.len(), 1, "Detach 不得清理检查点目录");
        assert!(folders[0].join("index.json").is_file());
        assert!(
            !folders[0].join("000000.mp4").exists(),
            "编码中段未校验不得成为正式段"
        );
        assert!(!output.exists());
        let log = collector.log_text(&id);
        assert!(
            !log.contains("无法清理分段缓存"),
            "Detach 不执行成功清理：{log}"
        );
        let snapshot = collector
            .events
            .iter()
            .rev()
            .find_map(|event| match event {
                QueueEvent::Snapshot(summaries) => Some(summaries.clone()),
                _ => None,
            })
            .expect("退出前快照");
        assert_eq!(
            snapshot[0].state,
            TaskState::Running,
            "Detach 保留运行中状态（下次恢复为断开/已停止）"
        );
        // 让被断开的假子进程自行结束（不杀进程）。
        std::thread::sleep(Duration::from_millis(600));
    }
}

#[test]
fn segment_two_tasks_same_input_different_ids_do_not_reuse() {
    let dir = TempDir::new("segment-two-tasks");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.flag("fail_merge");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    // 并发上限 2，让同输入/同预设的两任务使用不同 ID 的独立检查点目录。
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 1, |config| {
        config.feature_programs =
            FeatureProgramsTable::all_same(tools.ffmpeg.clone(), tools.ffprobe.clone());
    });
    add_segment_task(
        &command_tx,
        "同输入 A",
        &input,
        dir.path().join("out-a.mp4"),
        segment_preset(1, 0),
        true,
    );
    add_segment_task(
        &command_tx,
        "同输入 B",
        &input,
        dir.path().join("out-b.mp4"),
        segment_preset(1, 0),
        true,
    );
    let summaries = collector.wait_snapshot(Duration::from_secs(30), |summaries| {
        summaries.len() == 2 && summaries.iter().all(|s| s.state == TaskState::Error)
    });
    assert_ne!(summaries[0].id, summaries[1].id);
    let folders = checkpoint_dirs(dir.path());
    assert_eq!(folders.len(), 2, "不同任务 ID 必须使用不同检查点目录");
    assert_ne!(folders[0].file_name(), folders[1].file_name());
    for folder in &folders {
        assert!(folder.join("000000.mp4").is_file());
        assert!(folder.join("000001.mp4").is_file());
        assert!(folder.join("index.json").is_file());
    }
    assert_eq!(
        tools.encode_calls().len(),
        4,
        "两任务各编码两段（不跨任务复用）"
    );
    assert_eq!(tools.merge_calls().len(), 2, "两任务各自合并（均失败）");
    for summary in &summaries {
        let log = collector.log_text(&summary.id);
        assert!(
            !log.contains("复用检查点"),
            "同输入不同 ID 不得复用对方段：{log}"
        );
    }
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_precheck_requires_primary_local_input_and_distinct_output() {
    let dir = TempDir::new("segment-precheck-combo");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let input_dir = dir.path().join("input-dir");
    fs::create_dir_all(&input_dir).expect("创建输入目录");
    let preset = segment_preset(1, 0);
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);

    let wait_named_error = |collector: &mut EventCollector, name: &str| -> TaskSummary {
        collector
            .wait_snapshot(Duration::from_secs(10), |summaries| {
                summaries
                    .iter()
                    .any(|summary| summary.name == name && summary.state == TaskState::Error)
            })
            .into_iter()
            .find(|summary| summary.name == name)
            .expect("目标任务摘要")
    };

    // 1) 输入文件不存在。
    add_segment_task(
        &command_tx,
        "输入缺失",
        &dir.path().join("missing.mp4"),
        dir.path().join("out-missing.mp4"),
        preset.clone(),
        true,
    );
    let summary = wait_named_error(&mut collector, "输入缺失");
    let log = collector.log_text(&summary.id);
    assert!(
        log.contains("分段编码仅适用于本地文件的标准编码任务"),
        "缺失输入语义：{log}"
    );
    assert!(summary.failure.is_none());

    // 2) 输入是目录。
    add_segment_task(
        &command_tx,
        "输入目录",
        &input_dir,
        dir.path().join("out-dir.mp4"),
        preset.clone(),
        true,
    );
    let summary = wait_named_error(&mut collector, "输入目录");
    let log = collector.log_text(&summary.id);
    assert!(
        log.contains("分段编码仅适用于本地文件的标准编码任务"),
        "目录输入语义：{log}"
    );

    // 3) 输出 == 输入：分段专属语义，不得覆盖原片。
    add_segment_task(
        &command_tx,
        "覆盖原片",
        &input,
        input.clone(),
        preset.clone(),
        true,
    );
    let summary = wait_named_error(&mut collector, "覆盖原片");
    let log = collector.log_text(&summary.id);
    assert!(
        log.contains("分段输出不能覆盖原片"),
        "输出==输入语义：{log}"
    );
    assert_eq!(read_text(&input), "source", "原片不得被改写");

    // 4) 输出为空（常规输出模式无法计算）→ 既有“未指定输出文件或输出容器”语义。
    add_segment_task(
        &command_tx,
        "输出为空",
        &input,
        PathBuf::new(),
        preset.clone(),
        true,
    );
    let summary = wait_named_error(&mut collector, "输出为空");
    let log = collector.log_text(&summary.id);
    assert!(
        log.contains("未指定输出文件或输出容器，无法开始任务"),
        "空输出语义：{log}"
    );

    // 5) 功能非主要编码任务（恢复任务绕过加入校验，启动时必须再次校验）。
    let mut other = Task::new_preset(input.clone(), preset.clone());
    other.name = "非主要功能".to_owned();
    other.output = dir.path().join("out-feature.mp4");
    other.ffmpeg_feature = FfmpegFeature::Concat;
    let other_id = other.id.clone();
    command_tx
        .send(QueueCommand::RestoreTasks(vec![other]))
        .expect("发送 RestoreTasks");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries
            .iter()
            .any(|summary| summary.id == other_id && summary.name == "非主要功能")
    });
    command_tx
        .send(QueueCommand::Start(vec![other_id.clone()]))
        .expect("发送 Start");
    let summary = wait_named_error(&mut collector, "非主要功能");
    let log = collector.log_text(&summary.id);
    assert!(
        log.contains("分段编码仅适用于本地文件的标准编码任务"),
        "非主要功能语义：{log}"
    );
    assert!(summary.failure.is_none(), "启动前置失败不产生失败摘要");

    // 所有前置失败：0 进程、0 检查点目录、0 输出。
    assert!(tools.ffmpeg_calls().is_empty(), "不得启动 ffmpeg");
    assert!(tools.ffprobe_calls().is_empty(), "不得启动 ffprobe");
    assert!(checkpoint_dirs(dir.path()).is_empty(), "不得创建检查点目录");
    for name in ["out-missing.mp4", "out-dir.mp4", "out-feature.mp4"] {
        assert!(!dir.path().join(name).exists(), "不得写出 {name}");
    }
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}

#[test]
fn segment_min_duration_fallback_from_scan_and_index() {
    // 子场景 1：时长探测无数值（0）→ 继续扫描；扫描时长低于要求 → 回退普通编码。
    {
        let dir = TempDir::new("segment-fallback-scan");
        let data = DataPaths::from_root(dir.path());
        let tools = FakeSegmentTools::new(dir.path());
        tools.write_config("duration.txt", "0\n");
        tools.set_scan(30, 30.0);
        let input = dir.path().join("short.mp4");
        fs::write(&input, b"source").expect("写入输入");
        let output = dir.path().join("out.mp4");
        let script = format!("printf 'normal\\n' > '{}'", output.display());
        let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
            CommandStage::NormalSingle,
            &script,
        )]));
        let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
        add_segment_task(
            &command_tx,
            "扫描短片回退",
            &input,
            output.clone(),
            segment_preset(1, 10),
            true,
        );
        let summaries = wait_task_state(
            &mut collector,
            Duration::from_secs(15),
            TaskState::Completed,
        );
        let id = summaries[0].id.clone();
        assert_eq!(read_text(&output), "normal\n");
        assert_eq!(tools.duration_calls().len(), 1, "min>0 先做时长探测");
        assert_eq!(tools.scan_calls().len(), 1, "探测无数值后继续扫描");
        assert!(tools.encode_calls().is_empty(), "短片不得进入分段编码");
        assert!(
            checkpoint_dirs(dir.path()).is_empty(),
            "回退不得创建/保留检查点目录"
        );
        assert!(
            tools
                .ffprobe_calls()
                .iter()
                .all(|line| !line.contains("show_data_hash"))
        );
        let log = collector.log_text(&id);
        assert!(
            log.contains("未达到分段时长要求，改用普通编码"),
            "回退日志：{log}"
        );
        assert!(!log.contains("视频分段"), "不得编码分段：{log}");
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
    }

    // 子场景 2：预置可复用短片索引 → 直接回退（不再探测/扫描，不删除既有目录）。
    {
        let dir = TempDir::new("segment-fallback-index");
        let data = DataPaths::from_root(dir.path());
        let tools = FakeSegmentTools::new(dir.path());
        tools.write_config("duration.txt", "30.0\n");
        let input = dir.path().join("short.mp4");
        fs::write(&input, b"source").expect("写入输入");
        let output = dir.path().join("out.mp4");
        let preset = segment_preset(1, 10);
        let script = format!("printf 'normal\\n' > '{}'", output.display());
        let planner = Arc::new(FixedPlanner::new(vec![sh_stage(
            CommandStage::NormalSingle,
            &script,
        )]));
        let (command_tx, mut collector, _runner) = start_segment_engine(planner, &data, &tools);
        add_segment_task(
            &command_tx,
            "预置短片索引",
            &input,
            output.clone(),
            preset.clone(),
            false,
        );
        let pending = collector.wait_snapshot(Duration::from_secs(5), |summaries| {
            summaries.len() == 1 && summaries[0].state == TaskState::Pending
        });
        let id = pending[0].id.clone();
        let folder = segment_checkpoint_dir(&id, &input, &preset, &tools.ffmpeg, &output);
        fs::create_dir_all(&folder).expect("预建检查点目录");
        let index = SegmentIndex {
            numerator: 1,
            denominator: 1,
            total_frames: 30,
            duration_seconds: 30.0,
            codec_header: None,
            checksums: Vec::new(),
        };
        fs::write(
            folder.join("index.json"),
            serde_json::to_vec(&index).expect("序列化"),
        )
        .expect("写预置短片索引");
        let mark = collector.events.len();
        command_tx
            .send(QueueCommand::Start(vec![id.clone()]))
            .expect("发送 Start");
        let summaries = wait_task_state(
            &mut collector,
            Duration::from_secs(15),
            TaskState::Completed,
        );
        assert_eq!(summaries[0].progress.percent, 1.0);
        assert_eq!(read_text(&output), "normal\n");
        assert_eq!(tools.duration_calls().len(), 0, "已有可复用索引不得再探测");
        assert_eq!(tools.scan_calls().len(), 0, "已有可复用索引不得再扫描");
        assert!(tools.ffmpeg_calls().is_empty(), "不得进入分段编码/合并");
        assert!(folder.is_dir(), "回退不得删除既有检查点目录");
        assert!(folder.join("index.json").is_file(), "回退不得清理既有索引");
        let log = collector.log_text_since(&id, mark);
        assert!(
            log.contains("未达到分段时长要求，改用普通编码"),
            "回退日志：{log}"
        );
        assert!(!log.contains("视频分段"), "不得编码分段：{log}");
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
    }
}

#[test]
fn segment_merge_failure_preserves_preexisting_or_non_mp4_output() {
    // 子场景 A：合并阶段开始前已存在的 .mp4 → 失败不得删除（预存输出永远不删）。
    {
        let dir = TempDir::new("segment-merge-preexisting");
        let data = DataPaths::from_root(dir.path());
        let tools = FakeSegmentTools::new(dir.path());
        tools.flag("fail_merge");
        tools.flag("fail_merge_no_write");
        let input = dir.path().join("input.mp4");
        fs::write(&input, b"source").expect("写入输入");
        let output = dir.path().join("out.mp4");
        fs::write(&output, b"preexisting").expect("预存输出");
        let planner = Arc::new(FixedPlanner::new(Vec::new()));
        let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
            config.failed_output_delete = FailedOutputDelete::Permanently;
            config.feature_programs =
                FeatureProgramsTable::all_same(tools.ffmpeg.clone(), tools.ffprobe.clone());
        });
        add_segment_task(
            &command_tx,
            "预存输出",
            &input,
            output.clone(),
            segment_preset(1, 0),
            true,
        );
        let failed = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
        let id = failed[0].id.clone();
        assert_eq!(read_text(&output), "preexisting", "预存输出不得删除/改写");
        assert!(matches!(
            failed[0].failure,
            Some(TaskFailureSummary::StageExit { .. })
        ));
        assert_eq!(checkpoint_dirs(dir.path()).len(), 1, "合并失败保留检查点");
        let log = collector.log_text(&id);
        assert!(
            log.contains("阶段 合并视频并处理音频 退出码 1"),
            "普通失败路径：{log}"
        );
        assert!(
            !log.contains("报废 MP4 输出文件"),
            "预存输出不进入清理：{log}"
        );
        assert!(
            !log.contains("无法清理分段缓存"),
            "失败不执行成功清理：{log}"
        );
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
    }

    // 子场景 B：非 .mp4 输出 → 合并失败不删除（只处理新建 .mp4）。
    {
        let dir = TempDir::new("segment-merge-nonmp4");
        let data = DataPaths::from_root(dir.path());
        let tools = FakeSegmentTools::new(dir.path());
        tools.flag("fail_merge");
        let input = dir.path().join("input.mp4");
        fs::write(&input, b"source").expect("写入输入");
        let output = dir.path().join("out.mkv");
        let planner = Arc::new(FixedPlanner::new(Vec::new()));
        let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
            config.failed_output_delete = FailedOutputDelete::Permanently;
            config.feature_programs =
                FeatureProgramsTable::all_same(tools.ffmpeg.clone(), tools.ffprobe.clone());
        });
        add_segment_task(
            &command_tx,
            "非 MP4 输出",
            &input,
            output.clone(),
            segment_preset(1, 0),
            true,
        );
        let failed = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
        let id = failed[0].id.clone();
        assert_eq!(read_text(&output), "partial\n", "非 .mp4 输出不得删除");
        assert_eq!(checkpoint_dirs(dir.path()).len(), 1, "合并失败保留检查点");
        let log = collector.log_text(&id);
        assert!(
            !log.contains("报废 MP4 输出文件"),
            "非 .mp4 不进入清理：{log}"
        );
        assert!(log.contains("阶段 合并视频并处理音频 退出码 1"), "{log}");
        command_tx
            .send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown");
        collector.wait_finished(Duration::from_secs(5));
    }
}

#[test]
fn segment_detach_during_hash_keeps_checkpoint() {
    let dir = TempDir::new("segment-detach-hash");
    let data = DataPaths::from_root(dir.path());
    let tools = FakeSegmentTools::new(dir.path());
    tools.flag("fail_merge");
    let input = dir.path().join("input.mp4");
    fs::write(&input, b"source").expect("写入输入");
    let output = dir.path().join("out.mp4");
    let preset = segment_preset(1, 0);
    let gated = Arc::new(GatedSegmentIo::new());
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.feature_programs =
            FeatureProgramsTable::all_same(tools.ffmpeg.clone(), tools.ffprobe.clone());
        config.segment_io = gated.clone();
    });
    add_segment_task(
        &command_tx,
        "断开哈希",
        &input,
        output.clone(),
        preset,
        true,
    );
    let first = wait_task_state(&mut collector, Duration::from_secs(20), TaskState::Error);
    let id = first[0].id.clone();
    let folder = checkpoint_dirs(dir.path())
        .into_iter()
        .next()
        .expect("检查点目录");
    let index_before = fs::read(folder.join("index.json")).expect("读取索引");
    tools.unflag("fail_merge");
    tools.clear_calls();
    tools.clear_run_state();
    command_tx
        .send(QueueCommand::Reset(vec![id.clone()]))
        .expect("发送 Reset");
    collector.wait_snapshot(Duration::from_secs(5), |summaries| {
        summaries.len() == 1 && summaries[0].state == TaskState::Pending
    });
    let (gate, entered_rx, release_tx) = gate_pair();
    gated.set_hash_gate(gate);
    command_tx
        .send(QueueCommand::Start(vec![id.clone()]))
        .expect("发送 Start");
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("复用哈希应进入阻塞门");
    command_tx.send(QueueCommand::Detach).expect("发送 Detach");
    collector.wait_finished(Duration::from_secs(5));
    assert!(
        gated.last_hash_cancel_set(),
        "Detach 时必须置取消标志，后台哈希不得阻塞退出"
    );
    assert_eq!(
        fs::read(folder.join("index.json")).expect("读取索引"),
        index_before,
        "Detach 期间不得破坏/截断索引"
    );
    assert!(folder.join("000000.mp4").is_file());
    assert!(folder.join("000001.mp4").is_file());
    assert!(folder.join("video.ffconcat").is_file());
    assert!(!output.exists());
    release_tx.send(()).expect("放行哈希门");
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(
        fs::read(folder.join("index.json")).expect("读取索引"),
        index_before,
        "放行已取消的后台哈希后索引仍不得被改写"
    );
    assert!(!output.exists());
}

#[test]
#[ignore = "真实 ffmpeg 分段门控入口；设置 FFMPEGFREEUI_RS_REAL_SEGMENT=1 后手动运行"]
fn segment_real_ffmpeg_gated_entry() {
    assert_eq!(
        std::env::var("FFMPEGFREEUI_RS_REAL_SEGMENT").as_deref(),
        Ok("1"),
        "真实 ffmpeg 门控测试需设置 FFMPEGFREEUI_RS_REAL_SEGMENT=1"
    );
    let ffmpeg =
        std::env::var("FFMPEGFREEUI_RS_REAL_FFMPEG").unwrap_or_else(|_| "ffmpeg".to_owned());
    let ffprobe =
        std::env::var("FFMPEGFREEUI_RS_REAL_FFPROBE").unwrap_or_else(|_| "ffprobe".to_owned());
    let dir = TempDir::new("segment-real-ffmpeg");
    let input = dir.path().join("input.mp4");
    let status = std::process::Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=61:size=64x64:rate=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=61",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&input)
        .status()
        .expect("启动真实 ffmpeg 生成测试输入");
    assert!(status.success(), "生成真实测试输入失败");
    let output = dir.path().join("out.mp4");
    let data = DataPaths::from_root(dir.path());
    let planner = Arc::new(FixedPlanner::new(Vec::new()));
    let programs = FeatureProgramsTable::all_same(PathBuf::from(&ffmpeg), PathBuf::from(&ffprobe));
    let (command_tx, mut collector, _runner) = start_engine_with(planner, &data, 0, |config| {
        config.feature_programs = programs;
    });
    add_segment_task(
        &command_tx,
        "真实 ffmpeg 分段",
        &input,
        output.clone(),
        segment_preset(1, 0),
        true,
    );
    let summaries = wait_task_state(
        &mut collector,
        Duration::from_secs(180),
        TaskState::Completed,
    );
    assert_eq!(summaries[0].progress.percent, 1.0);
    assert!(output.is_file(), "真实 ffmpeg 合并应产出输出文件");
    assert!(
        checkpoint_dirs(dir.path()).is_empty(),
        "真实 ffmpeg 成功后不应残留 .3fui-* 检查点目录"
    );
    let folder_names: Vec<String> = fs::read_dir(dir.path())
        .expect("读取输出目录")
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    assert!(
        !folder_names.iter().any(|name| name.ends_with(".tmp")),
        "不得残留临时文件：{folder_names:?}"
    );
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    collector.wait_finished(Duration::from_secs(5));
}
