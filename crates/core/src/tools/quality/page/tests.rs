use super::*;
use crate::tools::quality::{QualityResult, VMAF_NON_HDR_ERROR};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_ROOT_SEQ: AtomicU64 = AtomicU64::new(0);

fn test_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ffmpegfreeui-rs-quality-page-{tag}-{}-{}",
        std::process::id(),
        TEST_ROOT_SEQ.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create temp root");
    root
}

fn temp_entries(root: &Path) -> Vec<String> {
    fs::read_dir(root)
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name.contains(".tmp"))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn config_defaults_and_serialization_match_desktop_contract() {
    let config = QualityPageConfig::default();
    assert_eq!(config.reference, "");
    assert_eq!(config.candidates, Vec::<String>::new());
    assert_eq!(config.head, "");
    assert_eq!(config.tail, "");
    assert_eq!(config.metric_flags, [false, true, true, true]);
    assert_eq!(config.sampling_flags, [false, true, true, true]);
    assert_eq!(
        config.thresholds,
        ["0.1", "0.001", "0.1", "0.1"].map(str::to_owned)
    );
    assert!(!config.trim_edges && !config.trim_outliers);
    assert_eq!(config.pool_index, 0);
    assert_eq!(config.subsample_index, 0);
    assert_eq!(config.model, QualityPageModel::default());
    assert!(config.model.is_auto());
    assert_eq!(config.local_models, Vec::<String>::new());
    assert_eq!(config.chart_metric, 0);
    assert_eq!(
        config.selected_metrics(),
        vec![
            QualityMetric::Ssim,
            QualityMetric::Vmaf,
            QualityMetric::Xpsnr
        ]
    );
    assert_eq!(config.subsample_step(), 1);

    let value = config.to_json_value();
    assert_eq!(value["reference"], serde_json::json!(""));
    assert_eq!(
        value["metric_flags"],
        serde_json::json!([false, true, true, true])
    );
    assert_eq!(
        value["sampling_flags"],
        serde_json::json!([false, true, true, true])
    );
    assert_eq!(
        value["thresholds"],
        serde_json::json!(["0.1", "0.001", "0.1", "0.1"])
    );
    assert_eq!(
        value["model"],
        serde_json::json!({"label": "AUTO", "cuda": false, "local": false})
    );
    assert!(value.get("start").is_none() && value.get("duration").is_none());
    assert!(value.get("version").is_none(), "配置对象不含 version");
    assert!(value.get("evaluation").is_none(), "配置对象不含 evaluation");
    assert_eq!(QualityPageConfig::from_document(&value), config);

    // 未启用项的抽样标记不写入配置（与桌面 persisted_config_value 一致）。
    let mut disabled = QualityPageConfig {
        metric_flags: [false, true, true, true],
        sampling_flags: [true, false, true, false],
        ..QualityPageConfig::default()
    };
    disabled.sampling_flags[0] = true;
    assert_eq!(
        disabled.to_json_value()["sampling_flags"],
        serde_json::json!([false, false, true, false])
    );

    assert_eq!(
        metrics_from_flags([true, false, true, false]),
        vec![QualityMetric::Psnr, QualityMetric::Vmaf]
    );
    assert_eq!(metric_index(QualityMetric::Xpsnr), 3);
}

#[test]
fn config_migrates_v1_v3_start_duration_and_prefers_v4_head_tail() {
    let cases: [(&str, &str, &str, &str); 4] = [
        ("01:00", "30", "01:00", "90"),
        ("2", "", "2", ""),
        ("", "15", "", "15"),
        ("2", "abc", "2", ""),
    ];
    for (start, duration, expected_head, expected_tail) in cases {
        let value = serde_json::json!({
            "version": 3,
            "reference": "/old/ref.mkv",
            "candidates": [],
            "start": start,
            "duration": duration,
            "metric_flags": [false, true, true, true],
            "sampling_flags": [false, true, true, true],
        });
        let config = QualityPageConfig::from_document(&value);
        assert_eq!(
            config.head, expected_head,
            "start={start} duration={duration}"
        );
        assert_eq!(
            config.tail, expected_tail,
            "start={start} duration={duration}"
        );
        let saved = config.to_json_value();
        assert_eq!(saved["head"], serde_json::json!(expected_head));
        assert_eq!(saved["tail"], serde_json::json!(expected_tail));
        assert!(saved.get("start").is_none() && saved.get("duration").is_none());
    }

    // v4 配置中的 head/tail 优先，即使同时存在遗留 start/duration。
    let v4 = serde_json::json!({
        "version": 4,
        "reference": "/new/ref.mkv",
        "candidates": [],
        "head": "5",
        "tail": "9",
        "start": "1",
        "duration": "2",
    });
    let config = QualityPageConfig::from_document(&v4);
    assert_eq!(config.head, "5");
    assert_eq!(config.tail, "9");

    // 只要出现 head 或 tail 键，旧 start/duration 就不再迁移（桌面行为）。
    let partial = serde_json::json!({
        "version": 4,
        "head": "7",
        "start": "1",
        "duration": "2",
    });
    let config = QualityPageConfig::from_document(&partial);
    assert_eq!(config.head, "7");
    assert_eq!(config.tail, "");
}

