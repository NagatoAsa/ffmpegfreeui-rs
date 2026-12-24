//! 滤镜排序、滤镜链收集与滤镜图/映射参数构建。
//!
//! 复刻 3FUI `生成滤镜图`（`预设命令行滤镜图_v6.vb`）：
//! - 前半：normalize 后按排序系统收集视频/音频线性滤镜链（空片段过滤）、插入
//!   trim/select 链首、规范化流选择器、按需补默认主流 `0:v:0`/`0:a:0`；
//! - 后半：构建 `-filter_complex`/`-map` 参数（视频/音频/字幕分支与滤镜图拼接）。

use crate::command::filters::{
    INPUT_PLACEHOLDER, OUTPUT_PLACEHOLDER, build_filter_item, normalized_color_range,
    normalized_color_value, trim_filter,
};
use crate::preset::normalize::normalize;
use crate::preset::{FilterStreamType, PresetV6, QualityControlMode};

/// 滤镜链收集结果（3FUI `生成滤镜图` 前半段的数据）。
///
/// `video`/`audio` 是已清理（去掉首尾逗号、过滤空片段）的线性滤镜片段，按排序系统顺序；
/// `*_streams` 是规范化的输入流选择器（`0:v:0` 形式，已补默认主流）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterChain {
    /// 视频线性滤镜片段。
    pub video: Vec<String>,
    /// 音频线性滤镜片段。
    pub audio: Vec<String>,
    /// 视频输入流选择器（如 `0:v:0`）。
    pub video_streams: Vec<String>,
    /// 音频输入流选择器（如 `0:a:0`）。
    pub audio_streams: Vec<String>,
    /// 字幕输入流选择器（如 `0:s:0`）。
    pub subtitle_streams: Vec<String>,
}

/// 收集滤镜链（预览模式：输入/输出使用 3FUI 占位符，`dry_run=true` 时烧字幕不探测文件）。
pub fn collect_chains(preset: &PresetV6, video_only: bool, dry_run: bool) -> FilterChain {
    collect_chains_with_inputs(
        preset,
        video_only,
        INPUT_PLACEHOLDER,
        OUTPUT_PLACEHOLDER,
        dry_run,
    )
}

/// 收集滤镜链（可指定输入/输出文件，用于真实任务命令生成）。
///
/// 内部先克隆预设并执行 [`normalize`]（复刻 3FUI 生成前 `初始化空集合` 的副作用），
/// 不修改调用方传入的预设。
pub fn collect_chains_with_inputs(
    preset: &PresetV6,
    video_only: bool,
    input_file: &str,
    output_file: &str,
    dry_run: bool,
) -> FilterChain {
    collect_chains_internal(preset, video_only, input_file, output_file, dry_run, false)
}

fn collect_chains_internal(
    preset: &PresetV6,
    video_only: bool,
    input_file: &str,
    output_file: &str,
    dry_run: bool,
    merge_concat: bool,
) -> FilterChain {
    let mut working = preset.clone();
    normalize(&mut working);

    let mut chain = FilterChain::default();
    for item in &working.filter_order {
        match item.target_stream_type {
            FilterStreamType::Video => {
                // 合并分段（3FUI `生成滤镜图` `合并分段`）：清空视频链，视频只来自合并输入。
                if !merge_concat
                    && let Some(fragment) =
                        collect_fragment(&working, item, input_file, output_file, dry_run)
                {
                    chain.video.push(fragment);
                }
            }
            FilterStreamType::Audio if !video_only => {
                if let Some(fragment) =
                    collect_fragment(&working, item, input_file, output_file, dry_run)
                {
                    chain.audio.push(fragment);
                }
            }
            _ => {}
        }
    }

    chain.video_streams = normalize_stream_list(&working.stream_video_map, "v");
    if !video_only {
        chain.audio_streams = normalize_stream_list(&working.stream_audio_map, "a");
        chain.subtitle_streams = normalize_stream_list(&working.stream_subtitle_map, "s");
    }

    // trim/select 插链首（3FUI 在收集完排序项后、补默认主流前插入）
    if let Some(fragment) = trim_filter(&working, false) {
        chain.video.insert(0, fragment);
    }
    if !video_only {
        let no_audio_configuration = chain.audio_streams.is_empty()
            && chain.audio.is_empty()
            && working.audio_encoder_id.is_empty();
        if !no_audio_configuration && let Some(fragment) = trim_filter(&working, true) {
            chain.audio.insert(0, fragment);
        }
    }

    // 默认主流补全：有链/编码器/附加参数时补 `0:v:0` / `0:a:0`
    if chain.video_streams.is_empty()
        && (!chain.video.is_empty()
            || !working.video_encoder_codec.is_empty()
            || video_output_extras_set(&working))
    {
        chain.video_streams.push("0:v:0".to_owned());
    }
    if !video_only
        && chain.audio_streams.is_empty()
        && (!chain.audio.is_empty()
            || !working.audio_encoder_id.is_empty()
            || audio_output_extras_set(&working))
    {
        chain.audio_streams.push("0:a:0".to_owned());
    }

    chain
}

