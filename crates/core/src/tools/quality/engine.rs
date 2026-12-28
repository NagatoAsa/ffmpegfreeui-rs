//! 统一质量引擎共享窗口：把同一候选的多个指标分支放进同一 `-filter_complex`，
//! 相同源路径只登记一次输入、共享解码；并负责逐帧日志（PSNR 元数据 / SSIM /
//! XPSNR stats / VMAF JSON）的顺序解析。
//!
//! 本模块只生成计划与解析文本，不启动进程；进程执行/窗口重试/失败隔离由服务层完成。

use std::path::PathBuf;

use crate::probe::StreamInfo;
use crate::tools::{ToolCommand, ToolError, ToolProgram};

use super::{
    QualityMetric, VmafModel, VmafPool, build_vmaf_preprocessing, filter_escape_arg,
    filter_path_value, format_filter, hdr_setparams, model_is_hdr, scale_filter, size_of,
};

/// 统一评测像素格式（两路像素格式不一致时统一到 10-bit 4:2:0，保留精度且不改变
/// 原始色度采样率）。
pub const UNIFIED_METRIC_PIXEL_FORMAT: &str = "yuv420p10le";

/// 滤镜图文件的传递方式（按 FFmpeg 版本能力回退）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphFileMode {
    /// `-/filter_complex <文件>`（较新 FFmpeg）。
    Stream,
    /// `-filter_complex_script <文件>`（旧版回退）。
    LegacyScript,
}

/// 一个共享输入路（参考/候选各一路；相同路径只登记一次）。
#[derive(Debug, Clone, PartialEq)]
pub struct SharedInputRoute {
    /// 源文件路径。
    pub path: PathBuf,
    /// 是否参考视频。
    pub is_reference: bool,
    /// 源帧率。
    pub fps: f64,
    /// 是否图片。
    pub is_image: bool,
    /// 是否仅元数据（未扫描逐包索引）。
    pub metadata_only: bool,
    /// 路由首个源帧（源时间轴帧号，可为 0）。
    pub first_frame: i64,
    /// 路由末个源帧（源时间轴帧号）。
    pub last_frame: i64,
    /// 路由首帧的源相对时间（微秒）。
    pub first_frame_us: i64,
    /// 路由末帧下一帧的源相对时间（微秒）。
    pub end_frame_us: i64,
    /// 文件开头时间（源时间戳原点，微秒）。
    pub origin_us: i64,
    /// 输入 seek 起点（微秒；0 = 不 seek）。
    pub seek_us: i64,
    /// 有效区间起点（微秒，仅元数据分支的 `-ss`/`-t` 使用）。
    pub interval_start_us: i64,
    /// 有效区间终点（微秒，`i64::MAX` = 到文件末尾）。
    pub interval_end_us: i64,
    /// 是否对输入加 `showinfo` 做帧位置对齐校验。
    pub check_frames: bool,
}

/// 一个计分分支（某个候选的某个指标在本窗口内）。
#[derive(Debug, Clone, PartialEq)]
pub struct SharedBranchSpec {
    /// 指标。
    pub metric: QualityMetric,
    /// 是否连续分支（不选帧；非采样/非配对路径）。
    pub continuous: bool,
    /// 非连续分支送入滤波器的区间内相对帧（含时域邻帧/预卷，升序）。
    pub input_frames: Vec<i32>,
    /// 非连续分支的目标帧（区间内相对帧，升序）；连续分支为空。
    pub target_frames: Vec<i32>,
    /// 连续分支的步长（VMAF 子采样时为 `frame_step`；非连续为 1）。
    pub step: u32,
    /// VMAF 汇总方式。
    pub pool: VmafPool,
    /// 日志文件名（在窗口目录内）。
    pub log_name: String,
}