#[test]
fn config_tolerates_missing_and_invalid_fields_and_clamps() {
    // 旧版没有 sampling_flags：启用项按常规全量恢复（sampling 全 false）。
    let legacy = serde_json::json!({
        "metric_flags": [true, false, true, false],
    });
    let config = QualityPageConfig::from_document(&legacy);
    assert_eq!(config.metric_flags, [true, false, true, false]);
    assert_eq!(config.sampling_flags, [false; 4]);
    assert_eq!(config.thresholds, ["0.1", "0.001", "0.1", "0.1"]);
    assert_eq!(config.model, QualityPageModel::default());

    // metric_flags 缺失时不因 sampling_flags 缺失而覆盖默认抽样策略。
    let config = QualityPageConfig::from_document(&serde_json::json!({}));
    assert_eq!(config.metric_flags, [false, true, true, true]);
    assert_eq!(config.sampling_flags, [false, true, true, true]);

    // 阈值：字符串保留，数字转文本；关闭项 sampling 清零；越界下标夹紧。
    let value = serde_json::json!({
        "metric_flags": [false, true, true, "bad"],
        "sampling_flags": [true, true, true, 7],
        "thresholds": ["x", 0.25, null],
        "pool_index": 99,
        "subsample_index": 99,
        "chart_metric": 99,
        "candidates": ["a.mkv", 3, null, "b.mkv"],
        "local_models": ["/models/a.json", 4],
        "trim_edges": "not-bool",
        "trim_outliers": true,
        "model": {"label": "vmaf_v0.6.1", "cuda": true, "local": false},
    });
    let config = QualityPageConfig::from_document(&value);
    assert_eq!(config.metric_flags, [false, true, true, true]);
    assert_eq!(config.sampling_flags, [false, true, true, false]);
    assert_eq!(config.thresholds[0], "x");
    assert_eq!(config.thresholds[1], "0.25");
    assert_eq!(config.thresholds[2], "0.1");
    assert_eq!(config.thresholds[3], "0.1");
    assert_eq!(config.pool_index, POOL_OPTIONS.len() - 1);
    assert_eq!(config.subsample_index, SUBSAMPLE_OPTIONS.len() - 1);
    assert_eq!(config.chart_metric, 3);
    assert_eq!(
        config.candidates,
        vec!["a.mkv".to_owned(), "b.mkv".to_owned()]
    );
    assert_eq!(config.local_models, vec!["/models/a.json".to_owned()]);
    assert!(!config.trim_edges);
    assert!(config.trim_outliers);
    assert_eq!(config.model.label, "vmaf_v0.6.1");
    assert!(config.model.cuda);
    assert!(!config.model.local);
    assert_eq!(config.subsample_step(), 15);

    // AUTO 归一（保留桌面 pending_model 的 AZ 语义）与非法 model 回退。
    let auto = QualityPageConfig::from_document(&serde_json::json!({
        "model": {"label": "auto", "cuda": true, "local": true},
    }));
    assert_eq!(auto.model, QualityPageModel::default());
    let invalid = QualityPageConfig::from_document(&serde_json::json!({"model": []}));
    assert_eq!(invalid.model, QualityPageModel::default());

    let config = QualityPageConfig {
        subsample_index: 9,
        ..QualityPageConfig::default()
    };
    assert_eq!(config.subsample_step(), 1, "越界下标回退 1");
}

#[test]
fn run_model_lifecycle_matches_desktop_and_marks_unselected_waiting() {
    let model = QualityRunModel::new();
    assert!(model.begin(
        "ref.mkv",
        &["a.mkv".to_owned()],
        &[QualityMetric::Psnr, QualityMetric::Vmaf],
        "AUTO → V1 · 3H（vmaf_v1.0.16_3d0h）",
        5,
    ));
    let snapshot = model.snapshot();
    assert!(snapshot.running);
    assert!(!snapshot.finished);
    assert_eq!(snapshot.files.len(), 1);
    assert_eq!(snapshot.frame_step, 5);
    assert_eq!(snapshot.actual_model, "vmaf_v1.0.16_3d0h");
    assert_eq!(snapshot.log, vec!["评测项目：PSNR, VMAF".to_owned()]);
    let file = &snapshot.files[0];
    assert_eq!(file.fps, 0.0);
    assert_eq!(file.cells[0].frame_step, 1);
    assert_eq!(file.cells[2].frame_step, 5);
    assert_eq!(file.cells[1].frame_step, 1);

    assert!(model.begin_file("a.mkv"));
    assert!(model.begin_metric("a.mkv", QualityMetric::Psnr));
    assert!(model.finish_metric(
        "a.mkv",
        QualityMetric::Psnr,
        &QualityResult {
            summary: Some(42.0),
            frames: vec![(0, 42.0)],
            model_note: None,
            ..Default::default()
        },
    ));
    assert!(model.finish(false, None));
    let snapshot = model.snapshot();
    assert!(!snapshot.running);
    assert!(snapshot.finished);
    assert_eq!(snapshot.files[0].state, QualityCellState::Done);
    assert_eq!(snapshot.files[0].cells[0].state, QualityCellState::Done);
    assert_eq!(snapshot.files[0].cells[0].summary, Some(42.0));
    assert_eq!(
        snapshot.files[0].cells[1].state,
        QualityCellState::Waiting,
        "未勾选指标保持未评测"
    );
    assert_eq!(
        snapshot.files[0].cells[3].state,
        QualityCellState::Waiting,
        "未勾选指标保持未评测"
    );

    // finish 把勾选但未开始的单元标失败；取消标已取消。
    let model = QualityRunModel::new();
    model.begin("ref", &["a".to_owned()], &[QualityMetric::Psnr], "note", 1);
    model.finish(false, None);
    assert_eq!(
        model.snapshot().files[0].cells[0].state,
        QualityCellState::Failed
    );
    assert_eq!(
        model.snapshot().files[0].state,
        QualityCellState::Waiting,
        "未 begin_file 的文件状态保持 waiting（桌面既有语义）"
    );

    let model = QualityRunModel::new();
    model.begin("ref", &["a".to_owned()], &[QualityMetric::Psnr], "note", 1);
    model.begin_file("a");
    model.begin_metric("a", QualityMetric::Psnr);
    model.request_cancel();
    assert!(model.cancel_requested());
    model.finish(true, None);
    let snapshot = model.snapshot();
    assert!(snapshot.cancelled && snapshot.finished);
    assert_eq!(
        snapshot.files[0].cells[0].state,
        QualityCellState::Cancelled
    );
    assert!(snapshot.log.iter().any(|line| line == "评测已取消"));

    let model = QualityRunModel::new();
    model.begin("ref", &["a".to_owned()], &[QualityMetric::Psnr], "note", 1);
    model.begin_file("a");
    model.begin_metric("a", QualityMetric::Psnr);
    model.finish(false, Some("评分结果无法解析"));
    let snapshot = model.snapshot();
    assert!(!snapshot.cancelled);
    assert_eq!(snapshot.error, "评分结果无法解析");
    assert_eq!(snapshot.files[0].cells[0].state, QualityCellState::Failed);
    assert_eq!(snapshot.files[0].recent_error, "");
    assert!(
        snapshot
            .log
            .iter()
            .any(|line| line == "评测失败：评分结果无法解析")
    );
}

