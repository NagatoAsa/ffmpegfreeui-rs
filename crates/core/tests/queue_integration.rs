#![cfg(unix)]

//! Task 23 真实 ffmpeg 集成测试（默认 `#[ignore]`，由环境变量门控）。
//!
//! 运行方式（Lead 验收）：
//! ```bash
//! FFMPEGFREEUI_RS_TEST_FFMPEG=1 scripts/cargo.sh test -p ffmpegfreeui-rs-core \
//!     --test queue_integration -- --ignored --nocapture
//! ```
//! 可选环境变量：
//! - `FFMPEGFREEUI_RS_TEST_FFMPEG_BIN`（默认 `ffmpeg`）
//! - `FFMPEGFREEUI_RS_TEST_FFPROBE_BIN`（默认 `ffprobe`）
//! - `FFMPEGFREEUI_RS_TEST_VIDEO_ENCODER`（默认 `libsvtav1`；本机 8.1.3 已验证可用）
//!
//! 说明：本用例用**真实 ffprobe + ffmpeg** 跑通引擎的完整阶段循环
//! （ffprobe 获取时长 → 解析时长 → 重建步骤 → 普通单次编码），断言输出文件、
//! 进度事件、任务完成日志与 `Finished` 统计。
//! 计划提供者在测试内直接构造 argv；`core::command::generate_plan`（Task 15）落地后，
//! 生产接线由 platform 的 `PlanProvider` 适配器替换（见 `queue/engine.rs` 模块文档）。

mod common;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use common::{StdRunner, TempDir};
use ffmpegfreeui_rs_core::preset::{CommandStage, PresetV6};
use ffmpegfreeui_rs_core::queue::{
    CommandPlan, EngineConfig, GeneratedStage, PlanProvider, QueueCommand, QueueEngine, QueueEvent,
    TaskState, TaskSummary,
};
use ffmpegfreeui_rs_core::settings::DataPaths;

/// 真实命令计划提供者：ffprobe 获取时长 + 单阶段 ffmpeg 编码。
struct RealCommandPlanner {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    encoder: String,
}

impl PlanProvider for RealCommandPlanner {
    fn plan(
        &self,
        _preset: &PresetV6,
        input: &Path,
        output: &Path,
        media_duration_seconds: Option<f64>,
    ) -> CommandPlan {
        let mut stages = Vec::new();
        if media_duration_seconds.is_none() {
            stages.push(self.probe_duration(input));
        }
        stages.push(self.encode(input, output));
        CommandPlan::new(stages)
    }

    fn probe_duration(&self, input: &Path) -> GeneratedStage {
        let mut stage = GeneratedStage::new(CommandStage::ProbeDuration, "ffprobe 获取时长");
        stage.program = self.ffprobe.clone();
        stage.argv = vec![
            "-v".to_owned(),
            "error".to_owned(),
            "-show_entries".to_owned(),
            "format=duration".to_owned(),
            "-of".to_owned(),
            "default=noprint_wrappers=1:nokey=1".to_owned(),
            input.to_string_lossy().into_owned(),
        ];
        stage.needs_duration = true;
        stage
    }
}

impl RealCommandPlanner {
    fn encode(&self, input: &Path, output: &Path) -> GeneratedStage {
        let mut stage = GeneratedStage::new(CommandStage::NormalSingle, "编码");
        stage.program = self.ffmpeg.clone();
        stage.argv = vec![
            "-hide_banner".to_owned(),
            "-nostdin".to_owned(),
            "-y".to_owned(),
            "-i".to_owned(),
            input.to_string_lossy().into_owned(),
            "-c:v".to_owned(),
            self.encoder.clone(),
            "-c:a".to_owned(),
            "aac".to_owned(),
            "-progress".to_owned(),
            "pipe:1".to_owned(),
            "-nostats".to_owned(),
            output.to_string_lossy().into_owned(),
        ];
        stage
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_owned())
}

/// 环境门控：未设置 `FFMPEGFREEUI_RS_TEST_FFMPEG=1` 时跳过（便于普通 `cargo test` 安全运行）。
fn ffmpeg_gate_enabled() -> bool {
    if std::env::var("FFMPEGFREEUI_RS_TEST_FFMPEG").ok().as_deref() == Some("1") {
        return true;
    }
    eprintln!("跳过真实 ffmpeg 集成测试：设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 后运行 --ignored");
    false
}