fn collect_fragment(
    preset: &PresetV6,
    item: &crate::preset::FilterOrderItem,
    input_file: &str,
    output_file: &str,
    dry_run: bool,
) -> Option<String> {
    let fragment = build_filter_item(preset, item, input_file, output_file, dry_run)?;
    let cleaned = clean_linear_fragment(&fragment);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// 清理线性滤镜片段（3FUI `清理线性滤镜片段`）：去首尾空白与多余逗号。
pub fn clean_linear_fragment(fragment: &str) -> String {
    let mut result = fragment.trim().to_owned();
    while let Some(rest) = result.strip_prefix(',') {
        result = rest.trim_start().to_owned();
    }
    while let Some(rest) = result.strip_suffix(',') {
        result = rest.trim_end().to_owned();
    }
    result
}

/// 规范化流选择器列表（3FUI `规范流列表`）：按 `,` 拆分，裸序号补 `0:类型:` 前缀并去重。
pub fn normalize_stream_list(values: &[String], stream_type: &str) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    for raw in values {
        for item in raw.split(',') {
            let value = item.trim();
            if value.is_empty() {
                continue;
            }
            let normalized = if value.contains(':') {
                value.to_owned()
            } else {
                format!("0:{stream_type}:{value}")
            };
            if !result.contains(&normalized) {
                result.push(normalized);
            }
        }
    }
    result
}

fn is_blank(value: &str) -> bool {
    value.trim().is_empty()
}

/// 3FUI `标准化帧率模式`：`cfr`/`vfr`（兼容中文显示文本），未知返回空串。
pub fn normalized_frame_rate_mode(value: &str) -> String {
    match value.trim().to_lowercase().as_str() {
        "cfr" | "固定帧率 cfr" => "cfr".to_owned(),
        "vfr" | "动态帧率 vfr" => "vfr".to_owned(),
        _ => String::new(),
    }
}

/// 3FUI `色彩元数据已设置`：处理方式为「写入元数据并转换 / 仅写入元数据」且任一色彩值非空。
pub fn color_metadata_set(preset: &PresetV6) -> bool {
    let mode = preset.color_process_mode.trim();
    if mode != "写入元数据并转换" && mode != "仅写入元数据" {
        return false;
    }
    !normalized_color_value(&preset.color_matrix).is_empty()
        || !normalized_color_value(&preset.color_primaries).is_empty()
        || !normalized_color_value(&preset.color_transfer).is_empty()
        || !normalized_color_range(&preset.color_range).is_empty()
}

/// 3FUI `视频输出附加参数已设置`：视频编码参数区是否会让 `-map` 之后需要编码视频流。
pub fn video_output_extras_set(preset: &PresetV6) -> bool {
    !is_blank(&preset.video_encoder_preset)
        || !is_blank(&preset.video_encoder_profile)
        || !is_blank(&preset.video_encoder_tune)
        || !is_blank(&preset.video_encoder_image_quality)
        || !is_blank(&preset.video_frame_rate)
        || !normalized_frame_rate_mode(&preset.video_frame_rate_mode).is_empty()
        || !is_blank(&preset.color_pixel_format)
        || color_metadata_set(preset)
        || !is_blank(&preset.video_encoder_gpu)
        || !is_blank(&preset.video_encoder_threads)
        || preset.video_quality_control_mode != QualityControlMode::NotSelected
        || !is_blank(&preset.video_bitrate_base)
        || !is_blank(&preset.video_bitrate_min)
        || !is_blank(&preset.video_bitrate_max)
        || !is_blank(&preset.video_bitrate_buffer)
        || !is_blank(&preset.video_quality_param_name)
        || !is_blank(&preset.video_quality_value)
        || !is_blank(&preset.video_quality_advanced_params)
}

/// 3FUI `音频输出附加参数已设置`：音频编码参数区是否会让 `-map` 之后需要编码音频流。
pub fn audio_output_extras_set(preset: &PresetV6) -> bool {
    !is_blank(&preset.audio_bitrate)
        || !is_blank(&preset.audio_quality_param_name)
        || !is_blank(&preset.audio_quality_value)
        || !is_blank(&preset.audio_quality_param_name2)
        || !is_blank(&preset.audio_quality_value2)
        || !is_blank(&preset.audio_bit_depth)
        || !is_blank(&preset.audio_sample_rate)
}

use crate::command::naming::suffix_of;
use crate::encoder::container::compatible_subtitle_codec;
use crate::encoder::{find_audio_encoder, find_video_encoder};
use crate::preset::SubtitleOperation;

/// 输入/输出流数量（`-1` 表示「保留其他流，数量无法静态确定」）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutputCounts {
    /// 视频输出数量。
    pub video: i32,
    /// 音频输出数量。
    pub audio: i32,
    /// 字幕输出数量。
    pub subtitle: i32,
}

/// 是否请求对应类型的输出。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutputRequests {
    /// 请求视频输出。
    pub video: bool,
    /// 请求音频输出。
    pub audio: bool,
    /// 请求字幕输出。
    pub subtitle: bool,
}

/// 链是否来自滤镜（决定编码参数分支）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FromFilter {
    /// 视频来自滤镜。
    pub video: bool,
    /// 音频来自滤镜。
    pub audio: bool,
}

/// 滤镜图生成结果（3FUI `滤镜图结果` 的 Rust 映射）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphResult {
    /// `-filter_complex` 的图内容（`;` 连接；空串表示无完整图）。
    pub graph: String,
    /// `-map`/`-c:* copy` 等映射参数（已去重、保持顺序；以单空格连接）。
    pub map_args: Vec<String>,
    /// `-filter:v`/`-filter:a` 输出滤镜参数。
    pub output_filter_args: Vec<String>,
    /// 编码视频输出流选择器（`v:0`…）。
    pub video_selectors: Vec<String>,
    /// 编码音频输出流选择器（`a:0`…）。
    pub audio_selectors: Vec<String>,
    /// 各类输出数量。
    pub counts: OutputCounts,
    /// 各类输出请求。
    pub requests: OutputRequests,
    /// 链来源。
    pub from_filter: FromFilter,
}

