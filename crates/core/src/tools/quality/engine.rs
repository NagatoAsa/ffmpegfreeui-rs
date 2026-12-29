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

/// 一个共享输入路（多路参考/候选；相同源只登记一次）。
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

/// 一对参考/候选视频（一个候选；多候选窗口含多个 pair）。
#[derive(Debug, Clone, PartialEq)]
pub struct SharedWindowPair {
    /// 参考输入在 [`SharedWindowSpec::routes`] 中的索引。
    pub reference_input: usize,
    /// 候选输入在 [`SharedWindowSpec::routes`] 中的索引。
    pub candidate_input: usize,
    /// 参考视频流信息。
    pub reference_video: StreamInfo,
    /// 候选视频流信息。
    pub candidate_video: StreamInfo,
    /// 参考首帧（时间轴帧号；有效区间起点）。
    pub reference_first: u32,
    /// 对比首帧（时间轴帧号；有效区间起点）。
    pub candidate_first: u32,
    /// 参考帧率（输入滤镜与时间基换算使用）。
    pub reference_fps: f64,
}

/// 一个计分分支（某个候选的某个指标在本窗口内）。
#[derive(Debug, Clone, PartialEq)]
pub struct SharedBranchSpec {
    /// 所属参考/候选对（[`SharedWindowSpec::pairs`] 索引）。
    pub pair: usize,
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
    /// 输入路（按服务注册顺序；同一源只登记一次；参考/候选路由按 pair 引用）。
    pub routes: Vec<SharedInputRoute>,
    /// 参考/候选对（分支通过 [`SharedBranchSpec::pair`] 引用）。
    pub pairs: Vec<SharedWindowPair>,
    /// 分支列表（顺序即输出映射与进度 sidx）。
    pub branches: Vec<SharedBranchSpec>,
    /// VMAF 模型。
    pub model: VmafModel,
    /// 是否使用 CUDA 模型。
    pub cuda_model: bool,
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
    /// 输入路数（[`SharedWindowSpec::routes`] 长度）。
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
    origin: u32,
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
    let route_offset = (route.first_frame - i64::from(origin)) as i32;
    let select = select_filter(&branch.input_frames, route_offset);
    let fps = if reference_fps > 0.0 {
        reference_fps
    } else {
        route.fps.max(1.0)
    };
    format!("{select}setpts=N/({fps}*TB)")
}

fn validate_window_spec(spec: &SharedWindowSpec) -> Result<(), ToolError> {
    if spec.branches.is_empty() {
        return Err(ToolError::InvalidArgument(
            "共享质量评测窗口没有任何分支".to_string(),
        ));
    }
    if spec.routes.is_empty() {
        return Err(ToolError::InvalidArgument(
            "共享质量评测窗口没有任何输入路".to_string(),
        ));
    }
    if spec.pairs.is_empty() {
        return Err(ToolError::InvalidArgument(
            "共享质量评测窗口没有任何参考/候选对".to_string(),
        ));
    }
    for (index, pair) in spec.pairs.iter().enumerate() {
        if pair.reference_input >= spec.routes.len() {
            return Err(ToolError::InvalidArgument(format!(
                "共享质量评测窗口参考对 {index} 的参考输入索引越界：{}（共 {} 路输入）",
                pair.reference_input,
                spec.routes.len()
            )));
        }
        if pair.candidate_input >= spec.routes.len() {
            return Err(ToolError::InvalidArgument(format!(
                "共享质量评测窗口参考对 {index} 的候选输入索引越界：{}（共 {} 路输入）",
                pair.candidate_input,
                spec.routes.len()
            )));
        }
    }
    let mut used_routes = vec![false; spec.routes.len()];
    for (index, branch) in spec.branches.iter().enumerate() {
        let Some(pair) = spec.pairs.get(branch.pair) else {
            return Err(ToolError::InvalidArgument(format!(
                "共享质量评测窗口分支 {index} 的参考对索引越界：{}（共 {} 对）",
                branch.pair,
                spec.pairs.len()
            )));
        };
        used_routes[pair.reference_input] = true;
        used_routes[pair.candidate_input] = true;
    }
    if let Some(unused) = used_routes.iter().position(|used| !used) {
        return Err(ToolError::InvalidArgument(format!(
            "共享质量评测窗口输入路 {unused} 未被任何分支使用"
        )));
    }
    Ok(())
}