#[test]
fn run_model_live_frames_cancel_fail_and_reset() {
    let state = QualityRunModel::new();
    state.begin(
        "ref.mkv",
        &["a.mkv".to_owned()],
        &[QualityMetric::Psnr, QualityMetric::Vmaf],
        "AUTO",
        1,
    );
    state.begin_file("a.mkv");
    state.begin_metric("a.mkv", QualityMetric::Psnr);
    state.append_live_frames("a.mkv", QualityMetric::Psnr, &[(0, 40.0), (1, 41.0)]);
    let snapshot = state.snapshot();
    assert!(snapshot.running);
    let cell = &snapshot.files[0].cells[0];
    assert_eq!(cell.state, QualityCellState::Running);
    assert_eq!(cell.summary, None);
    assert_eq!(cell.frames, vec![(0, 40.0), (1, 41.0)]);
    assert_eq!(cell.processed_frames, 2);

    state.append_live_frames("a.mkv", QualityMetric::Psnr, &[(2, 42.0)]);
    state.append_live_frames("a.mkv", QualityMetric::Psnr, &[(1, 41.25)]);
    state.append_live_frames("a.mkv", QualityMetric::Psnr, &[(3, f64::NAN)]);
    let snapshot = state.snapshot();
    let cell = &snapshot.files[0].cells[0];
    assert_eq!(cell.frames, vec![(0, 40.0), (1, 41.25), (2, 42.0)]);
    assert_eq!(cell.processed_frames, 3);

    state.set_processed_frames("a.mkv", QualityMetric::Psnr, 99);
    assert_eq!(state.snapshot().files[0].cells[0].processed_frames, 99);
    state.reset_live_metric("a.mkv", QualityMetric::Psnr);
    let snapshot = state.snapshot();
    let cell = &snapshot.files[0].cells[0];
    assert_eq!(cell.state, QualityCellState::Running);
    assert!(cell.frames.is_empty());
    assert_eq!(cell.processed_frames, 0);

    state.replace_live_frames(
        "a.mkv",
        QualityMetric::Psnr,
        &[
            (2, 42.0),
            (0, 40.0),
            (1, 41.0),
            (1, 41.5),
            (4, f64::INFINITY),
        ],
    );
    let snapshot = state.snapshot();
    assert_eq!(
        snapshot.files[0].cells[0].frames,
        vec![(0, 40.0), (1, 41.0), (2, 42.0)],
        "同帧号去重保留先出现的值"
    );
    state.append_live_frames("a.mkv", QualityMetric::Psnr, &[(0, 38.0), (1, 39.0)]);
    state.request_cancel();
    state.finish(true, None);
    let snapshot = state.snapshot();
    assert!(snapshot.cancelled && snapshot.finished);
    let cell = &snapshot.files[0].cells[0];
    assert_eq!(cell.state, QualityCellState::Cancelled);
    assert_eq!(cell.summary, None);
    assert_eq!(cell.frames, vec![(0, 38.0), (1, 39.0), (2, 42.0)]);
    state.append_live_frames("a.mkv", QualityMetric::Psnr, &[(5, 99.0)]);
    assert_eq!(
        state.snapshot().files[0].cells[0].frames,
        vec![(0, 38.0), (1, 39.0), (2, 42.0)],
        "结束后迟到的实时更新不得再增长"
    );
    state.replace_live_frames("a.mkv", QualityMetric::Psnr, &[(9, 1.0)]);
    assert_eq!(
        state.snapshot().files[0].cells[0].frames,
        vec![(0, 38.0), (1, 39.0), (2, 42.0)]
    );

    let failed = QualityRunModel::new();
    failed.begin(
        "ref.mkv",
        &["a.mkv".to_owned()],
        &[QualityMetric::Ssim],
        "AUTO",
        1,
    );
    failed.begin_file("a.mkv");
    failed.begin_metric("a.mkv", QualityMetric::Ssim);
    failed.replace_live_frames(
        "a.mkv",
        QualityMetric::Ssim,
        &[(0, 0.91), (1, 0.92), (2, 0.93)],
    );
    failed.reset_live_metric("a.mkv", QualityMetric::Ssim);
    failed.replace_live_frames("a.mkv", QualityMetric::Ssim, &[(0, 0.95), (1, 0.96)]);
    failed.fail_metric("a.mkv", QualityMetric::Ssim, "解码失败");
    failed.finish(false, None);
    let snapshot = failed.snapshot();
    let cell = &snapshot.files[0].cells[1];
    assert_eq!(cell.state, QualityCellState::Failed);
    assert_eq!(cell.summary, None);
    assert_eq!(
        cell.frames,
        vec![(0, 0.95), (1, 0.96)],
        "失败项只保留本轮重试已读到的帧"
    );
    assert_eq!(snapshot.files[0].recent_error, "解码失败");
}

#[test]
fn run_model_preserve_existing_keeps_done_and_resets_other_attempts() {
    let state = QualityRunModel::new();
    state.begin(
        "ref.mkv",
        &["dist.mkv".to_owned()],
        &[QualityMetric::Psnr, QualityMetric::Vmaf],
        "AUTO",
        5,
    );
    state.begin_file("dist.mkv");
    state.begin_metric("dist.mkv", QualityMetric::Psnr);
    state.finish_metric(
        "dist.mkv",
        QualityMetric::Psnr,
        &QualityResult {
            summary: Some(42.0),
            frames: vec![(0, 42.0), (1, 43.0)],
            model_note: None,
            ..Default::default()
        },
    );
    state.begin_metric("dist.mkv", QualityMetric::Vmaf);
    state.replace_live_frames("dist.mkv", QualityMetric::Vmaf, &[(0, 12.5), (1, 13.5)]);
    state.fail_metric("dist.mkv", QualityMetric::Vmaf, "旧尝试失败");
    state.finish(false, None);

    assert!(state.begin_with_timing(
        "ref.mkv",
        &["dist.mkv".to_owned()],
        &[30.0],
        1.25,
        &[QualityMetric::Psnr, QualityMetric::Vmaf],
        "AUTO",
        true,
        2,
    ));
    let snapshot = state.snapshot();
    let psnr = &snapshot.files[0].cells[0];
    assert_eq!(psnr.state, QualityCellState::Done, "Done 成绩必须保留");
    assert_eq!(psnr.summary, Some(42.0));
    assert_eq!(psnr.frames, vec![(0, 42.0), (1, 43.0)]);
    let vmaf = &snapshot.files[0].cells[2];
    assert_eq!(vmaf.state, QualityCellState::Waiting);
    assert_eq!(vmaf.summary, None);
    assert!(vmaf.frames.is_empty(), "不覆盖重跑开始时应清空非 Done 旧帧");
    assert_eq!(vmaf.processed_frames, 0);
    assert_eq!(vmaf.frame_step, 2, "VMAF 重跑使用新启动步长");
    assert!(vmaf.error.is_empty());
    assert!(vmaf.model_note.is_empty() && vmaf.actual_model.is_empty());
    assert_eq!(snapshot.files[0].fps, 30.0);
    assert_eq!(snapshot.files[0].start_seconds, 1.25);
    assert_eq!(snapshot.frame_step, 2);

    // 非保留模式重置全部单元。
    assert!(state.begin_with_timing(
        "ref.mkv",
        &["dist.mkv".to_owned()],
        &[30.0],
        0.0,
        &[QualityMetric::Psnr, QualityMetric::Vmaf],
        "AUTO",
        false,
        1,
    ));
    let snapshot = state.snapshot();
    assert_eq!(snapshot.files[0].cells[0].state, QualityCellState::Waiting);
    assert_eq!(snapshot.files[0].cells[0].summary, None);
    assert!(snapshot.files[0].cells[0].frames.is_empty());
}