/// 构建滤镜图与映射参数（预览模式：输入/输出使用占位符）。
pub fn build_graph(preset: &PresetV6, video_only: bool, dry_run: bool) -> GraphResult {
    build_graph_with_io(
        preset,
        video_only,
        crate::command::filters::INPUT_PLACEHOLDER,
        crate::command::filters::OUTPUT_PLACEHOLDER,
        dry_run,
    )
}

/// 构建滤镜图与映射参数（可指定真实输入/输出路径）。
pub fn build_graph_with_io(
    preset: &PresetV6,
    video_only: bool,
    input_file: &str,
    output_file: &str,
    dry_run: bool,
) -> GraphResult {
    build_graph_internal(preset, video_only, input_file, output_file, dry_run, false)
}

/// 构建合并分段滤镜图（3FUI `生成滤镜图(..., 合并分段:=True)`）：
/// 视频链清空、映射列表开头追加 `-map <分段输入>:v:0`，音频/字幕链按既有逻辑构建。
pub fn build_merge_graph_with_io(
    preset: &PresetV6,
    input_file: &str,
    output_file: &str,
    dry_run: bool,
) -> GraphResult {
    build_graph_internal(preset, false, input_file, output_file, dry_run, true)
}

fn build_graph_internal(
    preset: &PresetV6,
    video_only: bool,
    input_file: &str,
    output_file: &str,
    dry_run: bool,
    merge_concat: bool,
) -> GraphResult {
    let chain = collect_chains_internal(
        preset,
        video_only,
        input_file,
        output_file,
        dry_run,
        merge_concat,
    );
    let suffix = output_container_suffix(preset, output_file);
    let video_encoder = find_video_encoder(&preset.video_encoder_codec)
        .data()
        .clone();
    let audio_encoder = find_audio_encoder(&preset.audio_encoder_id);

    let mut segments: Vec<String> = Vec::new();
    let mut map_args: Vec<String> = Vec::new();
    let mut output_filter_args: Vec<String> = Vec::new();
    let mut video_selectors: Vec<String> = Vec::new();
    let mut audio_selectors: Vec<String> = Vec::new();
    let mut counts = OutputCounts::default();

    let keep_other_video = preset.stream_keep_other_video;
    let keep_other_audio = !video_only && preset.stream_keep_other_audio;
    let keep_other_subtitle = !video_only && preset.stream_keep_other_subtitle;

    let disable_video = video_encoder.is_disabled;
    let disable_audio = audio_encoder.is_some_and(|data| data.is_disabled);
    let video_extra = video_output_extras_set(preset);
    let audio_extra = audio_output_extras_set(preset);
    let request_video = !disable_video
        && (!chain.video.is_empty()
            || !chain.video_streams.is_empty()
            || keep_other_video
            || video_extra
            || encoder_requests_output_video(&video_encoder));
    let request_audio = !video_only
        && !disable_audio
        && (!chain.audio.is_empty()
            || !chain.audio_streams.is_empty()
            || keep_other_audio
            || audio_extra
            || encoder_requests_output_audio(audio_encoder));
    let request_subtitle =
        !video_only && (!chain.subtitle_streams.is_empty() || keep_other_subtitle);

    let video_chain_uses_output_filter =
        !chain.video.is_empty() && !keep_other_video && is_output_filter_chain(&chain.video);
    let audio_chain_uses_output_filter =
        !chain.audio.is_empty() && !keep_other_audio && is_output_filter_chain(&chain.audio);
    let video_chain_has_full_graph = chain
        .video
        .iter()
        .any(|fragment| !can_be_output_filter_fragment(fragment));
    let audio_chain_has_full_graph = chain
        .audio
        .iter()
        .any(|fragment| !can_be_output_filter_fragment(fragment));

    // 视频映射分支
    if merge_concat {
        // 3FUI `生成滤镜图`：合并分段时视频只来自 concat 输入；占位符由命令总装替换为实际索引。
        map_args.push("-map <分段输入>:v:0".to_owned());
    } else if request_video
        && !keep_other_video
        && !chain.video.is_empty()
        && video_chain_has_full_graph
    {
        let mut labels: Vec<String> = Vec::new();
        if add_complete_graph_chain(&mut segments, &chain.video, "vout0", "v0", &mut labels) {
            add_complete_graph_output_maps(&mut map_args, &mut video_selectors, &labels, "v");
        } else {
            for (index, stream) in chain.video_streams.iter().enumerate() {
                add_linear_chain_segment(
                    &mut segments,
                    stream,
                    &chain.video,
                    &format!("vout{index}"),
                    &format!("v{index}"),
                );
                map_args.push(format!("-map [vout{index}]?"));
                video_selectors.push(format!("v:{index}"));
            }
        }
    } else if request_video && !keep_other_video {
        for (index, stream) in chain.video_streams.iter().enumerate() {
            if !chain.video.is_empty() {
                if video_chain_uses_output_filter {
                    map_args.push(format!("-map {}", optional_input_stream_map(stream)));
                } else {
                    add_linear_chain_segment(
                        &mut segments,
                        stream,
                        &chain.video,
                        &format!("vout{index}"),
                        &format!("v{index}"),
                    );
                    map_args.push(format!("-map [vout{index}]?"));
                }
            } else {
                map_args.push(format!("-map {}", optional_input_stream_map(stream)));
            }
            video_selectors.push(format!("v:{index}"));
        }
        if video_chain_uses_output_filter {
            output_filter_args.push(format!("-filter:v {}", quote_3fui(&chain.video.join(","))));
        }
    } else if request_video && chain.video.is_empty() {
        for stream in &chain.video_streams {
            video_selectors.push(keep_mapped_output_selector(stream, "v"));
        }
    }

    // 音频映射分支
    if request_audio && !keep_other_audio && !chain.audio.is_empty() && audio_chain_has_full_graph {
        let mut labels: Vec<String> = Vec::new();
        if add_complete_graph_chain(&mut segments, &chain.audio, "aout0", "a0", &mut labels) {
            add_complete_graph_output_maps(&mut map_args, &mut audio_selectors, &labels, "a");
        } else {
            for (index, stream) in chain.audio_streams.iter().enumerate() {
                add_linear_chain_segment(
                    &mut segments,
                    stream,
                    &chain.audio,
                    &format!("aout{index}"),
                    &format!("a{index}"),
                );
                map_args.push(format!("-map [aout{index}]?"));
                audio_selectors.push(format!("a:{index}"));
            }
        }
    } else if request_audio && !keep_other_audio {
        for (index, stream) in chain.audio_streams.iter().enumerate() {
            if !chain.audio.is_empty() {
                if audio_chain_uses_output_filter {
                    map_args.push(format!("-map {}", optional_input_stream_map(stream)));
                } else {
                    add_linear_chain_segment(
                        &mut segments,
                        stream,
                        &chain.audio,
                        &format!("aout{index}"),
                        &format!("a{index}"),
                    );
                    map_args.push(format!("-map [aout{index}]?"));
                }
            } else {
                map_args.push(format!("-map {}", optional_input_stream_map(stream)));
            }
            audio_selectors.push(format!("a:{index}"));
        }
        if audio_chain_uses_output_filter {
            output_filter_args.push(format!("-filter:a {}", quote_3fui(&chain.audio.join(","))));
        }
    } else if request_audio && chain.audio.is_empty() {
        for stream in &chain.audio_streams {
            audio_selectors.push(keep_mapped_output_selector(stream, "a"));
        }
    }

    // 字幕直映射
    if request_subtitle && !keep_other_subtitle {
        for stream in &chain.subtitle_streams {
            map_args.push(format!("-map {}", optional_input_stream_map(stream)));
        }
    }

    // 保留其他视频
    if request_video && keep_other_video {
        if !chain.video.is_empty() {
            let mut labels: Vec<String> = Vec::new();
            if video_chain_has_full_graph
                && add_complete_graph_chain(
                    &mut segments,
                    &chain.video,
                    "vkeep0",
                    "vkeep",
                    &mut labels,
                )
            {
                add_complete_graph_output_maps(&mut map_args, &mut video_selectors, &labels, "v");
            } else {
                for (index, stream) in chain.video_streams.iter().enumerate() {
                    add_linear_chain_segment(
                        &mut segments,
                        stream,
                        &chain.video,
                        &format!("vkeep{index}"),
                        &format!("vkeep{index}"),
                    );
                    map_args.push(format!("-map [vkeep{index}]?"));
                    video_selectors.push(format!("v:{index}"));
                }
            }
        }
        map_args.push("-map 0:v?".to_owned());
        if !chain.video.is_empty() {
            for stream in &chain.video_streams {
                map_args.push(format!(
                    "-map {}",
                    optional_input_stream_map(&format!("-{stream}"))
                ));
            }
        }
        if chain.video.is_empty()
            || (!video_encoder.is_copy
                && !video_encoder.is_disabled
                && !video_encoder.command_name.trim().is_empty())
        {
            map_args.push("-c:v copy".to_owned());
        }
    }
    if request_video {
        counts.video = if keep_other_video {
            -1
        } else if !video_selectors.is_empty() {
            video_selectors.len() as i32
        } else {
            chain.video_streams.len() as i32
        };
    }

    // 保留其他音频
    if request_audio && keep_other_audio {
        if !chain.audio.is_empty() {
            let mut labels: Vec<String> = Vec::new();
            if audio_chain_has_full_graph
                && add_complete_graph_chain(
                    &mut segments,
                    &chain.audio,
                    "akeep0",
                    "akeep",
                    &mut labels,
                )
            {
                add_complete_graph_output_maps(&mut map_args, &mut audio_selectors, &labels, "a");
            } else {
                for (index, stream) in chain.audio_streams.iter().enumerate() {
                    add_linear_chain_segment(
                        &mut segments,
                        stream,
                        &chain.audio,
                        &format!("akeep{index}"),
                        &format!("akeep{index}"),
                    );
                    map_args.push(format!("-map [akeep{index}]?"));
                    audio_selectors.push(format!("a:{index}"));
                }
            }
        }
        map_args.push("-map 0:a?".to_owned());
        if !chain.audio.is_empty() {
            for stream in &chain.audio_streams {
                map_args.push(format!(
                    "-map {}",
                    optional_input_stream_map(&format!("-{stream}"))
                ));
            }
        }
        let audio_copy_ok = match audio_encoder {
            Some(data) => {
                !data.is_copy && !data.is_disabled && !data.command_name.trim().is_empty()
            }
            None => false,
        };
        if chain.audio.is_empty() || audio_copy_ok {
            map_args.push("-c:a copy".to_owned());
        }
    }
    if request_audio {
        counts.audio = if keep_other_audio {
            -1
        } else if !audio_selectors.is_empty() {
            audio_selectors.len() as i32
        } else {
            chain.audio_streams.len() as i32
        };
    }

    // 保留其他字幕
    if request_subtitle && keep_other_subtitle {
        map_args.push("-map 0:s?".to_owned());
        map_args.push("-c:s copy".to_owned());
    }

    // 字幕编码改写（容器兼容）
    let subtitle_parameters = compatible_subtitle_codec(
        &suffix,
        subtitle_operation_codec(preset.stream_subtitle_operation),
        false,
    );
    if request_subtitle && !subtitle_parameters.is_empty() && !chain.subtitle_streams.is_empty() {
        if keep_other_subtitle {
            let mut selectors: Vec<String> = Vec::new();
            for stream in &chain.subtitle_streams {
                let selector = keep_mapped_output_selector(stream, "s");
                if !selectors.contains(&selector) {
                    selectors.push(selector);
                }
            }
            for selector in selectors {
                map_args.push(format!("-c:{selector} {subtitle_parameters}"));
            }
        } else {
            map_args.push(format!("-c:s {subtitle_parameters}"));
        }
    }

    let counts = OutputCounts {
        subtitle: if video_only {
            0
        } else if keep_other_subtitle {
            -1
        } else {
            chain.subtitle_streams.len() as i32
        },
        ..counts
    };
    let deduped_maps = dedup_preserve_order(map_args);
    let deduped_output_filters = dedup_preserve_order(output_filter_args);
    GraphResult {
        graph: segments.join(";"),
        map_args: deduped_maps,
        output_filter_args: deduped_output_filters,
        video_selectors: dedup_preserve_order_case_insensitive(video_selectors),
        audio_selectors: dedup_preserve_order_case_insensitive(audio_selectors),
        counts,
        requests: OutputRequests {
            video: request_video,
            audio: request_audio,
            subtitle: request_subtitle,
        },
        from_filter: FromFilter {
            video: !chain.video.is_empty(),
            audio: !chain.audio.is_empty(),
        },
    }
}

