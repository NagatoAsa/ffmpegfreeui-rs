#![recursion_limit = "256"]

//! tools-host model tests (native, no wasm):
//!
//! - core tool parameters map to the `/tools/{tool}/run` DTO bodies for all six
//!   tools (`tool_request_dto_maps_core_fields`);
//! - `{kind:"task"}`/`{kind:"run"}` responses map to queue vs run state
//!   (`run_kind_maps_to_task_or_run_state`);
//! - extract progress/completed/failed/cancelled map to `ExtractRunState`
//!   actions (`extract_run_progress_completed_failed_cancelled`);
//! - bitrate terminal numeric results map to `BitrateRunState`; a completed
//!   run without results is an explicit protocol error (no unavailable
//!   fallback): `bitrate_missing_result_is_explicit_error`,
//!   `bitrate_terminal_numeric_results_feed_chart_state`,
//!   `bitrate_cancelled_terminal_applies_stopped_file`;
//! - quality request metrics, SSE notice summaries and failures map to
//!   `QualityRunState` (`quality_run_metrics_and_errors_map`);
//! - cancelling sends `DELETE /tools/runs/{id}` and marks the UI cancelled
//!   (`cancel_calls_delete_and_marks_cancelled`);
//! - missing/invalid capabilities disable tools with a Chinese reason
//!   (`capabilities_missing_disables_and_explains`);
//! - the Web never offers the per-model VMAF check
//!   (`vmaf_model_check_reports_unsupported_on_web`);
//! - the sync probe cache returns a pending marker instead of blocking
//!   (`probe_cache_returns_async_pending_without_blocking`);
//! - probed `MediaInfo` maps to the stream selector display data
//!   (`media_info_maps_to_stream_selector_data`);
//! - extract targets are reconstructed from planned extract commands
//!   (`extract_request_reconstructed_from_commands`);
//! - plan errors block `/run` and warnings are passed through
//!   (`plan_blocks_errors_and_reports_warnings`).

use std::path::PathBuf;

use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::probe::streams::StreamKind;
use ffmpegfreeui_rs_core::tools::ToolProgram;
use ffmpegfreeui_rs_core::tools::bitrate::{
    BitrateAnalysis, BitratePoint, BitratePrecision, BitrateView, MAX_POINTS_PER_FILE,
    MAX_POINTS_PER_RUN,
};
use ffmpegfreeui_rs_core::tools::extract::{ExtractTarget, build_extract_command};
use ffmpegfreeui_rs_core::tools::mux::{MuxDefaults, MuxInput, MuxStreamRef};
use ffmpegfreeui_rs_core::tools::quality::{
    QualityCandidate, QualityCommand, QualityJob, QualityMetric, QualityResult, VmafModel, VmafPool,
};
use ffmpegfreeui_rs_core::tools::whisper::{
    WhisperFormat, WhisperGpu, WhisperLanguage, WhisperOptions,
};
use ffmpegfreeui_rs_core::tools::{ToolCommand, ToolError};
use ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::{
    StreamProbeSnapshot, StreamProbeState,
};
use ffmpegfreeui_rs_ui::pages::tools::bitrate::{
    BitrateFileStatus, BitrateRequestFile, BitrateRunState,
};
use ffmpegfreeui_rs_ui::pages::tools::quality::{
    QualityCellState, QualityPageConfig, QualityRunSnapshot, QualityRunState,
    VmafModelCheckSnapshot, VmafModelCheckState, metric_index,
};
use ffmpegfreeui_rs_ui::state::{AppState, FFMPEG_NO_BINARY_MESSAGE};
use ffmpegfreeui_rs_ui_web::core::tools::{
    BITRATE_POINTS_PAGE_LIMIT_MAX, BITRATE_POINTS_PAGE_SIZE, BITRATE_RESULT_FETCH_ERROR_PREFIX,
    BITRATE_RESULT_MISSING_ERROR, BITRATE_SESSION_END_MESSAGE, BitrateAction,
    BitrateAnalysisSummary, BitrateFileErrorKind, BitratePointsPage, BitrateResultAssembler,
    BitrateRetrievalOutcome, CancelOutcome, ExtractAction, ExtractTracker, ParsedToolRunStatus,
    PlanGate, ProbeCache, ProbeLookup, QUALITY_PAGE_BLOCKED_MESSAGE, QUALITY_PAGE_CLEAR_PATH,
    QUALITY_PAGE_CONFIG_PATH, QUALITY_PAGE_LOAD_FAILED_MESSAGE, QUALITY_PAGE_PATH,
    QUALITY_PAGE_REMOVE_PATH, QUALITY_PAGE_SAVE_FAILED_MESSAGE, QualityAction, QualityCellPlan,
    QualityConfigSaveKind, QualityConfigSaver, QualityPageBlockedInfo, QualityPageView,
    QualityTerminalReadback, QualityTracker, RUN_NOT_FOUND_MESSAGE, RunStart, RunState, ToolKind,
    ToolRunStatus, ToolsCapabilitiesState, VMAF_CHECK_POLL_INTERVAL_MS, VMAF_MODEL_CHECK_PATH,
    VmafModelCheckEnvelope, abort_bitrate_tracking, api_error_message, apply_quality_page_view,
    bitrate_body, bitrate_fetch_allowed, bitrate_points_request, bitrate_run_budget_error,
    cancel_run_request, cancel_vmaf_model_check_request, capabilities_request, concat_body,
    decide_terminal_readback, extract_body, extract_request_from_commands, is_queue_tool,
    map_cancel_response, mux_body, parse_bitrate_points_page, parse_capabilities, parse_plan,
    parse_probe_response, parse_quality_notice, parse_quality_page_view,
    parse_quality_result_notice, parse_run_response, parse_run_status, parse_version_numbers,
    parse_vmaf_model_check_envelope, plan_gate, plan_request, probe_request, quality_body,
    quality_cell_plans, quality_config_save_kind, quality_conflict_reason,
    quality_page_active_run_id, quality_page_clear_request, quality_page_config_request,
    quality_page_config_request_value, quality_page_get_request, quality_page_http_error,
    quality_page_remove_request, quality_page_transport_error, quality_readback_allowed,
    remove_candidates_from_config, run_request, run_status_request, start_vmaf_model_check_request,
    stream_selector_data, vmaf_model_check_request, whisper_body,
};
use serde_json::Value;
use serde_json::json;

const MEDIA_JSON: &str = r#"{
  "format": {"filename": "/media/ref.mp4", "format_name": "mp4", "duration": "10.0"},
  "streams": [
    {"index": 0, "codec_type": "video", "codec_name": "h264", "profile": "High",
     "width": 1920, "height": 1080, "pix_fmt": "yuv420p",
     "r_frame_rate": "24000/1001", "avg_frame_rate": "24000/1001",
     "bit_rate": "3000000", "tags": {"language": "eng", "title": "Main"}},
    {"index": 1, "codec_type": "audio", "codec_name": "aac", "profile": "LC",
     "sample_rate": "48000", "channels": 2, "channel_layout": "stereo",
     "bit_rate": "640000", "tags": {"language": "jpn", "title": "Track 1"}},
    {"index": 2, "codec_type": "subtitle", "codec_name": "subrip",
     "tags": {"language": "chi", "title": "Simplified"}},
    {"index": 3, "codec_type": "attachment", "codec_name": "ttf",
     "tags": {"language": "eng", "title": "Font"}}
  ]
}"#;

fn media() -> ffmpegfreeui_rs_core::probe::MediaInfo {
    parse_probe_response(MEDIA_JSON).expect("媒体 fixture 应可解析")
}

fn request_file(path: &str, selection: &str) -> BitrateRequestFile {
    BitrateRequestFile {
        path: PathBuf::from(path),
        selection: selection.to_owned(),
    }
}

fn bitrate_summary(point_count: usize) -> BitrateAnalysisSummary {
    BitrateAnalysisSummary {
        avg_kbps: 1500.0,
        min_kbps: 1200.0,
        max_kbps: 1800.0,
        duration: 2.0,
        has_video: true,
        has_audio: true,
        point_count,
    }
}

fn point(time: f64) -> BitratePoint {
    BitratePoint {
        time,
        kbps: 1500.0,
        kilobits: 1500.0,
        duration: 1.0,
        video_frames: 25,
        audio_packets: 40,
        keyframes: 1,
    }
}

fn assemble_without_points(status: &ParsedToolRunStatus) -> ToolRunStatus {
    status.assemble_bitrate_results(BitrateRetrievalOutcome::default())
}

fn apply_bitrate_actions(state: &BitrateRunState, actions: Vec<BitrateAction>) {
    for action in actions {
        match action {
            BitrateAction::BeginFile(index) => state.begin_file(index),
            BitrateAction::SetStreams {
                index,
                selected,
                available,
                duration,
            } => state.set_streams(index, selected, available, duration),
            BitrateAction::SetResult { index, analysis } => state.set_result(index, analysis),
            BitrateAction::SetError { index, kind, error } => state.set_error(
                index,
                match kind {
                    BitrateFileErrorKind::Failed => BitrateFileStatus::Failed,
                    BitrateFileErrorKind::Stopped => BitrateFileStatus::Stopped,
                },
                error,
            ),
            BitrateAction::FailAll(message) => state.fail_all(&message),
            BitrateAction::Finish { cancelled } => state.finish(cancelled),
        }
    }
}

fn quality_job() -> QualityJob {
    let media = media();
    QualityJob {
        reference: PathBuf::from("/media/ref.mp4"),
        reference_media: Some(media.clone()),
        candidates: vec![QualityCandidate::new("/media/cand.mp4", Some(media))],
        metrics: vec![
            QualityMetric::Psnr,
            QualityMetric::Ssim,
            QualityMetric::Vmaf,
            QualityMetric::Xpsnr,
        ],
        model: Some(VmafModel::builtin("vmaf_v0.6.1")),
        subsample: 2,
        pool: VmafPool::HarmonicMean,
        start: 1.5,
        duration: Some(10.0),
        stats_dir: PathBuf::from("/server/tmp"),
        threads: Some(4),
        vmaf_cuda: true,
        sampling: Default::default(),
        trim: Default::default(),
        seed: None,
        unified: false,
    }
}

fn quality_commands() -> Vec<QualityCommand> {
    let media = media();
    let reference = "/media/ref.mp4";
    let candidate = "/media/cand.mp4";
    let mut commands = Vec::new();
    for metric in [
        QualityMetric::Psnr,
        QualityMetric::Ssim,
        QualityMetric::Vmaf,
        QualityMetric::Xpsnr,
    ] {
        if metric == QualityMetric::Vmaf {
            commands.push(QualityCommand::prefailed(
                metric,
                candidate,
                "参考视频没有视频流",
            ));
            continue;
        }
        let argv = vec![
            "-i".to_owned(),
            reference.to_owned(),
            "-i".to_owned(),
            candidate.to_owned(),
            "-f".to_owned(),
            "null".to_owned(),
            "-".to_owned(),
        ];
        commands.push(QualityCommand {
            metric,
            candidate: PathBuf::from(candidate),
            command: ToolCommand::new(ToolProgram::Ffmpeg, argv, "质量评测", None),
            fallback: None,
            stats_path: None,
            vmaf_log_path: None,
            prefailed: None,
        });
    }
    let _ = media;
    commands
}

#[test]
fn tool_request_dto_maps_core_fields() {
    // concat
    let concat = concat_body(
        &[PathBuf::from("/media/a.mp4"), PathBuf::from("/media/b.mp4")],
        std::path::Path::new("/media/out.mp4"),
    );
    assert_eq!(
        concat,
        json!({
            "files": ["/media/a.mp4", "/media/b.mp4"],
            "output": "/media/out.mp4",
        })
    );

    // mux: input/media/stream refs/defaults/chapters/metadata
    let media = media();
    let local = MuxInput {
        path: PathBuf::from("/media/a.mkv"),
        media: Some(media.clone()),
        video: vec![MuxStreamRef::local(0)],
        audio: vec![MuxStreamRef::new(1, 0)],
        subtitle: Vec::new(),
    };
    let mux = mux_body(
        &[local],
        std::path::Path::new("/media/out.mkv"),
        &MuxDefaults {
            video: Some(0),
            audio: Some(1),
            subtitle: None,
        },
        Some(0),
        Some(1),
    );
    assert_eq!(mux["files"][0]["path"], json!("/media/a.mkv"));
    assert_eq!(
        mux["files"][0]["media"]["streams"][0]["codec_name"],
        json!("h264")
    );
    assert_eq!(mux["files"][0]["video"][0], json!({"index": 0}));
    assert_eq!(mux["files"][0]["audio"][0], json!({"input": 1, "index": 0}));
    assert_eq!(mux["files"][0]["subtitle"], json!([]));
    assert_eq!(mux["output"], json!("/media/out.mkv"));
    assert_eq!(mux["default_video"], json!(0));
    assert_eq!(mux["default_audio"], json!(1));
    assert!(mux.get("default_subtitle").is_none());
    assert_eq!(mux["chapters_from"], json!(0));
    assert_eq!(mux["metadata_from"], json!(1));

    // extract: stream info + type_index
    let video = ExtractTarget::from_media(&media, 0).expect("视频目标");
    let audio = ExtractTarget::from_media(&media, 1).expect("音频目标");
    let extract = extract_body(
        std::path::Path::new("/media/ref.mp4"),
        "/media/out",
        &[video, audio],
    );
    assert_eq!(extract["source"], json!("/media/ref.mp4"));
    assert_eq!(extract["output_dir"], json!("/media/out"));
    assert_eq!(extract["targets"][0]["stream"]["index"], json!(0));
    assert_eq!(
        extract["targets"][0]["stream"]["codec_type"],
        json!("video")
    );
    assert_eq!(extract["targets"][0]["type_index"], json!(0));
    assert_eq!(extract["targets"][1]["stream"]["index"], json!(1));
    assert_eq!(
        extract["targets"][1]["stream"]["codec_type"],
        json!("audio")
    );
    assert_eq!(extract["targets"][1]["type_index"], json!(0));

    // quality: reference/candidates/metrics/model/subsample/pool/start/duration/threads/cuda
    let quality = quality_body(&quality_job(), false, None);
    assert_eq!(quality["reference"], json!("/media/ref.mp4"));
    assert!(quality["reference_media"].is_object());
    assert_eq!(quality["candidates"][0]["path"], json!("/media/cand.mp4"));
    assert!(quality["candidates"][0]["media"].is_object());
    assert_eq!(quality["metrics"], json!(["psnr", "ssim", "vmaf", "xpsnr"]));
    assert_eq!(quality["model"], json!("vmaf_v0.6.1"));
    assert_eq!(quality["subsample"], json!(2));
    assert_eq!(quality["pool"], json!("harmonic_mean"));
    assert_eq!(quality["start"], json!(1.5));
    assert_eq!(quality["duration"], json!(10.0));
    assert_eq!(quality["threads"], json!(4));
    assert_eq!(quality["vmaf_cuda"], json!(true));
    // 自适应抽样默认阈值（PSNR 0.1 / SSIM 0.001 / VMAF 0.1 / XPSNR 0.1），trim/outliers 默认关闭。
    assert_eq!(quality["sampling"], json!(true));
    assert_eq!(
        quality["thresholds"],
        json!({"psnr": 0.1, "ssim": 0.001, "vmaf": 0.1, "xpsnr": 0.1})
    );
    assert_eq!(quality["trim"], json!(false));
    assert_eq!(quality["outliers"], json!(false));
    assert_eq!(quality["preserve_existing"], json!(false));
    assert!(quality.get("page_config").is_none());
    assert!(quality.get("head").is_none());
    assert!(quality.get("tail").is_none());
    // 关闭抽样时请求 `sampling=false`，阈值保留原值由服务端忽略。
    let mut full_job = quality_job();
    full_job.sampling = ffmpegfreeui_rs_core::tools::quality::QualitySampling::full();
    let full_quality = quality_body(&full_job, false, None);
    assert_eq!(full_quality["sampling"], json!(false));
    // 掐头去尾/去极值/种子透传。
    let mut trim_job = quality_job();
    trim_job.trim = ffmpegfreeui_rs_core::tools::quality::QualityTrim {
        edges: true,
        head_seconds: Some(1.25),
        tail_seconds: Some(300.0),
        outliers: true,
    };
    trim_job.seed = Some(42);
    let trim_quality = quality_body(&trim_job, false, None);
    assert_eq!(trim_quality["trim"], json!(true));
    assert_eq!(trim_quality["outliers"], json!(true));
    assert_eq!(trim_quality["head"], json!(1.25));
    assert_eq!(trim_quality["tail"], json!(300.0));
    assert_eq!(trim_quality["seed"], json!(42));

    // quality: local model path + no optional duration/threads when absent
    let mut local_job = quality_job();
    local_job.model = Some(VmafModel::file("/models/custom.json"));
    local_job.duration = None;
    local_job.threads = None;
    let local_quality = quality_body(&local_job, false, None);
    assert_eq!(local_quality["model"], json!("/models/custom.json"));
    assert!(local_quality.get("duration").is_none());
    assert!(local_quality.get("threads").is_none());
    let mut auto_job = quality_job();
    auto_job.model = None;
    assert!(quality_body(&auto_job, false, None).get("model").is_none());

    // bitrate: files/selection/precision/view
    let bitrate = bitrate_body(
        &[
            request_file("/media/a.mkv", "v:0, a:0"),
            request_file("/media/b.mkv", ""),
        ],
        BitratePrecision::PerFrame,
        BitrateView::AudioOnly,
    );
    assert_eq!(
        bitrate,
        json!({
            "files": [
                {"path": "/media/a.mkv", "selection": "v:0, a:0"},
                {"path": "/media/b.mkv", "selection": ""},
            ],
            "precision": "per_frame",
            "view": "audio_only",
        })
    );

    // whisper: options -> WhisperRequest
    let mut options = WhisperOptions::new(
        "/media/in.mkv",
        "/models/ggml-medium.bin",
        "/media/out.srt",
        WhisperFormat::Srt,
    );
    options.audio_stream = Some(1);
    options.language = WhisperLanguage::Zh;
    options.translate = true;
    options.queue = 12;
    options.gpu = WhisperGpu::Enabled { device: 2 };
    options.max_len = 30;
    options.vad_model = Some(PathBuf::from("/models/vad.bin"));
    options.vad_threshold = Some(0.6);
    options.vad_min_speech_duration = Some(0.2);
    options.vad_min_silence_duration = Some(0.7);
    let whisper = whisper_body(&options);
    assert_eq!(whisper["input"], json!("/media/in.mkv"));
    assert_eq!(whisper["audio_stream"], json!(1));
    assert_eq!(whisper["model"], json!("/models/ggml-medium.bin"));
    assert_eq!(whisper["language"], json!("zh"));
    assert_eq!(whisper["translate"], json!(true));
    assert_eq!(whisper["queue"], json!(12));
    assert_eq!(whisper["gpu"], json!({"enabled": {"device": 2}}));
    assert_eq!(whisper["destination"], json!("/media/out.srt"));
    assert_eq!(whisper["format"], json!("srt"));
    assert_eq!(whisper["max_len"], json!(30));
    assert_eq!(whisper["vad_model"], json!("/models/vad.bin"));
    assert_eq!(whisper["vad_threshold"], json!(0.6));
    assert_eq!(whisper["vad_min_speech_duration"], json!(0.2));
    assert_eq!(whisper["vad_min_silence_duration"], json!(0.7));
    let auto = WhisperOptions::new(
        "/media/in.mkv",
        "/m.bin",
        "/media/out.txt",
        WhisperFormat::Text,
    );
    let auto_body = whisper_body(&auto);
    assert_eq!(auto_body["gpu"], json!("auto"));
    assert_eq!(auto_body["format"], json!("text"));
    assert_eq!(auto_body["language"], json!("auto"));
    assert!(auto_body.get("vad_model").is_none());
}

