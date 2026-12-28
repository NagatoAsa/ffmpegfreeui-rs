//! 集成工具 core 侧的真实环境集成测试（本机 ffmpeg/ffprobe）。
//!
//! 找不到 ffmpeg/ffprobe 或测试媒体时**跳过**（打印跳过原因），不失败；
//! 找到时验证：
//! - 比特率分析对真实 `sample.mkv` 的包数据聚合；
//! - PSNR/SSIM/XPSNR/VMAF 计划命令可被真实 ffmpeg 执行，stats/JSON 可解析；
//! - VMAF 6.6.6 适配（`FFMPEGFREEUI_RS_TEST_REAL_FFMPEG` 门控）：参考宽度对齐+居中补黑、
//!   奇数边 4:4:4、`-ss`/`trim=start_pts` 精准取段、HDR 模型配非 HDR 源预失败；
//! - 混流/抽流/合并命令可被真实 ffmpeg 执行并产出文件；
//! - 本机是否具备 `whisper` 滤镜与命令构造/中文错误一致。

use std::collections::HashSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use ffmpegfreeui_rs_core::probe::{MediaInfo, commands, parse_media_info_json};
use ffmpegfreeui_rs_core::tools::bitrate::{BitratePrecision, BitrateView, analyze_selected};
use ffmpegfreeui_rs_core::tools::concat::{build_concat_command, build_concat_list};
use ffmpegfreeui_rs_core::tools::extract::{ExtractTarget, build_extract_command};
use ffmpegfreeui_rs_core::tools::mux::{MuxDefaults, MuxInput, build_mux_command};
use ffmpegfreeui_rs_core::tools::quality::{
    QualityCandidate, QualityCommand, QualityJob, QualityMetric, VMAF_NON_HDR_ERROR, VmafModel,
    VmafPool, parse_stats, plan_jobs,
};
use ffmpegfreeui_rs_core::tools::whisper::{WhisperFormat, WhisperOptions, build_whisper_command};

// ---------------------------------------------------------------------------
// 环境探测
// ---------------------------------------------------------------------------