/// 共享窗口的滤镜图/输入参数。
#[derive(Debug, Clone, PartialEq)]
pub struct SharedWindowSpec {
    /// 参考输入路。
    pub reference: SharedInputRoute,
    /// 候选输入路。
    pub candidate: SharedInputRoute,
    /// 参考视频流信息。
    pub reference_video: StreamInfo,
    /// 候选视频流信息。
    pub candidate_video: StreamInfo,
    /// 参考首帧（时间轴帧号；有效区间起点）。
    pub reference_first: u32,
    /// 对比首帧（时间轴帧号；有效区间起点）。
    pub candidate_first: u32,
    /// VMAF 模型。
    pub model: VmafModel,
    /// 是否使用 CUDA 模型。
    pub cuda_model: bool,
    /// 分支列表（顺序即输出映射与进度 sidx）。
    pub branches: Vec<SharedBranchSpec>,
    /// 窗口工作目录（graph.txt 与分支日志写入此处）。
    pub folder: PathBuf,
    /// 是否优先硬件解码。
    pub hardware: bool,
    /// 滤镜图传递方式。
    pub graph_file: GraphFileMode,
    /// 是否输出分支进度（`-stats_mux_pre`）。
    pub branch_progress: bool,
    /// 是否限制滤镜缓冲帧数（`-filter_buffered_frames`）。
    pub limit_buffered_frames: bool,
    /// 线程预算。
    pub threads_budget: u32,
}

/// 已构建的共享窗口执行计划。
#[derive(Debug, Clone, PartialEq)]
pub struct SharedWindowPlan {
    /// 完整 FFmpeg 命令（不含可执行文件名）。
    pub command: ToolCommand,
    /// 滤镜图文本（写入 `graph.txt`）。
    pub graph_text: String,
    /// 滤镜图文件绝对路径。
    pub graph_path: PathBuf,
    /// 各分支日志绝对路径（与 `branches` 同序）。
    pub log_paths: Vec<PathBuf>,
    /// 分支日志对应指标（与 `branches` 同序）。
    pub log_metrics: Vec<QualityMetric>,
    /// 输入数（参考 + 候选）。
    pub input_count: usize,
    /// 是否 CUDA 模型。
    pub cuda: bool,
}

/// 分支输入帧生成参数（对齐上游 `创建分支` 的预卷/邻帧规则）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BranchInputParams<'a> {
    /// 指标。
    pub metric: QualityMetric,
    /// 参考首帧（时间轴帧号）。
    pub reference_first: u32,
    /// 对比首帧（时间轴帧号）。
    pub candidate_first: u32,
    /// 参考时间轴包数量。
    pub reference_count: u32,
    /// 对比时间轴包数量。
    pub candidate_count: u32,
    /// 参考帧率。
    pub reference_fps: f64,
    /// 目标帧（区间内相对帧，升序）。
    pub targets: &'a [i32],
    /// 是否抽样分支（抽样时 VMAF 不按子采样相位对齐）。
    pub sampled: bool,
    /// VMAF 子采样步长（常规 VMAF；非 VMAF 为 1）。
    pub frame_step: u32,
}

/// 生成非连续分支的输入帧与步长（与上游 `创建分支` 相同的邻帧/预卷规则）。
///
/// 返回 `(input_frames, step)`；`input_frames` 可能包含区间起点之前的负相对帧
/// （用于时域特征预卷），由输入路由的 `trim` 起点决定实际可用范围。
#[must_use]
pub fn branch_input_frames(params: &BranchInputParams<'_>) -> (Vec<i32>, u32) {
    let first = -(params.reference_first.min(params.candidate_first) as i64) as i32;
    let last = (params
        .reference_count
        .saturating_sub(params.reference_first)
        .min(
            params
                .candidate_count
                .saturating_sub(params.candidate_first),
        ) as i64
        - 1) as i32;
    if last < first || params.targets.is_empty() {
        return (Vec::new(), 1);
    }
    let mut previous = 0i32;
    let mut following = 0i32;
    if params.metric == QualityMetric::Xpsnr {
        previous = if params.reference_fps >= 32.0 { 2 } else { 1 };
    }
    if params.metric == QualityMetric::Vmaf {
        previous = 1;
        following = 1;
    }
    let targets = params.targets;
    if params.metric == QualityMetric::Vmaf && !params.sampled && params.frame_step > 1 {
        let stride = params.frame_step as i32;
        let head = targets[0];
        if head == first || head - stride >= first {
            let begin = if head == first { first } else { head - stride };
            let finish = last.min(targets[targets.len() - 1] + following);
            if finish >= begin {
                let input = (begin..=finish).collect();
                return (input, params.frame_step);
            }
        }
    }
    let mut keep: Vec<i32> = Vec::new();
    for index in targets {
        let start = (*index - previous).max(first);
        let end = (*index + following).min(last);
        for j in start..=end {
            if keep.last().is_none_or(|last_keep| j > *last_keep) {
                keep.push(j);
            }
        }
    }
    (keep, 1)
}