/// 构建共享窗口计划：多路输入 + 多 pair 的指标分支写进同一滤镜图，输出各分支日志。
///
/// `spec.routes` 是已按源去重、按服务注册顺序排列的输入路；`spec.pairs` 给出每个
/// 候选的参考/候选路由索引；`spec.branches` 的顺序即输出映射与进度 sidx 顺序。
///
/// # Errors
/// 分支为空、输入路/参考对为空、pair 或路由索引越界、输入路未被使用、
/// 或滤镜构建失败（如 HDR 模型缺少色彩标记）时返回错误。
pub fn build_shared_window(spec: &SharedWindowSpec) -> Result<SharedWindowPlan, ToolError> {
    validate_window_spec(spec)?;
    let vmaf_hdr = model_is_hdr(&spec.model);
    let route_count = spec.routes.len();
    let vmaf_count = spec
        .branches
        .iter()
        .filter(|branch| branch.metric == QualityMetric::Vmaf)
        .count();
    let first_pair = &spec.pairs[spec.branches[0].pair];
    let first_reference_route = &spec.routes[first_pair.reference_input];
    let mut args: Vec<String> = vec![
        "-nostdin".to_owned(),
        "-hide_banner".to_owned(),
        "-nostats".to_owned(),
        "-filter_complex_threads".to_owned(),
        spec.threads_budget.clamp(1, 4).to_string(),
    ];
    if !first_reference_route.metadata_only {
        args.push("-copyts".to_owned());
    }
    if vmaf_count > 0 && spec.cuda_model {
        args.extend([
            "-init_hw_device".to_owned(),
            "cuda=vmaf:0".to_owned(),
            "-filter_hw_device".to_owned(),
            "vmaf".to_owned(),
        ]);
    }
    // 每个输入路只登记一次；按分支顺序把参考/候选端口汇总到各路由。
    let mut route_ports: Vec<Vec<String>> = vec![Vec::new(); route_count];
    for (index, branch) in spec.branches.iter().enumerate() {
        let pair = &spec.pairs[branch.pair];
        route_ports[pair.reference_input].push(format!("r{index}"));
        route_ports[pair.candidate_input].push(format!("d{index}"));
    }
    if spec.limit_buffered_frames {
        let limit = 16usize
            .saturating_mul(route_count)
            .saturating_add(8usize.saturating_mul(spec.branches.len()))
            .max(64);
        args.extend(["-filter_buffered_frames".to_owned(), limit.to_string()]);
    }
    let total_threads_budget = spec.threads_budget.max(1);
    let divisor = route_count.saturating_add(vmaf_count).saturating_add(1);
    let divisor = u32::try_from(divisor).unwrap_or(u32::MAX).max(1);
    let threads = (total_threads_budget / divisor).max(1);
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
    for (number, (route, ports)) in spec.routes.iter().zip(&route_ports).enumerate() {
        append_input(route, number, ports);
    }
    let mut log_paths: Vec<PathBuf> = Vec::with_capacity(spec.branches.len());
    let mut log_metrics: Vec<QualityMetric> = Vec::with_capacity(spec.branches.len());
    for (index, branch) in spec.branches.iter().enumerate() {
        let pair = &spec.pairs[branch.pair];
        let reference_video = &pair.reference_video;
        let candidate_video = &pair.candidate_video;
        let reference_size = size_of(reference_video).unwrap_or_default();
        let candidate_size = size_of(candidate_video).unwrap_or_default();
        let reference_fps = pair.reference_fps.max(0.0);
        let log_path = spec.folder.join(&branch.log_name);
        log_paths.push(log_path.clone());
        log_metrics.push(branch.metric);
        let filter_path = filter_escape_arg(&filter_path_value(&log_path));
        let cuda = branch.metric == QualityMetric::Vmaf && spec.cuda_model;
        let is_vmaf = branch.metric == QualityMetric::Vmaf;
        let (mut branch_dist, mut branch_orig) = if is_vmaf {
            let pixel_format =
                metric_pixel_format(reference_video, candidate_video, spec.cuda_model);
            let pre = build_vmaf_preprocessing(
                reference_size,
                candidate_size,
                reference_video.pix_fmt.as_deref(),
                pixel_format.as_deref(),
                spec.cuda_model,
            );
            (pre.distorted, pre.reference)
        } else {
            // 非 VMAF 分支按各自的 pair 统一像素格式（两路同格式时不插入 format）。
            let fmt = metric_pixel_format(reference_video, candidate_video, false);
            (
                format!(
                    "{}{}",
                    scale_filter(candidate_size, reference_size),
                    format_filter(fmt.as_deref())
                ),
                format_filter(fmt.as_deref()),
            )
        };
        if is_vmaf && vmaf_hdr {
            branch_dist.push_str(&hdr_setparams(candidate_video)?);
            branch_orig.push_str(&hdr_setparams(reference_video)?);
        }
        let reference_route = &spec.routes[pair.reference_input];
        let candidate_route = &spec.routes[pair.candidate_input];
        let ref_input = input_filter(reference_route, branch, pair.reference_first, reference_fps);
        let dist_input = input_filter(candidate_route, branch, pair.candidate_first, reference_fps);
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
        route_count,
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
        input_count: route_count,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn route(path: &str, is_reference: bool) -> SharedInputRoute {
        SharedInputRoute {
            path: PathBuf::from(path),
            is_reference,
            fps: 30.0,
            is_image: false,
            metadata_only: false,
            first_frame: 0,
            last_frame: 9,
            first_frame_us: 0,
            end_frame_us: 333_333,
            origin_us: 0,
            seek_us: 0,
            interval_start_us: 0,
            interval_end_us: i64::MAX,
            check_frames: false,
        }
    }

    fn video(width: u32, height: u32, pix_fmt: &str) -> StreamInfo {
        StreamInfo {
            width: Some(width),
            height: Some(height),
            pix_fmt: Some(pix_fmt.to_owned()),
            ..StreamInfo::default()
        }
    }

    fn hdr_video(width: u32, height: u32, pix_fmt: &str, transfer: &str) -> StreamInfo {
        StreamInfo {
            color_range: Some("tv".to_owned()),
            color_primaries: Some("bt2020".to_owned()),
            color_transfer: Some(transfer.to_owned()),
            color_space: Some("bt2020nc".to_owned()),
            ..video(width, height, pix_fmt)
        }
    }

    fn image_route(path: &str, is_reference: bool) -> SharedInputRoute {
        let mut route = route(path, is_reference);
        route.is_image = true;
        route.metadata_only = true;
        route
    }

    fn pair(
        reference_input: usize,
        candidate_input: usize,
        reference_video: StreamInfo,
        candidate_video: StreamInfo,
    ) -> SharedWindowPair {
        SharedWindowPair {
            reference_input,
            candidate_input,
            reference_video,
            candidate_video,
            reference_first: 0,
            candidate_first: 0,
            reference_fps: 30.0,
        }
    }

    fn branch(pair: usize, metric: QualityMetric, log_name: &str) -> SharedBranchSpec {
        SharedBranchSpec {
            pair,
            metric,
            continuous: false,
            input_frames: vec![0, 1, 2],
            target_frames: vec![0, 1, 2],
            step: 1,
            pool: VmafPool::Mean,
            log_name: log_name.to_owned(),
        }
    }

    fn continuous_branch(pair: usize, metric: QualityMetric, log_name: &str) -> SharedBranchSpec {
        SharedBranchSpec {
            pair,
            metric,
            continuous: true,
            input_frames: Vec::new(),
            target_frames: Vec::new(),
            step: 1,
            pool: VmafPool::Mean,
            log_name: log_name.to_owned(),
        }
    }

    fn window_spec() -> SharedWindowSpec {
        SharedWindowSpec {
            routes: vec![route("ref.mp4", true), route("cand.mp4", false)],
            pairs: vec![pair(
                0,
                1,
                video(1920, 1080, "yuv420p"),
                video(1280, 720, "yuv420p"),
            )],
            branches: vec![branch(0, QualityMetric::Psnr, "metric0.log")],
            model: VmafModel::builtin("vmaf_v0.6.1"),
            cuda_model: false,
            folder: PathBuf::from("window"),
            hardware: true,
            graph_file: GraphFileMode::Stream,
            branch_progress: true,
            limit_buffered_frames: true,
            threads_budget: 16,
        }
    }

    fn flag_values<'a>(argv: &'a [String], flag: &str) -> Vec<&'a str> {
        argv.iter()
            .enumerate()
            .filter(|(_, arg)| arg.as_str() == flag)
            .map(|(index, _)| argv[index + 1].as_str())
            .collect()
    }

    fn count_flag(argv: &[String], flag: &str) -> usize {
        argv.iter().filter(|arg| arg.as_str() == flag).count()
    }

    fn graph_line<'a>(plan: &'a SharedWindowPlan, prefix: &str) -> &'a str {
        plan.graph_text
            .lines()
            .find(|line| line.starts_with(prefix))
            .map(|line| line.strip_suffix(';').unwrap_or(line))
            .unwrap_or_else(|| panic!("missing graph line {prefix}"))
    }

    #[test]
    fn single_pair_window_matches_legacy_command() {
        let mut spec = window_spec();
        spec.routes = vec![route("ref.mp4", true), route("cand.mp4", false)];
        spec.pairs = vec![pair(
            0,
            1,
            video(1920, 1080, "yuv420p"),
            video(1280, 720, "yuv420p"),
        )];
        spec.branches = vec![
            branch(0, QualityMetric::Psnr, "metric0.log"),
            branch(0, QualityMetric::Ssim, "metric1.log"),
            branch(0, QualityMetric::Xpsnr, "metric2.log"),
            branch(0, QualityMetric::Vmaf, "metric3.log"),
        ];
        let plan = build_shared_window(&spec).expect("legacy window");
        let expected_argv: Vec<String> = [
            "-nostdin",
            "-hide_banner",
            "-nostats",
            "-filter_complex_threads",
            "4",
            "-copyts",
            "-filter_buffered_frames",
            "64",
            "-threads",
            "4",
            "-hwaccel",
            "auto",
            "-i",
            "ref.mp4",
            "-threads",
            "4",
            "-hwaccel",
            "auto",
            "-i",
            "cand.mp4",
            "-/filter_complex",
            "window/graph.txt",
            "-map",
            "[out0]",
            "-map",
            "[out1]",
            "-map",
            "[out2]",
            "-map",
            "[out3]",
            "-stats_mux_pre",
            "pipe:1",
            "-stats_mux_pre_fmt",
            "{sidx}:{n}",
            "-threads:v",
            "1",
            "-fps_mode",
            "passthrough",
            "-f",
            "null",
            "-",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(plan.command.argv, expected_argv);
        assert_eq!(
            plan.command.description(),
            "共享质量评测：2 个输入，4 个分支（PSNR/SSIM/XPSNR/VMAF）"
        );
        let expected_graph = r#"[0:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333,split=4[r0][r1][r2][r3];
[1:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333,split=4[d0][d1][d2][d3];
[r0]setpts=N/(30*TB)[ref0];
[d0]setpts=N/(30*TB),scale=1920:1080:flags=bicubic[dist0];
[dist0][ref0]psnr=eof_action=endall,metadata=mode=print:key=lavfi.psnr.psnr_avg:file=window/metric0.log[out0];
[r1]setpts=N/(30*TB)[ref1];
[d1]setpts=N/(30*TB),scale=1920:1080:flags=bicubic[dist1];
[dist1][ref1]ssim=eof_action=endall:stats_file=window/metric1.log[out1];
[r2]setpts=N/(30*TB)[ref2];
[d2]setpts=N/(30*TB),scale=1920:1080:flags=bicubic[dist2];
[ref2][dist2]xpsnr=eof_action=endall:stats_file=window/metric2.log[out2];
[r3]setpts=N/(30*TB)[ref3];
[d3]setpts=N/(30*TB),scale=1920:1080:flags=bicubic[dist3];
[dist3][ref3]libvmaf=eof_action=endall:ts_sync_mode=nearest:log_fmt=json:log_path=window/metric3.log:n_threads=4:n_subsample=1:pool=mean:model=version=vmaf_v0.6.1[out3]"#;
        assert_eq!(plan.graph_text, expected_graph);
        assert_eq!(plan.graph_path, PathBuf::from("window/graph.txt"));
        assert_eq!(
            plan.log_paths,
            vec![
                PathBuf::from("window/metric0.log"),
                PathBuf::from("window/metric1.log"),
                PathBuf::from("window/metric2.log"),
                PathBuf::from("window/metric3.log"),
            ]
        );
        assert_eq!(
            plan.log_metrics,
            vec![
                QualityMetric::Psnr,
                QualityMetric::Ssim,
                QualityMetric::Xpsnr,
                QualityMetric::Vmaf,
            ]
        );
        assert_eq!(plan.input_count, 2);
        assert!(!plan.cuda);
    }

    #[test]
    fn two_candidates_share_one_reference_input() {
        let mut spec = window_spec();
        let mut reference = route("ref.mp4", true);
        reference.check_frames = true;
        let mut first_candidate = route("a.mp4", false);
        first_candidate.first_frame = 45;
        first_candidate.last_frame = 150;
        first_candidate.origin_us = 100_000;
        first_candidate.first_frame_us = 1_500_000;
        first_candidate.end_frame_us = 3_500_000;
        first_candidate.seek_us = 1_000_000;
        spec.routes = vec![reference, first_candidate, route("b.mp4", false)];
        spec.pairs = vec![
            pair(0, 1, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
            pair(0, 2, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
        ];
        spec.pairs[0].candidate_first = 45;
        spec.branches = vec![
            branch(0, QualityMetric::Psnr, "metric0.log"),
            branch(1, QualityMetric::Ssim, "metric1.log"),
        ];
        let plan = build_shared_window(&spec).expect("shared reference window");
        assert_eq!(plan.input_count, 3);
        assert_eq!(count_flag(&plan.command.argv, "-i"), 3);
        assert_eq!(
            flag_values(&plan.command.argv, "-i"),
            vec!["ref.mp4", "a.mp4", "b.mp4"]
        );
        assert_eq!(flag_values(&plan.command.argv, "-ss"), vec!["1.000000"]);
        assert_eq!(count_flag(&plan.command.argv, "-noaccurate_seek"), 1);
        assert_eq!(
            plan.command.description(),
            "共享质量评测：3 个输入，2 个分支（PSNR/SSIM）"
        );
        assert_eq!(
            graph_line(&plan, "[0:v:0]"),
            "[0:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333,showinfo@check0=checksum=0,split=2[r0][r1]"
        );
        assert_eq!(
            graph_line(&plan, "[1:v:0]"),
            "[1:v:0]settb=AVTB,trim=start_pts=1600000:end_pts=3600000[d0]"
        );
        assert_eq!(
            graph_line(&plan, "[2:v:0]"),
            "[2:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333[d1]"
        );
        assert_eq!(graph_line(&plan, "[r0]"), "[r0]setpts=N/(30*TB)[ref0]");
        assert_eq!(
            graph_line(&plan, "[d0]"),
            "[d0]setpts=N/(30*TB),scale=640:360:flags=bicubic[dist0]"
        );
        assert_eq!(graph_line(&plan, "[r1]"), "[r1]setpts=N/(30*TB)[ref1]");
        assert_eq!(
            graph_line(&plan, "[d1]"),
            "[d1]setpts=N/(30*TB),scale=640:360:flags=bicubic[dist1]"
        );
        assert!(plan.graph_text.contains(
            "[dist0][ref0]psnr=eof_action=endall,metadata=mode=print:key=lavfi.psnr.psnr_avg:file=window/metric0.log[out0]"
        ));
        assert!(
            plan.graph_text.contains(
                "[dist1][ref1]ssim=eof_action=endall:stats_file=window/metric1.log[out1]"
            )
        );
        assert_eq!(
            flag_values(&plan.command.argv, "-map"),
            vec!["[out0]", "[out1]"]
        );
        assert_eq!(
            plan.log_paths,
            vec![
                PathBuf::from("window/metric0.log"),
                PathBuf::from("window/metric1.log"),
            ]
        );
    }

    #[test]
    fn same_source_reference_and_candidate_use_one_route() {
        let mut spec = window_spec();
        spec.routes = vec![route("same.mp4", true)];
        spec.pairs = vec![pair(
            0,
            0,
            video(640, 360, "yuv420p"),
            video(640, 360, "yuv420p"),
        )];
        spec.branches = vec![branch(0, QualityMetric::Psnr, "metric0.log")];
        let plan = build_shared_window(&spec).expect("same source window");
        assert_eq!(plan.input_count, 1);
        assert_eq!(count_flag(&plan.command.argv, "-i"), 1);
        assert_eq!(flag_values(&plan.command.argv, "-i"), vec!["same.mp4"]);
        assert_eq!(count_flag(&plan.command.argv, "-copyts"), 1);
        assert_eq!(
            graph_line(&plan, "[0:v:0]"),
            "[0:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333,split=2[r0][d0]"
        );
        assert_eq!(graph_line(&plan, "[r0]"), "[r0]setpts=N/(30*TB)[ref0]");
        assert_eq!(graph_line(&plan, "[d0]"), "[d0]setpts=N/(30*TB)[dist0]");
        assert_eq!(
            plan.command.description(),
            "共享质量评测：1 个输入，1 个分支（PSNR）"
        );
    }

    #[test]
    fn multi_metric_multi_candidate_branch_order_logs_and_ports() {
        let mut spec = window_spec();
        spec.routes = vec![
            route("ref.mp4", true),
            route("a.mp4", false),
            route("b.mp4", false),
        ];
        spec.pairs = vec![
            pair(0, 1, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
            pair(0, 2, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
        ];
        spec.branches = vec![
            branch(0, QualityMetric::Psnr, "metric0.log"),
            branch(1, QualityMetric::Psnr, "metric1.log"),
            branch(0, QualityMetric::Ssim, "metric2.log"),
            branch(1, QualityMetric::Ssim, "metric3.log"),
        ];
        let plan = build_shared_window(&spec).expect("multi metric window");
        assert_eq!(
            plan.log_metrics,
            vec![
                QualityMetric::Psnr,
                QualityMetric::Psnr,
                QualityMetric::Ssim,
                QualityMetric::Ssim,
            ]
        );
        assert_eq!(
            plan.log_paths,
            vec![
                PathBuf::from("window/metric0.log"),
                PathBuf::from("window/metric1.log"),
                PathBuf::from("window/metric2.log"),
                PathBuf::from("window/metric3.log"),
            ]
        );
        assert_eq!(
            flag_values(&plan.command.argv, "-map"),
            vec!["[out0]", "[out1]", "[out2]", "[out3]"]
        );
        assert_eq!(
            graph_line(&plan, "[0:v:0]"),
            "[0:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333,split=4[r0][r1][r2][r3]"
        );
        assert_eq!(
            graph_line(&plan, "[1:v:0]"),
            "[1:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333,split=2[d0][d2]"
        );
        assert_eq!(
            graph_line(&plan, "[2:v:0]"),
            "[2:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333,split=2[d1][d3]"
        );
        assert_eq!(graph_line(&plan, "[r0]"), "[r0]setpts=N/(30*TB)[ref0]");
        assert_eq!(
            graph_line(&plan, "[d0]"),
            "[d0]setpts=N/(30*TB),scale=640:360:flags=bicubic[dist0]"
        );
        assert_eq!(graph_line(&plan, "[r1]"), "[r1]setpts=N/(30*TB)[ref1]");
        assert_eq!(
            graph_line(&plan, "[d1]"),
            "[d1]setpts=N/(30*TB),scale=640:360:flags=bicubic[dist1]"
        );
        assert_eq!(graph_line(&plan, "[r2]"), "[r2]setpts=N/(30*TB)[ref2]");
        assert_eq!(
            graph_line(&plan, "[d2]"),
            "[d2]setpts=N/(30*TB),scale=640:360:flags=bicubic[dist2]"
        );
        assert_eq!(graph_line(&plan, "[r3]"), "[r3]setpts=N/(30*TB)[ref3]");
        assert_eq!(
            graph_line(&plan, "[d3]"),
            "[d3]setpts=N/(30*TB),scale=640:360:flags=bicubic[dist3]"
        );
        assert!(plan.graph_text.contains(
            "[dist0][ref0]psnr=eof_action=endall,metadata=mode=print:key=lavfi.psnr.psnr_avg:file=window/metric0.log[out0]"
        ));
        assert!(plan.graph_text.contains(
            "[dist1][ref1]psnr=eof_action=endall,metadata=mode=print:key=lavfi.psnr.psnr_avg:file=window/metric1.log[out1]"
        ));
        assert!(
            plan.graph_text.contains(
                "[dist2][ref2]ssim=eof_action=endall:stats_file=window/metric2.log[out2]"
            )
        );
        assert!(
            plan.graph_text.contains(
                "[dist3][ref3]ssim=eof_action=endall:stats_file=window/metric3.log[out3]"
            )
        );
    }

    #[test]
    fn branches_use_their_pair_video_info_and_hdr_setparams() {
        let mut spec = window_spec();
        spec.model = VmafModel::builtin("hdr_vmaf_4k_v0.6.1");
        spec.routes = vec![
            route("ref0.mp4", true),
            route("cand0.mp4", false),
            route("ref1.mp4", true),
            route("cand1.mp4", false),
        ];
        spec.pairs = vec![
            pair(
                0,
                1,
                hdr_video(640, 360, "yuv420p", "smpte2084"),
                hdr_video(320, 180, "yuv420p", "smpte2084"),
            ),
            pair(
                2,
                3,
                hdr_video(320, 180, "yuv420p10le", "arib-std-b67"),
                hdr_video(320, 180, "yuv444p10le", "arib-std-b67"),
            ),
        ];
        spec.pairs[0].reference_fps = 24.0;
        spec.pairs[1].reference_fps = 30.0;
        spec.branches = vec![
            branch(0, QualityMetric::Psnr, "metric0.log"),
            branch(1, QualityMetric::Vmaf, "metric1.log"),
            branch(0, QualityMetric::Vmaf, "metric2.log"),
        ];
        let plan = build_shared_window(&spec).expect("hdr window");
        assert_eq!(
            graph_line(&plan, "[0:v:0]"),
            "[0:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333,split=2[r0][r2]"
        );
        assert_eq!(
            graph_line(&plan, "[1:v:0]"),
            "[1:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333,split=2[d0][d2]"
        );
        assert_eq!(
            graph_line(&plan, "[2:v:0]"),
            "[2:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333[r1]"
        );
        assert_eq!(
            graph_line(&plan, "[3:v:0]"),
            "[3:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333[d1]"
        );
        assert_eq!(graph_line(&plan, "[r0]"), "[r0]setpts=N/(24*TB)[ref0]");
        assert_eq!(
            graph_line(&plan, "[d0]"),
            "[d0]setpts=N/(24*TB),scale=640:360:flags=bicubic[dist0]"
        );
        assert_eq!(
            graph_line(&plan, "[r1]"),
            "[r1]setpts=N/(30*TB),format=yuv420p10le,setparams=range=limited:color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc[ref1]"
        );
        assert_eq!(
            graph_line(&plan, "[d1]"),
            "[d1]setpts=N/(30*TB),format=yuv420p10le,setparams=range=limited:color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc[dist1]"
        );
        assert_eq!(
            graph_line(&plan, "[r2]"),
            "[r2]setpts=N/(24*TB),setparams=range=limited:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc[ref2]"
        );
        assert_eq!(
            graph_line(&plan, "[d2]"),
            "[d2]setpts=N/(24*TB),scale=640:360:flags=bicubic,setparams=range=limited:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc[dist2]"
        );
        let vmaf_lines: Vec<&str> = plan
            .graph_text
            .lines()
            .filter(|line| line.contains("libvmaf="))
            .collect();
        assert_eq!(vmaf_lines.len(), 2);
        for line in vmaf_lines {
            assert!(line.contains(":n_threads=2:"), "{line}");
            assert!(line.contains(":model=version=hdr_vmaf_4k_v0.6.1"), "{line}");
        }
        assert_eq!(
            graph_line(&plan, "[dist0][ref0]"),
            "[dist0][ref0]psnr=eof_action=endall,metadata=mode=print:key=lavfi.psnr.psnr_avg:file=window/metric0.log[out0]"
        );
    }

    #[test]
    fn image_routes_never_use_hardware_acceleration_in_multi_candidate_window() {
        let mut spec = window_spec();
        spec.routes = vec![
            image_route("ref.png", true),
            image_route("a.png", false),
            image_route("b.png", false),
        ];
        spec.pairs = vec![
            pair(0, 1, video(64, 64, "rgb24"), video(64, 64, "rgb24")),
            pair(0, 2, video(64, 64, "rgb24"), video(64, 64, "rgb24")),
        ];
        spec.branches = vec![
            branch(0, QualityMetric::Psnr, "metric0.log"),
            branch(1, QualityMetric::Ssim, "metric1.log"),
        ];
        let plan = build_shared_window(&spec).expect("image window");
        assert_eq!(
            flag_values(&plan.command.argv, "-hwaccel"),
            vec!["none", "none", "none"]
        );
        assert_eq!(count_flag(&plan.command.argv, "-copyts"), 0);
        assert_eq!(
            graph_line(&plan, "[0:v:0]"),
            "[0:v:0]settb=AVTB,split=2[r0][r1]"
        );
        assert_eq!(graph_line(&plan, "[1:v:0]"), "[1:v:0]settb=AVTB[d0]");
        assert_eq!(graph_line(&plan, "[2:v:0]"), "[2:v:0]settb=AVTB[d1]");
        assert_eq!(graph_line(&plan, "[r0]"), "[r0]setpts=PTS-STARTPTS[ref0]");
        assert_eq!(graph_line(&plan, "[d0]"), "[d0]setpts=PTS-STARTPTS[dist0]");
        assert_eq!(graph_line(&plan, "[r1]"), "[r1]setpts=PTS-STARTPTS[ref1]");
        assert_eq!(graph_line(&plan, "[d1]"), "[d1]setpts=PTS-STARTPTS[dist1]");
        assert_eq!(plan.input_count, 3);
    }

    #[test]
    fn copyts_and_metadata_only_follow_first_branch_pair() {
        let mut spec = window_spec();
        let mut first_reference = route("ref.mp4", true);
        first_reference.origin_us = 100_000;
        first_reference.first_frame_us = 1_000_000;
        first_reference.end_frame_us = 2_000_000;
        first_reference.seek_us = 500_000;
        let first_candidate = route("cand.mp4", false);
        let mut metadata_reference = route("ref-meta.mp4", true);
        metadata_reference.metadata_only = true;
        metadata_reference.interval_start_us = 1_000_000;
        metadata_reference.interval_end_us = 2_000_000;
        let mut metadata_candidate = route("cand-meta.mp4", false);
        metadata_candidate.metadata_only = true;
        metadata_candidate.interval_start_us = 1_000_000;
        metadata_candidate.interval_end_us = 2_000_000;
        spec.routes = vec![
            first_reference,
            first_candidate,
            metadata_reference,
            metadata_candidate,
        ];
        spec.pairs = vec![
            pair(0, 1, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
            pair(2, 3, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
        ];
        spec.branches = vec![
            continuous_branch(1, QualityMetric::Psnr, "metric0.log"),
            continuous_branch(0, QualityMetric::Psnr, "metric1.log"),
        ];
        let metadata_first = build_shared_window(&spec).expect("metadata first window");
        assert_eq!(count_flag(&metadata_first.command.argv, "-copyts"), 0);
        assert_eq!(
            flag_values(&metadata_first.command.argv, "-ss"),
            vec!["0.500000", "1.000000", "1.000000"]
        );
        assert_eq!(
            flag_values(&metadata_first.command.argv, "-t"),
            vec!["1.000000", "1.000000"]
        );
        assert_eq!(
            count_flag(&metadata_first.command.argv, "-noaccurate_seek"),
            1
        );
        assert_eq!(
            graph_line(&metadata_first, "[0:v:0]"),
            "[0:v:0]settb=AVTB,trim=start_pts=1100000:end_pts=2100000[r1]"
        );
        assert_eq!(
            graph_line(&metadata_first, "[2:v:0]"),
            "[2:v:0]settb=AVTB[r0]"
        );
        assert_eq!(
            graph_line(&metadata_first, "[3:v:0]"),
            "[3:v:0]settb=AVTB[d0]"
        );
        spec.branches = vec![
            continuous_branch(0, QualityMetric::Psnr, "metric0.log"),
            continuous_branch(1, QualityMetric::Psnr, "metric1.log"),
        ];
        let video_first = build_shared_window(&spec).expect("video first window");
        assert_eq!(count_flag(&video_first.command.argv, "-copyts"), 1);
        assert_eq!(
            graph_line(&video_first, "[0:v:0]"),
            "[0:v:0]settb=AVTB,trim=start_pts=1100000:end_pts=2100000[r0]"
        );
        assert_eq!(graph_line(&video_first, "[2:v:0]"), "[2:v:0]settb=AVTB[r1]");
        assert_eq!(
            graph_line(&video_first, "[r0]"),
            "[r0]setpts=PTS-STARTPTS[ref0]"
        );
    }

    #[test]
    fn threads_and_buffer_formulas_scale_with_route_and_branch_counts() {
        let mut spec = window_spec();
        spec.routes = vec![
            route("ref.mp4", true),
            route("a.mp4", false),
            route("b.mp4", false),
        ];
        spec.pairs = vec![
            pair(0, 1, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
            pair(0, 2, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
        ];
        spec.branches = vec![
            branch(0, QualityMetric::Psnr, "metric0.log"),
            branch(1, QualityMetric::Psnr, "metric1.log"),
            branch(0, QualityMetric::Vmaf, "metric2.log"),
        ];
        spec.threads_budget = 20;
        let plan = build_shared_window(&spec).expect("three routes");
        assert_eq!(
            flag_values(&plan.command.argv, "-filter_complex_threads"),
            vec!["4"]
        );
        assert_eq!(
            flag_values(&plan.command.argv, "-threads"),
            vec!["4", "4", "4"]
        );
        assert_eq!(
            flag_values(&plan.command.argv, "-filter_buffered_frames"),
            vec!["72"]
        );
        assert!(plan.graph_text.contains(":n_threads=4:"));

        let mut four_routes = window_spec();
        four_routes.routes = vec![
            route("ref.mp4", true),
            route("a.mp4", false),
            route("b.mp4", false),
            route("c.mp4", false),
        ];
        four_routes.pairs = vec![
            pair(0, 1, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
            pair(0, 2, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
            pair(0, 3, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
        ];
        four_routes.branches = vec![
            branch(0, QualityMetric::Psnr, "metric0.log"),
            branch(1, QualityMetric::Psnr, "metric1.log"),
            branch(2, QualityMetric::Psnr, "metric2.log"),
        ];
        four_routes.threads_budget = 8;
        let plan = build_shared_window(&four_routes).expect("four routes");
        assert_eq!(
            flag_values(&plan.command.argv, "-filter_complex_threads"),
            vec!["4"]
        );
        assert_eq!(
            flag_values(&plan.command.argv, "-threads"),
            vec!["1", "1", "1", "1"]
        );
        assert_eq!(
            flag_values(&plan.command.argv, "-filter_buffered_frames"),
            vec!["88"]
        );

        let mut small = window_spec();
        small.threads_budget = 3;
        let plan = build_shared_window(&small).expect("small window");
        assert_eq!(
            flag_values(&plan.command.argv, "-filter_complex_threads"),
            vec!["3"]
        );
        assert_eq!(flag_values(&plan.command.argv, "-threads"), vec!["1", "1"]);
        assert_eq!(
            flag_values(&plan.command.argv, "-filter_buffered_frames"),
            vec!["64"]
        );
        small.limit_buffered_frames = false;
        let plan = build_shared_window(&small).expect("no buffer limit");
        assert!(flag_values(&plan.command.argv, "-filter_buffered_frames").is_empty());

        let mut vmaf = window_spec();
        vmaf.branches = vec![branch(0, QualityMetric::Vmaf, "metric0.log")];
        vmaf.threads_budget = 40;
        let plan = build_shared_window(&vmaf).expect("wide thread budget");
        assert_eq!(
            flag_values(&plan.command.argv, "-filter_complex_threads"),
            vec!["4"]
        );
        assert_eq!(flag_values(&plan.command.argv, "-threads"), vec!["4", "4"]);
        assert_eq!(
            flag_values(&plan.command.argv, "-filter_buffered_frames"),
            vec!["64"]
        );
        assert!(plan.graph_text.contains(":n_threads=10:"));
    }

    #[test]
    fn cuda_device_args_follow_vmaf_branch_count() {
        let mut spec = window_spec();
        spec.cuda_model = true;
        spec.branches = vec![
            branch(0, QualityMetric::Vmaf, "metric0.log"),
            branch(0, QualityMetric::Vmaf, "metric1.log"),
            branch(0, QualityMetric::Psnr, "metric2.log"),
        ];
        spec.threads_budget = 20;
        let plan = build_shared_window(&spec).expect("cuda window");
        assert_eq!(
            flag_values(&plan.command.argv, "-init_hw_device"),
            vec!["cuda=vmaf:0"]
        );
        assert_eq!(
            flag_values(&plan.command.argv, "-filter_hw_device"),
            vec!["vmaf"]
        );
        assert_eq!(plan.graph_text.matches("libvmaf_cuda=").count(), 2);
        assert_eq!(plan.graph_text.matches("libvmaf=").count(), 0);
        assert_eq!(plan.graph_text.matches(":n_threads=0:").count(), 2);
        assert_eq!(
            flag_values(&plan.command.argv, "-hwaccel"),
            vec!["auto", "auto"]
        );
        assert_eq!(flag_values(&plan.command.argv, "-threads"), vec!["4", "4"]);
        assert_eq!(
            flag_values(&plan.command.argv, "-filter_buffered_frames"),
            vec!["64"]
        );

        spec.branches = vec![branch(0, QualityMetric::Psnr, "metric0.log")];
        let plan = build_shared_window(&spec).expect("cuda without vmaf");
        assert!(flag_values(&plan.command.argv, "-init_hw_device").is_empty());
        assert!(flag_values(&plan.command.argv, "-filter_hw_device").is_empty());
        assert!(!plan.graph_text.contains("libvmaf"));

        spec.branches = vec![branch(0, QualityMetric::Vmaf, "metric0.log")];
        spec.hardware = false;
        let plan = build_shared_window(&spec).expect("software decode cuda model");
        assert_eq!(
            flag_values(&plan.command.argv, "-hwaccel"),
            vec!["none", "none"]
        );
        assert_eq!(
            flag_values(&plan.command.argv, "-init_hw_device"),
            vec!["cuda=vmaf:0"]
        );
        assert!(plan.graph_text.contains("libvmaf_cuda="));
    }

    #[test]
    fn input_filter_origin_uses_branch_pair() {
        let mut spec = window_spec();
        let mut shared = route("shared.mp4", true);
        shared.first_frame = 20;
        shared.last_frame = 200;
        let mut candidate0 = route("cand0.mp4", false);
        candidate0.first_frame = 30;
        candidate0.last_frame = 200;
        let mut reference1 = route("ref1.mp4", true);
        reference1.first_frame = 50;
        reference1.last_frame = 200;
        spec.routes = vec![shared, candidate0, reference1];
        spec.pairs = vec![
            pair(0, 1, video(640, 360, "yuv420p"), video(320, 180, "yuv420p")),
            pair(2, 0, video(320, 180, "yuv420p"), video(640, 360, "yuv420p")),
        ];
        spec.pairs[0].reference_first = 20;
        spec.pairs[0].candidate_first = 30;
        spec.pairs[1].reference_first = 50;
        spec.pairs[1].candidate_first = 20;
        spec.branches = vec![
            branch(0, QualityMetric::Psnr, "metric0.log"),
            branch(1, QualityMetric::Psnr, "metric1.log"),
        ];
        spec.branches[1].input_frames = vec![1, 3];
        spec.branches[1].target_frames = vec![1, 3];
        let plan = build_shared_window(&spec).expect("shared route window");
        assert_eq!(
            graph_line(&plan, "[0:v:0]"),
            "[0:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333,split=2[r0][d1]"
        );
        assert_eq!(
            graph_line(&plan, "[1:v:0]"),
            "[1:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333[d0]"
        );
        assert_eq!(
            graph_line(&plan, "[2:v:0]"),
            "[2:v:0]settb=AVTB,trim=start_pts=0:end_pts=333333[r1]"
        );
        assert_eq!(graph_line(&plan, "[r0]"), "[r0]setpts=N/(30*TB)[ref0]");
        assert_eq!(
            graph_line(&plan, "[d0]"),
            "[d0]setpts=N/(30*TB),scale=640:360:flags=bicubic[dist0]"
        );
        assert_eq!(
            graph_line(&plan, "[r1]"),
            "[r1]select='if(lt(n,3),eq(n,1),eq(n,3))',setpts=N/(30*TB)[ref1]"
        );
        assert_eq!(
            graph_line(&plan, "[d1]"),
            "[d1]select='if(lt(n,3),eq(n,1),eq(n,3))',setpts=N/(30*TB),scale=320:180:flags=bicubic[dist1]"
        );
    }

    #[test]
    fn invalid_window_shape_is_rejected() {
        let mut cases: Vec<(&str, SharedWindowSpec)> = Vec::new();
        let mut empty_branches = window_spec();
        empty_branches.branches.clear();
        cases.push(("empty branches", empty_branches));
        let mut empty_routes = window_spec();
        empty_routes.routes.clear();
        cases.push(("empty routes", empty_routes));
        let mut empty_pairs = window_spec();
        empty_pairs.pairs.clear();
        cases.push(("empty pairs", empty_pairs));
        let mut bad_branch_pair = window_spec();
        bad_branch_pair.branches[0].pair = 1;
        cases.push(("branch pair index", bad_branch_pair));
        let mut bad_reference = window_spec();
        bad_reference.pairs[0].reference_input = 2;
        cases.push(("reference route index", bad_reference));
        let mut bad_candidate = window_spec();
        bad_candidate.pairs[0].candidate_input = 2;
        cases.push(("candidate route index", bad_candidate));
        let mut unused_route = window_spec();
        unused_route.routes.push(route("unused.mp4", false));
        cases.push(("unused route", unused_route));
        let mut bad_unused_pair = window_spec();
        bad_unused_pair.pairs.push(pair(
            0,
            9,
            video(64, 64, "yuv420p"),
            video(64, 64, "yuv420p"),
        ));
        cases.push(("unused pair route index", bad_unused_pair));
        for (name, spec) in cases {
            match build_shared_window(&spec) {
                Ok(_) => panic!("{name} should fail"),
                Err(ToolError::InvalidArgument(message)) => {
                    assert!(!message.is_empty(), "{name} returned empty error");
                }
                Err(other) => panic!("{name}: unexpected error {other:?}"),
            }
        }
    }
}