fn find_in_path(program: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

fn locate_sample() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("FFMPEGFREEUI_RS_TEST_MEDIA") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    let candidate = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test-media/sample.mkv");
    candidate.is_file().then_some(candidate)
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ffmpegfreeui-rs-tools-real-{tag}-{}-{unique}",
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

/// 运行 ffprobe 媒体信息命令并解析。
fn probe_media(ffprobe: &Path, path: &Path) -> MediaInfo {
    let output = Command::new(ffprobe)
        .args(commands::media_info_args(path))
        .output()
        .expect("运行 ffprobe 失败");
    assert!(output.status.success(), "ffprobe 失败：{:?}", output.status);
    parse_media_info_json(&String::from_utf8_lossy(&output.stdout)).expect("解析 ffprobe JSON 失败")
}

/// 运行 ffmpeg（参数来自工具命令）。
fn run_ffmpeg(ffmpeg: &Path, argv: &[String]) {
    let output = Command::new(ffmpeg)
        .args(argv)
        .output()
        .expect("运行 ffmpeg 失败");
    assert!(
        output.status.success(),
        "ffmpeg 失败（状态 {:?}）：{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .join(" | ")
    );
}

// ---------------------------------------------------------------------------
// 比特率分析（真实 sample.mkv）
// ---------------------------------------------------------------------------

#[test]
fn real_tools_bitrate_analysis_on_sample() {
    let Some(ffprobe) = find_in_path("ffprobe") else {
        eprintln!("[跳过] 未找到 ffprobe");
        return;
    };
    let Some(sample) = locate_sample() else {
        eprintln!("[跳过] 未找到 test-media/sample.mkv");
        return;
    };
    let media = probe_media(&ffprobe, &sample);
    let output = Command::new(&ffprobe)
        .args(commands::packets_args(&sample))
        .output()
        .expect("运行 ffprobe 包命令失败");
    assert!(output.status.success());

    for precision in [
        BitratePrecision::PerSecond,
        BitratePrecision::PerFrame,
        BitratePrecision::PerKeyframe,
    ] {
        let analysis = analyze_selected(
            Cursor::new(output.stdout.clone()),
            &media,
            precision,
            BitrateView::Both,
            &[],
        )
        .unwrap_or_else(|err| panic!("{precision:?} 分析失败：{err}"));
        assert!(!analysis.is_empty(), "{precision:?} 应有采样点");
        assert!(analysis.duration > 0.0);
        assert!(analysis.avg_kbps > 0.0, "{precision:?} 平均码率应为正");
        assert!(analysis.has_video && analysis.has_audio);
        assert!(analysis.points.iter().all(|point| point.time.is_finite()));
        let mut previous = f64::NEG_INFINITY;
        for point in &analysis.points {
            assert!(point.time >= previous, "{precision:?} 时间轴应递增");
            previous = point.time;
        }
        eprintln!(
            "[真实比特率] {precision:?}: 点数={} 平均={:.1} kbit/s 最低={:.1} 最高={:.1} 时长={:.3}s",
            analysis.points.len(),
            analysis.avg_kbps,
            analysis.min_kbps,
            analysis.max_kbps,
            analysis.duration
        );
    }

    // 3FUI 没有点数降采样选项：全量返回秒桶（缺口补 0）。
    let full = analyze_selected(
        Cursor::new(output.stdout),
        &media,
        BitratePrecision::PerSecond,
        BitrateView::Both,
        &[],
    )
    .expect("全量分析失败");
    assert!(!full.points.is_empty());
    assert!(full.points.len() as f64 >= full.duration.floor().max(1.0));
}

// ---------------------------------------------------------------------------
// 质量评测（真实 ffmpeg 执行 PSNR/SSIM/XPSNR/VMAF）
// ---------------------------------------------------------------------------

#[test]
fn real_tools_quality_metrics_execute_and_parse() {
    let Some(ffmpeg) = find_in_path("ffmpeg") else {
        eprintln!("[跳过] 未找到 ffmpeg");
        return;
    };
    let Some(ffprobe) = find_in_path("ffprobe") else {
        eprintln!("[跳过] 未找到 ffprobe");
        return;
    };
    let Some(reference) = locate_sample() else {
        eprintln!("[跳过] 未找到测试媒体");
        return;
    };
    let work = TempDir::new("quality");
    let dist = work.path().join("dist.mkv");
    // 生成低质量对比文件（mpeg4 编码，避免依赖 libx264/libx265）。
    run_ffmpeg(
        &ffmpeg,
        &[
            "-v".to_string(),
            "error".to_string(),
            "-y".to_string(),
            "-i".to_string(),
            reference.to_string_lossy().into_owned(),
            "-c:v".to_string(),
            "mpeg4".to_string(),
            "-q:v".to_string(),
            "12".to_string(),
            "-c:a".to_string(),
            "aac".to_string(),
            dist.to_string_lossy().into_owned(),
        ],
    );
    let reference_media = probe_media(&ffprobe, &reference);
    let dist_media = probe_media(&ffprobe, &dist);

    let job = QualityJob {
        reference: reference.clone(),
        reference_media: Some(reference_media),
        candidates: vec![QualityCandidate::new(dist.clone(), Some(dist_media))],
        metrics: vec![
            QualityMetric::Psnr,
            QualityMetric::Ssim,
            QualityMetric::Xpsnr,
            QualityMetric::Vmaf,
        ],
        model: None,
        subsample: 1,
        pool: VmafPool::Mean,
        start: 0.0,
        duration: Some(1.0),
        stats_dir: work.path().to_path_buf(),
        threads: Some(2),
        vmaf_cuda: false,
        sampling: Default::default(),
        trim: Default::default(),
        seed: None,
        unified: false,
    };
    let planned = plan_jobs(&job).expect("规划质量评测命令失败");
    assert_eq!(planned.len(), 4);
    for planned_command in &planned {
        run_ffmpeg(&ffmpeg, &planned_command.command.argv);
        let (stats_text, stderr) =
            match (&planned_command.stats_path, &planned_command.vmaf_log_path) {
                (Some(stats_path), _) => (
                    std::fs::read_to_string(stats_path).expect("stats 文件应存在"),
                    String::new(),
                ),
                (_, Some(vmaf_log)) => (
                    std::fs::read_to_string(vmaf_log).expect("VMAF JSON 应存在"),
                    String::new(),
                ),
                _ => panic!("缺少 stats/log 路径"),
            };
        let result = parse_stats(planned_command.metric, &stats_text, &stderr, job.pool);
        assert!(
            !result.frames.is_empty(),
            "{} 应有逐帧结果",
            planned_command.metric.label()
        );
        let summary = result
            .summary
            .unwrap_or_else(|| panic!("{} 缺少汇总值", planned_command.metric.label()));
        match planned_command.metric {
            QualityMetric::Psnr => assert!((20.0..70.0).contains(&summary), "PSNR={summary}"),
            QualityMetric::Ssim => assert!((0.5..=1.0).contains(&summary), "SSIM={summary}"),
            QualityMetric::Xpsnr => assert!((10.0..70.0).contains(&summary), "XPSNR={summary}"),
            QualityMetric::Vmaf => assert!((0.0..=100.0).contains(&summary), "VMAF={summary}"),
        }
        eprintln!(
            "[真实质量评测] {}: 汇总={:.4} 帧数={} 模型={:?}",
            planned_command.metric.label(),
            summary,
            result.frames.len(),
            result.model_note
        );
    }

    // 模型探测：真实 `ffmpeg -h filter=libvmaf` 输出。
    let help = Command::new(&ffmpeg)
        .args(ffmpegfreeui_rs_core::tools::quality::vmaf_help_args())
        .output()
        .expect("运行 ffmpeg -h 失败");
    let help_text =
        String::from_utf8_lossy(&help.stdout).into_owned() + &String::from_utf8_lossy(&help.stderr);
    let models = ffmpegfreeui_rs_core::tools::quality::detect_vmaf_models(&help_text);
    assert!(!models.is_empty(), "应探测到内置 VMAF 模型");
    assert_eq!(
        models[0].label,
        ffmpegfreeui_rs_core::tools::quality::DEFAULT_VMAF_MODEL
    );
    eprintln!(
        "[真实 VMAF 模型] 共 {} 个，默认 {}",
        models.len(),
        models[0].label
    );
}

// ---------------------------------------------------------------------------
// VMAF 6.6.6 尺寸对齐/精准取段/失败隔离（真实 ffmpeg，FFMPEGFREEUI_RS_TEST_REAL_FFMPEG 门控）
// ---------------------------------------------------------------------------

/// 真实 ffmpeg/ffprobe（未设置 `FFMPEGFREEUI_RS_TEST_REAL_FFMPEG` 时跳过）。
fn real_ffmpeg_from_env() -> Option<(PathBuf, PathBuf)> {
    let Ok(ffmpeg) = std::env::var("FFMPEGFREEUI_RS_TEST_REAL_FFMPEG") else {
        eprintln!("[跳过] 未设置 FFMPEGFREEUI_RS_TEST_REAL_FFMPEG");
        return None;
    };
    let ffmpeg = PathBuf::from(ffmpeg);
    let ffprobe = ffmpeg.with_file_name("ffprobe");
    if !ffmpeg.is_file() || !ffprobe.is_file() {
        eprintln!("[跳过] FFMPEGFREEUI_RS_TEST_REAL_FFMPEG 指向的 ffmpeg/ffprobe 不可用");
        return None;
    }
    Some((ffmpeg, ffprobe))
}

/// 从参考素材生成 25 帧测试变体（ffv1，避免依赖具体编码器；强制 SDR 色彩标记）。
fn generate_quality_variant(ffmpeg: &Path, source: &Path, output: &Path, filters: &str) {
    let filters = format!(
        "{filters},setparams=range=limited:color_primaries=bt709:color_trc=bt709:colorspace=bt709"
    );
    let status = Command::new(ffmpeg)
        .args(["-v", "error", "-y", "-i"])
        .arg(source)
        .args(["-frames:v", "25", "-vf", &filters, "-c:v", "ffv1", "-an"])
        .arg(output)
        .status()
        .expect("运行 ffmpeg 生成测试变体失败");
    assert!(status.success(), "生成测试变体失败：{}", output.display());
}

#[allow(clippy::too_many_arguments)]
fn real_quality_job(
    ffprobe: &Path,
    reference: &Path,
    candidate: &Path,
    metrics: Vec<QualityMetric>,
    model: Option<VmafModel>,
    start: f64,
    stats_dir: &Path,
) -> QualityJob {
    std::fs::create_dir_all(stats_dir).expect("创建质量评测 stats 目录失败");
    QualityJob {
        reference: reference.to_path_buf(),
        reference_media: Some(probe_media(ffprobe, reference)),
        candidates: vec![QualityCandidate::new(
            candidate,
            Some(probe_media(ffprobe, candidate)),
        )],
        metrics,
        model,
        subsample: 1,
        pool: VmafPool::Mean,
        start,
        duration: Some(0.5),
        stats_dir: stats_dir.to_path_buf(),
        threads: Some(2),
        vmaf_cuda: false,
        sampling: Default::default(),
        trim: Default::default(),
        seed: None,
        unified: false,
    }
}

fn run_planned_quality(ffmpeg: &Path, job: &QualityJob, planned: &[QualityCommand]) {
    for planned_command in planned {
        run_ffmpeg(ffmpeg, &planned_command.command.argv);
        let stats_text = planned_command
            .stats_path
            .as_ref()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .or_else(|| {
                planned_command
                    .vmaf_log_path
                    .as_ref()
                    .and_then(|path| std::fs::read_to_string(path).ok())
            })
            .unwrap_or_default();
        let result = parse_stats(planned_command.metric, &stats_text, "", job.pool);
        assert!(
            !result.frames.is_empty(),
            "{} 应有逐帧结果",
            planned_command.metric.label()
        );
        assert!(
            result.summary.is_some_and(f64::is_finite),
            "{} 应有有限汇总值：{:?}",
            planned_command.metric.label(),
            result.summary
        );
        eprintln!(
            "[真实 VMAF 6.6.6] {}: 汇总={:?} 帧数={}",
            planned_command.metric.label(),
            result.summary,
            result.frames.len()
        );
    }
}

fn lavfi_graph(command: &QualityCommand) -> &str {
    let argv = &command.command.argv;
    let index = argv
        .iter()
        .position(|arg| arg == "-lavfi")
        .expect("质量评测命令应包含 -lavfi");
    &argv[index + 1]
}

#[test]
fn real_tools_quality_vmaf_alignment_seek_and_isolation_when_env_configured() {
    let Some((ffmpeg, ffprobe)) = real_ffmpeg_from_env() else {
        return;
    };
    let source = std::env::var("FFMPEGFREEUI_RS_TEST_REAL_REF")
        .ok()
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .or_else(locate_sample);
    let Some(source) = source else {
        eprintln!("[跳过] 未找到参考素材（FFMPEGFREEUI_RS_TEST_REAL_REF 或 sample.mkv）");
        return;
    };
    let work = TempDir::new("quality-vmaf-666");
    let base = work.path().join("base_320x240.mkv");
    let wide = work.path().join("wide_360x240.mkv");
    let odd_reference = work.path().join("odd_ref_321x241.mkv");
    let odd_candidate = work.path().join("odd_cand_321x241.mkv");
    generate_quality_variant(&ffmpeg, &source, &base, "scale=320:240,format=yuv420p");
    generate_quality_variant(&ffmpeg, &source, &wide, "scale=360:240,format=yuv420p");
    generate_quality_variant(
        &ffmpeg,
        &source,
        &odd_reference,
        "scale=321:241:flags=bicubic,format=yuv444p",
    );
    generate_quality_variant(
        &ffmpeg,
        &source,
        &odd_candidate,
        "scale=321:241:flags=bilinear,format=yuv444p",
    );

    // A) 参考宽度对齐 + 居中补黑 + 精准取段（输入 -ss / trim=start_pts）。
    let stats = work.path().join("stats-main");
    let job = real_quality_job(
        &ffprobe,
        &base,
        &wide,
        vec![QualityMetric::Psnr, QualityMetric::Vmaf],
        None,
        0.5,
        &stats,
    );
    let planned = plan_jobs(&job).expect("规划命令失败");
    assert_eq!(planned.len(), 2);
    let vmaf_command = planned
        .iter()
        .find(|command| command.metric == QualityMetric::Vmaf)
        .expect("应有 VMAF 命令");
    let graph = lavfi_graph(vmaf_command);
    assert!(
        graph.contains("pad=360:240:20:0:color=black[ref]"),
        "参考应居中补黑到同一画布：{graph}"
    );
    assert!(
        graph.contains("trim=start_pts=500000"),
        "应按微秒精准取段：{graph}"
    );
    let argv = &vmaf_command.command.argv;
    assert!(argv.iter().any(|arg| arg == "-copyts"));
    assert!(argv.iter().any(|arg| arg == "-ss"));
    assert!(
        !argv.iter().any(|arg| arg == "-r"),
        "有 seek 时不应写 -r：{argv:?}"
    );
    run_planned_quality(&ffmpeg, &job, &planned);

    // B) 奇数边且满足整倍数规则 → 4:4:4 回退，真实 ffmpeg 可执行。
    let stats = work.path().join("stats-444");
    let job = real_quality_job(
        &ffprobe,
        &odd_reference,
        &odd_candidate,
        vec![QualityMetric::Vmaf],
        None,
        0.0,
        &stats,
    );
    let planned = plan_jobs(&job).expect("规划奇数边命令失败");
    let graph = lavfi_graph(&planned[0]);
    assert!(
        graph.contains("format=yuv444p"),
        "奇数边应回退 4:4:4：{graph}"
    );
    run_planned_quality(&ffmpeg, &job, &planned);

    // C) HDR 模型 + 非 HDR 源 → VMAF 预失败（不启动 ffmpeg），不是整轮失败。
    let stats = work.path().join("stats-nonhdr");
    let job = real_quality_job(
        &ffprobe,
        &base,
        &wide,
        vec![QualityMetric::Vmaf],
        Some(VmafModel::builtin("hdr_vmaf_v1.1.8_3d0h")),
        0.0,
        &stats,
    );
    let planned = plan_jobs(&job).expect("规划非 HDR 命令失败");
    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0].prefailed.as_deref(), Some(VMAF_NON_HDR_ERROR));
    assert!(
        planned[0].command.argv.is_empty(),
        "预失败项不应执行 ffmpeg"
    );
}