/// 选择帧滤镜表达式（`select='...'`）；覆盖全部输入帧时返回空串。
///
/// `input_frames` 为分支输入帧（区间内相对帧），`route_offset` 为路由首个输入帧
/// （相对区间起点）。返回的表达式以 `,` 结尾（或空串）。
#[must_use]
pub fn select_filter(input_frames: &[i32], route_offset: i32) -> String {
    if input_frames.is_empty() {
        return String::new();
    }
    let indices: Vec<i32> = input_frames
        .iter()
        .map(|frame| frame - route_offset)
        .collect();
    if indices[0] == 0 && indices.len() == indices[indices.len() - 1] as usize + 1 {
        return String::new();
    }
    let mut ranges: Vec<(i32, i32)> = Vec::new();
    for index in &indices {
        match ranges.last_mut() {
            Some((_, end)) if *end + 1 == *index => *end = *index,
            _ => ranges.push((*index, *index)),
        }
    }
    let expression = range_expression(&ranges, 0, ranges.len());
    format!("select='{expression}',")
}

fn range_expression(ranges: &[(i32, i32)], start: usize, end: usize) -> String {
    if end - start == 1 {
        let (a, b) = ranges[start];
        if a == b {
            format!("eq(n,{a})")
        } else {
            format!("between(n,{a},{b})")
        }
    } else {
        let middle = start + (end - start) / 2;
        format!(
            "if(lt(n,{}),{},{})",
            ranges[middle].0,
            range_expression(ranges, start, middle),
            range_expression(ranges, middle, end)
        )
    }
}

fn cuda_pixel_format(reference: &StreamInfo, candidate: &StreamInfo) -> &'static str {
    let high = [reference.pix_fmt.as_deref(), candidate.pix_fmt.as_deref()]
        .into_iter()
        .flatten()
        .any(|format| {
            let lower = format.to_ascii_lowercase();
            ["10", "12", "16", "p010", "p016"]
                .iter()
                .any(|needle| lower.contains(needle))
        });
    if high { "yuv444p16le" } else { "yuv420p" }
}

fn clean_pix_fmt(value: Option<&str>) -> Option<String> {
    let text = value?.trim().to_ascii_lowercase();
    if text.is_empty()
        || text == "unknown"
        || !text
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        return None;
    }
    Some(text)
}

fn metric_pixel_format(
    reference: &StreamInfo,
    candidate: &StreamInfo,
    cuda: bool,
) -> Option<String> {
    if cuda {
        return Some(cuda_pixel_format(reference, candidate).to_owned());
    }
    let reference_format = clean_pix_fmt(reference.pix_fmt.as_deref());
    let candidate_format = clean_pix_fmt(candidate.pix_fmt.as_deref());
    if reference_format.is_some() && reference_format == candidate_format {
        None
    } else {
        Some(UNIFIED_METRIC_PIXEL_FORMAT.to_owned())
    }
}

fn input_filter(
    route: &SharedInputRoute,
    branch: &SharedBranchSpec,
    reference_first: u32,
    candidate_first: u32,
    reference_fps: f64,
) -> String {
    if branch.continuous {
        let same_rate = route.metadata_only && reference_fps > 0.0 && route.fps == reference_fps;
        if same_rate {
            // 同帧率 MKV/MP4 时间基可能不同；仅校正舍入偏差，变帧率/掉帧仍按实际时间配对。
            let step_us = 1_000_000.0 / reference_fps;
            let tolerance = (250_000.0 / reference_fps).min(1500.0);
            return format!(
                "setpts='if(lte(abs(PTS-STARTPTS-N*{step_us}),{tolerance}),round(N*{step_us}),PTS-STARTPTS)'"
            );
        }
        return "setpts=PTS-STARTPTS".to_owned();
    }
    if route.is_image {
        return "setpts=PTS-STARTPTS".to_owned();
    }
    let origin = if route.is_reference {
        reference_first
    } else {
        candidate_first
    };
    let route_offset = (route.first_frame - i64::from(origin)) as i32;
    let select = select_filter(&branch.input_frames, route_offset);
    let fps = if reference_fps > 0.0 {
        reference_fps
    } else {
        route.fps.max(1.0)
    };
    format!("{select}setpts=N/({fps}*TB)")
}