#[test]
#[ignore = "需要真实 ffmpeg：FFMPEGFREEUI_RS_TEST_FFMPEG=1 ... -- --ignored"]
fn real_ffmpeg_full_queue_run() {
    if !ffmpeg_gate_enabled() {
        return;
    }
    let ffmpeg = PathBuf::from(env_or("FFMPEGFREEUI_RS_TEST_FFMPEG_BIN", "ffmpeg"));
    let ffprobe = PathBuf::from(env_or("FFMPEGFREEUI_RS_TEST_FFPROBE_BIN", "ffprobe"));
    let encoder = env_or("FFMPEGFREEUI_RS_TEST_VIDEO_ENCODER", "libsvtav1");

    let dir = TempDir::new("real-ffmpeg");
    let data = DataPaths::from_root(dir.path());
    let input = dir.path().join("sample.mkv");
    let output = dir.path().join("out.mkv");

    // 1) 准备测试素材：1 秒 testsrc + sine（用通用 mpeg4/aac，避免依赖被测编码器）。
    let status = std::process::Command::new(&ffmpeg)
        .args([
            "-hide_banner",
            "-nostdin",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=128x72:rate=5:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            "-shortest",
        ])
        .arg(&input)
        .status()
        .expect("启动 ffmpeg 生成测试素材");
    assert!(status.success(), "ffmpeg 生成测试素材失败");
    assert!(input.is_file());

    // 2) 启动引擎（真实 runner + 真实 planner）。
    let runner = Arc::new(StdRunner::new());
    let planner = Arc::new(RealCommandPlanner {
        ffmpeg: ffmpeg.clone(),
        ffprobe: ffprobe.clone(),
        encoder: encoder.clone(),
    });
    let config = EngineConfig::new(runner.clone(), planner, data.clone())
        .with_tick(Duration::from_millis(20))
        .with_programs(ffmpeg.clone(), ffprobe.clone());
    let (command_tx, event_rx) = QueueEngine::start(config);

    command_tx
        .send(QueueCommand::AddPreset {
            name: "真实 ffmpeg 集成".to_owned(),
            input: input.clone(),
            output: output.clone(),
            output_auto_named: false,
            preset: Box::new(PresetV6::default()),
            allow_auto_start: true,
        })
        .expect("发送 AddPreset");

    // 3) 等待任务完成（ffprobe → 重建 → 编码）。
    let mut events = Vec::new();
    let mut last_snapshot: Vec<TaskSummary> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    let mut completed = false;
    while std::time::Instant::now() < deadline {
        match event_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(QueueEvent::Snapshot(summaries)) => {
                last_snapshot = summaries.clone();
                events.push(QueueEvent::Snapshot(summaries));
                if last_snapshot
                    .iter()
                    .any(|task| task.state == TaskState::Completed)
                {
                    completed = true;
                    break;
                }
                if last_snapshot
                    .iter()
                    .any(|task| task.state == TaskState::Error)
                {
                    break;
                }
            }
            Ok(event) => events.push(event),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
        }
    }
    assert!(
        completed,
        "真实 ffmpeg 任务未完成；最后快照：{last_snapshot:?}"
    );
    let summary = &last_snapshot[0];
    assert_eq!(summary.state, TaskState::Completed);
    assert_eq!(summary.progress.percent, 1.0);
    assert_eq!(summary.progress.percent_text, "100%");
    assert_eq!(summary.step_count, 1, "ffprobe 成功后应重建为单编码步骤");

    // 4) 输出文件与大小。
    assert!(output.is_file(), "输出文件应存在");
    let output_size = std::fs::metadata(&output).expect("读取输出大小").len();
    assert!(output_size > 0, "输出文件不应为空");
    assert_eq!(summary.input_size, std::fs::metadata(&input).unwrap().len());

    // 5) 日志与进度事件。
    let log_text = events
        .iter()
        .filter_map(|event| match event {
            QueueEvent::TaskLog { entries, .. } => Some(
                entries
                    .iter()
                    .map(|entry| entry.text.clone())
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        log_text.contains("[ffmpegfreeui-rs] 已获取媒体总时长"),
        "日志缺少 ffprobe 时长解析：{log_text}"
    );
    assert!(
        log_text.contains("[ffmpegfreeui-rs] 任务完成"),
        "日志缺少任务完成"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, QueueEvent::TaskProgress { .. })),
        "应有进度事件"
    );

    // 6) 关闭引擎并检查统计。
    command_tx
        .send(QueueCommand::Shutdown { stop_running: true })
        .expect("发送 Shutdown");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut finished = None;
    while std::time::Instant::now() < deadline {
        if let Ok(QueueEvent::Finished { errors, completed }) =
            event_rx.recv_timeout(Duration::from_millis(100))
        {
            finished = Some((errors, completed));
            break;
        }
    }
    assert_eq!(finished, Some((0, 1)));
}
