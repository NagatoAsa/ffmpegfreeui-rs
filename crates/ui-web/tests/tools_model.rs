//! tools-host model tests (native, no wasm):
//!
//! - core tool parameters map to the `/tools/{tool}/run` DTO bodies for all six
//!   tools (`tool_request_dto_maps_core_fields`);
//! - `{kind:"task"}`/`{kind:"run"}` responses map to queue vs run state
//!   (`run_kind_maps_to_task_or_run_state`);
//! - extract progress/completed/failed/cancelled map to `ExtractRunState`
//!   actions (`extract_run_progress_completed_failed_cancelled`);
//! - bitrate progress/completed/failed map to `BitrateRunState` without
//!   fabricating analysis values (`bitrate_run_results_map_to_ui`);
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
use ffmpegfreeui_rs_core::tools::ToolCommand;
use ffmpegfreeui_rs_core::tools::ToolProgram;
use ffmpegfreeui_rs_core::tools::bitrate::{BitratePrecision, BitrateView};
use ffmpegfreeui_rs_core::tools::extract::{ExtractTarget, build_extract_command};
use ffmpegfreeui_rs_core::tools::mux::{MuxDefaults, MuxInput, MuxStreamRef};
use ffmpegfreeui_rs_core::tools::quality::{
    QualityCandidate, QualityCommand, QualityJob, QualityMetric, QualityResult, VmafModel, VmafPool,
};
use ffmpegfreeui_rs_core::tools::whisper::{
    WhisperFormat, WhisperGpu, WhisperLanguage, WhisperOptions,
};
use ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::{
    StreamProbeSnapshot, StreamProbeState,
};
use ffmpegfreeui_rs_ui::pages::tools::bitrate::{
    BitrateFileStatus, BitrateRequestFile, BitrateRunState,
};
use ffmpegfreeui_rs_ui::pages::tools::quality::{
    QualityCellState, QualityRunState, VmafModelCheckSnapshot, VmafModelCheckState, metric_index,
};
use ffmpegfreeui_rs_ui::state::{AppState, FFMPEG_NO_BINARY_MESSAGE};
use ffmpegfreeui_rs_ui_web::core::tools::{
    BITRATE_RESULTS_UNAVAILABLE_MESSAGE, CancelOutcome, ExtractAction, ExtractTracker, PlanGate,
    ProbeCache, ProbeLookup, QualityAction, QualityCellPlan, QualityTracker, RunStart, RunState,
    ToolKind, ToolsCapabilitiesState, VMAF_CHECK_POLL_INTERVAL_MS, VMAF_MODEL_CHECK_PATH,
    VmafModelCheckEnvelope, api_error_message, bitrate_body, cancel_run_request,
    cancel_vmaf_model_check_request, capabilities_request, concat_body, extract_body,
    extract_request_from_commands, is_queue_tool, map_cancel_response, mux_body,
    parse_capabilities, parse_plan, parse_probe_response, parse_quality_notice,
    parse_quality_result_notice, parse_run_response, parse_run_status, parse_version_numbers,
    parse_vmaf_model_check_envelope, plan_gate, plan_request, probe_request, quality_body,
    quality_cell_plans, run_request, run_status_request, start_vmaf_model_check_request,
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
    let quality = quality_body(&quality_job());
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
    assert!(quality.get("head").is_none());
    assert!(quality.get("tail").is_none());
    // 关闭抽样时请求 `sampling=false`，阈值保留原值由服务端忽略。
    let mut full_job = quality_job();
    full_job.sampling = ffmpegfreeui_rs_core::tools::quality::QualitySampling::full();
    let full_quality = quality_body(&full_job);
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
    let trim_quality = quality_body(&trim_job);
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
    let local_quality = quality_body(&local_job);
    assert_eq!(local_quality["model"], json!("/models/custom.json"));
    assert!(local_quality.get("duration").is_none());
    assert!(local_quality.get("threads").is_none());
    let mut auto_job = quality_job();
    auto_job.model = None;
    assert!(quality_body(&auto_job).get("model").is_none());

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
fn bitrate_run_results_map_to_ui() {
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
    };
    let files = [
        request_file("/media/a.mkv", ""),
        request_file("/media/b.mkv", "v:0"),
    ];
    let file_names = vec!["/media/a.mkv".to_owned(), "/media/b.mkv".to_owned()];

    // Progress messages name the current file; completion maps every file to
    // "no numeric results available" (frozen DTO) rather than fabricating data.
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
    let actions = tracker.on_status(
        &parse_run_status(r#"{"id":"bitrate-1","tool":"bitrate","state":"completed"}"#)
            .expect("completed"),
    );
    assert_eq!(actions.len(), 3, "{actions:?}");
    for (index, action) in actions.iter().take(2).enumerate() {
        match action {
            ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::MarkUnavailable {
                index: marked,
                message,
            } => {
                assert_eq!(*marked, index);
                assert_eq!(message, BITRATE_RESULTS_UNAVAILABLE_MESSAGE);
            }
            other => panic!("应标记无逐文件结果：{other:?}"),
        }
    }
    assert_eq!(
        actions[2],
        ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::Finish { cancelled: false }
    );
    assert!(tracker.is_terminal());
    assert!(!BITRATE_RESULTS_UNAVAILABLE_MESSAGE.is_empty());
    assert!(BITRATE_RESULTS_UNAVAILABLE_MESSAGE.contains("未获取到逐文件"));
    assert!(!BITRATE_RESULTS_UNAVAILABLE_MESSAGE.contains("Web"));

    // Apply to the real UI BitrateRunState.
    let state = BitrateRunState::new();
    state.begin(&files, BitratePrecision::PerSecond, BitrateView::Both);
    state.begin_file(1);
    for action in actions {
        match action {
            ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::BeginFile(index) => {
                state.begin_file(index);
            }
            ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::MarkUnavailable {
                index,
                message,
            } => {
                state.set_error(index, BitrateFileStatus::Ready, message);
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
        assert_eq!(file.status, BitrateFileStatus::Ready);
        assert_eq!(file.error, BITRATE_RESULTS_UNAVAILABLE_MESSAGE);
        assert!(file.analysis.is_none(), "不得伪造比特率结果");
    }

    // Failed -> fail_all with the server error; cancelled -> finish(cancelled).
    let mut tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    tracker.begin(&file_names);
    let failed = tracker.on_status(
        &parse_run_status(
            r#"{"id":"bitrate-1","tool":"bitrate","state":"failed","error":"ffprobe 读取包数据失败"}"#,
        )
        .expect("failed"),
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
        tracker.on_status(
            &parse_run_status(r#"{"id":"bitrate-1","tool":"bitrate","state":"cancelled"}"#)
                .expect("cancelled")
        ),
        vec![ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::Finish { cancelled: true }]
    );
    let mut tracker = ffmpegfreeui_rs_ui_web::core::tools::BitrateTracker::default();
    tracker.begin(&file_names);
    assert_eq!(
        tracker.on_cancel_accepted(),
        vec![ffmpegfreeui_rs_ui_web::core::tools::BitrateAction::Finish { cancelled: true }]
    );
    assert!(tracker.is_terminal() && tracker.is_cancelled());
}

#[test]
fn quality_run_metrics_and_errors_map() {
    // Request metrics are all four indicators in snake_case.
    let job = quality_job();
    let body = quality_body(&job);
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