/// 构建共享窗口计划：两路输入 + 多指标分支写进同一滤镜图，输出各分支日志。
///
/// # Errors
/// 滤镜构建失败（如 HDR 模型缺少色彩标记）或分支为空时返回错误。
pub fn build_shared_window(spec: &SharedWindowSpec) -> Result<SharedWindowPlan, ToolError> {
    if spec.branches.is_empty() {
        return Err(ToolError::InvalidArgument(
            "共享质量评测窗口没有任何分支".to_string(),
        ));
    }
    let reference_size = size_of(&spec.reference_video).unwrap_or_default();
    let candidate_size = size_of(&spec.candidate_video).unwrap_or_default();
    let reference_fps = spec.reference.fps.max(0.0);
    let vmaf_hdr = model_is_hdr(&spec.model);
    let mut args: Vec<String> = vec![
        "-nostdin".to_owned(),
        "-hide_banner".to_owned(),
        "-nostats".to_owned(),
        "-filter_complex_threads".to_owned(),
        spec.threads_budget.clamp(1, 4).to_string(),
    ];
    if !spec.reference.metadata_only {
        args.push("-copyts".to_owned());
    }
    let vmaf_count = spec
        .branches
        .iter()
        .filter(|branch| branch.metric == QualityMetric::Vmaf)
        .count();
    if vmaf_count > 0 && spec.cuda_model {
        args.extend([
            "-init_hw_device".to_owned(),
            "cuda=vmaf:0".to_owned(),
            "-filter_hw_device".to_owned(),
            "vmaf".to_owned(),
        ]);
    }
    // 分支端口：参考/候选各注册一次输入，按分支顺序添加端口。
    let mut reference_ports: Vec<String> = Vec::with_capacity(spec.branches.len());
    let mut candidate_ports: Vec<String> = Vec::with_capacity(spec.branches.len());
    for index in 0..spec.branches.len() {
        reference_ports.push(format!("r{index}"));
        candidate_ports.push(format!("d{index}"));
    }
    if spec.limit_buffered_frames {
        let limit = (16 * 2 + 8 * spec.branches.len()).max(64);
        args.extend(["-filter_buffered_frames".to_owned(), limit.to_string()]);
    }
    let total_threads_budget = spec.threads_budget.max(1);
    let threads = (total_threads_budget / (2 + vmaf_count as u32 + 1)).max(1);
    let input_threads = threads.min(4);
    let mut graph: Vec<String> = Vec::new();
    let mut append_input = |route: &SharedInputRoute, number: usize, ports: &[String]| {
        let hardware = spec.hardware && !route.is_image;
        args.push("-threads".to_owned());
        args.push(input_threads.to_string());
        args.push("-hwaccel".to_owned());
        args.push(if hardware { "auto" } else { "none" }.to_owned());
        let split = if ports.len() == 1 {
            format!("[{}]", ports[0])
        } else {
            let mut text = format!(",split={}", ports.len());
            for port in ports {
                text.push('[');
                text.push_str(port);
                text.push(']');
            }
            text
        };
        if route.metadata_only {
            if route.interval_start_us > 0 {
                args.push("-ss".to_owned());
                args.push(format!(
                    "{:.6}",
                    route.interval_start_us as f64 / 1_000_000.0
                ));
            }
            if route.interval_end_us != i64::MAX {
                args.push("-t".to_owned());
                args.push(format!(
                    "{:.6}",
                    (route.interval_end_us - route.interval_start_us) as f64 / 1_000_000.0
                ));
            }
            args.push("-i".to_owned());
            args.push(route.path.to_string_lossy().into_owned());
            graph.push(format!("[{number}:v:0]settb=AVTB{split}"));
            return;
        }
        if route.first_frame_us > 0 && !route.is_image && route.seek_us > 0 {
            args.push("-ss".to_owned());
            args.push(format!("{:.6}", route.seek_us as f64 / 1_000_000.0));
            args.push("-noaccurate_seek".to_owned());
        }
        args.push("-i".to_owned());
        args.push(route.path.to_string_lossy().into_owned());
        let mut head = format!(
            "[{number}:v:0]settb=AVTB,trim=start_pts={}:end_pts={}",
            route.origin_us + route.first_frame_us,
            route.origin_us + route.end_frame_us
        );
        if route.check_frames {
            head.push_str(&format!(",showinfo@check{number}=checksum=0"));
        }
        head.push_str(&split);
        graph.push(head);
    };
    append_input(&spec.reference, 0, &reference_ports);
    append_input(&spec.candidate, 1, &candidate_ports);
    let (dist_preprocess, origin_preprocess) = {
        let pixel_format = metric_pixel_format(
            &spec.reference_video,
            &spec.candidate_video,
            spec.cuda_model,
        );
        if spec
            .branches
            .iter()
            .any(|branch| branch.metric == QualityMetric::Vmaf)
        {
            let pre = build_vmaf_preprocessing(
                reference_size,
                candidate_size,
                spec.reference_video.pix_fmt.as_deref(),
                pixel_format.as_deref(),
                spec.cuda_model,
            );
            (pre.distorted, pre.reference)
        } else {
            (
                format!(
                    "{}{}",
                    scale_filter(candidate_size, reference_size),
                    format_filter(pixel_format.as_deref())
                ),
                format_filter(pixel_format.as_deref()),
            )
        }
    };
    let mut log_paths: Vec<PathBuf> = Vec::with_capacity(spec.branches.len());
    let mut log_metrics: Vec<QualityMetric> = Vec::with_capacity(spec.branches.len());
    for (index, branch) in spec.branches.iter().enumerate() {
        let log_path = spec.folder.join(&branch.log_name);
        log_paths.push(log_path.clone());
        log_metrics.push(branch.metric);
        let filter_path = filter_escape_arg(&filter_path_value(&log_path));
        let cuda = branch.metric == QualityMetric::Vmaf && spec.cuda_model;
        let is_vmaf = branch.metric == QualityMetric::Vmaf;
        let branch_pixel_format: Option<String> = if is_vmaf {
            None
        } else {
            metric_pixel_format(&spec.reference_video, &spec.candidate_video, false)
        };
        // 非 VMAF 分支按各自指标统一像素格式（两路同格式时不插入 format）。
        let (branch_dist, branch_orig) = if is_vmaf {
            (dist_preprocess.clone(), origin_preprocess.clone())
        } else {
            let fmt = branch_pixel_format.as_deref();
            (
                format!(
                    "{}{}",
                    scale_filter(candidate_size, reference_size),
                    format_filter(fmt)
                ),
                format_filter(fmt),
            )
        };
        let mut branch_dist = branch_dist;
        let mut branch_orig = branch_orig;
        if is_vmaf && vmaf_hdr {
            branch_dist.push_str(&hdr_setparams(&spec.candidate_video)?);
            branch_orig.push_str(&hdr_setparams(&spec.reference_video)?);
        }
        let ref_input = input_filter(
            &spec.reference,
            branch,
            spec.reference_first,
            spec.candidate_first,
            reference_fps,
        );
        let dist_input = input_filter(
            &spec.candidate,
            branch,
            spec.reference_first,
            spec.candidate_first,
            reference_fps,
        );
        let ref_label = format!("ref{index}");
        let dist_label = format!("dist{index}");
        let out_label = format!("out{index}");
        let reference_chain = format!("[r{index}]{ref_input}{branch_orig}[{ref_label}]");
        let candidate_chain = format!("[d{index}]{dist_input}{branch_dist}[{dist_label}]");
        let inputs = if branch.metric == QualityMetric::Xpsnr {
            format!("[{ref_label}][{dist_label}]")
        } else {
            format!("[{dist_label}][{ref_label}]")
        };
        let node = match branch.metric {
            QualityMetric::Psnr => format!(
                "psnr=eof_action=endall,metadata=mode=print:key=lavfi.psnr.psnr_avg:file={filter_path}"
            ),
            QualityMetric::Ssim => {
                format!("ssim=eof_action=endall:stats_file={filter_path}")
            }
            QualityMetric::Xpsnr => {
                format!("xpsnr=eof_action=endall:stats_file={filter_path}")
            }
            QualityMetric::Vmaf => {
                let filter_name = if cuda { "libvmaf_cuda" } else { "libvmaf" };
                let n_threads = if cuda { 0 } else { threads };
                let model_arg = filter_escape_arg(&spec.model.model_arg());
                let step = branch.step.max(1);
                format!(
                    "{filter_name}=eof_action=endall:ts_sync_mode=nearest:log_fmt=json:log_path={filter_path}:n_threads={n_threads}:n_subsample={step}:pool={}:model={model_arg}",
                    branch.pool.as_str()
                )
            }
        };
        graph.push(reference_chain);
        graph.push(candidate_chain);
        graph.push(format!("{inputs}{node}[{out_label}]"));
    }
    let graph_text = graph.join(";\n");
    let graph_path = spec.folder.join("graph.txt");
    args.push(match spec.graph_file {
        GraphFileMode::Stream => "-/filter_complex".to_owned(),
        GraphFileMode::LegacyScript => "-filter_complex_script".to_owned(),
    });
    args.push(graph_path.to_string_lossy().into_owned());
    for index in 0..spec.branches.len() {
        args.push("-map".to_owned());
        args.push(format!("[out{index}]"));
    }
    if spec.branch_progress {
        args.extend([
            "-stats_mux_pre".to_owned(),
            "pipe:1".to_owned(),
            "-stats_mux_pre_fmt".to_owned(),
            "{sidx}:{n}".to_owned(),
        ]);
    }
    args.extend([
        "-threads:v".to_owned(),
        "1".to_owned(),
        "-fps_mode".to_owned(),
        "passthrough".to_owned(),
        "-f".to_owned(),
        "null".to_owned(),
        "-".to_owned(),
    ]);
    let description = format!(
        "共享质量评测：{} 个输入，{} 个分支（{}）",
        2,
        spec.branches.len(),
        spec.branches
            .iter()
            .map(|branch| branch.metric.label())
            .collect::<Vec<_>>()
            .join("/")
    );
    Ok(SharedWindowPlan {
        command: ToolCommand::new(ToolProgram::Ffmpeg, args, description, None),
        graph_text,
        graph_path,
        log_paths,
        log_metrics,
        input_count: 2,
        cuda: spec.cuda_model,
    })
}