fn dedup_preserve_order(values: Vec<String>) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    for value in values {
        if !result.contains(&value) {
            result.push(value);
        }
    }
    result
}

fn dedup_preserve_order_case_insensitive(values: Vec<String>) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    for value in values {
        if value.is_empty() {
            continue;
        }
        if !result
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&value))
        {
            result.push(value);
        }
    }
    result
}

/// 取输出容器扩展名（优先真实输出文件后缀，其次预设 `输出容器`）。
pub fn output_container_suffix(preset: &PresetV6, output_file: &str) -> String {
    let suffix = suffix_of(output_file);
    if !suffix.is_empty() {
        return suffix.trim_start_matches('.').to_owned();
    }
    crate::encoder::container::normalize_extension(&preset.output_container)
}

/// 3FUI `获取字幕编码参数`：字幕流操作枚举 → 编码名。
pub fn subtitle_operation_codec(operation: SubtitleOperation) -> &'static str {
    match operation {
        SubtitleOperation::Copy => "copy",
        SubtitleOperation::ToMovText => "mov_text",
        SubtitleOperation::ToSrt => "srt",
        SubtitleOperation::ToAss => "ass",
        SubtitleOperation::ToSsa => "ssa",
        _ => "",
    }
}

fn encoder_requests_output_video(encoder: &crate::encoder::VideoEncoderData) -> bool {
    !encoder.command_name.trim().is_empty()
}