#[test]
fn run_model_clear_remove_and_restore_respect_running_guard() {
    let state = QualityRunModel::new();
    state.begin(
        "ref.mkv",
        &["a.mkv".to_owned(), "b.mkv".to_owned()],
        &[QualityMetric::Psnr],
        "AUTO",
        1,
    );
    state.begin_file("a.mkv");
    state.begin_metric("a.mkv", QualityMetric::Psnr);
    state.finish_metric(
        "a.mkv",
        QualityMetric::Psnr,
        &QualityResult {
            summary: Some(42.0),
            frames: vec![(0, 42.0)],
            ..Default::default()
        },
    );
    state.finish_file("a.mkv");
    state.begin_file("b.mkv");
    state.finish(false, None);
    assert_eq!(state.snapshot().files.len(), 2);
    assert_eq!(state.snapshot().files[0].state, QualityCellState::Done);
    assert_eq!(state.snapshot().files[1].state, QualityCellState::Failed);

    assert!(state.clear_records(Some("a.mkv")));
    let snapshot = state.snapshot();
    assert_eq!(snapshot.files.len(), 2);
    assert_eq!(snapshot.files[0].state, QualityCellState::Waiting);
    assert!(snapshot.files[0].recent_error.is_empty());
    assert_eq!(snapshot.files[0].cells[0].state, QualityCellState::Waiting);
    assert_eq!(
        snapshot.files[1].state,
        QualityCellState::Failed,
        "清除单个文件不影响其它文件"
    );

    assert!(state.remove_file("a.mkv"));
    assert_eq!(state.snapshot().files.len(), 1);
    assert_eq!(state.snapshot().files[0].path, "b.mkv");
    assert!(state.clear_records(None));
    assert_eq!(state.snapshot().files[0].state, QualityCellState::Waiting);
    assert!(state.remove_all());
    assert!(state.snapshot().files.is_empty());

    // 运行中拒绝清除/移除，并返回 false（不触发持久化）。
    state.begin(
        "ref.mkv",
        &["a.mkv".to_owned()],
        &[QualityMetric::Psnr],
        "AUTO",
        1,
    );
    assert!(!state.clear_records(None));
    assert!(!state.remove_file("a.mkv"));
    assert!(!state.remove_all());
    assert_eq!(state.snapshot().files.len(), 1);
    assert!(state.snapshot().running);

    // 运行中 restore 拒绝覆盖；结束后恢复并复位取消标志。
    let stale = QualityRunSnapshot {
        finished: true,
        reference: "stale-ref.mkv".to_owned(),
        note: "stale".to_owned(),
        ..QualityRunSnapshot::default()
    };
    assert!(!state.restore_snapshot(stale.clone()));
    assert_eq!(state.snapshot().reference, "ref.mkv");
    state.request_cancel();
    state.finish(true, None);
    assert!(state.restore_snapshot(stale));
    let snapshot = state.snapshot();
    assert_eq!(snapshot.reference, "stale-ref.mkv");
    assert!(!snapshot.running);
    assert!(!snapshot.cancelled);
    assert!(!state.cancel_requested());
}