/// 逐帧日志解析结果（按输出顺序；`frame` 为日志序号 0 基，不代表真实帧号）。
#[derive(Debug, Clone, PartialEq)]
pub struct LogRow {
    /// 日志输出顺序（VMAF 为 `frameNum`；PSNR/SSIM/XPSNR 为行序）。
    pub sequence: u32,
    /// 逐帧成绩（`frame` 字段由调用方映射真实帧号后填写）。
    pub score: super::stats::FrameScore,
}

/// 解析分支日志全部内容。失败时返回中文可读错误。
///
/// # Errors
/// 日志为空、帧号不连续、分数缺失或 JSON 损坏时返回错误。
pub fn parse_branch_log(metric: QualityMetric, text: &str) -> Result<Vec<LogRow>, String> {
    match metric {
        QualityMetric::Psnr => parse_psnr_metadata(text),
        QualityMetric::Ssim => parse_ssim_stats(text),
        QualityMetric::Xpsnr => parse_xpsnr_stats(text),
        QualityMetric::Vmaf => parse_vmaf_json_rows(text),
    }
}

/// 解析 VMAF JSON 中已完整写出的帧（运行中实时读取；容忍半 JSON 尾部）。
///
/// 返回 `(frameNum, value)`，按 frameNum 升序。
#[must_use]
pub fn parse_vmaf_json_prefix(text: &str) -> Vec<(u32, f64)> {
    let Some(frames_start) = text.find("\"frames\"") else {
        return Vec::new();
    };
    let after_key = &text[frames_start + "\"frames\"".len()..];
    let Some(colon) = after_key.find(':') else {
        return Vec::new();
    };
    let after_colon = &after_key[colon + 1..];
    let Some(bracket) = after_colon.find('[') else {
        return Vec::new();
    };
    let body = &after_colon[bracket + 1..];
    let bytes = body.as_bytes();
    let mut cursor = 0usize;
    let mut rows = Vec::new();
    while cursor < bytes.len() {
        if bytes[cursor] != b'{' {
            if bytes[cursor] == b']' {
                break;
            }
            cursor += 1;
            continue;
        }
        let start = cursor;
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        let mut completed = false;
        while cursor < bytes.len() {
            let byte = bytes[cursor];
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
            } else {
                match byte {
                    b'"' => in_string = true,
                    b'{' => depth += 1,
                    b'}' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            completed = true;
                            cursor += 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            cursor += 1;
        }
        if !completed {
            break;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&body[start..cursor])
            && let Some((frame, vmaf)) = vmaf_entry(&value)
        {
            rows.push((frame, vmaf));
        }
    }
    rows.sort_by_key(|(frame, _)| *frame);
    rows.dedup_by_key(|(frame, _)| *frame);
    rows
}

fn vmaf_entry(entry: &serde_json::Value) -> Option<(u32, f64)> {
    let frame = entry.get("frameNum")?.as_u64()?;
    let value = entry
        .get("metrics")?
        .get("vmaf")?
        .as_f64()
        .filter(|value| !value.is_nan())?;
    Some((u32::try_from(frame).unwrap_or(u32::MAX), value))
}

fn parse_vmaf_json_rows(text: &str) -> Result<Vec<LogRow>, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|_| "VMAF 输出不是完整 JSON".to_owned())?;
    let frames = value
        .get("frames")
        .and_then(|frames| frames.as_array())
        .ok_or_else(|| "VMAF 输出缺少 frames".to_owned())?;
    let mut rows = Vec::with_capacity(frames.len());
    for (index, entry) in frames.iter().enumerate() {
        let (frame, vmaf) =
            vmaf_entry(entry).ok_or_else(|| "VMAF 输出帧号或分数异常".to_owned())?;
        if frame as usize != index {
            return Err("VMAF 输出帧号或分数异常".to_owned());
        }
        rows.push(LogRow {
            sequence: frame,
            score: super::stats::FrameScore {
                value: vmaf,
                ..super::stats::FrameScore::default()
            },
        });
    }
    Ok(rows)
}