#[test]
fn run_kind_maps_to_task_or_run_state() {
    assert_eq!(
        parse_run_response(r#"{"kind":"task","task_id":"task-7"}"#),
        Ok(RunStart::Task {
            task_id: "task-7".to_owned()
        })
    );
    assert_eq!(
        parse_run_response(r#"{"kind":"run","run_id":"extract-3"}"#),
        Ok(RunStart::Run {
            run_id: "extract-3".to_owned()
        })
    );
    assert!(parse_run_response(r#"{"kind":"task","task_id":"  "}"#).is_err());
    assert!(parse_run_response(r#"{"kind":"run"}"#).is_err());
    assert!(parse_run_response(r#"{"kind":"other"}"#).is_err());
    assert!(parse_run_response("not json").is_err());

    // Ownership is fixed by the service contract.
    assert!(is_queue_tool(ToolKind::Concat));
    assert!(is_queue_tool(ToolKind::Mux));
    assert!(is_queue_tool(ToolKind::Whisper));
    assert!(!is_queue_tool(ToolKind::Extract));
    assert!(!is_queue_tool(ToolKind::Quality));
    assert!(!is_queue_tool(ToolKind::Bitrate));

    // Run status DTO parsing.
    let status = parse_run_status(
        r#"{"id":"extract-1","tool":"extract","state":"running",
            "progress":{"percent":42.5,"message":"a.aac"},"outputs":[]}"#,
    )
    .expect("运行状态");
    assert_eq!(status.tool, Some(ToolKind::Extract));
    assert_eq!(status.state, RunState::Running);
    assert_eq!(status.percent, Some(42.5));
    assert_eq!(status.message.as_deref(), Some("a.aac"));
    assert!(status.outputs.is_empty());
    let failed = parse_run_status(
        r#"{"id":"bitrate-2","tool":"bitrate","state":"failed",
            "progress":{},"outputs":[],"error":"ffprobe 读取包数据失败"}"#,
    )
    .expect("失败状态");
    assert_eq!(failed.state, RunState::Failed);
    assert_eq!(failed.error.as_deref(), Some("ffprobe 读取包数据失败"));
    let cancelled = parse_run_status(r#"{"id":"quality-1","tool":"quality","state":"cancelled"}"#)
        .expect("取消状态");
    assert_eq!(cancelled.state, RunState::Cancelled);
    assert!(cancelled.outputs.is_empty());
    assert!(cancelled.percent.is_none());
    assert!(
        parse_run_status(r#"{"id":"x","tool":"x","state":"bogus"}"#).is_err(),
        "未知状态应报错"
    );
    assert!(parse_run_status("not json").is_err());
    assert!(!RunState::Running.is_terminal());
    assert!(RunState::Completed.is_terminal());
    assert!(RunState::Failed.is_terminal());
    assert!(RunState::Cancelled.is_terminal());
}

#[test]
fn extract_run_progress_completed_failed_cancelled() {
    let running = |percent: f64, message: Option<&str>| {
        parse_run_status(
            &json!({
                "id": "extract-1",
                "tool": "extract",
                "state": "running",
                "progress": {"percent": percent, "message": message},
            })
            .to_string(),
        )
        .expect("运行中状态")
    };
    let status = |state: &str, error: Option<&str>| {
        parse_run_status(
            &json!({
                "id": "extract-1",
                "tool": "extract",
                "state": state,
                "error": error,
            })
            .to_string(),
        )
        .expect("终态")
    };

    // Progress: message/index changes emit progress; duplicates emit nothing.
    let mut tracker = ExtractTracker::default();
    tracker.begin(2);
    let actions = tracker.on_status(&running(0.0, Some("a.aac")));
    assert_eq!(
        actions,
        vec![ExtractAction::Progress {
            index: 0,
            current: Some("a.aac".to_owned()),
            percent: 0.0,
        }]
    );
    assert!(tracker.on_status(&running(0.0, Some("a.aac"))).is_empty());
    let actions = tracker.on_status(&running(50.0, None));
    assert_eq!(
        actions,
        vec![ExtractAction::Progress {
            index: 1,
            current: None,
            percent: 50.0,
        }]
    );
    let actions = tracker.on_status(&running(75.0, Some("b.aac")));
    assert_eq!(
        actions,
        vec![ExtractAction::Progress {
            index: 1,
            current: Some("b.aac".to_owned()),
            percent: 75.0,
        }]
    );
    // Completed sets 100% and completed = total in the UI state.
    let actions = tracker.on_status(&status("completed", None));
    assert_eq!(actions, vec![ExtractAction::Finish { cancelled: false }]);
    assert!(tracker.is_terminal());
    assert!(!tracker.is_cancelled());
    assert!(tracker.on_status(&running(100.0, None)).is_empty());

    // Failed carries the server error.
    let mut tracker = ExtractTracker::default();
    tracker.begin(1);
    let actions = tracker.on_status(&status("failed", Some("抽流失败：权限不足")));
    assert_eq!(
        actions,
        vec![ExtractAction::Fail("抽流失败：权限不足".to_owned())]
    );
    assert!(tracker.is_terminal());
    // Failed without error text still reports a Chinese message.
    let mut tracker = ExtractTracker::default();
    tracker.begin(1);
    let actions = tracker.on_status(&status("failed", None));
    assert!(matches!(actions.as_slice(), [ExtractAction::Fail(message)] if message == "抽流失败"));

    // Cancelled marks the UI run cancelled.
    let mut tracker = ExtractTracker::default();
    tracker.begin(1);
    let actions = tracker.on_status(&status("cancelled", None));
    assert_eq!(actions, vec![ExtractAction::Finish { cancelled: true }]);
    assert!(tracker.is_terminal() && tracker.is_cancelled());

    // DELETE accepted marks cancelled without waiting for the next poll.
    let mut tracker = ExtractTracker::default();
    tracker.begin(1);
    assert_eq!(
        tracker.on_cancel_accepted(),
        vec![ExtractAction::Finish { cancelled: true }]
    );
    assert!(tracker.is_terminal() && tracker.is_cancelled());
    assert!(tracker.on_cancel_accepted().is_empty());

    // Apply the mapped actions to the real UI ExtractRunState.
    let state = ffmpegfreeui_rs_ui::pages::tools::extract::ExtractRunState::new();
    state.begin(2);
    for action in [
        ExtractAction::Progress {
            index: 0,
            current: Some("a.aac".to_owned()),
            percent: 0.0,
        },
        ExtractAction::Progress {
            index: 1,
            current: None,
            percent: 50.0,
        },
        ExtractAction::Finish { cancelled: false },
    ] {
        match action {
            ExtractAction::Progress {
                index,
                current,
                percent,
            } => {
                if let Some(current) = current {
                    state.begin_stream(index, current, percent);
                } else {
                    state.set_percent(percent);
                }
            }
            ExtractAction::Fail(error) => state.fail(error),
            ExtractAction::Finish { cancelled } => state.finish(cancelled),
        }
    }
    let snapshot = state.snapshot();
    assert!(snapshot.finished && !snapshot.running && !snapshot.cancelled);
    assert_eq!(snapshot.completed, 2);
    assert_eq!(snapshot.percent, 100.0);
}

#[test]
fn bitrate_missing_result_is_explicit_error() {
    let running = |message: &str| {
        parse_run_status(
            &json!({
                "id": "bitrate-1",
                "tool": "bitrate",
                "state": "running",
                "progress": {"percent": 10.0, "message": message},
            })
            .to_string(),
        )
        .expect("运行中状态")
        .assemble_bitrate_results(BitrateRetrievalOutcome::default())
    };
    let files = [
        request_file("/media/a.mkv", ""),
        request_file("/media/b.mkv", "v:0"),
    ];
    let file_names = vec!["/media/a.mkv".to_owned(), "/media/b.mkv".to_owned()];

    // Progress messages name the current file.
    let mut tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    tracker.begin(&file_names);
    assert!(
        tracker
            .on_status(&running("比特率分析：2 个文件"))
            .is_empty()
    );
    assert_eq!(
        tracker.on_status(&running("/media/b.mkv")),
        vec![ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::BeginFile(1)]
    );
    assert!(tracker.on_status(&running("/media/b.mkv")).is_empty());
    // A completed run whose terminal DTO has no per-file `bitrate` result is
    // an explicit protocol error; no unavailable marker / old-server fallback.
    let missing_completed =
        parse_run_status(r#"{"id":"bitrate-1","tool":"bitrate","state":"completed"}"#)
            .expect("缺 bitrate 的响应仍可解析为 DTO（但视为协议错误）");
    assert!(missing_completed.bitrate.is_none());
    let actions = tracker.on_status(&assemble_without_points(&missing_completed));
    assert_eq!(
        actions,
        vec![BitrateAction::FailAll(
            BITRATE_RESULT_MISSING_ERROR.to_owned()
        )],
        "完成但缺少逐文件结果必须报明确错误"
    );
    assert!(tracker.is_terminal());
    assert!(!tracker.is_cancelled());
    assert!(!BITRATE_RESULT_MISSING_ERROR.contains("未获取到"));
    assert!(!BITRATE_RESULT_MISSING_ERROR.contains("Web"));
    let mut empty_tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    empty_tracker.begin(&file_names);
    let empty_result = parse_run_status(
        r#"{"id":"bitrate-1","tool":"bitrate","state":"completed","bitrate":{"files":[]}}"#,
    )
    .expect("空结果对象");
    assert_eq!(
        empty_tracker.on_status(&assemble_without_points(&empty_result)),
        vec![BitrateAction::FailAll(
            BITRATE_RESULT_MISSING_ERROR.to_owned()
        )],
        "空 bitrate.files 也按缺少结果处理"
    );

    // Apply to the real UI BitrateRunState.
    let state = BitrateRunState::new();
    state.begin(&files, BitratePrecision::PerSecond, BitrateView::Both);
    state.begin_file(1);
    for action in actions {
        match action {
            ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::BeginFile(index) => {
                state.begin_file(index);
            }
            ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::SetStreams {
                index,
                selected,
                available,
                duration,
            } => state.set_streams(index, selected, available, duration),
            ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::SetResult { index, analysis } => {
                state.set_result(index, analysis);
            }
            ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::SetError { index, kind, error } => {
                state.set_error(
                    index,
                    match kind {
                        ffmpegfreeui_rs_ui_web::core::tools::BitrateFileErrorKind::Failed => {
                            BitrateFileStatus::Failed
                        }
                        ffmpegfreeui_rs_ui_web::core::tools::BitrateFileErrorKind::Stopped => {
                            BitrateFileStatus::Stopped
                        }
                    },
                    error,
                )
            }
            ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::FailAll(message) => {
                state.fail_all(&message);
            }
            ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::Finish { cancelled } => {
                state.finish(cancelled);
            }
        }
    }
    let snapshot = state.snapshot();
    assert!(snapshot.finished && !snapshot.running && !snapshot.cancelled);
    assert_eq!(snapshot.files.len(), 2);
    for file in &snapshot.files {
        assert_eq!(file.status, BitrateFileStatus::Failed);
        assert_eq!(file.error, BITRATE_RESULT_MISSING_ERROR);
        assert!(file.analysis.is_none(), "缺结果不得伪造比特率数据");
    }

    // Failed -> fail_all with the server error; cancelled -> finish(cancelled).
    let mut tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    tracker.begin(&file_names);
    let failed = tracker.on_status(
        &assemble_without_points(&parse_run_status(
            r#"{"id":"bitrate-1","tool":"bitrate","state":"failed","error":"ffprobe 读取包数据失败"}"#,
        )
        .expect("failed")),
    );
    assert_eq!(
        failed,
        vec![ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::FailAll(
            "ffprobe 读取包数据失败".to_owned()
        )]
    );
    let state = BitrateRunState::new();
    state.begin(&files, BitratePrecision::PerSecond, BitrateView::Both);
    state.fail_all("ffprobe 读取包数据失败");
    let snapshot = state.snapshot();
    assert!(snapshot.finished);
    assert!(
        snapshot
            .files
            .iter()
            .all(|file| file.status == BitrateFileStatus::Failed
                && file.error == "ffprobe 读取包数据失败")
    );

    let mut tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    tracker.begin(&file_names);
    assert_eq!(
        tracker.on_status(&assemble_without_points(
            &parse_run_status(r#"{"id":"bitrate-1","tool":"bitrate","state":"cancelled"}"#)
                .expect("cancelled")
        )),
        vec![BitrateAction::FailAll(
            BITRATE_RESULT_MISSING_ERROR.to_owned()
        )],
        "取消但缺少逐文件结果同样按协议错误 FailAll，不能当作正常停止"
    );
    assert!(tracker.is_terminal());
    assert!(
        !tracker.is_cancelled(),
        "缺结果的 cancelled 不得置 cancelled"
    );
    let mut empty_cancelled = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    empty_cancelled.begin(&file_names);
    let cancelled_empty = parse_run_status(
        r#"{"id":"bitrate-1","tool":"bitrate","state":"cancelled","bitrate":{"files":[]}}"#,
    )
    .expect("空取消结果对象");
    assert_eq!(
        empty_cancelled.on_status(&assemble_without_points(&cancelled_empty)),
        vec![BitrateAction::FailAll(
            BITRATE_RESULT_MISSING_ERROR.to_owned()
        )],
        "空 bitrate.files 的 cancelled 也按缺少结果处理"
    );
    assert!(!empty_cancelled.is_cancelled());
    let mut tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    tracker.begin(&file_names);
    assert_eq!(
        tracker.on_cancel_accepted(),
        vec![ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::Finish { cancelled: true }]
    );
    assert!(tracker.is_terminal() && tracker.is_cancelled());
}

#[test]
fn bitrate_terminal_numeric_results_feed_chart_state() {
    let sample_point = point(0.0);
    let analysis = BitrateAnalysis {
        points: vec![sample_point.clone()],
        avg_kbps: 1500.0,
        min_kbps: 1500.0,
        max_kbps: 1500.0,
        duration: 1.0,
        has_video: true,
        has_audio: true,
    };
    let summary = BitrateAnalysisSummary {
        avg_kbps: 1500.0,
        min_kbps: 1500.0,
        max_kbps: 1500.0,
        duration: 1.0,
        has_video: true,
        has_audio: true,
        point_count: 1,
    };
    let summary_json = json!({
        "avg_kbps": 1500.0,
        "min_kbps": 1500.0,
        "max_kbps": 1500.0,
        "duration": 1.0,
        "has_video": true,
        "has_audio": true,
        "point_count": 1,
    });
    let completed = parse_run_status(
        &json!({
            "id": "bitrate-1",
            "tool": "bitrate",
            "state": "completed",
            "progress": {},
            "outputs": [],
            "bitrate": {
                "files": [
                    {
                        "index": 0,
                        "selected": "v:0, a:0",
                        "available": "v:0, a:0",
                        "duration": 1.0,
                        "analysis": summary_json,
                    },
                    {
                        "index": 1,
                        "error": "ffprobe 读取包数据失败（请检查媒体文件）",
                        "error_kind": "failed",
                    },
                ],
            },
        })
        .to_string(),
    )
    .expect("终态结果状态");
    let result = completed.bitrate.as_ref().expect("应解析 bitrate 结果");
    assert_eq!(result.files.len(), 2);
    assert_eq!(result.files[0].analysis.as_ref(), Some(&summary));
    assert_eq!(result.files[0].selected, "v:0, a:0");
    assert_eq!(
        result.files[1].error_kind,
        Some(BitrateFileErrorKind::Failed)
    );
    assert!(result.files[1].analysis.is_none());

    // The terminal DTO only carries the summary; points are fetched through
    // the paged endpoint and reassembled into the complete analysis.
    let page = parse_bitrate_points_page(
        &json!({
            "offset": 0,
            "limit": BITRATE_POINTS_PAGE_SIZE,
            "total": 1,
            "points": [sample_point],
        })
        .to_string(),
    )
    .expect("分页响应");
    let mut assembler = BitrateResultAssembler::new(summary.clone()).expect("摘要可装配");
    assert!(!assembler.is_complete());
    assert_eq!(assembler.next_offset(), 0);
    assembler.push_page(page).expect("点页有效");
    assert!(assembler.is_complete());
    let full = assembler.finish().expect("重组完整分析");
    assert_eq!(full, analysis);
    let mut retrieval = BitrateRetrievalOutcome::default();
    retrieval.analyses.insert(0, full);
    let completed = completed.assemble_bitrate_results(retrieval);

    let files = [
        request_file("/media/a.mkv", ""),
        request_file("/media/b.mkv", "v:0"),
    ];
    let file_names = vec!["/media/a.mkv".to_owned(), "/media/b.mkv".to_owned()];
    let mut tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    tracker.begin(&file_names);
    let actions = tracker.on_status(&completed);
    assert_eq!(
        actions,
        vec![
            BitrateAction::SetStreams {
                index: 0,
                selected: "v:0, a:0".to_owned(),
                available: "v:0, a:0".to_owned(),
                duration: 1.0,
            },
            BitrateAction::SetResult {
                index: 0,
                analysis: analysis.clone(),
            },
            BitrateAction::SetError {
                index: 1,
                kind: BitrateFileErrorKind::Failed,
                error: "ffprobe 读取包数据失败（请检查媒体文件）".to_owned(),
            },
            BitrateAction::Finish { cancelled: false },
        ],
        "完成终态应返回真实结果与逐文件错误，而非 unavailable 文案"
    );
    assert!(tracker.is_terminal());
    assert!(
        !actions
            .iter()
            .any(|action| matches!(action, BitrateAction::FailAll(_))),
        "新结果路径不得报缺结果错误"
    );

    // Apply the actions to the real UI BitrateRunState (chart/table source).
    let state = BitrateRunState::new();
    state.begin(&files, BitratePrecision::PerSecond, BitrateView::Both);
    for action in actions {
        match action {
            BitrateAction::BeginFile(index) => state.begin_file(index),
            BitrateAction::SetStreams {
                index,
                selected,
                available,
                duration,
            } => state.set_streams(index, selected, available, duration),
            BitrateAction::SetResult { index, analysis } => state.set_result(index, analysis),
            BitrateAction::SetError { index, kind, error } => state.set_error(
                index,
                match kind {
                    BitrateFileErrorKind::Failed => BitrateFileStatus::Failed,
                    BitrateFileErrorKind::Stopped => BitrateFileStatus::Stopped,
                },
                error,
            ),
            BitrateAction::FailAll(message) => state.fail_all(&message),
            BitrateAction::Finish { cancelled } => state.finish(cancelled),
        }
    }
    let snapshot = state.snapshot();
    assert!(snapshot.finished && !snapshot.running && !snapshot.cancelled);
    assert_eq!(snapshot.files.len(), 2);
    let done = &snapshot.files[0];
    assert_eq!(done.status, BitrateFileStatus::Done);
    assert_eq!(done.selected, "v:0, a:0");
    assert_eq!(done.duration, 1.0);
    assert_eq!(done.error, "");
    let chart = done.analysis.as_ref().expect("图表应拿到真实分析结果");
    assert_eq!(chart, &analysis);
    assert!(!chart.points.is_empty());
    let failed = &snapshot.files[1];
    assert_eq!(failed.status, BitrateFileStatus::Failed);
    assert_eq!(failed.error, "ffprobe 读取包数据失败（请检查媒体文件）");
    assert!(failed.analysis.is_none());
}

#[test]
fn bitrate_cancelled_terminal_applies_stopped_file() {
    let cancelled = parse_run_status(
        &json!({
            "id": "bitrate-2",
            "tool": "bitrate",
            "state": "cancelled",
            "progress": {},
            "outputs": [],
            "bitrate": {
                "files": [{
                    "index": 0,
                    "selected": "v:0, a:0",
                    "available": "v:0, a:0",
                    "duration": 2.0,
                    "error": "已停止",
                    "error_kind": "stopped",
                }],
            },
        })
        .to_string(),
    )
    .expect("取消终态");
    let result = cancelled.bitrate.as_ref().expect("取消结果");
    assert_eq!(
        result.files[0].error_kind,
        Some(BitrateFileErrorKind::Stopped)
    );
    let file_names = vec!["/media/a.mkv".to_owned()];
    let mut tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    tracker.begin(&file_names);
    assert_eq!(
        tracker.on_status(&assemble_without_points(&cancelled)),
        vec![
            BitrateAction::SetStreams {
                index: 0,
                selected: "v:0, a:0".to_owned(),
                available: "v:0, a:0".to_owned(),
                duration: 2.0,
            },
            BitrateAction::SetError {
                index: 0,
                kind: BitrateFileErrorKind::Stopped,
                error: "已停止".to_owned(),
            },
            BitrateAction::Finish { cancelled: true },
        ]
    );
    assert!(tracker.is_terminal() && tracker.is_cancelled());
}

#[test]
fn bitrate_terminal_summary_pages_assemble_zero_single_multi_and_empty_page() {
    // 0 points: complete immediately, so the adapter must not request a page.
    let zero = BitrateResultAssembler::new(bitrate_summary(0)).expect("0 点摘要");
    assert!(zero.is_complete());
    assert_eq!(zero.next_offset(), 0);
    let zero_analysis = zero.finish().expect("0 点分析");
    assert!(zero_analysis.points.is_empty());
    assert_eq!(zero_analysis.avg_kbps, 1500.0);

    // Single page (parsed from the wire JSON).
    let summary = bitrate_summary(2);
    let page = parse_bitrate_points_page(
        &json!({
            "offset": 0,
            "limit": 2,
            "total": 2,
            "points": [point(0.0), point(1.0)],
        })
        .to_string(),
    )
    .expect("单页响应");
    let mut assembler = BitrateResultAssembler::new(summary.clone()).expect("单页摘要");
    assert!(!assembler.is_complete());
    assert_eq!(assembler.next_offset(), 0);
    assembler.push_page(page).expect("单页有效");
    assert!(assembler.is_complete());
    assert_eq!(assembler.next_offset(), 2);
    let single = assembler.finish().expect("单页分析");
    assert_eq!(single.points, vec![point(0.0), point(1.0)]);
    assert_eq!(single.max_kbps, summary.max_kbps);
    assert_eq!(single.duration, summary.duration);
    assert_eq!(
        (single.has_video, single.has_audio),
        (summary.has_video, summary.has_audio)
    );

    // Multiple pages, last page shorter than its limit, plus the terminal
    // offset==total empty page accepted without changing the result.
    let multi_summary = bitrate_summary(5);
    let mut assembler = BitrateResultAssembler::new(multi_summary).expect("多页摘要");
    for (offset, page_points) in [
        (0usize, vec![point(0.0), point(1.0)]),
        (2, vec![point(2.0), point(3.0)]),
        (4, vec![point(4.0)]),
    ] {
        let len = page_points.len();
        assembler
            .push_page(BitratePointsPage {
                offset,
                limit: 2,
                total: 5,
                points: page_points,
            })
            .expect("分页有效");
        assert_eq!(assembler.next_offset(), offset + len);
    }
    assert!(assembler.is_complete());
    assembler
        .push_page(BitratePointsPage {
            offset: 5,
            limit: BITRATE_POINTS_PAGE_SIZE,
            total: 5,
            points: Vec::new(),
        })
        .expect("offset==total 的空页合法");
    let multi = assembler.finish().expect("多页分析");
    assert_eq!(
        multi.points.iter().map(|p| p.time).collect::<Vec<_>>(),
        vec![0.0, 1.0, 2.0, 3.0, 4.0]
    );

    // No old full-analysis (points) fallback at the terminal boundary.
    let old_shape = parse_run_status(
        &json!({
            "id": "bitrate-1",
            "tool": "bitrate",
            "state": "completed",
            "bitrate": {"files": [{
                "index": 0,
                "analysis": {
                    "points": [point(0.0)],
                    "avg_kbps": 1500.0,
                    "min_kbps": 1200.0,
                    "max_kbps": 1800.0,
                    "duration": 2.0,
                    "has_video": true,
                    "has_audio": true,
                },
            }]},
        })
        .to_string(),
    );
    assert!(old_shape.is_err(), "旧完整 analysis 形状不得再被接受");
}

#[test]
fn bitrate_points_validation_limits_and_loop_protection() {
    let base = || BitrateResultAssembler::new(bitrate_summary(3)).expect("3 点摘要");
    let page =
        |offset: usize, limit: usize, total: usize, points: Vec<BitratePoint>| BitratePointsPage {
            offset,
            limit,
            total,
            points,
        };

    let parse_error = parse_bitrate_points_page("not json").expect_err("非法分页 JSON");
    assert!(parse_error.contains("比特率分页解析失败"), "{parse_error}");
    let missing_fields = parse_bitrate_points_page(r#"{"offset":0,"limit":2,"total":3}"#)
        .expect_err("缺 points 的分页响应");
    assert!(
        missing_fields.contains("比特率分页解析失败"),
        "{missing_fields}"
    );

    let mut assembler = base();
    let error = assembler
        .push_page(page(0, 3, 2, vec![point(0.0)]))
        .expect_err("total 与摘要不一致");
    assert!(error.contains("point_count"), "{error}");

    let mut assembler = base();
    let error = assembler
        .push_page(page(0, 0, 3, vec![point(0.0)]))
        .expect_err("limit 0");
    assert!(error.contains("limit 非法"), "{error}");
    let error = assembler
        .push_page(page(
            0,
            BITRATE_POINTS_PAGE_LIMIT_MAX + 1,
            3,
            vec![point(0.0)],
        ))
        .expect_err("limit 超过上限");
    assert!(error.contains("limit 非法"), "{error}");

    let mut assembler = base();
    let error = assembler
        .push_page(page(0, 1, 3, vec![point(0.0), point(1.0)]))
        .expect_err("点数超过 limit");
    assert!(error.contains("超过 limit"), "{error}");

    let mut assembler = base();
    let error = assembler
        .push_page(page(0, 3, 3, Vec::new()))
        .expect_err("空页未到 total");
    assert!(
        error.contains("空页") && error.contains("尚未到达 total"),
        "{error}"
    );

    let mut assembler = base();
    let error = assembler
        .push_page(page(1, 2, 3, vec![point(1.0)]))
        .expect_err("offset 跳变");
    assert!(error.contains("offset 不连续"), "{error}");

    let mut assembler = base();
    assembler
        .push_page(page(0, 2, 3, vec![point(0.0), point(1.0)]))
        .expect("第一页");
    let error = assembler
        .push_page(page(0, 2, 3, vec![point(0.0)]))
        .expect_err("重复 offset");
    assert!(error.contains("offset 不连续"), "{error}");
    let error = assembler
        .push_page(page(2, 2, 3, vec![point(2.0), point(3.0)]))
        .expect_err("页长度超过 total");
    assert!(error.contains("超过 total"), "{error}");
    let mut incomplete = BitrateResultAssembler::new(bitrate_summary(3)).expect("3 点摘要");
    incomplete
        .push_page(page(0, 2, 3, vec![point(0.0), point(1.0)]))
        .expect("未取的页");
    let error = incomplete.finish().expect_err("未取完不能 finish");
    assert!(
        error.contains("未取完") && error.contains("2 / 3"),
        "{error}"
    );

    // Page-loop protection: a server returning short pages with a large limit
    // is cut off after ceil(point_count / limit) + 1 pages.
    let mut looping = BitrateResultAssembler::new(bitrate_summary(5)).expect("5 点摘要");
    let mut error = None;
    for offset in 0..3 {
        if let Err(message) = looping.push_page(page(offset, 5, 5, vec![point(offset as f64)])) {
            error = Some(message);
            break;
        }
    }
    let error = error.expect("短页循环应被上限拦截");
    assert!(
        error.contains("页数超过上限") && error.contains("循环"),
        "{error}"
    );

    // Single-file budget uses the shared ToolError wording.
    let per_file = ToolError::BitratePointLimitExceeded {
        scope: "单文件",
        limit: MAX_POINTS_PER_FILE,
        points: MAX_POINTS_PER_FILE + 1,
    }
    .to_string();
    assert_eq!(
        BitrateResultAssembler::new(bitrate_summary(MAX_POINTS_PER_FILE + 1))
            .expect_err("单文件超限"),
        per_file
    );
    assert!(per_file.contains("单文件上限 600000"), "{per_file}");

    let status = |counts: &[usize]| {
        parse_run_status(
            &json!({
                "id": "bitrate-1",
                "tool": "bitrate",
                "state": "completed",
                "bitrate": {"files": counts.iter().enumerate().map(|(index, point_count)| {
                    json!({
                        "index": index,
                        "duration": 2.0,
                        "analysis": {
                            "avg_kbps": 1500.0,
                            "min_kbps": 1200.0,
                            "max_kbps": 1800.0,
                            "duration": 2.0,
                            "has_video": true,
                            "has_audio": true,
                            "point_count": point_count,
                        },
                    })
                }).collect::<Vec<_>>()},
            })
            .to_string(),
        )
        .expect("摘要状态")
    };
    let over_run = status(&[500_000, 500_000, 500_000]);
    let files = &over_run.bitrate.as_ref().expect("bitrate").files;
    let run_error = ToolError::BitratePointLimitExceeded {
        scope: "本轮",
        limit: MAX_POINTS_PER_RUN,
        points: 1_500_000,
    }
    .to_string();
    assert_eq!(
        bitrate_run_budget_error(files),
        Some(run_error.clone()),
        "运行预算超限应不请求 points"
    );
    assert!(run_error.contains("本轮上限 1200000"), "{run_error}");
    let at_limit = status(&[600_000, 600_000]);
    assert_eq!(
        bitrate_run_budget_error(&at_limit.bitrate.as_ref().expect("bitrate").files),
        None,
        "恰好达到单文件/单运行上限仍合法"
    );
    let over_file = status(&[MAX_POINTS_PER_FILE + 1]);
    assert_eq!(
        bitrate_run_budget_error(&over_file.bitrate.as_ref().expect("bitrate").files),
        Some(per_file)
    );
}

#[test]
fn bitrate_page_failure_keeps_successful_files_and_synthesizes_failed() {
    let parsed = parse_run_status(
        &json!({
            "id": "bitrate-3",
            "tool": "bitrate",
            "state": "completed",
            "progress": {},
            "outputs": [],
            "bitrate": {
                "files": [
                    {
                        "index": 0,
                        "selected": "v:0, a:0",
                        "available": "v:0, a:0",
                        "duration": 2.0,
                        "analysis": {
                            "avg_kbps": 1500.0,
                            "min_kbps": 1200.0,
                            "max_kbps": 1800.0,
                            "duration": 2.0,
                            "has_video": true,
                            "has_audio": true,
                            "point_count": 1,
                        },
                    },
                    {
                        "index": 1,
                        "selected": "v:0",
                        "available": "v:0",
                        "duration": 2.0,
                        "analysis": {
                            "avg_kbps": 1500.0,
                            "min_kbps": 1200.0,
                            "max_kbps": 1800.0,
                            "duration": 2.0,
                            "has_video": true,
                            "has_audio": true,
                            "point_count": 2,
                        },
                    },
                ],
            },
        })
        .to_string(),
    )
    .expect("摘要状态");
    let summary = parsed.bitrate.as_ref().expect("bitrate").files[0]
        .analysis
        .clone()
        .expect("第一文件摘要");
    let full = summary.into_analysis(vec![point(0.0)]);
    let mut outcome = BitrateRetrievalOutcome::default();
    outcome.analyses.insert(0, full.clone());
    outcome
        .errors
        .insert(1, "读取响应失败：连接中断".to_owned());
    let completed = parsed.assemble_bitrate_results(outcome);
    assert_eq!(completed.state, RunState::Failed);
    assert_eq!(
        completed.error.as_deref(),
        Some(format!("{BITRATE_RESULT_FETCH_ERROR_PREFIX}读取响应失败：连接中断").as_str())
    );
    let files = &completed.bitrate.as_ref().expect("bitrate").files;
    assert_eq!(files[0].analysis.as_ref(), Some(&full));
    assert!(files[0].error.is_none());
    assert_eq!(files[1].error.as_deref(), Some("读取响应失败：连接中断"));
    assert_eq!(files[1].error_kind, Some(BitrateFileErrorKind::Failed));
    assert!(files[1].analysis.is_none());

    let file_names = vec!["/media/a.mkv".to_owned(), "/media/b.mkv".to_owned()];
    let mut tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    tracker.begin(&file_names);
    let actions = tracker.on_status(&completed);
    assert_eq!(
        actions,
        vec![
            BitrateAction::SetStreams {
                index: 0,
                selected: "v:0, a:0".to_owned(),
                available: "v:0, a:0".to_owned(),
                duration: 2.0,
            },
            BitrateAction::SetResult {
                index: 0,
                analysis: full.clone(),
            },
            BitrateAction::SetStreams {
                index: 1,
                selected: "v:0".to_owned(),
                available: "v:0".to_owned(),
                duration: 2.0,
            },
            BitrateAction::SetError {
                index: 1,
                kind: BitrateFileErrorKind::Failed,
                error: "读取响应失败：连接中断".to_owned(),
            },
            BitrateAction::FailAll(format!(
                "{BITRATE_RESULT_FETCH_ERROR_PREFIX}读取响应失败：连接中断"
            )),
        ]
    );
    assert!(tracker.is_terminal() && !tracker.is_cancelled());

    let files = [
        request_file("/media/a.mkv", ""),
        request_file("/media/b.mkv", ""),
    ];
    let state = BitrateRunState::new();
    state.begin(&files, BitratePrecision::PerSecond, BitrateView::Both);
    apply_bitrate_actions(&state, actions);
    let snapshot = state.snapshot();
    assert!(snapshot.finished && !snapshot.running && !snapshot.cancelled);
    assert_eq!(snapshot.files[0].status, BitrateFileStatus::Done);
    assert_eq!(snapshot.files[0].analysis.as_ref(), Some(&full));
    assert_eq!(snapshot.files[1].status, BitrateFileStatus::Failed);
    assert_eq!(snapshot.files[1].error, "读取响应失败：连接中断");
    assert!(snapshot.files[1].analysis.is_none());
}

#[test]
fn bitrate_failed_and_cancelled_with_partial_results_apply_analyses_first() {
    let full = bitrate_summary(1).into_analysis(vec![point(0.0)]);
    let parsed = |state: &str, error: Option<&str>| {
        parse_run_status(
            &json!({
                "id": "bitrate-4",
                "tool": "bitrate",
                "state": state,
                "error": error,
                "bitrate": {
                    "files": [
                        {
                            "index": 0,
                            "selected": "v:0",
                            "available": "v:0",
                            "duration": 2.0,
                            "analysis": {
                                "avg_kbps": 1500.0,
                                "min_kbps": 1200.0,
                                "max_kbps": 1800.0,
                                "duration": 2.0,
                                "has_video": true,
                                "has_audio": true,
                                "point_count": 1,
                            },
                        },
                        {
                            "index": 1,
                            "selected": "v:0",
                            "available": "v:0",
                            "duration": 2.0,
                            "error": "已停止",
                            "error_kind": "stopped",
                        },
                    ],
                },
            })
            .to_string(),
        )
        .expect("带部分结果的终态")
    };
    let files = [
        request_file("/media/a.mkv", ""),
        request_file("/media/b.mkv", ""),
    ];
    let file_names = vec!["/media/a.mkv".to_owned(), "/media/b.mkv".to_owned()];
    for (state, error, cancelled) in [
        ("failed", Some("ffprobe 读取包数据失败"), false),
        ("cancelled", None, true),
    ] {
        let parsed = parsed(state, error);
        let mut outcome = BitrateRetrievalOutcome::default();
        outcome.analyses.insert(0, full.clone());
        let status = parsed.assemble_bitrate_results(outcome);
        assert_eq!(
            status.state,
            if cancelled {
                RunState::Cancelled
            } else {
                RunState::Failed
            }
        );
        if let Some(error) = error {
            assert_eq!(status.error.as_deref(), Some(error));
        }
        let mut tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
        tracker.begin(&file_names);
        let actions = tracker.on_status(&status);
        assert!(
            actions.iter().any(|action| matches!(
                action,
                BitrateAction::SetResult { index: 0, analysis } if analysis == &full
            )),
            "部分结果应先应用：{actions:?}"
        );
        assert!(actions.iter().any(|action| matches!(
            action,
            BitrateAction::SetError {
                index: 1,
                kind: BitrateFileErrorKind::Stopped,
                error,
            } if error == "已停止"
        )));
        let state_ui = BitrateRunState::new();
        state_ui.begin(&files, BitratePrecision::PerSecond, BitrateView::Both);
        apply_bitrate_actions(&state_ui, actions);
        let snapshot = state_ui.snapshot();
        assert!(snapshot.finished && !snapshot.running);
        assert_eq!(snapshot.cancelled, cancelled);
        assert_eq!(snapshot.files[0].status, BitrateFileStatus::Done);
        assert_eq!(snapshot.files[0].analysis.as_ref(), Some(&full));
        assert_eq!(snapshot.files[1].status, BitrateFileStatus::Stopped);
        if !cancelled {
            assert!(tracker.is_terminal() && !tracker.is_cancelled());
        } else {
            assert!(tracker.is_terminal() && tracker.is_cancelled());
        }
    }
}

#[test]
fn bitrate_points_request_and_run_not_found_message_match_contract() {
    assert_eq!(
        RUN_NOT_FOUND_MESSAGE,
        "运行记录不存在（可能已过期，或服务已重启）"
    );
    assert!(!RUN_NOT_FOUND_MESSAGE.contains("服务重启后运行状态丢失"));
    assert_eq!(BITRATE_POINTS_PAGE_SIZE, 8_192);
    assert_eq!(BITRATE_POINTS_PAGE_LIMIT_MAX, 8_192);
    assert_eq!(BITRATE_RESULT_FETCH_ERROR_PREFIX, "获取比特率结果失败：");

    let request = bitrate_points_request("bitrate-9", 2, 8192, BITRATE_POINTS_PAGE_SIZE);
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.path,
        "/api/v1/tools/runs/bitrate-9/bitrate/files/2/points?offset=8192&limit=8192"
    );
    assert!(request.body.is_none());
    assert!(!request.csrf, "GET 分页请求不携带 CSRF");
}

#[test]
fn bitrate_session_end_and_stale_generation_cleanup() {
    assert!(bitrate_fetch_allowed(true, true));
    assert!(!bitrate_fetch_allowed(false, true), "会话结束必须停止取页");
    assert!(!bitrate_fetch_allowed(true, false), "代际变化必须丢弃结果");
    assert_eq!(
        BITRATE_SESSION_END_MESSAGE,
        "登录已过期，已停止跟踪比特率分析（任务可能仍在运行）"
    );

    let files = [
        request_file("/media/a.mkv", ""),
        request_file("/media/b.mkv", ""),
    ];
    let state = BitrateRunState::new();
    state.begin(&files, BitratePrecision::PerSecond, BitrateView::Both);
    let full = bitrate_summary(1).into_analysis(vec![point(0.0)]);
    state.set_result(0, full.clone());
    state.begin_file(1);
    let file_names = vec!["/media/a.mkv".to_owned(), "/media/b.mkv".to_owned()];
    let mut tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    tracker.begin(&file_names);
    assert!(
        abort_bitrate_tracking(&mut tracker, &state),
        "活动运行应被会话结束清理"
    );
    let snapshot = state.snapshot();
    assert!(snapshot.finished && !snapshot.running && !snapshot.cancelled);
    assert_eq!(snapshot.files[0].status, BitrateFileStatus::Done);
    assert_eq!(snapshot.files[0].analysis.as_ref(), Some(&full));
    assert_eq!(snapshot.files[1].status, BitrateFileStatus::Failed);
    assert_eq!(snapshot.files[1].error, BITRATE_SESSION_END_MESSAGE);
    assert!(snapshot.files[1].analysis.is_none());
    assert!(
        !abort_bitrate_tracking(&mut tracker, &state),
        "已结束的运行不再重复清理"
    );

    // A late terminal response after the session-end reset is ignored.
    let late = parse_run_status(r#"{"id":"bitrate-1","tool":"bitrate","state":"completed"}"#)
        .expect("迟到终态");
    assert!(
        tracker
            .on_status(&assemble_without_points(&late))
            .is_empty(),
        "会话结束重置后不得再应用旧运行状态"
    );
}

#[test]
fn quality_run_metrics_and_errors_map() {
    // Request metrics are all four indicators in snake_case.
    let job = quality_job();
    let body = quality_body(&job, false, None);
    assert_eq!(body["metrics"], json!(["psnr", "ssim", "vmaf", "xpsnr"]));

    let commands = quality_commands();
    let plans = quality_cell_plans(&commands);
    assert_eq!(plans.len(), 4);
    assert_eq!(plans[2].metric, QualityMetric::Vmaf);
    assert!(plans[2].prefailed.is_some(), "VMAF 预失败项应保留原因");
    assert!(plans[0].prefailed.is_none());

    // Notice parsing for all four metrics.
    for (label, metric) in [
        ("PSNR", QualityMetric::Psnr),
        ("SSIM", QualityMetric::Ssim),
        ("VMAF", QualityMetric::Vmaf),
        ("XPSNR", QualityMetric::Xpsnr),
    ] {
        let text = format!("质量评测完成（{label}，候选 /media/cand.mp4）：41.2500");
        let notice = parse_quality_notice(&text).expect("notice 应可解析");
        assert_eq!(notice.metric, metric);
        assert_eq!(notice.candidate, "/media/cand.mp4");
        assert!((notice.summary - 41.25).abs() < f64::EPSILON);
    }
    assert_eq!(parse_quality_notice("无关通知"), None);
    assert_eq!(
        parse_quality_notice("质量评测完成（VMAF，候选 /media/cand.mp4）：NaN"),
        None
    );

    // Running progress -> BeginMetric; notices -> FinishMetric; completed ->
    // unresolved cells fail with a Chinese reason.
    let mut tracker = QualityTracker::new(plans.clone());
    let status = |state: &str, message: Option<&str>, error: Option<&str>| {
        parse_run_status(
            &json!({
                "id": "quality-1",
                "tool": "quality",
                "state": state,
                "progress": {"message": message},
                "error": error,
            })
            .to_string(),
        )
        .expect("状态")
    };
    assert!(
        tracker
            .on_status(&status("running", Some("质量评测：/media/ref.mp4"), None))
            .is_empty()
    );
    assert_eq!(
        tracker.on_status(&status("running", Some("PSNR：/media/cand.mp4"), None)),
        vec![QualityAction::BeginMetric {
            path: "/media/cand.mp4".to_owned(),
            metric: QualityMetric::Psnr,
        }]
    );
    assert_eq!(
        tracker.on_status(&status("running", Some("SSIM：/media/cand.mp4"), None)),
        vec![QualityAction::BeginMetric {
            path: "/media/cand.mp4".to_owned(),
            metric: QualityMetric::Ssim,
        }]
    );
    assert_eq!(
        tracker.on_notice("质量评测完成（PSNR，候选 /media/cand.mp4）：41.2500"),
        Some(QualityAction::FinishMetric {
            path: "/media/cand.mp4".to_owned(),
            metric: QualityMetric::Psnr,
            summary: 41.25,
        })
    );
    // Duplicate notices are ignored.
    assert_eq!(
        tracker.on_notice("质量评测完成（PSNR，候选 /media/cand.mp4）：41.2500"),
        None
    );
    assert_eq!(
        tracker.on_notice("质量评测完成（SSIM，候选 /media/cand.mp4）：0.9800"),
        Some(QualityAction::FinishMetric {
            path: "/media/cand.mp4".to_owned(),
            metric: QualityMetric::Ssim,
            summary: 0.98,
        })
    );
    // Unknown candidate notice is ignored.
    assert_eq!(
        tracker.on_notice("质量评测完成（PSNR，候选 /media/other.mp4）：1.0"),
        None
    );
    let completed = tracker.on_status(&status("completed", None, None));
    // Completion only finishes the run: unresolved cells are marked failed by
    // `QualityRunState::finish` (per-metric results arrive via notice events,
    // including possibly after the terminal poll).
    assert_eq!(
        completed,
        vec![QualityAction::Finish {
            cancelled: false,
            error: None,
        }]
    );
    assert!(tracker.is_terminal());
    // A notice arriving after the terminal poll still fills in its summary.
    assert_eq!(
        tracker.on_notice("质量评测完成（XPSNR，候选 /media/cand.mp4）：38.0000"),
        Some(QualityAction::FinishMetric {
            path: "/media/cand.mp4".to_owned(),
            metric: QualityMetric::Xpsnr,
            summary: 38.0,
        })
    );

    // Failed status maps the server error to unresolved cells + run finish.
    let mut tracker = QualityTracker::new(plans.clone());
    let failed = tracker.on_status(&status("failed", None, Some("服务端质量评测失败")));
    match failed.as_slice() {
        [
            QualityAction::FailCells { cells, error },
            QualityAction::Finish {
                cancelled: false,
                error: Some(finish_error),
            },
        ] => {
            assert_eq!(cells.len(), 3, "PSNR/SSIM/XPSNR 未完成项应失败：{cells:?}");
            assert_eq!(error, "服务端质量评测失败");
            assert_eq!(finish_error, "服务端质量评测失败");
        }
        other => panic!("quality failed 映射错误：{other:?}"),
    }

    // Cancelled maps to Finish{cancelled:true}; DELETE accepted too.
    let mut tracker = QualityTracker::new(plans.clone());
    assert_eq!(
        tracker.on_status(&status("cancelled", None, None)),
        vec![QualityAction::Finish {
            cancelled: true,
            error: None,
        }]
    );
    let mut tracker = QualityTracker::new(plans.clone());
    assert_eq!(
        tracker.on_cancel_accepted(),
        vec![QualityAction::Finish {
            cancelled: true,
            error: None,
        }]
    );
    assert!(tracker.is_terminal() && tracker.is_cancelled());

    // Apply the actions to the real UI QualityRunState.
    let state = QualityRunState::new();
    state.begin_with_timing(
        "/media/ref.mp4",
        &["/media/cand.mp4".to_owned()],
        &[24.0],
        1.5,
        &job.metrics,
        "手动模型：vmaf_v0.6.1",
        false,
    );
    let mut tracker = QualityTracker::new(plans);
    for (path, metric, prefailed) in [
        ("/media/cand.mp4", QualityMetric::Psnr, None),
        ("/media/cand.mp4", QualityMetric::Ssim, None),
        (
            "/media/cand.mp4",
            QualityMetric::Vmaf,
            Some("参考视频没有视频流"),
        ),
        ("/media/cand.mp4", QualityMetric::Xpsnr, None),
    ] {
        state.begin_file(path);
        match prefailed {
            Some(error) => {
                state.begin_metric(path, metric);
                state.fail_metric(path, metric, error);
            }
            None => state.begin_metric(path, metric),
        }
        let _ = (path, metric);
    }
    let _ = tracker.on_status(&status("running", Some("PSNR：/media/cand.mp4"), None));
    let _ = tracker.on_status(&status("running", Some("SSIM：/media/cand.mp4"), None));
    for notice in [
        "质量评测完成（PSNR，候选 /media/cand.mp4）：41.2500",
        "质量评测完成（SSIM，候选 /media/cand.mp4）：0.9800",
    ] {
        if let Some(QualityAction::FinishMetric {
            path,
            metric,
            summary,
        }) = tracker.on_notice(notice)
        {
            state.finish_metric(
                &path,
                metric,
                &QualityResult {
                    summary: Some(summary),
                    frames: Vec::new(),
                    model_note: None,
                    ..Default::default()
                },
            );
        }
    }
    for action in tracker.on_status(&status("completed", None, None)) {
        match action {
            QualityAction::BeginMetric { path, metric } => {
                state.begin_metric(&path, metric);
            }
            QualityAction::FinishMetric {
                path,
                metric,
                summary,
            } => {
                state.finish_metric(
                    &path,
                    metric,
                    &QualityResult {
                        summary: Some(summary),
                        frames: Vec::new(),
                        model_note: None,
                        ..Default::default()
                    },
                );
            }
            QualityAction::FinishMetricDetailed { notice } => {
                state.finish_metric(
                    &notice.candidate,
                    notice.metric,
                    &QualityResult {
                        summary: Some(notice.summary),
                        error: notice.error,
                        sampled: notice.sampled,
                        processed_frames: notice.processed_frames,
                        total_frames: notice.total_frames,
                        frame_step: notice.frame_step,
                        first_frame: notice.first_frame,
                        start_seconds: notice.start_seconds,
                        actual_model: notice.actual_model,
                        frames: Vec::new(),
                        model_note: None,
                    },
                );
            }
            QualityAction::FailCells { cells, error } => {
                for (path, metric) in cells {
                    state.fail_metric(&path, metric, &error);
                }
            }
            QualityAction::Finish { cancelled, error } => {
                state.finish(cancelled, error.as_deref());
            }
        }
    }
    let snapshot = state.snapshot();
    assert!(snapshot.finished && !snapshot.running && !snapshot.cancelled);
    let file = &snapshot.files[0];
    assert_eq!(
        file.cells[metric_index(QualityMetric::Psnr)].state,
        QualityCellState::Done
    );
    assert_eq!(
        file.cells[metric_index(QualityMetric::Psnr)].summary,
        Some(41.25)
    );
    assert_eq!(
        file.cells[metric_index(QualityMetric::Ssim)].state,
        QualityCellState::Done
    );
    assert_eq!(
        file.cells[metric_index(QualityMetric::Ssim)].summary,
        Some(0.98)
    );
    let vmaf = &file.cells[metric_index(QualityMetric::Vmaf)];
    assert_eq!(vmaf.state, QualityCellState::Failed);
    assert_eq!(vmaf.error, "参考视频没有视频流");
    let xpsnr = &file.cells[metric_index(QualityMetric::Xpsnr)];
    assert_eq!(xpsnr.state, QualityCellState::Failed);
    assert!(snapshot.error.is_empty());
}

#[test]
fn cancel_calls_delete_and_marks_cancelled() {
    let request = cancel_run_request("extract-7");
    assert_eq!(request.method, "DELETE");
    assert_eq!(request.path, "/api/v1/tools/runs/extract-7");
    assert!(request.csrf, "取消是写请求，需携带 CSRF");
    assert!(request.body.is_none());
    assert_eq!(run_status_request("extract-7").method, "GET");
    assert_eq!(
        run_status_request("extract-7").path,
        "/api/v1/tools/runs/extract-7"
    );
    assert!(!run_status_request("extract-7").csrf);

    assert_eq!(map_cancel_response(204, ""), CancelOutcome::Accepted);
    assert_eq!(map_cancel_response(200, "{}"), CancelOutcome::Accepted);
    assert_eq!(map_cancel_response(409, ""), CancelOutcome::AlreadyFinished);
    assert_eq!(map_cancel_response(404, ""), CancelOutcome::NotFound);
    let failed = map_cancel_response(
        500,
        r#"{"error":{"code":"internal","message":"服务器内部错误"}}"#,
    );
    assert_eq!(
        failed,
        CancelOutcome::Failed {
            message: "服务器内部错误".to_owned()
        }
    );
    assert_eq!(
        CancelOutcome::AlreadyFinished,
        map_cancel_response(409, r#"{"error":{"code":"conflict","message":"x"}}"#)
    );

    // Trackers mark the run cancelled on DELETE accepted and stop polling.
    let mut extract = ExtractTracker::default();
    extract.begin(1);
    assert_eq!(
        extract.on_cancel_accepted(),
        vec![ExtractAction::Finish { cancelled: true }]
    );
    assert!(extract.is_terminal() && extract.is_cancelled());

    let mut bitrate = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    bitrate.begin(&["/media/a.mkv".to_owned()]);
    assert_eq!(
        bitrate.on_cancel_accepted(),
        vec![ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::Finish { cancelled: true }]
    );
    assert!(bitrate.is_terminal() && bitrate.is_cancelled());

    let mut quality = QualityTracker::new(vec![QualityCellPlan {
        path: "/media/cand.mp4".to_owned(),
        metric: QualityMetric::Psnr,
        prefailed: None,
    }]);
    assert_eq!(
        quality.on_cancel_accepted(),
        vec![QualityAction::Finish {
            cancelled: true,
            error: None,
        }]
    );
    assert!(quality.is_terminal() && quality.is_cancelled());
    // Terminal runs ignore a second cancel request.
    assert!(quality.on_cancel_accepted().is_empty());
    assert!(extract.on_cancel_accepted().is_empty());
    assert!(bitrate.on_cancel_accepted().is_empty());
}

#[test]
fn capabilities_missing_disables_and_explains() {
    // Missing capabilities: tools are disabled with a Chinese reason and no
    // VMAF model/HDR/CUDA claims are fabricated.
    let mut state = ToolsCapabilitiesState::default();
    assert!(!state.is_loaded());
    let reason = state.disabled_reason().expect("缺失时应给出原因");
    assert!(!reason.is_empty());
    assert!(state.vmaf_model_names().is_empty());
    assert!(!state.vmaf_hdr());
    assert!(!state.vmaf_cuda());

    // While a request is in flight the reason says it is loading.
    let seq = state.begin_request();
    assert!(state.is_requested());
    assert!(
        state
            .disabled_reason()
            .expect("加载中")
            .contains("正在加载 FFmpeg 能力")
    );
    let error = "FFmpeg 未配置：请在容器内挂载 FFmpeg 目录（如 /opt/ffmpeg）";
    assert!(state.apply_error(seq, error));
    assert!(!state.is_loaded());
    let reason = state.disabled_reason().expect("失败原因");
    assert_eq!(reason, format!("FFmpeg 能力不可用：{error}"));

    // Successful capabilities load: enabled + VMAF fields mapped.
    let seq = state.begin_request();
    let body = json!({
        "ffmpeg": "/opt/ffmpeg/ffmpeg",
        "version": "ffmpeg version 9.0.3 Copyright (c) 2000-2026",
        "encoders": ["libx264", "libx265"],
        "filters": ["libvmaf", "libvmaf_cuda", "whisper"],
        "hwaccels": ["vaapi"],
        "formats": ["matroska"],
        "vmaf_models": ["vmaf_v0.6.1", "vmaf_4k_v0.6.1"],
        "vmaf_hdr": true,
        "vmaf_cuda": true,
    })
    .to_string();
    assert!(state.apply_body(seq, &body));
    assert!(state.is_loaded());
    assert_eq!(state.disabled_reason(), None);
    assert_eq!(
        state.vmaf_model_names(),
        vec!["vmaf_v0.6.1".to_owned(), "vmaf_4k_v0.6.1".to_owned()]
    );
    assert!(state.vmaf_hdr());
    assert!(state.vmaf_cuda());
    assert_eq!(state.error(), None);

    // Stale responses (after invalidation) are dropped.
    let stale = state.begin_request();
    state.invalidate();
    assert!(!state.accept(stale));
    assert!(!state.apply_body(stale, &body));
    assert!(!state.is_loaded());
    assert!(state.disabled_reason().is_some());
    // Malformed capabilities response disables with a Chinese parse error.
    let seq = state.begin_request();
    assert!(state.apply_body(seq, "not json"));
    assert!(
        state
            .error()
            .is_some_and(|error| error.contains("解析失败"))
    );
    assert!(
        parse_capabilities(r#"{"ffmpeg":"/f","version":"9.0.3","vmaf_hdr":true}"#)
            .expect("最小能力响应")
            .vmaf_hdr
    );
    assert!(parse_capabilities("not json").is_err());
    assert_eq!(capabilities_request().path, "/api/v1/tools/capabilities");
    assert_eq!(
        parse_version_numbers("ffmpeg version 9.0.3 Copyright"),
        (9, 0, 3)
    );
    assert_eq!(parse_version_numbers("ffmpeg version n7.1"), (7, 1, 0));

    // UI-side reason consumed by the tool pages (shared helper) matches: without
    // FFmpeg the pages disable actions and explain the no-mount guidance.
    let app = AppState::new(
        ffmpegfreeui_rs_core::settings::DataPaths::from_root(
            std::env::temp_dir().join("ffmpegfreeui-rs-task12-capabilities"),
        ),
        ffmpegfreeui_rs_core::settings::Settings::default(),
    );
    assert_eq!(
        app.capabilities_disabled_reason().as_deref(),
        Some(FFMPEG_NO_BINARY_MESSAGE)
    );
    assert!(FFMPEG_NO_BINARY_MESSAGE.contains("FFmpeg"));
}

#[test]
fn vmaf_model_check_envelope_maps_to_ui_state() {
    // 未启动/重启后：check=null（不伪造检查状态）；最小缺省信封也可解析。
    let empty = parse_vmaf_model_check_envelope(r#"{"check":null,"vmaf_models":[]}"#)
        .expect("空信封应可解析");
    assert_eq!(empty.check, None);
    assert_eq!(empty.scan_error, None);
    assert!(empty.vmaf_models.is_empty());
    assert_eq!(
        parse_vmaf_model_check_envelope("{}").expect("缺省字段"),
        VmafModelCheckEnvelope::default()
    );

    // 运行中：进度/总数/当前模型/CUDA。
    let running = parse_vmaf_model_check_envelope(
        &json!({
            "check": {
                "running": true, "finished": false, "cancelled": false,
                "total": 2, "checked": 1,
                "current_model": "vmaf_v0.6.1",
                "other_models": ["vmaf_v0.6.1"],
                "cuda_available": true
            },
            "vmaf_models": ["vmaf_v0.6.1", "vmaf_v1.0.16_3d0h"]
        })
        .to_string(),
    )
    .expect("运行中信封应可解析");
    let state = VmafModelCheckState::new();
    let snapshot = running.check.clone().expect("check");
    assert!(snapshot.running && !snapshot.finished && !snapshot.cancelled);
    assert_eq!((snapshot.total, snapshot.checked), (2, 1));
    assert_eq!(snapshot.current_model, "vmaf_v0.6.1");
    assert_eq!(snapshot.other_models, vec!["vmaf_v0.6.1".to_owned()]);
    assert!(snapshot.cuda_available);
    assert_eq!(snapshot.error, None);
    state.apply_snapshot(snapshot);
    assert_eq!(state.snapshot(), running.check.clone().unwrap());
    assert_eq!(
        running.vmaf_models,
        vec!["vmaf_v0.6.1".to_owned(), "vmaf_v1.0.16_3d0h".to_owned()]
    );

    // 完成：other_models 追加、finished、无错误。
    let finished = parse_vmaf_model_check_envelope(
        &json!({
            "check": {
                "running": false, "finished": true, "cancelled": false,
                "total": 1, "checked": 1,
                "current_model": "vmaf_v0.6.1",
                "other_models": ["vmaf_v0.6.1"],
                "cuda_available": false
            },
            "vmaf_models": ["vmaf_v0.6.1"]
        })
        .to_string(),
    )
    .expect("完成信封应可解析");
    state.apply_snapshot(finished.check.clone().expect("check"));
    let snapshot = state.snapshot();
    assert!(snapshot.finished && !snapshot.running);
    assert_eq!(snapshot.other_models, vec!["vmaf_v0.6.1".to_owned()]);
    assert_eq!(snapshot.error, None);

    // 扫描/滤镜错误：快照 error 与信封 scan_error 都映射为可展示中文。
    let failed = parse_vmaf_model_check_envelope(
        &json!({
            "check": {
                "finished": true, "total": 0, "checked": 0,
                "error": "当前 FFmpeg 不支持 libvmaf 滤镜"
            },
            "scan_error": "当前 FFmpeg 不支持 libvmaf 滤镜",
            "vmaf_models": []
        })
        .to_string(),
    )
    .expect("错误信封应可解析");
    assert_eq!(
        failed.scan_error.as_deref(),
        Some("当前 FFmpeg 不支持 libvmaf 滤镜")
    );
    let snapshot = failed.check.clone().expect("check");
    assert_eq!(
        snapshot.error.as_deref(),
        Some("当前 FFmpeg 不支持 libvmaf 滤镜")
    );
    assert!(snapshot.finished);
    state.apply_snapshot(snapshot);
    assert_eq!(
        state.snapshot().error.as_deref(),
        Some("当前 FFmpeg 不支持 libvmaf 滤镜")
    );

    // 取消：cancelled=true，不追加其他模型。
    let cancelled = parse_vmaf_model_check_envelope(
        &json!({
            "check": {
                "running": false, "finished": true, "cancelled": true,
                "total": 1, "checked": 1, "cuda_available": false
            },
            "vmaf_models": ["vmaf_v0.6.1"]
        })
        .to_string(),
    )
    .expect("取消信封应可解析");
    state.apply_snapshot(cancelled.check.clone().expect("check"));
    let snapshot = state.snapshot();
    assert!(snapshot.finished && snapshot.cancelled && snapshot.other_models.is_empty());
    assert_eq!(snapshot.error, None);

    // 空候选：服务端 finished=true、total=0（UI 显示「未检测到可用的其他 VMAF 模型」）。
    let empty_candidates = parse_vmaf_model_check_envelope(
        &json!({
            "check": {
                "running": false, "finished": true, "cancelled": false,
                "total": 0, "checked": 0, "cuda_available": false
            },
            "vmaf_models": []
        })
        .to_string(),
    )
    .expect("空候选信封应可解析");
    let snapshot = empty_candidates.check.clone().expect("check");
    assert!(snapshot.finished && snapshot.total == 0 && snapshot.other_models.is_empty());
    state.apply_snapshot(snapshot);
    assert!(state.snapshot().finished && state.snapshot().other_models.is_empty());

    // 本地取消标志不被后续服务端快照回退。
    let cancelling = VmafModelCheckState::new();
    cancelling.request_cancel();
    cancelling.apply_snapshot(VmafModelCheckSnapshot {
        running: true,
        total: 1,
        ..VmafModelCheckSnapshot::default()
    });
    assert!(cancelling.snapshot().cancelled);

    // 最新 vmaf_models 同步进能力缓存（检查后模型列表刷新）；未加载能力时忽略。
    let mut caps = ToolsCapabilitiesState::default();
    caps.apply_vmaf_models(vec!["ignored".to_owned()]);
    assert!(
        caps.vmaf_model_names().is_empty(),
        "未加载能力时不应凭空写入模型"
    );
    let seq = caps.begin_request();
    assert!(caps.apply_body(
        seq,
        r#"{"ffmpeg":"/opt/ffmpeg/ffmpeg","version":"ffmpeg version 9.0.3","encoders":[],"filters":["libvmaf"],"hwaccels":[],"formats":[],"vmaf_models":["vmaf_v0.6.1neg","vmaf_v1.0.16_3d0h"],"vmaf_hdr":false,"vmaf_cuda":false}"#
    ));
    assert_eq!(
        caps.vmaf_model_names(),
        vec!["vmaf_v0.6.1neg".to_owned(), "vmaf_v1.0.16_3d0h".to_owned()]
    );
    caps.apply_vmaf_models(vec!["vmaf_v0.6.1".to_owned()]);
    assert_eq!(caps.vmaf_model_names(), vec!["vmaf_v0.6.1".to_owned()]);
    assert!(caps.disabled_reason().is_none());

    // 非法响应：中文解析错误。
    let error = parse_vmaf_model_check_envelope("not json").expect_err("应报错");
    assert!(error.contains("解析失败"));
}

#[test]
fn vmaf_model_check_requests_use_csrf_and_paths() {
    let get = vmaf_model_check_request();
    assert_eq!(get.method, "GET");
    assert_eq!(get.path, VMAF_MODEL_CHECK_PATH);
    assert_eq!(get.path, "/api/v1/tools/vmaf-model-check");
    assert!(!get.csrf, "GET 只需会话");
    assert!(get.body.is_none());

    let start = start_vmaf_model_check_request();
    assert_eq!(start.method, "POST");
    assert_eq!(start.path, VMAF_MODEL_CHECK_PATH);
    assert!(start.csrf, "启动是写请求，需 CSRF+Origin");
    assert!(start.body.is_none());

    let cancel = cancel_vmaf_model_check_request();
    assert_eq!(cancel.method, "DELETE");
    assert_eq!(cancel.path, VMAF_MODEL_CHECK_PATH);
    assert!(cancel.csrf, "取消是写请求，需 CSRF+Origin");
    assert!(cancel.body.is_none());

    assert!(
        (300..=500).contains(&VMAF_CHECK_POLL_INTERVAL_MS),
        "轮询间隔应在 300-500ms：{VMAF_CHECK_POLL_INTERVAL_MS}"
    );
    // 服务端错误信封映射为可展示中文（409 并发/已结束、503 无 FFmpeg）。
    assert_eq!(
        api_error_message(
            409,
            r#"{"error":{"code":"conflict","message":"已有 VMAF 模型检查正在进行，请稍候或先取消"}}"#
        ),
        "已有 VMAF 模型检查正在进行，请稍候或先取消"
    );
    assert!(
        api_error_message(
            503,
            r#"{"error":{"code":"service_unavailable","message":"无法检查其他 VMAF 模型：未配置 FFmpeg"}}"#
        )
        .contains("无法检查其他 VMAF 模型")
    );
}

#[test]
fn no_web_unsupported_vmaf_constants_or_disabled_reason() {
    // 源码级回归守卫（VMAF 逐模型检查取代旧限制）：旧禁用常量/原因/锚点全部移除；
    // 质量页刷新/菜单/取消锚点与 apply_snapshot 仍在。
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let cases: [(&str, &[&str]); 4] = [
        (
            "src/core/tools.rs",
            &[
                "VMAF_MODEL_CHECK_UNSUPPORTED_REASON",
                "vmaf_model_check_availability",
                "Web 端不支持逐个检查",
            ],
        ),
        (
            "src/tools.rs",
            &[
                "VMAF_MODEL_CHECK_UNSUPPORTED_REASON",
                "unsupported_reason",
                "Web 端不支持逐个检查",
                "vmaf_check_disabled_reason",
            ],
        ),
        (
            "../ui/src/pages/tools/mod.rs",
            &[
                "VMAF_MODEL_CHECK_UNSUPPORTED_REASON",
                "vmaf_check_disabled_reason",
                "Web 端不支持逐个检查",
            ],
        ),
        (
            "../ui/src/pages/tools/quality.rs",
            &[
                "vmaf_check_disabled_reason",
                "model_refresh_disabled",
                "Web 端不支持逐个检查",
            ],
        ),
    ];
    for (path, needles) in cases {
        let source = std::fs::read_to_string(manifest.join(path))
            .unwrap_or_else(|error| panic!("读取 {path} 失败：{error}"));
        for needle in needles {
            assert!(
                !source.contains(needle),
                "{path} 不应再包含旧 Web 禁用内容：{needle}"
            );
        }
    }
    let quality = std::fs::read_to_string(manifest.join("../ui/src/pages/tools/quality.rs"))
        .expect("读取 quality.rs 失败");
    for anchor in [
        "tools.quality.model_refresh",
        "tools.quality.model_check_other",
        "tools.quality.model_cancel",
        "apply_snapshot",
    ] {
        assert!(quality.contains(anchor), "quality.rs 应保留 {anchor}");
    }
}

#[test]
fn probe_cache_returns_async_pending_without_blocking() {
    assert_eq!(
        ffmpegfreeui_rs_ui::pages::tools::PROBE_PENDING_MESSAGE,
        ffmpegfreeui_rs_ui_web::core::tools::PROBE_PENDING_MESSAGE
    );
    assert!(ffmpegfreeui_rs_ui::pages::tools::is_probe_pending(
        ffmpegfreeui_rs_ui_web::core::tools::PROBE_PENDING_MESSAGE
    ));

    let path = std::path::Path::new("/media/ref.mp4");
    let mut cache = ProbeCache::new();
    assert!(cache.is_empty());
    // First lookup: caller must start the async probe (no blocking).
    assert!(matches!(
        cache.lookup(FfmpegFeature::Extract, path),
        ProbeLookup::Start
    ));
    assert_eq!(cache.pending_count(), 1);
    // Repeated lookups while in flight: explicit pending, no duplicate request.
    assert!(matches!(
        cache.lookup(FfmpegFeature::Extract, path),
        ProbeLookup::Pending
    ));
    assert_eq!(cache.pending_count(), 1);
    // Same path with another feature is a separate cache entry.
    assert!(matches!(
        cache.lookup(FfmpegFeature::Quality, path),
        ProbeLookup::Start
    ));
    assert_eq!(cache.pending_count(), 2);
    assert_eq!(cache.len(), 2);

    // Resolve with the server body: derived fields (fps) are recomputed.
    cache.resolve_body(FfmpegFeature::Extract, path, MEDIA_JSON);
    assert_eq!(cache.pending_count(), 1);
    match cache.lookup(FfmpegFeature::Extract, path) {
        ProbeLookup::Cached(Ok(media)) => {
            assert_eq!(media.streams.len(), 4);
            assert_eq!(
                media.streams[0].fps,
                Some(24000.0 / 1001.0),
                "parse_media_info_json 应重算 fps"
            );
            assert_eq!(media.primary_video().expect("视频流").width, Some(1920));
        }
        other => panic!("应命中缓存成功结果：{other:?}"),
    }
    assert_eq!(cache.pending_count(), 1);

    // Failure is returned once (never cached until logout); the next lookup
    // re-triggers the probe (see `probe_failure_is_retryable_and_can_succeed`).
    cache.resolve_result(
        FfmpegFeature::Quality,
        path,
        Err("路径超出媒体根范围".to_owned()),
    );
    assert_eq!(cache.pending_count(), 0);
    match cache.lookup(FfmpegFeature::Quality, path) {
        ProbeLookup::Cached(Err(message)) => assert_eq!(message, "路径超出媒体根范围"),
        other => panic!("应命中缓存失败结果：{other:?}"),
    }

    // Invalidating all entries re-arms the probe (feature paths changed).
    cache.invalidate_all();
    assert!(cache.is_empty());
    assert_eq!(cache.pending_count(), 0);
    assert!(matches!(
        cache.lookup(FfmpegFeature::Extract, path),
        ProbeLookup::Start
    ));

    // Malformed probe body is a Chinese error.
    assert!(
        parse_probe_response("not json")
            .expect_err("非法响应应报错")
            .contains("解析失败")
    );
    let request = probe_request(FfmpegFeature::Extract, path);
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/v1/tools/probe");
    assert!(request.csrf);
    let body: Value = serde_json::from_str(request.body.as_deref().expect("body")).expect("JSON");
    assert_eq!(body["path"], json!("/media/ref.mp4"));
    assert_eq!(body["feature"], json!("extract"));
    let _ = &mut cache;
}

#[test]
fn probe_failure_is_retryable_and_can_succeed() {
    let path = std::path::Path::new("/media/ref.mp4");
    let mut cache = ProbeCache::new();
    assert!(matches!(
        cache.lookup(FfmpegFeature::Quality, path),
        ProbeLookup::Start
    ));
    cache.resolve_result(
        FfmpegFeature::Quality,
        path,
        Err("路径超出媒体根范围".to_owned()),
    );
    assert_eq!(cache.pending_count(), 0);
    // The failure is reported once to the caller...
    match cache.lookup(FfmpegFeature::Quality, path) {
        ProbeLookup::Cached(Err(message)) => assert_eq!(message, "路径超出媒体根范围"),
        other => panic!("应返回缓存的失败结果一次：{other:?}"),
    }
    // ...and is not cached until logout: the next lookup retries.
    assert!(cache.is_empty(), "失败结果不得永久留在缓存中");
    assert!(matches!(
        cache.lookup(FfmpegFeature::Quality, path),
        ProbeLookup::Start
    ));
    assert_eq!(cache.pending_count(), 1);
    // The retried request can succeed with the same key.
    cache.resolve_body(FfmpegFeature::Quality, path, MEDIA_JSON);
    assert_eq!(cache.pending_count(), 0);
    match cache.lookup(FfmpegFeature::Quality, path) {
        ProbeLookup::Cached(Ok(media)) => {
            assert_eq!(media.streams.len(), 4);
            assert_eq!(media.primary_video().expect("视频流").width, Some(1920));
        }
        other => panic!("重试成功后应命中成功结果：{other:?}"),
    }
    // A successful cached result is still reused until invalidation.
    assert!(matches!(
        cache.lookup(FfmpegFeature::Quality, path),
        ProbeLookup::Cached(Ok(_))
    ));
}

#[test]
fn capabilities_retry_after_failure_recovers() {
    let body = json!({
        "ffmpeg": "/opt/ffmpeg/ffmpeg",
        "version": "ffmpeg version 9.0.3 Copyright (c) 2000-2026",
        "encoders": ["libx264"],
        "filters": ["libvmaf"],
        "hwaccels": ["vaapi"],
        "formats": ["matroska"],
        "vmaf_models": ["vmaf_v0.6.1"],
        "vmaf_hdr": true,
        "vmaf_cuda": false,
    })
    .to_string();
    let mut state = ToolsCapabilitiesState::default();
    // First load fails (e.g. FFmpeg not configured yet / 503).
    let first = state.begin_request();
    assert!(state.apply_error(
        first,
        "探测 FFmpeg 能力失败（ffmpeg）：无法启动 ffmpeg（ffmpeg）：No such file"
    ));
    assert!(!state.is_loaded());
    assert!(
        !state.is_requested(),
        "失败后必须允许再次请求，不得直到登出都不重试"
    );
    assert!(
        state
            .disabled_reason()
            .expect("失败原因")
            .contains("FFmpeg 能力不可用")
    );

    // The next operation / periodic retry starts a new generation; the stale
    // generation can no longer overwrite the new result.
    let second = state.begin_request();
    assert_ne!(second, first);
    assert!(
        state
            .disabled_reason()
            .expect("加载中")
            .contains("正在加载 FFmpeg 能力")
    );
    assert!(!state.apply_body(first, &body), "旧代次响应应被丢弃");
    assert!(!state.is_loaded());
    assert!(state.apply_body(second, &body), "重试应能成功加载");
    assert!(state.is_loaded());
    assert_eq!(state.disabled_reason(), None);
    assert!(!state.is_requested());
    assert_eq!(state.vmaf_model_names(), vec!["vmaf_v0.6.1".to_owned()]);
    assert!(state.vmaf_hdr());
    assert!(!state.vmaf_cuda());

    // A malformed body is also a retryable failure, not a terminal state.
    state.invalidate();
    let third = state.begin_request();
    assert!(state.apply_body(third, "not json"));
    assert!(!state.is_loaded());
    assert!(!state.is_requested(), "解析失败后应允许重试");
    assert!(
        state
            .error()
            .is_some_and(|error| error.contains("解析失败"))
    );
    let fourth = state.begin_request();
    assert!(state.apply_body(fourth, &body));
    assert!(state.is_loaded());
    assert_eq!(state.disabled_reason(), None);

    // Transport errors likewise leave the state retryable.
    state.invalidate();
    let fifth = state.begin_request();
    assert!(state.apply_error(fifth, "加载工具能力失败：网络错误"));
    assert!(!state.is_requested());
    let sixth = state.begin_request();
    assert!(state.apply_body(sixth, &body));
    assert!(state.is_loaded());
}

#[test]
fn media_info_maps_to_stream_selector_data() {
    let media = media();
    let data = stream_selector_data(&media);
    assert_eq!(data.stream_count(), 3);
    assert_eq!(data.video.len(), 1);
    assert_eq!(data.audio.len(), 1);
    assert_eq!(data.subtitle.len(), 1);
    let video = &data.video[0];
    assert_eq!(video.index, 0);
    assert_eq!(video.kind, StreamKind::Video);
    assert_eq!(video.resolution, "1920x1080");
    assert_eq!(video.fps, "24fps");
    assert_eq!(video.bitrate, "3000kbps");
    assert_eq!(video.codec, "h264 (High)");
    assert_eq!(video.pixel_format, "yuv420p");
    assert_eq!(video.language, "eng");
    assert_eq!(video.title, "Main");
    let audio = &data.audio[0];
    assert_eq!(audio.index, 0);
    assert_eq!(audio.channels, "stereo");
    assert_eq!(audio.sample_rate, "48000Hz");
    assert_eq!(audio.bitrate, "640kbps");
    assert_eq!(audio.codec, "aac (LC)");
    assert_eq!(audio.language, "jpn");
    let subtitle = &data.subtitle[0];
    assert_eq!(subtitle.codec, "subrip");
    assert_eq!(subtitle.language, "chi");
    assert_eq!(subtitle.title, "Simplified");

    // The stream-probe state can be filled from the mapped data (Ready).
    let state = StreamProbeState::from_ready(data.clone());
    match state.snapshot() {
        StreamProbeSnapshot::Ready(ready) => assert_eq!(ready, data),
        other => panic!("应为 Ready：{other:?}"),
    }
}

#[test]
fn extract_request_reconstructed_from_commands() {
    let media = media();
    let video = ExtractTarget::from_media(&media, 0).expect("视频目标");
    let audio = ExtractTarget::from_media(&media, 1).expect("音频目标");
    let attachment = ExtractTarget::from_media(&media, 3).expect("附件目标");
    assert_eq!(attachment.type_index, 0);
    let source = std::path::Path::new("/media/ref.mp4");
    let commands = vec![
        build_extract_command(
            source,
            &video,
            std::path::Path::new("/media/out/ref_v0_h264.h264"),
        )
        .expect("视频抽流命令"),
        build_extract_command(
            source,
            &audio,
            std::path::Path::new("/media/out/ref_a0_aac.aac"),
        )
        .expect("音频抽流命令"),
        build_extract_command(
            source,
            &attachment,
            std::path::Path::new("/media/out/font.ttf"),
        )
        .expect("附件抽流命令"),
    ];
    let (output_dir, targets) =
        extract_request_from_commands(&commands, &media).expect("应可重建抽流请求");
    assert_eq!(output_dir, "/media/out");
    assert_eq!(targets.len(), 3);
    assert_eq!(targets[0].stream.index, 0);
    assert_eq!(targets[0].type_index, 0);
    assert_eq!(targets[1].stream.index, 1);
    assert_eq!(targets[1].type_index, 0);
    assert_eq!(targets[2].stream.codec_type, "attachment");
    assert_eq!(targets[2].type_index, 0);

    // Relative/empty output dir: no parent dir -> empty (source directory).
    let command =
        build_extract_command(source, &audio, std::path::Path::new("out.aac")).expect("相对输出");
    let (output_dir, targets) =
        extract_request_from_commands(&[command], &media).expect("应可重建");
    assert_eq!(output_dir, "");
    assert_eq!(targets.len(), 1);

    // A command without `-map`/`-dump_attachment` cannot be mapped.
    let unknown = ToolCommand::new(
        ToolProgram::Ffmpeg,
        vec!["-i".to_owned(), "/media/ref.mp4".to_owned()],
        "未知命令",
        None,
    );
    let error = extract_request_from_commands(&[unknown], &media).expect_err("应报错");
    assert!(error.contains("无法从抽流命令解析"));
    assert!(extract_request_from_commands(&[], &media).is_err());
    // Unknown stream index is a Chinese error.
    let missing = ToolCommand::new(
        ToolProgram::Ffmpeg,
        vec!["-map".to_owned(), "0:99".to_owned(), "out.bin".to_owned()],
        "无效流",
        Some(PathBuf::from("/media/out/out.bin")),
    );
    assert!(
        extract_request_from_commands(&[missing], &media)
            .expect_err("越界流应报错")
            .contains("流 #99")
    );
    let _ = audio;
}

#[test]
fn plan_blocks_errors_and_reports_warnings() {
    let plan = parse_plan(
        &json!({
            "name": "合并任务 120000",
            "commands": [{"program": "ffmpeg", "argv": ["-i", "a"], "display": "ffmpeg -i a"}],
            "warnings": ["提示一"],
            "errors": [],
        })
        .to_string(),
    )
    .expect("计划");
    assert_eq!(plan.name, "合并任务 120000");
    assert_eq!(plan.commands.len(), 1);
    assert_eq!(plan.commands[0].display, "ffmpeg -i a");
    assert_eq!(
        plan_gate(&plan),
        PlanGate::Proceed {
            warnings: vec!["提示一".to_owned()]
        }
    );

    let blocked = parse_plan(
        &json!({
            "name": "",
            "commands": [],
            "warnings": [],
            "errors": ["缺少 whisper 滤镜", "Whisper 模型文件不存在"],
        })
        .to_string(),
    )
    .expect("计划");
    match plan_gate(&blocked) {
        PlanGate::Block { errors } => {
            assert_eq!(errors.len(), 2);
            assert_eq!(errors[0], "缺少 whisper 滤镜");
        }
        other => panic!("错误应阻断运行：{other:?}"),
    }
    assert!(parse_plan("not json").is_err());

    let plan_request = plan_request(ToolKind::Quality, &json!({"reference": "/media/ref.mp4"}));
    assert_eq!(plan_request.method, "POST");
    assert_eq!(plan_request.path, "/api/v1/tools/quality/plan");
    assert!(plan_request.csrf);
    assert_eq!(
        serde_json::from_str::<Value>(plan_request.body.as_deref().expect("body")).expect("JSON"),
        json!({"reference": "/media/ref.mp4"})
    );
    let run_request = run_request(ToolKind::Mux, &json!({"output": "/media/out.mkv"}));
    assert_eq!(run_request.path, "/api/v1/tools/mux/run");
    assert!(run_request.csrf);
    assert_eq!(
        api_error_message(
            422,
            r#"{"error":{"code":"invalid_request","message":"输出目录不存在"}}"#
        ),
        "输出目录不存在"
    );
    assert!(api_error_message(503, "upstream down").contains("503"));
}

#[test]
fn structured_quality_notice_maps_2se_and_sampling_fields() {
    let text = r#"质量评测结果（SSIM，候选 /media/cand.mp4）：{"metric":"ssim","candidate":"/media/cand.mp4","summary":0.951,"error":0.0008,"sampled":true,"processed_frames":600,"total_frames":900,"frame_step":1,"first_frame":25,"start_seconds":1.0,"actual_model":"vmaf_v1.0.16_3d0h"}"#;
    let notice = parse_quality_result_notice(text).expect("结构化通知可解析");
    assert_eq!(notice.metric, QualityMetric::Ssim);
    assert_eq!(notice.candidate, "/media/cand.mp4");
    assert_eq!(notice.summary, 0.951);
    assert_eq!(notice.error, Some(0.0008));
    assert!(notice.sampled);
    assert_eq!(notice.processed_frames, 600);
    assert_eq!(notice.total_frames, 900);
    assert_eq!(notice.frame_step, 1);
    assert_eq!(notice.first_frame, 25);
    assert_eq!(notice.start_seconds, 1.0);
    assert_eq!(notice.actual_model.as_deref(), Some("vmaf_v1.0.16_3d0h"));
    assert!(
        parse_quality_notice(text).is_none(),
        "结构化通知不应被旧的纯数值解析器误读"
    );
    let mut tracker = QualityTracker::new(quality_cell_plans(&quality_commands()));
    let action = tracker.on_notice(text).expect("结构化通知应映射为结果动作");
    match action {
        QualityAction::FinishMetricDetailed { notice: parsed } => {
            assert_eq!(parsed.metric, QualityMetric::Ssim);
            assert_eq!(parsed.error, Some(0.0008));
            assert_eq!(parsed.processed_frames, 600);
            assert_eq!(parsed.total_frames, 900);
        }
        other => panic!("结构化通知应产生 FinishMetricDetailed：{other:?}"),
    }
    // 旧通知同帧不重复映射（后到的纯数值通知忽略）。
    assert!(
        tracker
            .on_notice("质量评测完成（SSIM，候选 /media/cand.mp4）：0.9500")
            .is_none()
    );
    // +∞ 成绩（完全相同的画面）以字符串传递，解析后仍为无穷大估计值。
    let infinite = r#"质量评测结果（PSNR，候选 /media/cand.mp4）：{"metric":"psnr","candidate":"/media/cand.mp4","summary":"Infinity","error":null,"sampled":false,"processed_frames":750,"total_frames":750,"frame_step":1,"first_frame":0,"start_seconds":0.0,"actual_model":null}"#;
    let notice = parse_quality_result_notice(infinite).expect("无穷成绩结构化通知可解析");
    assert_eq!(notice.summary, f64::INFINITY);
    assert_eq!(notice.processed_frames, 750);
    assert!(!notice.sampled);
    // 旧纯数值通知仍按旧动作映射。
    let mut legacy = QualityTracker::new(quality_cell_plans(&quality_commands()));
    assert_eq!(
        legacy.on_notice("质量评测完成（PSNR，候选 /media/cand.mp4）：41.0000"),
        Some(QualityAction::FinishMetric {
            path: "/media/cand.mp4".to_owned(),
            metric: QualityMetric::Psnr,
            summary: 41.0,
        })
    );
}

// ---------------------------------------------------------------------------
// Quality page persistence model (`GET/PUT/POST /api/v1/quality/page*`)
// ---------------------------------------------------------------------------

fn quality_page_document(running: bool, finished: bool, cancelled: bool) -> Value {
    let file_status = if running {
        "running"
    } else if cancelled {
        "cancelled"
    } else {
        "done"
    };
    let psnr_status = if running { "running" } else { "done" };
    let psnr_success = !running;
    let psnr_summary = if running { 0.0 } else { 40.5 };
    json!({
        "version": 4,
        "reference": "/media/ref.mp4",
        "candidates": ["/media/a.mkv"],
        "head": "1",
        "tail": "5",
        "metric_flags": [true, false, true, false],
        "sampling_flags": [false, false, false, false],
        "thresholds": ["0.1", "0.001", "0.1", "0.1"],
        "trim_edges": false,
        "trim_outliers": false,
        "pool_index": 1,
        "subsample_index": 2,
        "model": {"label": "AUTO", "cuda": false, "local": false},
        "local_models": [],
        "chart_metric": 2,
        "evaluation": {
            "reference": "/media/ref.mp4",
            "note": "AUTO",
            "actual_model": "vmaf_v0.6.1",
            "frame_step": 1,
            "running": running,
            "finished": finished,
            "cancelled": cancelled,
            "error": "",
            "metrics": ["PSNR", "VMAF"],
            "log": [],
            "files": [{
                "path": "/media/a.mkv",
                "status": file_status,
                "recent_error": "",
                "fps": 30.0,
                "start_seconds": 0.0,
                "results": {
                    "PSNR": {
                        "status": psnr_status,
                        "success": psnr_success,
                        "summary": psnr_summary,
                        "frames": [40.0, 40.5],
                        "frame_numbers": [3, 4],
                        "fps": 30.0,
                        "start_seconds": 0.0,
                        "frame_step": 1,
                        "processed_frames": 2,
                        "error": "",
                        "actual_model": "",
                        "model_note": "",
                        "error_2se": null,
                        "sampled": false,
                        "total_frames": 10,
                        "first_frame": 3
                    },
                    "VMAF": {
                        "status": "done",
                        "success": true,
                        "summary": 90.5,
                        "frames": [90.5, 91.25],
                        "frame_numbers": [0, 2],
                        "fps": 30.0,
                        "start_seconds": 0.0,
                        "frame_step": 2,
                        "processed_frames": 2,
                        "error": "",
                        "actual_model": "vmaf_v0.6.1",
                        "model_note": "note",
                        "error_2se": 0.25,
                        "sampled": false,
                        "total_frames": 10,
                        "first_frame": 0
                    }
                }
            }]
        }
    })
}

fn quality_page_view(
    document: Option<Value>,
    active_run_id: Option<&str>,
    evaluation_run_id: Option<&str>,
    blocked: Option<QualityPageBlockedInfo>,
) -> QualityPageView {
    QualityPageView {
        document,
        active_run_id: active_run_id.map(str::to_owned),
        evaluation_run_id: evaluation_run_id.map(str::to_owned),
        blocked,
    }
}

fn blocked_info(reason: &str, message: &str) -> QualityPageBlockedInfo {
    QualityPageBlockedInfo {
        reason: reason.to_owned(),
        message: message.to_owned(),
    }
}

#[test]
fn quality_request_body_carries_preserve_and_page_config() {
    let config = QualityPageConfig {
        reference: "/media/ref.mp4".to_owned(),
        candidates: vec!["/media/cand.mp4".to_owned()],
        head: "1".to_owned(),
        chart_metric: 2,
        ..QualityPageConfig::default()
    };
    let body = quality_body(&quality_job(), true, Some(&config));
    assert_eq!(body["preserve_existing"], json!(true));
    let page_config = body.get("page_config").expect("应携带 page_config");
    assert_eq!(page_config, &config.to_json_value());
    assert!(page_config.get("version").is_none());
    assert!(page_config.get("evaluation").is_none());
    let default_body = quality_body(&quality_job(), false, None);
    assert_eq!(default_body["preserve_existing"], json!(false));
    assert!(default_body.get("page_config").is_none());
}

#[test]
fn quality_page_requests_and_paths_match_contract() {
    assert_eq!(QUALITY_PAGE_PATH, "/api/v1/quality/page");
    assert_eq!(QUALITY_PAGE_CONFIG_PATH, "/api/v1/quality/page/config");
    assert_eq!(QUALITY_PAGE_CLEAR_PATH, "/api/v1/quality/page/clear");
    assert_eq!(QUALITY_PAGE_REMOVE_PATH, "/api/v1/quality/page/remove");
    let service = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../service/src/api/mod.rs"),
    )
    .expect("读取 service 路由常量");
    for path in [
        QUALITY_PAGE_PATH,
        QUALITY_PAGE_CONFIG_PATH,
        QUALITY_PAGE_CLEAR_PATH,
        QUALITY_PAGE_REMOVE_PATH,
    ] {
        assert!(
            service.contains(&format!("\"{path}\"")),
            "service 路由应包含 {path}"
        );
    }
    let get = quality_page_get_request();
    assert_eq!(
        (get.method, get.path.as_str()),
        ("GET", "/api/v1/quality/page")
    );
    assert!(!get.csrf && get.body.is_none());
    let config = QualityPageConfig {
        reference: "/media/ref.mp4".to_owned(),
        candidates: vec!["/media/a.mkv".to_owned()],
        chart_metric: 1,
        ..QualityPageConfig::default()
    };
    let put = quality_page_config_request(&config);
    assert_eq!(
        (put.method, put.path.as_str()),
        ("PUT", "/api/v1/quality/page/config")
    );
    assert!(put.csrf);
    assert_eq!(
        serde_json::from_str::<Value>(put.body.as_deref().expect("body")).expect("json"),
        config.to_json_value()
    );
    let value_put = quality_page_config_request_value(&config.to_json_value());
    assert_eq!(value_put.path, QUALITY_PAGE_CONFIG_PATH);
    let clear_all = quality_page_clear_request(None);
    assert_eq!(
        (clear_all.method, clear_all.path.as_str()),
        ("POST", "/api/v1/quality/page/clear")
    );
    assert!(clear_all.csrf);
    assert_eq!(
        serde_json::from_str::<Value>(clear_all.body.as_deref().expect("body")).expect("json"),
        json!({})
    );
    let clear_one = quality_page_clear_request(Some("/media/a.mkv"));
    assert_eq!(
        serde_json::from_str::<Value>(clear_one.body.as_deref().expect("body")).expect("json"),
        json!({"path": "/media/a.mkv"})
    );
    let remove = quality_page_remove_request(
        &["/media/a.mkv".to_owned(), "/media/b.mkv".to_owned()],
        false,
    );
    assert_eq!(
        (remove.method, remove.path.as_str()),
        ("POST", "/api/v1/quality/page/remove")
    );
    assert!(remove.csrf);
    assert_eq!(
        serde_json::from_str::<Value>(remove.body.as_deref().expect("body")).expect("json"),
        json!({"paths": ["/media/a.mkv", "/media/b.mkv"]})
    );
    let remove_all = quality_page_remove_request(&["/ignored.mkv".to_owned()], true);
    assert_eq!(
        serde_json::from_str::<Value>(remove_all.body.as_deref().expect("body")).expect("json"),
        json!({"all": true})
    );
}

#[test]
fn quality_page_view_parses_contract_and_reports_malformed_bodies() {
    let text = json!({
        "document": quality_page_document(false, true, false),
        "active_run_id": null,
        "evaluation_run_id": "run-1",
        "blocked": null,
    })
    .to_string();
    let view = parse_quality_page_view(&text).expect("解析视图");
    assert!(view.document.is_some());
    assert_eq!(view.active_run_id, None);
    assert_eq!(view.evaluation_run_id.as_deref(), Some("run-1"));
    assert!(view.blocked.is_none());
    let empty = parse_quality_page_view(
        r#"{"document":null,"active_run_id":null,"evaluation_run_id":null,"blocked":null}"#,
    )
    .expect("空态");
    assert!(empty.document.is_none() && empty.blocked.is_none());
    let blocked = parse_quality_page_view(
        &json!({
            "document": null,
            "active_run_id": "run-2",
            "evaluation_run_id": "run-2",
            "blocked": {"reason": "corrupt", "message": ""},
        })
        .to_string(),
    )
    .expect("blocked 视图");
    let info = blocked.blocked.expect("blocked");
    assert_eq!(info.reason, "corrupt");
    assert_eq!(info.message, QUALITY_PAGE_BLOCKED_MESSAGE);
    assert!(blocked.document.is_none());
    // blocked wins over a non-null document
    let blocked_doc = parse_quality_page_view(
        &json!({
            "document": {"version": 4},
            "active_run_id": null,
            "evaluation_run_id": null,
            "blocked": {"reason": "invalid", "message": "损坏"},
        })
        .to_string(),
    )
    .expect("blocked 覆盖文档");
    assert!(blocked_doc.document.is_none());
    assert_eq!(
        blocked_doc.blocked.map(|blocked| blocked.message),
        Some("损坏".to_owned())
    );
    assert!(
        parse_quality_page_view(
            r#"{"document":[],"active_run_id":null,"evaluation_run_id":null,"blocked":null}"#
        )
        .is_err(),
        "document 非对象应报错"
    );
    assert!(parse_quality_page_view("not json").is_err());
}

#[test]
fn quality_page_apply_restores_frames_config_and_preserves_active_running() {
    // 空闲视图：文档遗留 running 按共享恢复规则归一为 cancelled，帧/结果仍恢复。
    let stale = quality_page_view(
        Some(quality_page_document(true, false, false)),
        None,
        Some("run-old"),
        None,
    );
    let applied = apply_quality_page_view(&stale);
    assert!(applied.blocked.is_none());
    assert_eq!(applied.active_run_id, None);
    let config = applied.config.expect("配置");
    assert_eq!(config.reference, "/media/ref.mp4");
    assert_eq!(config.candidates, vec!["/media/a.mkv".to_owned()]);
    assert_eq!(config.head, "1");
    assert_eq!(config.tail, "5");
    assert_eq!(config.chart_metric, 2);
    assert_eq!(config.pool_index, 1);
    assert_eq!(config.subsample_index, 2);
    assert_eq!(config.model.label, "AUTO");
    let snapshot = applied.snapshot.expect("快照");
    assert!(!snapshot.running && snapshot.finished && snapshot.cancelled);
    assert_eq!(
        snapshot.metrics,
        vec![QualityMetric::Psnr, QualityMetric::Vmaf]
    );
    let file = &snapshot.files[0];
    assert_eq!(file.state, QualityCellState::Cancelled);
    let psnr = &file.cells[metric_index(QualityMetric::Psnr)];
    assert_eq!(psnr.state, QualityCellState::Cancelled);
    assert_eq!(psnr.frames, vec![(3, 40.0), (4, 40.5)]);
    let vmaf = &file.cells[metric_index(QualityMetric::Vmaf)];
    assert_eq!(vmaf.state, QualityCellState::Done);
    assert_eq!(vmaf.summary, Some(90.5));
    assert_eq!(vmaf.frames, vec![(0, 90.5), (2, 91.25)]);

    // 活动运行：active_run_id + running 文档 → 保留 running 并给出附着 run id。
    let active = quality_page_view(
        Some(quality_page_document(true, false, false)),
        Some("run-1"),
        Some("run-1"),
        None,
    );
    let applied = apply_quality_page_view(&active);
    assert_eq!(applied.active_run_id.as_deref(), Some("run-1"));
    let snapshot = applied.snapshot.expect("活动快照");
    assert!(snapshot.running && !snapshot.finished && !snapshot.cancelled);
    let file = &snapshot.files[0];
    assert_eq!(file.state, QualityCellState::Running);
    let psnr = &file.cells[metric_index(QualityMetric::Psnr)];
    assert_eq!(psnr.state, QualityCellState::Running);
    assert_eq!(psnr.frames, vec![(3, 40.0), (4, 40.5)]);
    let vmaf = &file.cells[metric_index(QualityMetric::Vmaf)];
    assert_eq!(vmaf.state, QualityCellState::Done);
    assert_eq!(vmaf.frames, vec![(0, 90.5), (2, 91.25)]);

    // 终态视图：finished 保留（不归一为 cancelled），含 frames。
    let done = quality_page_view(
        Some(quality_page_document(false, true, false)),
        None,
        Some("run-1"),
        None,
    );
    let applied = apply_quality_page_view(&done);
    let snapshot = applied.snapshot.expect("终态快照");
    assert!(!snapshot.running && snapshot.finished && !snapshot.cancelled);
    assert_eq!(
        snapshot.files[0].cells[metric_index(QualityMetric::Vmaf)].summary,
        Some(90.5)
    );
}

#[test]
fn quality_page_apply_migrates_legacy_config_and_handles_blocked() {
    let legacy = json!({
        "version": 3,
        "reference": "/old/ref.mkv",
        "candidates": ["/old/a.mkv"],
        "start": "1",
        "duration": "10",
        "metric_flags": [true, false, true, false],
    });
    let view = quality_page_view(Some(legacy), None, None, None);
    let applied = apply_quality_page_view(&view);
    let config = applied.config.expect("迁移配置");
    assert_eq!(config.head, "1");
    assert_eq!(config.tail, "11");
    assert_eq!(config.sampling_flags, [false; 4]);
    assert!(applied.snapshot.is_none());
    assert_eq!(applied.active_run_id, None);

    let blocked = quality_page_view(
        None,
        Some("run-1"),
        Some("run-1"),
        Some(blocked_info("version_newer", "版本较新")),
    );
    let applied = apply_quality_page_view(&blocked);
    assert!(applied.config.is_none());
    assert!(applied.snapshot.is_none());
    assert_eq!(applied.active_run_id, None);
    assert_eq!(
        applied
            .blocked
            .as_ref()
            .map(|blocked| blocked.reason.as_str()),
        Some("version_newer")
    );
}

#[test]
fn quality_page_active_attach_requires_active_run_and_running_document() {
    let active = quality_page_view(
        Some(quality_page_document(true, false, false)),
        Some("run-1"),
        Some("run-1"),
        None,
    );
    assert_eq!(
        quality_page_active_run_id(&active).as_deref(),
        Some("run-1")
    );
    let idle = quality_page_view(
        Some(quality_page_document(true, false, false)),
        None,
        None,
        None,
    );
    assert_eq!(quality_page_active_run_id(&idle), None);
    let finished_doc = quality_page_view(
        Some(quality_page_document(false, true, false)),
        Some("run-1"),
        Some("run-1"),
        None,
    );
    assert_eq!(
        quality_page_active_run_id(&finished_doc),
        None,
        "文档已结束的运行不附着"
    );
    let blocked = quality_page_view(
        None,
        Some("run-1"),
        Some("run-1"),
        Some(blocked_info("corrupt", "损坏")),
    );
    assert_eq!(quality_page_active_run_id(&blocked), None);
}

#[test]
fn quality_terminal_readback_checks_run_id_generation_and_restores_frames() {
    let finished = quality_page_view(
        Some(quality_page_document(false, true, false)),
        None,
        Some("run-1"),
        None,
    );
    match decide_terminal_readback(&finished, "run-1") {
        QualityTerminalReadback::Apply(snapshot) => {
            assert!(!snapshot.running && snapshot.finished && !snapshot.cancelled);
            let vmaf = &snapshot.files[0].cells[metric_index(QualityMetric::Vmaf)];
            assert_eq!(vmaf.frames, vec![(0, 90.5), (2, 91.25)]);
            assert_eq!(vmaf.summary, Some(90.5));
            let psnr = &snapshot.files[0].cells[metric_index(QualityMetric::Psnr)];
            assert_eq!(psnr.frames, vec![(3, 40.0), (4, 40.5)]);
        }
        other => panic!("应回读应用：{other:?}"),
    }
    match decide_terminal_readback(&finished, "run-other") {
        QualityTerminalReadback::Stale {
            active_run_id,
            evaluation_run_id,
        } => {
            assert_eq!(active_run_id, None);
            assert_eq!(evaluation_run_id.as_deref(), Some("run-1"));
        }
        other => panic!("归属不符应丢弃：{other:?}"),
    }
    let new_active = quality_page_view(
        Some(quality_page_document(false, true, false)),
        Some("run-2"),
        Some("run-1"),
        None,
    );
    match decide_terminal_readback(&new_active, "run-1") {
        QualityTerminalReadback::Stale { active_run_id, .. } => {
            assert_eq!(active_run_id.as_deref(), Some("run-2"));
        }
        other => panic!("新运行活动应丢弃旧回读：{other:?}"),
    }
    let no_eval_id = quality_page_view(
        Some(quality_page_document(false, true, false)),
        None,
        None,
        None,
    );
    assert!(matches!(
        decide_terminal_readback(&no_eval_id, "run-1"),
        QualityTerminalReadback::Stale { .. }
    ));
    let blocked = quality_page_view(
        None,
        None,
        Some("run-1"),
        Some(blocked_info("corrupt", "损坏")),
    );
    match decide_terminal_readback(&blocked, "run-1") {
        QualityTerminalReadback::Blocked(info) => assert_eq!(info.reason, "corrupt"),
        other => panic!("blocked 应单独上报：{other:?}"),
    }
    let empty = quality_page_view(None, None, Some("run-1"), None);
    assert!(matches!(
        decide_terminal_readback(&empty, "run-1"),
        QualityTerminalReadback::Empty
    ));
    let still_running = quality_page_view(
        Some(quality_page_document(true, false, false)),
        None,
        Some("run-1"),
        None,
    );
    assert!(matches!(
        decide_terminal_readback(&still_running, "run-1"),
        QualityTerminalReadback::Empty
    ));

    assert!(quality_readback_allowed(true, 3, 3));
    assert!(!quality_readback_allowed(true, 3, 4));
    assert!(!quality_readback_allowed(false, 3, 3));
    assert_eq!(
        quality_page_http_error(
            QUALITY_PAGE_LOAD_FAILED_MESSAGE,
            500,
            r#"{"error":{"code":"internal","message":"读取质量评测页面状态失败"}}"#
        ),
        "读取质量评测页面状态失败",
        "固定服务端消息不重复加前缀"
    );
    let not_found = quality_page_http_error(QUALITY_PAGE_LOAD_FAILED_MESSAGE, 404, "missing");
    assert!(
        not_found.starts_with("读取质量评测页面状态失败：HTTP 404"),
        "{not_found}"
    );
    let save_err = quality_page_http_error(
        QUALITY_PAGE_SAVE_FAILED_MESSAGE,
        409,
        r#"{"error":{"code":"conflict","message":"质量评测页面状态文件损坏或版本不兼容，已保留原文件并暂停自动保存。"}}"#,
    );
    assert!(save_err.contains("质量评测页面状态文件损坏或版本不兼容"));
    assert_eq!(
        quality_page_transport_error(QUALITY_PAGE_LOAD_FAILED_MESSAGE, "offline"),
        "读取质量评测页面状态失败：offline"
    );
}

#[test]
fn quality_config_saver_merges_single_flight_and_retries() {
    let mut saver = QualityConfigSaver::new();
    let a = json!({"head": "1"});
    let b = json!({"head": "2"});
    let c = json!({"head": "3"});
    assert_eq!(saver.request(a.clone()), Some(a.clone()));
    assert!(saver.busy());
    assert_eq!(saver.in_flight(), Some(&a));
    assert_eq!(saver.request(b.clone()), None);
    assert_eq!(saver.pending(), Some(&b));
    assert_eq!(saver.request(c.clone()), None);
    assert_eq!(saver.pending(), Some(&c), "合并为最新配置");
    assert_eq!(saver.on_success(), Some(c.clone()));
    assert_eq!(saver.last_saved(), Some(&a));
    assert_eq!(saver.in_flight(), Some(&c));
    assert_eq!(saver.on_success(), None);
    assert_eq!(saver.last_saved(), Some(&c));
    assert!(!saver.busy());
    assert_eq!(saver.request(c.clone()), None, "相同配置不重复保存");

    let d = json!({"head": "4"});
    assert_eq!(saver.request(d.clone()), Some(d.clone()));
    assert_eq!(saver.on_failure(QualityConfigSaveKind::Retry), None);
    assert_eq!(saver.pending(), Some(&d));
    assert_eq!(saver.retry(), Some(d.clone()));
    assert_eq!(saver.on_failure(QualityConfigSaveKind::RunActive), None);
    assert_eq!(saver.pending(), Some(&d));
    assert_eq!(saver.retry(), Some(d.clone()));
    assert_eq!(saver.on_success(), None);

    let e = json!({"head": "5"});
    let f = json!({"head": "6"});
    assert_eq!(saver.request(e.clone()), Some(e.clone()));
    assert_eq!(saver.request(f.clone()), None);
    assert_eq!(
        saver.on_failure(QualityConfigSaveKind::Fatal),
        Some(f.clone()),
        "Fatal 只丢弃失败体，仍发送期间合并的新配置"
    );
    assert_eq!(saver.in_flight(), Some(&f));
    assert_eq!(saver.on_failure(QualityConfigSaveKind::Fatal), None);
    assert!(!saver.busy());

    let g = json!({"head": "7"});
    assert_eq!(saver.request(g.clone()), Some(g));
    assert_eq!(saver.on_failure(QualityConfigSaveKind::Blocked), None);
    assert!(!saver.busy(), "blocked 后不再积压");

    let h = json!({"head": "8"});
    saver.defer(h.clone());
    assert_eq!(saver.pending(), Some(&h), "运行中冻结只积压最新配置");
    assert_eq!(saver.retry(), Some(h.clone()));
    assert_eq!(saver.on_success(), None);

    let i = json!({"head": "9"});
    saver.defer(i.clone());
    saver.sync_loaded(Some(i.clone()));
    assert_eq!(saver.pending(), None);
    assert_eq!(saver.last_saved(), Some(&i));
    saver.defer(json!({"head": "10"}));
    saver.discard_pending();
    assert_eq!(saver.pending(), None);
    saver.on_session_end();
    assert!(!saver.busy());
    assert_eq!(saver.last_saved(), None);
}

#[test]
fn quality_config_save_kind_classifies_conflicts_and_retryable_errors() {
    assert_eq!(
        quality_config_save_kind(204, ""),
        QualityConfigSaveKind::Saved
    );
    assert_eq!(
        quality_config_save_kind(200, "{}"),
        QualityConfigSaveKind::Saved
    );
    let run_active = r#"{"error":{"code":"conflict","message":"质量评测正在运行，暂不能保存页面配置","details":{"reason":"quality_run_active"}}}"#;
    assert_eq!(
        quality_config_save_kind(409, run_active),
        QualityConfigSaveKind::RunActive
    );
    let blocked = r#"{"error":{"code":"conflict","message":"质量评测页面状态文件损坏或版本不兼容，已保留原文件并暂停自动保存。","details":{"reason":"quality_page_blocked"}}}"#;
    assert_eq!(
        quality_config_save_kind(409, blocked),
        QualityConfigSaveKind::Blocked
    );
    assert_eq!(
        quality_config_save_kind(409, r#"{"error":{"code":"conflict","message":"x"}}"#),
        QualityConfigSaveKind::Fatal
    );
    assert_eq!(
        quality_config_save_kind(422, r#"{"error":{"code":"invalid_request","message":"x"}}"#),
        QualityConfigSaveKind::Fatal
    );
    assert_eq!(
        quality_config_save_kind(413, "{}"),
        QualityConfigSaveKind::Fatal
    );
    for status in [408, 429, 500, 503] {
        assert_eq!(
            quality_config_save_kind(status, "{}"),
            QualityConfigSaveKind::Retry,
            "HTTP {status} 应可重试"
        );
    }
    assert_eq!(
        quality_conflict_reason(blocked).as_deref(),
        Some("quality_page_blocked")
    );
    assert_eq!(quality_conflict_reason("nope"), None);
}

#[test]
fn quality_tracker_attach_keeps_restored_results_and_polls_active_run() {
    let active_view = quality_page_view(
        Some(quality_page_document(true, false, false)),
        Some("run-1"),
        Some("run-1"),
        None,
    );
    let snapshot = apply_quality_page_view(&active_view)
        .snapshot
        .expect("活动快照");
    let state = QualityRunState::new();
    assert!(state.restore_snapshot(snapshot.clone()));
    let restored: QualityRunSnapshot = state.snapshot();
    assert!(restored.running);
    assert_eq!(
        restored.files[0].cells[metric_index(QualityMetric::Vmaf)].frames,
        vec![(0, 90.5), (2, 91.25)]
    );

    let mut tracker = QualityTracker::attach(&snapshot);
    assert_eq!(tracker.cells().len(), 2);
    assert!(!tracker.is_terminal());
    let running = parse_run_status(
        r#"{"id":"run-1","tool":"quality","state":"running","progress":{"message":"PSNR：/media/a.mkv"}}"#,
    )
    .expect("运行状态");
    assert_eq!(
        tracker.on_status(&running),
        vec![QualityAction::BeginMetric {
            path: "/media/a.mkv".to_owned(),
            metric: QualityMetric::Psnr,
        }]
    );
    assert!(
        tracker
            .on_notice(r#"质量评测结果（VMAF，候选 /media/a.mkv）：{"summary":1.0}"#)
            .is_none(),
        "已恢复的 Done 单元不得被迟到通知覆盖"
    );
    let failed =
        parse_run_status(r#"{"id":"run-1","tool":"quality","state":"failed","error":"磁盘已满"}"#)
            .expect("失败状态");
    let actions = tracker.on_status(&failed);
    match actions.first() {
        Some(QualityAction::FailCells { cells, error }) => {
            assert_eq!(
                cells,
                &vec![("/media/a.mkv".to_owned(), QualityMetric::Psnr)],
                "只失败未恢复的单元"
            );
            assert_eq!(error, "磁盘已满");
        }
        other => panic!("失败应只标记未完成单元：{other:?}"),
    }
    assert!(tracker.is_terminal());
    assert!(matches!(
        actions.last(),
        Some(QualityAction::Finish {
            cancelled: false,
            error: Some(_)
        })
    ));

    let mut notice_tracker = QualityTracker::attach(&snapshot);
    let notice = "质量评测结果（PSNR，候选 /media/a.mkv）：{\"summary\":41.0,\"error\":0.1,\"sampled\":true,\"processed_frames\":2,\"total_frames\":10,\"frame_step\":1,\"first_frame\":3,\"start_seconds\":0.0,\"actual_model\":null}";
    assert!(matches!(
        notice_tracker.on_notice(notice),
        Some(QualityAction::FinishMetricDetailed { .. })
    ));
    let completed = parse_run_status(r#"{"id":"run-1","tool":"quality","state":"completed"}"#)
        .expect("完成状态");
    assert_eq!(
        notice_tracker.on_status(&completed),
        vec![QualityAction::Finish {
            cancelled: false,
            error: None,
        }]
    );

    let finished_view = quality_page_view(
        Some(quality_page_document(false, true, true)),
        None,
        Some("run-2"),
        None,
    );
    let finished = apply_quality_page_view(&finished_view)
        .snapshot
        .expect("终态快照");
    assert!(finished.finished && finished.cancelled);
    let tracker = QualityTracker::attach(&finished);
    assert!(tracker.is_terminal() && tracker.is_cancelled());
}

fn quality_config_json(candidates: &[&str], head: &str) -> Value {
    QualityPageConfig {
        candidates: candidates.iter().map(|path| (*path).to_owned()).collect(),
        head: head.to_owned(),
        ..QualityPageConfig::default()
    }
    .to_json_value()
}

#[test]
fn quality_remove_baseline_realigns_candidates_for_readd_and_remove_all() {
    let c_ab = quality_config_json(&["/a.mkv", "/b.mkv"], "1");
    let c_a = quality_config_json(&["/a.mkv"], "1");
    // 纯基线对齐：remove 单文件/全部只移除 candidates，其余字段保留；缺失基线保持 None。
    assert_eq!(
        remove_candidates_from_config(Some(&c_ab), &["/b.mkv".to_owned()], false),
        Some(c_a.clone())
    );
    assert_eq!(
        remove_candidates_from_config(Some(&c_ab), &[], true),
        Some(quality_config_json(&[], "1"))
    );
    assert_eq!(
        remove_candidates_from_config(None, &["/b.mkv".to_owned()], false),
        None
    );

    let mut saver = QualityConfigSaver::new();
    saver.sync_loaded(Some(c_ab.clone()));
    // 移除最后一个候选（b）：服务端 remove 改写 candidates，基线必须同步去掉 b，
    // 否则随后按原顺序加回 b 会因配置等于旧基线被 request 跳过（刷新丢候选）。
    saver.begin_removal(c_a.clone());
    assert!(saver.removing());
    assert_eq!(
        saver.finish_removal_success(&["/b.mkv".to_owned()], false),
        None
    );
    assert!(!saver.removing());
    assert_eq!(saver.last_saved(), Some(&c_a));
    assert!(!saver.busy());
    assert_eq!(
        saver.request(c_ab.clone()),
        Some(c_ab.clone()),
        "移除后按原顺序加回候选必须重新发送 PUT"
    );
    assert_eq!(saver.on_success(), None);
    assert_eq!(saver.last_saved(), Some(&c_ab));

    // 移除全部：基线 candidates 变空，再加回原顺序全部候选同样必须重新发送。
    saver.begin_removal(quality_config_json(&[], "1"));
    assert_eq!(saver.finish_removal_success(&[], true), None);
    assert_eq!(
        saver.last_saved().map(|config| &config["candidates"]),
        Some(&json!([]))
    );
    assert_eq!(saver.request(c_ab.clone()), Some(c_ab.clone()));
    assert_eq!(saver.on_success(), None);
    assert_eq!(saver.last_saved(), Some(&c_ab));
}

#[test]
fn quality_remove_barrier_settles_in_flight_put_before_server_remove() {
    let c_ab_head1 = quality_config_json(&["/a.mkv", "/b.mkv"], "1");
    let c_ab_head2 = quality_config_json(&["/a.mkv", "/b.mkv"], "2");
    let c_a_head2 = quality_config_json(&["/a.mkv"], "2");
    let mut saver = QualityConfigSaver::new();
    saver.sync_loaded(Some(c_ab_head1.clone()));
    // 一次延迟完成的配置保存（旧体仍含 b）在途。
    assert_eq!(saver.request(c_ab_head2.clone()), Some(c_ab_head2.clone()));
    // 本地移除 b：移除屏障用“移除后 UI 配置”替换待保存；在途 PUT 完成不得链式重发。
    saver.begin_removal(c_a_head2.clone());
    assert!(saver.removing());
    assert_eq!(saver.on_success(), None);
    assert_eq!(
        saver.last_saved(),
        Some(&c_ab_head2),
        "在途 PUT 完成只更新服务端基线"
    );
    assert_eq!(
        saver.pending(),
        Some(&c_a_head2),
        "旧 PUT 完成不得冲掉移除后的待保存配置"
    );
    assert!(saver.in_flight().is_none(), "屏障期间不启动新 PUT");
    // 模拟 remove 在“在途 PUT 已落盘”后成功：基线 = 服务端配置去掉 b = 当前 UI 配置。
    assert_eq!(
        saver.finish_removal_success(&["/b.mkv".to_owned()], false),
        None
    );
    assert_eq!(saver.last_saved(), Some(&c_a_head2));
    assert!(!saver.removing());
    assert!(!saver.busy());
    // UI 重新加回 b（仍为 head=2）：必须重新 PUT，旧在途 PUT 不会回写/复活旧状态。
    assert_eq!(saver.request(c_ab_head2.clone()), Some(c_ab_head2));

    // 变体：在途旧 PUT 失败（Retry）也不得在 remove 后重发旧体；移除后 UI 又编辑，则
    // 在 remove 成功时发送最新 UI 配置（而不是失败旧体或移除时快照）。
    let c_a_head3 = quality_config_json(&["/a.mkv"], "3");
    let mut saver = QualityConfigSaver::new();
    saver.sync_loaded(Some(quality_config_json(&["/a.mkv", "/b.mkv"], "1")));
    assert!(
        saver
            .request(quality_config_json(&["/a.mkv", "/b.mkv"], "2"))
            .is_some()
    );
    saver.begin_removal(c_a_head2.clone());
    assert_eq!(
        saver.request(c_a_head3.clone()),
        None,
        "屏障期间新保存只更新待保存配置"
    );
    assert_eq!(saver.pending(), Some(&c_a_head3));
    assert_eq!(
        saver.on_failure(QualityConfigSaveKind::Retry),
        None,
        "屏障期间旧 PUT 失败不立即重试"
    );
    assert!(saver.in_flight().is_none());
    assert_eq!(saver.pending(), Some(&c_a_head3));
    assert_eq!(
        saver.finish_removal_success(&["/b.mkv".to_owned()], false),
        Some(c_a_head3.clone()),
        "remove 成功后应发送最新 UI 配置（head=3，无 b）"
    );
    assert_eq!(saver.in_flight(), Some(&c_a_head3));
    assert_eq!(saver.on_success(), None);
    assert_eq!(saver.last_saved(), Some(&c_a_head3));
}