#[test]
fn document_roundtrip_preserves_config_results_frames_failures_and_infinity() {
    let good = "/videos/good.mkv".to_owned();
    let inf = "/videos/inf.mkv".to_owned();
    let fail = "/videos/fail.mkv".to_owned();
    let empty = "/videos/empty.mkv".to_owned();
    let config = QualityPageConfig {
        reference: "/videos/ref.mkv".to_owned(),
        candidates: vec![good.clone(), inf.clone(), fail.clone(), empty.clone()],
        head: "2".to_owned(),
        tail: "00:01:32".to_owned(),
        metric_flags: [true, false, true, true],
        sampling_flags: [false, false, true, true],
        thresholds: [
            "0.1".to_owned(),
            "0.001".to_owned(),
            "0.2".to_owned(),
            "0.1".to_owned(),
        ],
        trim_edges: true,
        trim_outliers: true,
        pool_index: 1,
        subsample_index: 3,
        model: QualityPageModel {
            label: "vmaf_v1.0.16_3d0h".to_owned(),
            cuda: false,
            local: false,
        },
        local_models: vec!["/models/custom.json".to_owned()],
        chart_metric: 2,
    };
    let mut good_cells: [QualityCellSnapshot; 4] = Default::default();
    good_cells[0] = QualityCellSnapshot {
        state: QualityCellState::Done,
        summary: Some(42.125),
        frames: vec![(0, 42.0), (2, 43.0), (3, f64::NAN), (4, f64::INFINITY)],
        processed_frames: 3,
        fps: 30.0,
        start_seconds: 2.5,
        frame_step: 1,
        ..QualityCellSnapshot::default()
    };
    good_cells[2] = QualityCellSnapshot {
        state: QualityCellState::Done,
        summary: Some(94.5),
        frames: vec![(0, 93.25), (5, 94.75)],
        processed_frames: 10,
        model_note: "libvmaf 3.0.0".to_owned(),
        actual_model: "vmaf_v1.0.16_3d0h".to_owned(),
        fps: 30.0,
        start_seconds: 2.5,
        frame_step: 5,
        error_2se: Some(0.12),
        sampled: true,
        total_frames: 900,
        first_frame: 25,
        ..QualityCellSnapshot::default()
    };
    good_cells[3] = QualityCellSnapshot {
        state: QualityCellState::Failed,
        error: "xpsnr 解码失败".to_owned(),
        ..QualityCellSnapshot::default()
    };
    let mut inf_cells: [QualityCellSnapshot; 4] = Default::default();
    inf_cells[0] = QualityCellSnapshot {
        state: QualityCellState::Done,
        summary: Some(f64::INFINITY),
        frames: vec![(0, 100.0), (1, 100.0)],
        processed_frames: 2,
        frame_step: 1,
        ..QualityCellSnapshot::default()
    };
    let mut fail_cells: [QualityCellSnapshot; 4] = Default::default();
    fail_cells[0] = QualityCellSnapshot {
        state: QualityCellState::Failed,
        error: "解码失败".to_owned(),
        ..QualityCellSnapshot::default()
    };
    fail_cells[2] = QualityCellSnapshot {
        state: QualityCellState::Failed,
        error: VMAF_NON_HDR_ERROR.to_owned(),
        ..QualityCellSnapshot::default()
    };
    let note = "AUTO → V1 · 3H（vmaf_v1.0.16_3d0h）";
    let snapshot = QualityRunSnapshot {
        running: false,
        finished: true,
        cancelled: false,
        reference: "/videos/ref.mkv".to_owned(),
        note: note.to_owned(),
        actual_model: "vmaf_v1.0.16_3d0h".to_owned(),
        frame_step: 5,
        metrics: vec![
            QualityMetric::Psnr,
            QualityMetric::Vmaf,
            QualityMetric::Xpsnr,
        ],
        // 故意打乱文件顺序：文档按配置 candidates 顺序输出。
        files: vec![
            QualityFileSnapshot {
                path: fail.clone(),
                state: QualityCellState::Failed,
                recent_error: "解码失败".to_owned(),
                fps: 24.0,
                start_seconds: 1.0,
                cells: fail_cells,
            },
            QualityFileSnapshot {
                path: good.clone(),
                state: QualityCellState::Done,
                recent_error: "xpsnr 解码失败".to_owned(),
                fps: 30.0,
                start_seconds: 2.5,
                cells: good_cells,
            },
            QualityFileSnapshot {
                path: inf.clone(),
                state: QualityCellState::Done,
                recent_error: String::new(),
                fps: 25.0,
                start_seconds: 0.5,
                cells: inf_cells,
            },
            QualityFileSnapshot {
                path: empty.clone(),
                state: QualityCellState::Waiting,
                ..QualityFileSnapshot::default()
            },
        ],
        log: vec![
            "评测项目：PSNR, VMAF, XPSNR".to_owned(),
            "评测已取消".to_owned(),
        ],
        error: String::new(),
    };

    let text = page_document_json(&config, &snapshot);
    let doc: serde_json::Value = serde_json::from_str(&text).expect("parse document");
    // 配置字段与版本。
    assert_eq!(doc["version"], serde_json::json!(4));
    assert_eq!(doc["head"], serde_json::json!("2"));
    assert_eq!(doc["tail"], serde_json::json!("00:01:32"));
    assert!(doc.get("start").is_none() && doc.get("duration").is_none());
    assert_eq!(
        doc["sampling_flags"],
        serde_json::json!([false, false, true, true])
    );
    assert_eq!(
        doc["thresholds"],
        serde_json::json!(["0.1", "0.001", "0.2", "0.1"])
    );
    assert_eq!(doc["trim_edges"], serde_json::json!(true));
    assert_eq!(doc["trim_outliers"], serde_json::json!(true));
    assert_eq!(
        doc["model"]["label"],
        serde_json::json!("vmaf_v1.0.16_3d0h")
    );
    assert_eq!(
        doc["local_models"],
        serde_json::json!(["/models/custom.json"])
    );
    assert_eq!(doc["chart_metric"], serde_json::json!(2));
    // evaluation 元数据。
    assert_eq!(doc["evaluation"]["note"], serde_json::json!(note));
    assert_eq!(
        doc["evaluation"]["actual_model"],
        serde_json::json!("vmaf_v1.0.16_3d0h")
    );
    assert_eq!(doc["evaluation"]["frame_step"], serde_json::json!(5));
    assert_eq!(doc["evaluation"]["finished"], serde_json::json!(true));
    assert_eq!(doc["evaluation"]["running"], serde_json::json!(false));
    // 结果行顺序按 candidates，空文件也保留。
    let files = doc["evaluation"]["files"].as_array().expect("files array");
    assert_eq!(
        files
            .iter()
            .map(|file| file["path"].as_str().expect("file path"))
            .collect::<Vec<_>>(),
        vec![good.as_str(), inf.as_str(), fail.as_str(), empty.as_str()]
    );
    assert_eq!(files[3]["results"], serde_json::json!({}));
    // 单元格字段、非有限帧过滤、±∞ 字符串。
    let saved_vmaf = &files[0]["results"]["VMAF"];
    assert_eq!(saved_vmaf["status"], serde_json::json!("done"));
    assert_eq!(saved_vmaf["success"], serde_json::json!(true));
    assert_eq!(saved_vmaf["summary"], serde_json::json!(94.5));
    assert_eq!(saved_vmaf["frames"], serde_json::json!([93.25, 94.75]));
    assert_eq!(saved_vmaf["frame_numbers"], serde_json::json!([0, 5]));
    assert_eq!(saved_vmaf["frame_step"], serde_json::json!(5));
    assert_eq!(saved_vmaf["processed_frames"], serde_json::json!(10));
    assert_eq!(saved_vmaf["fps"], serde_json::json!(30.0));
    assert_eq!(saved_vmaf["start_seconds"], serde_json::json!(2.5));
    assert_eq!(saved_vmaf["model_note"], serde_json::json!("libvmaf 3.0.0"));
    assert_eq!(saved_vmaf["error_2se"], serde_json::json!(0.12));
    assert_eq!(saved_vmaf["sampled"], serde_json::json!(true));
    assert_eq!(saved_vmaf["total_frames"], serde_json::json!(900));
    assert_eq!(saved_vmaf["first_frame"], serde_json::json!(25));
    assert_eq!(
        &files[0]["results"]["PSNR"]["frames"],
        &serde_json::json!([42.0, 43.0]),
        "非有限帧必须被过滤"
    );
    assert_eq!(
        &files[0]["results"]["PSNR"]["frame_numbers"],
        &serde_json::json!([0, 2])
    );
    assert!(
        files[0]["results"].get("SSIM").is_none(),
        "未勾选且未触碰的指标不写"
    );
    assert_eq!(
        files[1]["results"]["PSNR"]["summary"],
        serde_json::json!("Infinity")
    );
    assert_eq!(
        files[1]["results"]["PSNR"]["success"],
        serde_json::json!(true)
    );
    assert_eq!(
        files[2]["results"]["PSNR"]["summary"],
        serde_json::json!(0.0)
    );
    assert_eq!(
        files[2]["results"]["PSNR"]["success"],
        serde_json::json!(false)
    );
    assert_eq!(
        files[2]["results"]["PSNR"]["error"],
        serde_json::json!("解码失败")
    );

    // 恢复：存在性全部为真；候选顺序与指标回退。
    let restored = restore_page_document(&doc, &|_| true);
    assert_eq!(restored.config, config);
    assert!(restored.model_field_present);
    let restored = restored.snapshot.expect("snapshot restored");
    assert!(!restored.running);
    assert!(restored.finished);
    assert!(!restored.cancelled);
    assert_eq!(restored.note, note);
    assert_eq!(restored.actual_model, "vmaf_v1.0.16_3d0h");
    assert_eq!(restored.frame_step, 5);
    assert_eq!(
        restored.metrics,
        vec![
            QualityMetric::Psnr,
            QualityMetric::Vmaf,
            QualityMetric::Xpsnr
        ]
    );
    assert_eq!(restored.files.len(), 4);
    assert_eq!(restored.files[0].path, good);
    assert_eq!(restored.files[0].state, QualityCellState::Done);
    assert_eq!(restored.files[0].recent_error, "xpsnr 解码失败");
    assert_eq!(restored.files[0].fps, 30.0);
    assert_eq!(restored.files[0].start_seconds, 2.5);
    assert_eq!(restored.files[0].cells[0].state, QualityCellState::Done);
    assert_eq!(restored.files[0].cells[0].summary, Some(42.125));
    assert_eq!(
        restored.files[0].cells[0].frames,
        vec![(0, 42.0), (2, 43.0)],
        "非有限帧不得混入恢复结果"
    );
    assert_eq!(restored.files[0].cells[0].processed_frames, 3);
    assert_eq!(restored.files[0].cells[1].state, QualityCellState::Waiting);
    assert_eq!(
        restored.files[0].cells[2].frames,
        vec![(0, 93.25), (5, 94.75)]
    );
    assert_eq!(restored.files[0].cells[2].model_note, "libvmaf 3.0.0");
    assert_eq!(restored.files[0].cells[2].actual_model, "vmaf_v1.0.16_3d0h");
    assert_eq!(restored.files[0].cells[2].processed_frames, 10);
    assert_eq!(restored.files[0].cells[2].error_2se, Some(0.12));
    assert!(restored.files[0].cells[2].sampled);
    assert_eq!(restored.files[0].cells[2].total_frames, 900);
    assert_eq!(restored.files[0].cells[2].first_frame, 25);
    assert_eq!(restored.files[0].cells[3].state, QualityCellState::Failed);
    assert_eq!(restored.files[0].cells[3].summary, None);
    assert_eq!(restored.files[0].cells[3].error, "xpsnr 解码失败");
    assert_eq!(restored.files[1].path, inf);
    assert_eq!(restored.files[1].state, QualityCellState::Done);
    assert_eq!(restored.files[1].cells[0].summary, Some(f64::INFINITY));
    assert_eq!(restored.files[2].path, fail);
    assert_eq!(restored.files[2].state, QualityCellState::Failed);
    assert_eq!(restored.files[2].recent_error, "解码失败");
    assert_eq!(restored.files[2].cells[2].error, VMAF_NON_HDR_ERROR);
    assert_eq!(restored.files[3].path, empty);
    assert_eq!(restored.files[3].state, QualityCellState::Waiting);
}