fn parse_float(text: &str) -> Option<f64> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("inf") || text.eq_ignore_ascii_case("infinity") {
        return Some(f64::INFINITY);
    }
    if text.eq_ignore_ascii_case("nan") {
        return None;
    }
    text.parse::<f64>().ok().filter(|value| !value.is_nan())
}

/// 在行中查找 `key` 后的第一个数值（不区分大小写；`key` 形如 `All:` / `y:`）。
fn value_after_key(line: &str, key: &str) -> Option<f64> {
    let lower_line = line.to_ascii_lowercase();
    let lower_key = key.to_ascii_lowercase();
    let mut search_from = 0usize;
    while let Some(relative) = lower_line[search_from..].find(&lower_key) {
        let position = search_from + relative;
        let before_ok =
            position == 0 || !lower_line.as_bytes()[position - 1].is_ascii_alphanumeric();
        let after = position + lower_key.len();
        let rest = lower_line[after..].trim_start();
        let value_text: String = rest
            .chars()
            .take_while(|ch| {
                ch.is_ascii_digit()
                    || *ch == '.'
                    || *ch == '-'
                    || *ch == '+'
                    || *ch == 'i'
                    || *ch == 'n'
                    || *ch == 'f'
                    || *ch == 'a'
                    || *ch == 'e'
            })
            .collect();
        if before_ok && let Some(value) = parse_float(&value_text) {
            return Some(value);
        }
        search_from = after;
    }
    None
}