fn encoder_requests_output_audio(encoder: Option<&crate::encoder::AudioEncoderData>) -> bool {
    encoder.is_some_and(|data| !data.command_name.trim().is_empty())
}

/// 3FUI `可作为输出滤镜链`。
fn is_output_filter_chain(chain: &[String]) -> bool {
    !chain.is_empty()
        && chain
            .iter()
            .all(|fragment| can_be_output_filter_fragment(fragment))
}

/// 3FUI `可作为输出滤镜片段`：片段不含（引号外的）`[];` 结构字符。
fn can_be_output_filter_fragment(fragment: &str) -> bool {
    let value = fragment.trim();
    if value.is_empty() {
        return false;
    }
    !contains_unquoted_chars(value, "[];")
}

/// 3FUI `包含未引用滤镜结构字符`：状态机跳过单/双引号与反斜杠转义。
fn contains_unquoted_chars(value: &str, chars: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double && chars.contains(ch) {
            return true;
        }
    }
    false
}

/// 3FUI `获取未引用滤镜标签`：提取引号外的 `[...]` 标签。
fn unreferenced_filter_labels(graph: &str) -> Vec<String> {
    let mut labels = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut label_start: Option<usize> = None;
    for (index, ch) in graph.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if let Some(start) = label_start {
            if ch == ']' {
                labels.push(graph[start + 1..index].to_owned());
                label_start = None;
            }
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if in_single || in_double {
            continue;
        }
        if ch == '[' {
            label_start = Some(index);
        }
    }
    labels
}

/// 3FUI `是输入流标签`。
fn is_input_stream_label(label: &str) -> bool {
    let value = label.trim();
    if value.is_empty() {
        return false;
    }
    if value.contains(':') {
        return true;
    }
    value.chars().all(|ch| ch.is_ascii_digit())
}

/// 3FUI `获取完整滤镜图输出标签`：只出现一次且非输入流标签的标签。
fn complete_graph_output_labels(graph: &str) -> Vec<String> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for label in unreferenced_filter_labels(graph) {
        let label = label.trim().to_owned();
        if label.is_empty() || is_input_stream_label(&label) {
            continue;
        }
        if let Some((_, count)) = counts.iter_mut().find(|(name, _)| *name == label) {
            *count += 1;
        } else {
            counts.push((label, 1));
        }
    }
    counts
        .into_iter()
        .filter(|(_, count)| *count == 1)
        .map(|(label, _)| label)
        .collect()
}