#[test]
fn restore_page_filters_missing_files_orders_candidates_and_falls_back_metrics() {
    let doc = serde_json::json!({
        "version": 4,
        "reference": "/videos/ref.mkv",
        "candidates": ["/videos/b.mkv", "/videos/missing.mkv", "/videos/a.mkv", "/videos/d.mkv"],
        "metric_flags": [true, false, true, false],
        "sampling_flags": [false, false, false, false],
        "subsample_index": 3,
        "model": {"label": "AUTO", "cuda": false, "local": false},
        "evaluation": {
            "reference": "/videos/ref.mkv",
            "note": "",
            "actual_model": "",
            "running": false,
            "finished": true,
            "cancelled": false,
            "metrics": [],
            "log": [],
            "files": [
                {
                    "path": "/videos/a.mkv",
                    "status": "done",
                    "fps": 30.0,
                    "start_seconds": 0.0,
                    "results": {"PSNR": {"status": "done", "summary": 11.0, "frames": [11.0], "frame_numbers": [0]}}
                },
                {
                    "path": "/videos/b.mkv",
                    "status": "done",
                    "fps": 24.0,
                    "start_seconds": 0.0,
                    "results": {"PSNR": {"status": "done", "summary": 22.0, "frames": [22.0], "frame_numbers": [0]}}
                },
                {
                    "path": "/videos/stray.mkv",
                    "status": "done",
                    "fps": 25.0,
                    "start_seconds": 0.0,
                    "results": {"PSNR": {"status": "done", "summary": 33.0, "frames": [33.0], "frame_numbers": [0]}}
                },
                {
                    "path": "/videos/missing.mkv",
                    "status": "done",
                    "fps": 25.0,
                    "start_seconds": 0.0,
                    "results": {"PSNR": {"status": "done", "summary": 44.0, "frames": [44.0], "frame_numbers": [0]}}
                }
            ]
        }
    });
    let exists = |path: &str| path != "/videos/missing.mkv";
    let restored = restore_page_document(&doc, &exists);
    assert_eq!(
        restored.config.candidates,
        vec![
            "/videos/b.mkv".to_owned(),
            "/videos/a.mkv".to_owned(),
            "/videos/d.mkv".to_owned()
        ],
        "候选配置是权威：缺失候选被过滤，结果中的旧候选/额外文件不得加回"
    );
    let snapshot = restored.snapshot.expect("snapshot");
    assert_eq!(
        snapshot
            .files
            .iter()
            .map(|file| file.path.as_str())
            .collect::<Vec<_>>(),
        vec!["/videos/b.mkv", "/videos/a.mkv"],
        "结果行跟随候选顺序，缺失文件与未列入候选的结果被丢弃"
    );
    assert_eq!(snapshot.files[0].cells[0].summary, Some(22.0));
    assert_eq!(snapshot.files[1].cells[0].summary, Some(11.0));
    assert_eq!(
        snapshot.metrics,
        vec![QualityMetric::Psnr, QualityMetric::Vmaf],
        "evaluation.metrics 为空时回退配置启用指标"
    );
    assert!(restored.model_field_present);

    // 没有 candidates 字段（旧文档）：结果文件补充到候选列表。
    let no_candidates = serde_json::json!({
        "version": 4,
        "reference": "/videos/ref.mkv",
        "evaluation": {
            "finished": true,
            "files": [
                {"path": "/videos/x.mkv", "status": "done", "results": {}},
                {"path": "/videos/y.mkv", "status": "done", "results": {}}
            ]
        }
    });
    let restored = restore_page_document(&no_candidates, &|_| true);
    assert_eq!(
        restored.config.candidates,
        vec!["/videos/x.mkv".to_owned(), "/videos/y.mkv".to_owned()]
    );
    assert_eq!(restored.snapshot.expect("snapshot").files.len(), 2);
    assert!(!restored.model_field_present);

    // 旧版仅配置（无 evaluation）返回 None 快照但配置迁移完成。
    let config_only = serde_json::json!({
        "version": 3,
        "reference": "/old/ref.mkv",
        "candidates": ["/old/a.mkv"],
        "start": "1",
        "duration": "10",
        "metric_flags": [true, false, true, false],
        "pool_index": 2,
        "subsample_index": 4,
        "model": {"label": "AUTO", "cuda": false, "local": false},
        "local_models": [],
        "chart_metric": 1
    });
    let restored = restore_page_document(&config_only, &|_| true);
    assert!(restored.snapshot.is_none());
    assert_eq!(restored.config.head, "1");
    assert_eq!(restored.config.tail, "11");
    assert_eq!(restored.config.metric_flags, [true, false, true, false]);
    assert_eq!(restored.config.sampling_flags, [false; 4]);
    assert_eq!(restored.config.pool_index, 2);
    assert_eq!(restored.config.subsample_index, 4);
    assert_eq!(restored.config.chart_metric, 1);
    assert_eq!(restored.config.selected_metrics()[0], QualityMetric::Psnr);
    let saved = restored.config.to_json_value();
    assert!(saved.get("start").is_none() && saved.get("duration").is_none());
}