fn frame_number_from_line(line: &str) -> Option<u32> {
    let value = value_after_key(line, "n:")?;
    let index = value.max(0.0).round() as u64;
    Some(u32::try_from(index).unwrap_or(u32::MAX))
}

fn parse_psnr_metadata(text: &str) -> Result<Vec<LogRow>, String> {
    let mut rows = Vec::new();
    let mut pending_frame: Option<u32> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("frame:") {
            let frame = value_after_key(trimmed, "frame:")
                .map(|value| value.max(0.0).round() as u32)
                .ok_or_else(|| "PSNR 元数据帧号不连续".to_owned())?;
            if frame != rows.len() as u32 {
                return Err("PSNR 元数据帧号不连续".to_owned());
            }
            pending_frame = Some(frame);
            continue;
        }
        if let Some(frame) = pending_frame.take() {
            let score = value_after_key(trimmed, "lavfi.psnr.psnr_avg=")
                .or_else(|| value_after_key(trimmed, "psnr_avg="))
                .ok_or_else(|| "PSNR 元数据缺少分数".to_owned())?;
            rows.push(LogRow {
                sequence: frame,
                score: super::stats::FrameScore {
                    value: score,
                    ..super::stats::FrameScore::default()
                },
            });
        }
    }
    if pending_frame.is_some() {
        return Err("PSNR 元数据不完整".to_owned());
    }
    if rows.is_empty() {
        return Err("PSNR 元数据缺少分数".to_owned());
    }
    Ok(rows)
}