/// 3FUI `添加完整滤镜图链`。
fn add_complete_graph_chain(
    segments: &mut Vec<String>,
    chain: &[String],
    output_label: &str,
    intermediate_prefix: &str,
    output_labels: &mut Vec<String>,
) -> bool {
    if chain.is_empty() {
        return false;
    }
    if chain.len() == 1 && !can_be_output_filter_fragment(&chain[0]) {
        segments.push(chain[0].clone());
        output_labels.extend(complete_graph_output_labels(&chain[0]));
        return true;
    }
    if can_be_output_filter_fragment(&chain[0])
        || !chain[1..]
            .iter()
            .all(|fragment| can_be_output_filter_fragment(fragment))
    {
        return false;
    }
    let labels = complete_graph_output_labels(&chain[0]);
    if labels.is_empty() {
        let following = chain[1..]
            .iter()
            .filter(|fragment| can_be_output_filter_fragment(fragment))
            .cloned()
            .collect::<Vec<_>>();
        segments.push(format!(
            "{}{}",
            chain[0],
            if following.is_empty() {
                String::new()
            } else {
                format!(",{}", following.join(","))
            }
        ));
        return true;
    }
    if labels.len() != 1 {
        add_complete_graph_raw_segments(segments, chain, output_labels);
        return true;
    }
    segments.push(chain[0].clone());
    let mut current_label = labels[0].clone();
    for (index, fragment) in chain.iter().enumerate().skip(1) {
        let next_label = if index == chain.len() - 1 {
            output_label.to_owned()
        } else {
            format!("{intermediate_prefix}step{index}")
        };
        segments.push(format!("[{current_label}]{fragment}[{next_label}]"));
        current_label = next_label;
    }
    output_labels.push(output_label.to_owned());
    true
}

/// 3FUI `添加完整滤镜图原样片段`。
fn add_complete_graph_raw_segments(
    segments: &mut Vec<String>,
    chain: &[String],
    output_labels: &mut Vec<String>,
) {
    for fragment in chain
        .iter()
        .filter(|fragment| !can_be_output_filter_fragment(fragment))
    {
        segments.push(fragment.clone());
        output_labels.extend(complete_graph_output_labels(fragment));
    }
}

/// 3FUI `添加完整滤镜图输出映射`。
fn add_complete_graph_output_maps(
    map_args: &mut Vec<String>,
    selectors: &mut Vec<String>,
    labels: &[String],
    stream_type: &str,
) {
    if labels.is_empty() {
        selectors.push(format!("{stream_type}:0"));
        return;
    }
    for (index, label) in dedup_preserve_order(
        labels
            .iter()
            .filter(|label| !label.trim().is_empty())
            .cloned()
            .collect(),
    )
    .into_iter()
    .enumerate()
    {
        map_args.push(format!("-map [{label}]?"));
        selectors.push(format!("{stream_type}:{index}"));
    }
}

/// 3FUI `添加线性滤镜链图段`。
fn add_linear_chain_segment(
    segments: &mut Vec<String>,
    input_label: &str,
    chain: &[String],
    output_label: &str,
    intermediate_prefix: &str,
) {
    let mut current_label = input_label.to_owned();
    for (index, fragment) in chain.iter().enumerate() {
        let next_label = if index == chain.len() - 1 {
            output_label.to_owned()
        } else {
            format!("{intermediate_prefix}step{index}")
        };
        segments.push(format!("[{current_label}]{fragment}[{next_label}]"));
        current_label = next_label;
    }
}

/// 3FUI `可选输入流映射`。
pub fn optional_input_stream_map(stream: &str) -> String {
    let mut value = stream.trim();
    if value.is_empty() {
        return String::new();
    }
    if value.starts_with('[') && value.ends_with(']') {
        return format!("{value}?");
    }
    let negative = value.starts_with('-');
    if negative {
        value = value[1..].trim_start();
    }
    value = value.trim_end_matches('?');
    if value.starts_with('[') && value.ends_with(']') {
        return format!("{}{}?", if negative { "-" } else { "" }, value);
    }
    if value.is_empty() {
        return String::new();
    }
    format!("{}{}?", if negative { "-" } else { "" }, value)
}

/// 3FUI `获取保留映射输出流选择器`。
fn keep_mapped_output_selector(stream: &str, stream_type: &str) -> String {
    let value = stream.trim().trim_end_matches('?');
    let parts: Vec<&str> = value.split(':').filter(|part| !part.is_empty()).collect();
    if parts.len() >= 2
        && parts[parts.len() - 2].eq_ignore_ascii_case(stream_type)
        && let Ok(index) = parts[parts.len() - 1].parse::<i32>()
    {
        return format!("{stream_type}:{index}");
    }
    if parts.len() >= 2 && parts[parts.len() - 1].eq_ignore_ascii_case(stream_type) {
        return stream_type.to_owned();
    }
    stream_type.to_owned()
}