// ---------------------------------------------------------------------------
// 混流 / 抽流 / 合并命令真实执行
// ---------------------------------------------------------------------------

#[test]
fn real_tools_mux_extract_concat_commands_execute() {
    let Some(ffmpeg) = find_in_path("ffmpeg") else {
        eprintln!("[跳过] 未找到 ffmpeg");
        return;
    };
    let Some(ffprobe) = find_in_path("ffprobe") else {
        eprintln!("[跳过] 未找到 ffprobe");
        return;
    };
    let Some(sample) = locate_sample() else {
        eprintln!("[跳过] 未找到测试媒体");
        return;
    };
    let work = TempDir::new("commands");
    let media = probe_media(&ffprobe, &sample);

    // 抽流：抽第一条视频流到 .ivf。
    let target = ExtractTarget::from_media(&media, 0).expect("样本应有视频流");
    let extracted = work.path().join(format!(
        "stream0.{}",
        ffmpegfreeui_rs_core::tools::extract::suggest_extension(&target.stream)
    ));
    let extract_command =
        build_extract_command(&sample, &target, &extracted).expect("构造抽流命令失败");
    run_ffmpeg(&ffmpeg, &extract_command.argv);
    assert!(
        extracted.is_file() && std::fs::metadata(&extracted).unwrap().len() > 0,
        "抽流输出应非空：{}",
        extracted.display()
    );

    // 混流：样本全部流 → 新 mkv。
    let mux_input = MuxInput::with_all_streams(&sample, media.clone());
    let muxed = work.path().join("muxed.mkv");
    let mux_command = build_mux_command(&[mux_input], &muxed, None, None, &MuxDefaults::default())
        .expect("构造混流命令失败");
    run_ffmpeg(&ffmpeg, &mux_command.argv);
    assert!(muxed.is_file(), "混流输出应存在");
    let muxed_media = probe_media(&ffprobe, &muxed);
    assert_eq!(
        muxed_media.streams.len(),
        media.streams.len(),
        "混流应保留全部流"
    );

    // 合并：同一文件拼接两次（编码参数一致，可直接 copy）。
    let list_path = work.path().join("concat.txt");
    std::fs::write(
        &list_path,
        build_concat_list(&[sample.clone(), sample.clone()]),
    )
    .expect("写 concat 清单失败");
    let concatenated = work.path().join("concat.mkv");
    let concat_command =
        build_concat_command(&[sample.clone(), sample.clone()], &concatenated, &list_path)
            .expect("构造合并命令失败");
    run_ffmpeg(&ffmpeg, &concat_command.argv);
    assert!(concatenated.is_file(), "合并输出应存在");
    let concatenated_media = probe_media(&ffprobe, &concatenated);
    let reference_duration = media.duration_seconds().unwrap_or_default();
    let concatenated_duration = concatenated_media.duration_seconds().unwrap_or_default();
    assert!(
        concatenated_duration > reference_duration * 1.5,
        "拼接后时长应明显变长：{concatenated_duration} vs {reference_duration}"
    );
    eprintln!(
        "[真实命令] 抽流={}B 混流={} 流 合并时长={:.3}s",
        std::fs::metadata(&extracted).unwrap().len(),
        muxed_media.streams.len(),
        concatenated_duration
    );
}