fn parse_ssim_stats(text: &str) -> Result<Vec<LogRow>, String> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.contains("n:") {
            continue;
        }
        let Some(frame) = frame_number_from_line(trimmed) else {
            continue;
        };
        let expected = frame.saturating_sub(1);
        if expected != rows.len() as u32 {
            return Err("统计日志帧号不连续".to_owned());
        }
        let score =
            value_after_key(trimmed, "All:").ok_or_else(|| "统计日志缺少分数".to_owned())?;
        rows.push(LogRow {
            sequence: expected,
            score: super::stats::FrameScore {
                value: score,
                ..super::stats::FrameScore::default()
            },
        });
    }
    if rows.is_empty() {
        return Err("统计日志缺少分数".to_owned());
    }
    Ok(rows)
}

fn parse_xpsnr_stats(text: &str) -> Result<Vec<LogRow>, String> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.to_ascii_lowercase().starts_with("xpsnr average,") {
            continue;
        }
        let Some(frame) = frame_number_from_line(trimmed) else {
            continue;
        };
        let expected = frame.saturating_sub(1);
        if expected != rows.len() as u32 {
            return Err("统计日志帧号不连续".to_owned());
        }
        let y = value_after_key(trimmed, "y:");
        let u = value_after_key(trimmed, "u:");
        let v = value_after_key(trimmed, "v:");
        let score = match (y, u, v) {
            // 通道存在即计为有色度（u/v 可能为 inf：该帧色度完全一致）。
            (Some(y), Some(u), Some(v)) => super::stats::FrameScore {
                value: y,
                u,
                v,
                has_chroma: true,
                ..super::stats::FrameScore::default()
            },
            (None, _, _) => {
                let channels: Vec<f64> = [u, v].into_iter().flatten().collect();
                let finite: Vec<f64> = channels
                    .iter()
                    .copied()
                    .filter(|value| value.is_finite())
                    .collect();
                let value = if finite.is_empty() {
                    if channels.contains(&f64::INFINITY) {
                        f64::INFINITY
                    } else {
                        return Err("统计日志缺少分数".to_owned());
                    }
                } else {
                    finite.iter().sum::<f64>() / finite.len() as f64
                };
                super::stats::FrameScore {
                    value,
                    ..super::stats::FrameScore::default()
                }
            }
            (Some(y), _, _) => super::stats::FrameScore {
                value: y,
                ..super::stats::FrameScore::default()
            },
        };
        if score.score().is_nan() {
            return Err("统计日志缺少分数".to_owned());
        }
        rows.push(LogRow {
            sequence: expected,
            score,
        });
    }
    if rows.is_empty() {
        return Err("统计日志缺少分数".to_owned());
    }
    Ok(rows)
}