/// 3FUI `Q`：display 层引号。
fn quote_3fui(value: &str) -> String {
    crate::command::args::quote_windows(value)
}
#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 测试里逐个设置字段更直观

    use super::*;
    use crate::preset::{
        DenoiseMethod, EditMethod, FilterIdentifier, FilterOrderItem, FilterStreamType, PresetV6,
    };

    fn video_item(identifier: FilterIdentifier) -> FilterOrderItem {
        FilterOrderItem {
            filter_identifier: identifier,
            target_stream_type: identifier.stream_type(),
            display_name: identifier.display_name().to_owned(),
            ..FilterOrderItem::default()
        }
    }

    fn custom_item(content: &str, stream_type: FilterStreamType) -> FilterOrderItem {
        FilterOrderItem {
            filter_identifier: if stream_type == FilterStreamType::Audio {
                FilterIdentifier::CustomAudioFilter
            } else {
                FilterIdentifier::CustomVideoFilter
            },
            target_stream_type: stream_type,
            is_custom: true,
            custom_filter_content: content.to_owned(),
            ..FilterOrderItem::default()
        }
    }

    #[test]
    fn chains_skip_disabled_and_order_user_filters() {
        let mut preset = PresetV6::default();
        preset.video_resolution = "1920:1080".to_owned();
        preset.video_mpdecimate_max = "8".to_owned();
        // 用户拖成「抽帧在前、缩放在后」（与内置默认优先级相反）
        preset.filter_order = vec![
            video_item(FilterIdentifier::FrameDrop),
            video_item(FilterIdentifier::Scale),
        ];
        // 过期的内置排序项（参数已关闭）应被 normalize 清除，不进入链
        preset
            .filter_order
            .push(video_item(FilterIdentifier::Denoise));
        preset.video_denoise_method = DenoiseMethod::NotSelected;

        let chain = collect_chains(&preset, false, true);
        assert_eq!(
            chain.video,
            vec!["mpdecimate=max=8".to_owned(), "scale=1920:1080".to_owned()]
        );

        // 自定义滤镜项保留并做占位符替换
        preset
            .filter_order
            .push(custom_item("hflip", FilterStreamType::Video));
        let chain = collect_chains(&preset, false, true);
        assert_eq!(chain.video.last().map(String::as_str), Some("hflip"));

        // 空片段（只有空白/逗号）被过滤
        preset.video_resolution.clear();
        preset.video_mpdecimate_max.clear();
        preset.filter_order = vec![custom_item("  ,  ", FilterStreamType::Video)];
        let chain = collect_chains(&preset, false, true);
        assert!(chain.video.is_empty(), "空片段应被过滤：{:?}", chain.video);
    }

    #[test]
    fn trim_inserted_first_and_stream_selectors_normalized() {
        let mut preset = PresetV6::default();
        preset.clip_method = EditMethod::TrimFilter;
        preset.clip_start = "00:00:10".to_owned();
        preset.clip_end = "00:00:20".to_owned();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.audio_encoder_id = "aac".to_owned();
        // 流选择器：裸序号补 0:类型: 前缀；重复项去重；同一条目里允许逗号分隔
        preset.stream_video_map = vec!["0".to_owned(), "0:v:1".to_owned(), "1,1".to_owned()];
        preset.stream_audio_map = vec!["0:a:1".to_owned()];
        preset.stream_subtitle_map = vec!["0".to_owned()];

        let chain = collect_chains(&preset, false, true);
        assert_eq!(
            chain.video.first().map(String::as_str),
            Some("trim=start=10:end=20,setpts=PTS-STARTPTS")
        );
        assert_eq!(
            chain.video_streams,
            vec!["0:v:0".to_owned(), "0:v:1".to_owned(), "0:v:1".to_owned()]
                .into_iter()
                .fold(Vec::new(), |mut acc, item| {
                    if !acc.contains(&item) {
                        acc.push(item);
                    }
                    acc
                })
        );
        assert_eq!(chain.audio_streams, vec!["0:a:1".to_owned()]);
        assert_eq!(chain.subtitle_streams, vec!["0:s:0".to_owned()]);
        assert_eq!(
            chain.audio.first().map(String::as_str),
            Some("atrim=start=10:end=20,asetpts=PTS-STARTPTS")
        );

        // 无任何音频配置时不插入音频 trim（避免凭空生成音频链）
        let mut silent = preset.clone();
        silent.audio_encoder_id.clear();
        silent.stream_audio_map.clear();
        let chain = collect_chains(&silent, false, true);
        assert!(chain.audio.is_empty());
        assert!(chain.audio_streams.is_empty());
    }

    #[test]
    fn default_main_stream_added_when_encoder_or_chain_present() {
        // 无流选择器 + 设置编码器 → 补 0:v:0
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.audio_encoder_id = "aac".to_owned();
        let chain = collect_chains(&preset, false, true);
        assert_eq!(chain.video_streams, vec!["0:v:0".to_owned()]);
        assert_eq!(chain.audio_streams, vec!["0:a:0".to_owned()]);

        // 无编码器但有视频附加参数（编码预设） → 也补
        let mut extras_only = PresetV6::default();
        extras_only.video_encoder_preset = "slow".to_owned();
        let chain = collect_chains(&extras_only, false, true);
        assert_eq!(chain.video_streams, vec!["0:v:0".to_owned()]);
        assert!(chain.audio_streams.is_empty());

        // 什么都没有 → 不补
        let chain = collect_chains(&PresetV6::default(), false, true);
        assert!(chain.video_streams.is_empty());
        assert!(chain.audio_streams.is_empty());
        assert!(chain.video.is_empty());
        assert!(chain.audio.is_empty());
        assert!(chain.subtitle_streams.is_empty());
    }

    #[test]
    fn video_only_skips_audio_and_subtitles() {
        let mut preset = PresetV6::default();
        preset.audio_encoder_id = "aac".to_owned();
        preset.stream_audio_map = vec!["0:a:0".to_owned()];
        preset.stream_subtitle_map = vec!["0:s:0".to_owned()];
        preset.filter_order = vec![custom_item("loudnorm=I=-24", FilterStreamType::Audio)];

        let chain = collect_chains(&preset, true, true);
        assert!(chain.audio.is_empty());
        assert!(chain.audio_streams.is_empty());
        assert!(chain.subtitle_streams.is_empty());
    }

    #[test]
    fn collect_chains_normalizes_legacy_custom_filters() {
        let mut preset = PresetV6::default();
        preset.custom_video_filters = "hqdn3d=4:3:6:4.5".to_owned();
        preset.custom_audio_filters = "loudnorm=I=-16".to_owned();
        preset.audio_encoder_id = "aac".to_owned();
        let chain = collect_chains(&preset, false, true);
        assert_eq!(chain.video, vec!["hqdn3d=4:3:6:4.5".to_owned()]);
        assert_eq!(chain.audio, vec!["loudnorm=I=-16".to_owned()]);
        // 旧字段已在 normalize 中清空（collect_chains 不修改调用方原预设）
        assert_eq!(preset.custom_video_filters, "hqdn3d=4:3:6:4.5");
    }

    #[test]
    fn clean_linear_fragment_strips_surrounding_commas() {
        assert_eq!(clean_linear_fragment(" ,hflip, "), "hflip");
        assert_eq!(clean_linear_fragment(",,a,b,,"), "a,b");
        assert_eq!(clean_linear_fragment("   "), "");
        assert_eq!(clean_linear_fragment(","), "");
        assert_eq!(clean_linear_fragment("scale=1280:-2"), "scale=1280:-2");
    }

    #[test]
    fn output_extras_predicates_match_3fui() {
        let mut preset = PresetV6::default();
        assert!(!video_output_extras_set(&preset));
        assert!(!audio_output_extras_set(&preset));

        preset.video_encoder_preset = "slow".to_owned();
        assert!(video_output_extras_set(&preset));

        preset.video_encoder_preset.clear();
        preset.video_frame_rate_mode = "固定帧率 cfr".to_owned();
        assert!(video_output_extras_set(&preset));

        // 色彩元数据：仅「写入元数据并转换 / 仅写入元数据」且值非空时算附加参数
        let mut color = PresetV6::default();
        color.color_process_mode = "写入元数据并转换".to_owned();
        color.color_primaries = "bt2020".to_owned();
        assert!(color_metadata_set(&color));
        assert!(video_output_extras_set(&color));
        color.color_primaries = "auto".to_owned();
        assert!(!color_metadata_set(&color));
        color.color_process_mode = "转换滤镜".to_owned();
        color.color_primaries = "bt2020".to_owned();
        assert!(!color_metadata_set(&color));

        let mut audio = PresetV6::default();
        audio.audio_sample_rate = "48000".to_owned();
        assert!(audio_output_extras_set(&audio));
        audio.audio_bit_depth.clear();
        audio.audio_sample_rate.clear();
        assert!(!audio_output_extras_set(&audio));
    }

    #[test]
    fn graph_linear_filter_goes_to_vf() {
        let mut preset = PresetV6::default();
        preset.video_resolution = "1920:1080".to_owned();
        preset.video_encoder_codec = "libx264".to_owned();

        let graph = build_graph(&preset, false, true);
        assert!(graph.graph.is_empty(), "线性链不需要 -filter_complex");
        assert_eq!(graph.map_args, vec!["-map 0:v:0?".to_owned()]);
        assert_eq!(
            graph.output_filter_args,
            vec!["-filter:v \"scale=1920:1080\"".to_owned()]
        );
        assert_eq!(graph.video_selectors, vec!["v:0".to_owned()]);
        assert_eq!(graph.counts.video, 1);
        assert!(graph.requests.video);
        assert!(!graph.requests.audio);
        assert!(graph.from_filter.video);
    }

    #[test]
    fn graph_full_filtergraph_uses_filter_complex_with_labels() {
        let content = "split=2[a][b];[a]scale=1280:-2[v1];[b]scale=640:-2[v2]";
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.filter_order = vec![custom_item(content, FilterStreamType::Video)];

        let graph = build_graph(&preset, false, true);
        assert_eq!(graph.graph, content);
        assert_eq!(
            graph.map_args,
            vec!["-map [v1]?".to_owned(), "-map [v2]?".to_owned()]
        );
        assert_eq!(
            graph.video_selectors,
            vec!["v:0".to_owned(), "v:1".to_owned()]
        );
        assert_eq!(graph.counts.video, 2);
        assert!(graph.output_filter_args.is_empty());
    }

    #[test]
    fn graph_keep_other_streams_negative_maps() {
        let mut preset = PresetV6::default();
        preset.video_resolution = "1920:1080".to_owned();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.stream_keep_other_video = true;

        let graph = build_graph(&preset, false, true);
        assert!(graph.map_args.iter().any(|item| item == "-map 0:v?"));
        assert!(graph.map_args.iter().any(|item| item == "-map -0:v:0?"));
        assert!(graph.map_args.iter().any(|item| item == "-c:v copy"));
        assert_eq!(graph.counts.video, -1);
        assert!(graph.map_args.iter().any(|item| item == "-map [vkeep0]?"));
    }

    #[test]
    fn graph_multi_output_selectors() {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.stream_video_map = vec!["0".to_owned(), "1".to_owned()];

        let graph = build_graph(&preset, false, true);
        assert_eq!(
            graph.map_args,
            vec!["-map 0:v:0?".to_owned(), "-map 0:v:1?".to_owned()]
        );
        assert_eq!(
            graph.video_selectors,
            vec!["v:0".to_owned(), "v:1".to_owned()]
        );
        assert_eq!(graph.counts.video, 2);
    }

    #[test]
    fn graph_subtitle_codec_rewritten_for_container() {
        let mut preset = PresetV6::default();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.stream_subtitle_map = vec!["0".to_owned()];
        preset.stream_subtitle_operation = crate::preset::SubtitleOperation::ToMovText;

        let mp4 = build_graph_with_io(&preset, false, "<输入文件>", "/outputs/输出 测试.mp4", true);
        assert!(mp4.map_args.iter().any(|item| item == "-c:s mov_text"));
        assert!(mp4.map_args.iter().any(|item| item == "-map 0:s:0?"));
        assert_eq!(mp4.counts.subtitle, 1);

        // MKV 支持附件：mov_text 请求还原为 copy（3FUI 兼容行为）
        let mkv = build_graph_with_io(&preset, false, "<输入文件>", "/outputs/输出 测试.mkv", true);
        assert!(mkv.map_args.iter().any(|item| item == "-c:s copy"));
    }
}