#[test]
fn restore_cell_aligns_frame_numbers_fills_missing_and_handles_infinities() {
    let metric = QualityMetric::Psnr;
    let saved = serde_json::json!({
        "status": "done",
        "summary": "Infinity",
        "frames": [10.0, "bad", 20.0],
        "frame_numbers": [3],
        "frame_step": 5,
        "fps": 30.0,
        "start_seconds": 1.5,
        "processed_frames": 99,
        "error": "ignored",
        "model_note": "note",
        "actual_model": "vmaf_x",
        "error_2se": 0.25,
        "sampled": true,
        "total_frames": 100,
        "first_frame": 7,
        "extra": "ignored",
    });
    let (cell, was_running) = restore_cell(&saved, metric, 1, 0.0, 0.0);
    assert!(!was_running);
    assert_eq!(cell.state, QualityCellState::Done);
    assert_eq!(cell.summary, Some(f64::INFINITY));
    assert_eq!(
        cell.frames,
        vec![(0, 10.0), (5, 20.0)],
        "frame_numbers 长度不一致时按 frame_step 补帧号"
    );
    assert_eq!(cell.frame_step, 5);
    assert_eq!(cell.processed_frames, 99);
    assert_eq!(cell.fps, 30.0);
    assert_eq!(cell.start_seconds, 1.5);
    assert_eq!(cell.error, "ignored");
    assert_eq!(cell.model_note, "note");
    assert_eq!(cell.actual_model, "vmaf_x");
    assert_eq!(cell.error_2se, Some(0.25));
    assert!(cell.sampled);
    assert_eq!(cell.total_frames, 100);
    assert_eq!(cell.first_frame, 7);

    // 缺失 frame_numbers：按步长补帧号；缺失 processed_frames：非抽样按末帧+1。
    let saved = serde_json::json!({
        "status": "completed",
        "summary": -10.0,
        "frames": [1.0, 2.0],
        "frame_step": 4,
    });
    let (cell, was_running) = restore_cell(&saved, QualityMetric::Ssim, 1, 30.0, 0.0);
    assert!(!was_running);
    assert_eq!(cell.state, QualityCellState::Done);
    assert_eq!(cell.summary, Some(-10.0));
    assert_eq!(cell.frames, vec![(0, 1.0), (4, 2.0)]);
    assert_eq!(cell.processed_frames, 5);
    assert_eq!(cell.fps, 30.0);

    // running → cancelled，非 done 的 summary 丢弃；未知状态/缺字段回退 waiting。
    let saved = serde_json::json!({
        "status": "running",
        "summary": 50.0,
        "frames": [1.0],
    });
    let (cell, was_running) = restore_cell(&saved, metric, 1, 0.0, 0.0);
    assert!(was_running);
    assert_eq!(cell.state, QualityCellState::Cancelled);
    assert_eq!(cell.summary, None);
    let (cell, was_running) = restore_cell(&serde_json::json!({}), metric, 1, 0.0, 0.0);
    assert!(!was_running);
    assert_eq!(cell.state, QualityCellState::Waiting);
    assert_eq!(cell.frame_step, 1);
    assert_eq!(cell.processed_frames, 0);

    // VMAF 缺失 frame_step 用文件/快照默认步长。
    let (cell, _) = restore_cell(
        &serde_json::json!({"status": "done", "summary": 90.0}),
        QualityMetric::Vmaf,
        5,
        0.0,
        0.0,
    );
    assert_eq!(cell.frame_step, 5);

    // 已标 done 但缺失 summary 的文件状态推算：Done 不再 downgrade 到文件；恢复单元格为 done。
    let (cell, _) = restore_cell(
        &serde_json::json!({"status": "done", "summary": null}),
        metric,
        1,
        0.0,
        0.0,
    );
    assert_eq!(cell.state, QualityCellState::Done);
    assert_eq!(cell.summary, None);
    assert_eq!(state_key(QualityCellState::Cancelled), "cancelled");
    assert_eq!(state_from_key("Pending"), Some(QualityCellState::Waiting));
    assert_eq!(state_from_key("nope"), None);
    assert_eq!(
        metric_from_key("vmaf").map(|(_, metric)| metric),
        Some(QualityMetric::Vmaf)
    );
}

#[test]
fn restore_page_running_state_is_normalized_to_cancelled() {
    let doc = serde_json::json!({
        "version": 4,
        "candidates": ["/videos/a.mkv", "/videos/missing.mkv"],
        "metric_flags": [true, true, true, true],
        "sampling_flags": [false, false, false, false],
        "subsample_index": 2,
        "evaluation": {
            "reference": "/videos/ref.mkv",
            "note": "手动模型：vmaf_v1.0.16_3d0h",
            "actual_model": "vmaf_v1.0.16_3d0h",
            "running": true,
            "files": [
                {
                    "path": "/videos/a.mkv",
                    "status": "running",
                    "fps": 30.0,
                    "results": {
                        "PSNR": {"status": "running", "frames": [40.0], "frame_numbers": [0]},
                        "SSIM": {
                            "status": "done",
                            "summary": "Infinity",
                            "frames": [0.95],
                            "frame_step": 3,
                            "processed_frames": 7
                        }
                    }
                },
                {"path": "/videos/missing.mkv", "status": "done", "results": {}}
            ]
        }
    });
    let exists = |path: &str| path == "/videos/a.mkv";
    let restored = restore_page_document(&doc, &exists);
    assert_eq!(restored.config.candidates, vec!["/videos/a.mkv".to_owned()]);
    let snapshot = restored.snapshot.expect("snapshot");
    assert!(!snapshot.running);
    assert!(snapshot.finished);
    assert!(snapshot.cancelled);
    assert_eq!(
        snapshot.frame_step, 3,
        "evaluation 缺 frame_step 用配置步长"
    );
    assert_eq!(snapshot.actual_model, "vmaf_v1.0.16_3d0h");
    assert_eq!(
        snapshot.metrics,
        vec![
            QualityMetric::Psnr,
            QualityMetric::Ssim,
            QualityMetric::Vmaf,
            QualityMetric::Xpsnr
        ],
        "metrics 缺省回退页面配置启用项"
    );
    assert_eq!(snapshot.files.len(), 1);
    assert_eq!(snapshot.files[0].state, QualityCellState::Cancelled);
    assert_eq!(
        snapshot.files[0].cells[0].state,
        QualityCellState::Cancelled
    );
    assert_eq!(snapshot.files[0].cells[0].summary, None);
    assert_eq!(snapshot.files[0].cells[1].state, QualityCellState::Done);
    assert_eq!(snapshot.files[0].cells[1].summary, Some(f64::INFINITY));
    assert_eq!(snapshot.files[0].cells[1].frames, vec![(0, 0.95)]);
    assert_eq!(snapshot.files[0].cells[1].processed_frames, 7);
    assert_eq!(snapshot.files[0].cells[1].frame_step, 3);

    let empty_evaluation = serde_json::json!({
        "version": 4,
        "evaluation": {"finished": false, "files": []}
    });
    let restored = restore_page_document(&empty_evaluation, &|_| true);
    assert!(restored.snapshot.is_none(), "空 evaluation 不应生成空快照");
}