// ---------------------------------------------------------------------------
// Whisper 能力探测（本机 ffmpeg 8.1.3 无 whisper 滤镜）
// ---------------------------------------------------------------------------

#[test]
fn real_tools_whisper_capability_matches_ffmpeg() {
    let Some(ffmpeg) = find_in_path("ffmpeg") else {
        eprintln!("[跳过] 未找到 ffmpeg");
        return;
    };
    let output = Command::new(&ffmpeg)
        .args(["-hide_banner", "-filters"])
        .output()
        .expect("运行 ffmpeg -filters 失败");
    let filters_text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    let filters: HashSet<String> = filters_text
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let _flags = parts.next()?;
            let name = parts.next()?;
            let _io = parts.next()?;
            Some(name.to_string())
        })
        .collect();
    let options = WhisperOptions::new(
        "/videos/输入.mkv",
        "/models/ggml-medium.bin",
        "/outputs/字幕.srt",
        WhisperFormat::Srt,
    );
    match build_whisper_command(&options, &filters) {
        Ok(command) => {
            eprintln!(
                "[真实 Whisper] 本机 ffmpeg 含 whisper 滤镜，命令参数数={}",
                command.argv.len()
            );
            assert!(command.argv.iter().any(|arg| arg == "-af"));
        }
        Err(err) => {
            // 本机（ffmpeg 8.1.3）预期命中：缺少 whisper 滤镜 → 中文可读错误。
            let message = err.to_string();
            assert!(message.contains("whisper"), "{message}");
            assert!(message.contains("缺少"), "{message}");
            eprintln!("[真实 Whisper][预期] {message}");
        }
    }
}