#[test]
fn validate_quality_document_reports_corrupt_invalid_and_newer_versions() {
    let broken = validate_quality_document_text("{ broken json").expect_err("broken json");
    assert_eq!(broken.reason(), "corrupt");
    assert!(broken.load_message().contains("JSON 无法解析"));
    assert_eq!(
        broken.write_message(),
        "QualityPage.json 已损坏，保留原文件"
    );

    let array = validate_quality_document_text("[]").expect_err("top array");
    assert_eq!(array.reason(), "corrupt");
    assert!(array.load_message().contains("顶层不是对象"));
    assert_eq!(array.write_message(), "QualityPage.json 已损坏，保留原文件");

    let invalid_version =
        validate_quality_document_text("{\"version\": \"4\"}").expect_err("string version");
    assert_eq!(invalid_version.reason(), "invalid");
    assert!(invalid_version.load_message().contains("版本字段无效"));
    assert_eq!(
        invalid_version.write_message(),
        "QualityPage.json 版本或结果结构无效，保留原文件"
    );

    let newer = validate_quality_document_text("{\"version\": 5}").expect_err("newer");
    assert_eq!(newer, QualityPageDocumentError::VersionNewer(5));
    assert_eq!(newer.reason(), "version_newer");
    assert!(newer.load_message().contains("版本较新（5）"));
    assert_eq!(
        newer.write_message(),
        "QualityPage.json 版本或结果结构无效，保留原文件"
    );

    let invalid_eval = validate_quality_document_text("{\"version\": 2, \"evaluation\": []}")
        .expect_err("eval array");
    assert_eq!(invalid_eval.reason(), "invalid");
    assert!(invalid_eval.load_message().contains("结果字段不是对象"));
    assert_eq!(
        invalid_eval.write_message(),
        "QualityPage.json 版本或结果结构无效，保留原文件"
    );

    // 无 version（v1）、旧版本与当前版本均可读；字节入口语义一致。
    for text in [
        "{}",
        "{\"version\": 1}",
        "{\"version\": 2, \"evaluation\": {}}",
        "{\"version\": 4, \"evaluation\": {\"finished\": true}}",
    ] {
        let value = validate_quality_document_text(text).expect("valid document");
        assert!(value.is_object());
        validate_quality_document_bytes(text.as_bytes()).expect("valid bytes");
    }
    let invalid_utf8 = validate_quality_document_bytes(&[0xff, 0xfe, 0xfd])
        .expect_err("invalid utf8 bytes are corrupt");
    assert_eq!(invalid_utf8.reason(), "corrupt");
}

#[test]
fn native_atomic_write_rejects_corrupt_and_newer_files_and_cleans_temp() {
    let root = test_root("atomic-guards");
    let path = root.join("QualityPage.json");
    let valid = "{\"version\":4,\"reference\":\"ok\",\"evaluation\":{}}";

    // 不存在时直接原子写并创建目录。
    let nested = root.join("nested").join("QualityPage.json");
    write_quality_json_atomic(&nested, valid).expect("create nested page file");
    assert_eq!(fs::read_to_string(&nested).expect("read nested"), valid);
    assert!(temp_entries(nested.parent().expect("parent")).is_empty());

    let bad_cases: [(&[u8], &str); 5] = [
        (b"{ broken json", "QualityPage.json 已损坏，保留原文件"),
        (b"[]", "QualityPage.json 已损坏，保留原文件"),
        (
            b"{\"version\":99}",
            "QualityPage.json 版本或结果结构无效，保留原文件",
        ),
        (
            b"{\"version\":\"x\"}",
            "QualityPage.json 版本或结果结构无效，保留原文件",
        ),
        (
            b"{\"version\":2,\"evaluation\":[]}",
            "QualityPage.json 版本或结果结构无效，保留原文件",
        ),
    ];
    for (bytes, expected_message) in bad_cases {
        fs::write(&path, bytes).expect("write corrupt file");
        let error = write_quality_json_atomic(&path, valid).expect_err("must refuse overwrite");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), expected_message);
        assert_eq!(fs::read(&path).expect("original preserved"), bytes);
        assert!(temp_entries(&root).is_empty());
    }

    // 旧版本文件可被当前版本覆盖。
    fs::write(&path, "{\"version\":2,\"reference\":\"old\"}").expect("write old file");
    write_quality_json_atomic(&path, valid).expect("overwrite old version");
    assert_eq!(fs::read_to_string(&path).expect("read updated"), valid);
    assert!(temp_entries(&root).is_empty());

    // 读取 helper：不存在返回 None，存在返回文本。
    assert_eq!(
        read_quality_page_text(&root.join("missing.json")).expect("missing read"),
        None
    );
    assert_eq!(
        read_quality_page_text(&path).expect("existing read"),
        Some(valid.to_owned())
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn native_atomic_write_rename_failure_preserves_old_file_and_cleans_temp() {
    let root = test_root("atomic-rename");
    let path = root.join("QualityPage.json");
    let old = "{\"version\":2,\"reference\":\"old\"}";
    fs::write(&path, old).expect("write old state");
    let error = write_quality_json_atomic_with_rename(
        &path,
        "{\"version\":2,\"reference\":\"new\"}",
        |_temp, _target| Err(io::Error::other("simulated rename failure")),
    )
    .expect_err("rename failure");
    assert_eq!(error.to_string(), "simulated rename failure");
    assert_eq!(
        fs::read_to_string(&path).expect("read old state"),
        old,
        "rename 失败时必须保留旧文件"
    );
    assert!(temp_entries(&root).is_empty(), "失败后不得残留临时文件");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn page_path_uses_data_root_and_v4_version_constant() {
    assert_eq!(QUALITY_PERSIST_VERSION, 4);
    assert_eq!(
        quality_page_path(Path::new("/data/root")),
        PathBuf::from("/data/root/QualityPage.json")
    );
    assert_eq!(
        page_document_json(
            &QualityPageConfig::default(),
            &QualityRunSnapshot::default()
        ),
        persisted_document_json(
            &QualityPageConfig::default().to_json_value(),
            &QualityRunSnapshot::default()
        )
    );
}
