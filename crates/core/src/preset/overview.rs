//! 参数总览文本与命令行模板生成。
//!
//! 逐行复刻 3FUI 6.5.2：
//! - `预设面板总览_参数文本_v6.vb:63-366` 的 `显示参数总览` 行集/顺序/条件；
//! - `预设面板总览_兼容性_v6.vb` 的辅助格式化与兼容性警告（行抑制规则见该文件 `:17-22`：
//!   空白行、以 `：` 或 `=` 结尾的行不输出；空总览由 [`OverviewDocument`] 使用回退 `未设置参数`）；
//! - 生成期记录每行的流类别、名称前缀长度与警告标记，UI 只按元数据着色；
//!   警告只由四个前缀判定（`警告：`、`没有指定 AviSynth 模板`、`没有指定 VapourSynth 模板`、
//!   `必须指定解码硬件的参数`），不再按标题/关键字二次猜测。
//!
//! 与 3FUI 一致，总览始终先执行一次规范化（`初始化空集合`），因此内置滤镜项/排序内容与
//! 实际命令使用同一份派生数据；本函数接收 `&PresetV6`，内部克隆后规范化，不修改调用方。
//!
//! [`render_command_template`] 直接调用 [`crate::command::segment::generate_preview_plan`]
//! 与 [`crate::command::display_plan`]（分段启用且无冲突时为分段模板，其余等价普通计划）；
//! 进程名可用
//! [`render_command_template_with_programs`] 传入设置中的 ffmpeg/ffprobe 文件名
//! （3FUI `预设命令行核心_v6.vb:59-87`：空名回退 `ffmpeg`、含空白时加引号、空结果返回 `""`）。

use std::path::Path;

use super::enums::{
    AttachmentOption, AttachmentType, ChapterOption, MetadataOption, SubtitleOperation,
    SubtitleSource,
};
use super::{EditMethod, FilterIdentifier, FilterStreamType, PresetV6, QualityControlMode};
use crate::command::display_plan;
use crate::command::filters::{
    INPUT_PLACEHOLDER, OUTPUT_PLACEHOLDER, build_filter_item, subtitle_color_is_set,
};
use crate::command::graph::subtitle_operation_codec;
use crate::command::segment::generate_preview_plan;
use crate::encoder::container::normalize_extension;
use crate::encoder::{
    capabilities, compatible_subtitle_codec, find_audio_encoder, find_video_encoder,
};

/// 参数总览行的流类别（决定名称前缀着色）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum OverviewCategory {
    /// 视频相关区段（帧服务器、解码、视频编码/画面/字幕/质量/色彩、视频流控制等）。
    Video,
    /// 音频相关区段。
    Audio,
    /// 其它/未设定（输出、兼容性警告、剪辑、元数据等）及字幕/数据流。
    #[default]
    Other,
}

/// 参数总览一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverviewLine {
    /// 单行显示文本（不含 CR/LF；多行值已拆成多行）。
    pub text: String,
    /// 生成该项时的流类别（显式传入或当前类别）。
    pub category: OverviewCategory,
    /// 仅该项首行：首个全角冒号（含冒号）之前的 UTF-8 字节长度；续行/无冒号为 0。
    pub label_len: usize,
    /// 仅该项首行且命中警告前缀；整行警告色。续行恒 `false`。
    pub warning: bool,
}

impl OverviewLine {
    /// 普通行（`Other` 类别，首行按全角冒号计算名称长度）。
    pub fn plain(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            label_len: label_len_of(&text),
            text,
            category: OverviewCategory::Other,
            warning: false,
        }
    }

    /// 警告行（整行警告色；`Other` 类别）。
    pub fn warning(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            label_len: label_len_of(&text),
            text,
            category: OverviewCategory::Other,
            warning: true,
        }
    }
}

/// 参数总览文档：逐行文本与空文档回退文本。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OverviewDocument {
    /// 已拆行的总览行。
    pub lines: Vec<OverviewLine>,
    /// `lines` 为空时显示/复制的文本。
    pub fallback: String,
}

impl OverviewDocument {
    /// 用已有行与空文档回退文本构造文档。
    pub fn from_lines(lines: Vec<OverviewLine>, fallback: impl Into<String>) -> Self {
        Self {
            lines,
            fallback: fallback.into(),
        }
    }

    /// 纯文本文档（命令行任务/无任务/错误提示）：拆行，无类别/名称长度/警告。
    pub fn from_plain(text: impl Into<String>) -> Self {
        let text = text.into();
        if text.is_empty() {
            return Self::default();
        }
        let normalized = normalize_line_endings(&text);
        let lines = normalized
            .split('\n')
            .map(|line| OverviewLine {
                text: line.to_owned(),
                category: OverviewCategory::Other,
                label_len: 0,
                warning: false,
            })
            .collect();
        Self {
            lines,
            fallback: String::new(),
        }
    }

    /// 控件显示/复制文本：有行则按 `\n` 连接，否则使用回退文本。
    pub fn text(&self) -> String {
        if self.lines.is_empty() {
            self.fallback.clone()
        } else {
            overview_text(&self.lines)
        }
    }

    /// 逐行视图。
    pub fn lines(&self) -> &[OverviewLine] {
        &self.lines
    }

    /// 是否没有任何总览行（回退文本不参与判断）。
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }
}

/// 总览生成期状态化构建器：按当前类别追加文本，并完成 trim/跳过/拆行/样式记录。
#[derive(Debug, Default)]
struct OverviewBuilder {
    category: OverviewCategory,
    lines: Vec<OverviewLine>,
}

impl OverviewBuilder {
    fn new() -> Self {
        Self::default()
    }

    fn set_category(&mut self, category: OverviewCategory) {
        self.category = category;
    }

    fn push(&mut self, text: impl Into<String>) {
        let category = self.category;
        self.push_with_category(text, category);
    }

    fn push_with_category(&mut self, text: impl Into<String>, category: OverviewCategory) {
        let text = text.into();
        let trimmed = text.trim();
        if trimmed.is_empty() || trimmed.ends_with('：') || trimmed.ends_with('=') {
            return;
        }
        let normalized = normalize_line_endings(trimmed);
        for (index, line) in normalized.split('\n').enumerate() {
            let first = index == 0;
            self.lines.push(OverviewLine {
                text: line.to_owned(),
                category,
                label_len: if first { label_len_of(line) } else { 0 },
                warning: first && is_overview_warning_line(line),
            });
        }
    }

    fn finish(self) -> Vec<OverviewLine> {
        self.lines
    }
}

/// 生成参数总览行（3FUI `显示参数总览`）。
///
/// `dry_run` 仅为既有 API 兼容保留：3FUI 总览用输入占位符构造烧字幕滤镜，不做
/// `File.Exists` 探测，因此两种取值输出一致。
pub fn render_overview(preset: &PresetV6, dry_run: bool) -> Vec<OverviewLine> {
    let _ = dry_run;
    let mut working = preset.clone();
    crate::preset::normalize::normalize(&mut working);
    let a = &working;
    let mut b = OverviewBuilder::new();

    // ---- 分段编码（位于帧服务器/输出/完全自己写之前）----
    if crate::segment::enabled(a) {
        b.set_category(OverviewCategory::Video);
        let requirement = if a.video_segment_min_minutes == 0 {
            "任何长度".to_owned()
        } else {
            format!("原片 ≥ {} 分钟", a.video_segment_min_minutes)
        };
        b.push(format!(
            "分段编码：每 {} 分钟，{}",
            a.video_segment_minutes, requirement
        ));
        b.push("音频在合并时一次处理");
        if let Some(conflict) = crate::segment::conflict(a) {
            b.push(format!("警告：{}", conflict.message()));
        }
    }

    // ---- 完全自己写短路 ----
    if !a.custom_full_command.trim().is_empty() {
        b.push("正在使用完全自己写参数模式，其他参数均不会生效");
        b.push(format!("完全自己写参数：{}", a.custom_full_command));
        return b.finish();
    }

    // ---- 帧服务器 ----
    b.set_category(OverviewCategory::Video);
    if a.frameserver_use_avisynth {
        b.push("正在使用 AviSynth，请不要直接将此任务的命令行直接复制到其他地方运行，因为与任务对应的脚本文件还未生成，至少运行一次任务再尝试外部操作！",
        );
        if !a.frameserver_avs_script.trim().is_empty() {
            b.push(format!("AviSynth 指定模板：{}", a.frameserver_avs_script));
        } else {
            b.push("没有指定 AviSynth 模板");
        }
    }
    if a.frameserver_use_vapoursynth {
        b.push("正在使用 VapourSynth，请不要直接将此任务的命令行直接复制到其他地方运行，因为与任务对应的脚本文件还未生成，至少运行一次任务再尝试外部操作！",
        );
        if !a.frameserver_vpy_script.trim().is_empty() {
            b.push(format!(
                "VapourSynth 指定模板：{}",
                a.frameserver_vpy_script
            ));
        } else {
            b.push("没有指定 VapourSynth 模板");
        }
    }

    // ---- 输出设置 ----
    b.set_category(OverviewCategory::Other);
    if a.output_container.trim().is_empty() {
        b.push("警告：没有指定输出后缀/输出容器，常规输出文件无法生成正确扩展名");
    } else {
        b.push(format!("输出容器：{}", a.output_container));
    }
    if a.output_file_param_usage.as_i32() != 0 {
        b.push(format!(
            "输出文件参数使用方法：{}",
            enum_name(a.output_file_param_usage.as_3fui_name())
        ));
    }
    if a.output_mp4_faststart
        && a.output_container.trim().to_lowercase() == ".mp4"
        && a.output_file_param_usage.as_i32() != 2
    {
        b.push("MP4 索引前置：将 moov 元数据移至文件头");
    }
    if a.auto_naming_option.as_i32() != 1 {
        b.push(format!(
            "自动命名方式：{}",
            enum_name(a.auto_naming_option.as_3fui_name())
        ));
    }
    b.push(format!("输出文件开头文本：{}", a.naming_prefix_text));
    b.push(format!("输出文件替代文本：{}", a.naming_replacement_text));
    b.push(format!("输出文件结尾文本：{}", a.naming_suffix_text));
    if a.naming_keep_creation_time {
        b.push("输出命名：保留创建时间");
    }
    if a.naming_keep_modification_time {
        b.push("输出命名：保留修改时间");
    }
    if a.naming_keep_access_time {
        b.push("输出命名：保留访问时间");
    }
    if !a.output_location.trim().is_empty() {
        b.push(format!("输出位置：{}", a.output_location));
    }
    if !a.output_location_structure_root.trim().is_empty() {
        b.push(format!(
            "保留子文件夹结构起始点：{}",
            a.output_location_structure_root
        ));
    }

    // ---- 解码 ----
    b.set_category(OverviewCategory::Video);
    b.push(format!("解码器：{}", a.decode_decoder));
    b.push(format!("CPU 解码线程数：{}", a.decode_cpu_threads));
    b.push(format!("解码数据格式：{}", a.decode_data_format));
    if !a.decode_hw_param_name.trim().is_empty() {
        if !a.decode_hw_param_value.trim().is_empty() {
            b.push(format!(
                "指定解码硬件参数：{} {}",
                crate::command::encoders::normalize_ffmpeg_param(&a.decode_hw_param_name),
                a.decode_hw_param_value
            ));
        } else {
            b.push("必须指定解码硬件的参数，那不是选了就能用的");
        }
    }

    // ---- 视频编码器 ----
    if a.video_encoder_type.as_i32() != 0 {
        b.push(format!(
            "视频编码器类型：{}",
            enum_name(a.video_encoder_type.as_3fui_name())
        ));
    }
    b.push(format!("视频编码类别：{}", a.video_encoder_category));
    b.push(format!("视频编码器：{}", a.video_encoder_codec));
    b.push(format!("图片编码器质量：{}", a.video_encoder_image_quality));
    b.push(format!("视频编码预设：{}", a.video_encoder_preset));
    b.push(format!("视频编码配置文件：{}", a.video_encoder_profile));
    b.push(format!("视频编码场景优化：{}", a.video_encoder_tune));
    b.push(format!("视频编码 GPU 设备索引：{}", a.video_encoder_gpu));
    b.push(format!("视频编码 CPU 线程数：{}", a.video_encoder_threads));

    // ---- 画面帧 ----
    b.push(format!("视频分辨率：{}", a.video_resolution));
    if !a.video_resolution_auto_scale_filter.trim().is_empty() {
        b.push(format!(
            "视频缩放滤镜：{}",
            a.video_resolution_auto_scale_filter
        ));
    }
    b.push(format!("视频缩放：宽 = {}", a.video_resolution_auto_width));
    b.push(format!("视频缩放：高 = {}", a.video_resolution_auto_height));
    b.push(format!(
        "视频缩放算法：{}",
        a.video_resolution_auto_scale_algorithm
    ));
    b.push(format!("画面裁剪：{}", a.video_resolution_crop_params));
    b.push(format!("输出帧率：{}", a.video_frame_rate));
    if !a.video_frame_rate_mode.trim().is_empty() {
        b.push(format!("输出帧率模式：{}", a.video_frame_rate_mode));
    }

    if any_set(&[
        &a.video_mpdecimate_max,
        &a.video_mpdecimate_keep,
        &a.video_mpdecimate_hi,
        &a.video_mpdecimate_lo,
        &a.video_mpdecimate_frac,
    ]) {
        b.push(format!(
            "抽帧：{}",
            join_named(
                "；",
                &[
                    ("max", &a.video_mpdecimate_max),
                    ("keep", &a.video_mpdecimate_keep),
                    ("hi", &a.video_mpdecimate_hi),
                    ("lo", &a.video_mpdecimate_lo),
                    ("frac", &a.video_mpdecimate_frac),
                ],
            )
        ));
    }

    if !a.video_interp_target_fps.trim().is_empty() {
        b.push(format!("插帧目标帧率：{}", a.video_interp_target_fps));
        b.push(format!(
            "插帧模式：{}",
            interp_display(
                &a.video_interp_mode,
                &[("两帧加权平均", "blend"), ("运动补偿插值", "mci")]
            )
        ));
        b.push(format!(
            "运动估计模式：{}",
            interp_display(
                &a.video_interp_me_mode,
                &[("双向运动估计", "bidir"), ("双侧运动估计", "bilat")]
            )
        ));
        b.push(format!(
            "运动估计算法：{}",
            interp_display(
                &a.video_interp_me_algorithm,
                &[
                    ("穷举搜索", "esa"),
                    ("三步搜索", "tss"),
                    ("二维对数搜索", "tdls"),
                    ("新三步搜索", "ntss"),
                    ("四步搜索", "fss"),
                    ("菱形搜索", "ds"),
                    ("基于 Hexagon", "hexbs"),
                    ("增强的预测区域", "epzs"),
                    ("不均匀多六边形", "umh"),
                ]
            )
        ));
        b.push(format!(
            "运动补偿模式：{}",
            interp_display(
                &a.video_interp_mc_mode,
                &[("重叠块运动补偿", "obmc"), ("加权 obmc", "aobmc")]
            )
        ));
        if a.video_interp_variable_block {
            b.push("插帧：已启用可变块大小运动补偿");
        }
        b.push(format!("插帧块大小：{}", a.video_interp_block_size));
        b.push(format!("插帧搜索范围：{}", a.video_interp_search_range));
        b.push(format!(
            "场景变化检测强度：{}",
            a.video_interp_scene_change_strength
        ));
    }

    if !a.video_nv_fruc_target_fps.trim().is_empty() {
        b.push(format!(
            "NVIDIA Vulkan FRUC 目标帧率：{}",
            a.video_nv_fruc_target_fps
        ));
        b.push(format!(
            "NVIDIA Vulkan FRUC 质量和速度：{}",
            a.video_nv_fruc_quality_speed
        ));
        b.push(format!(
            "NVIDIA Vulkan FRUC 网格大小：{}",
            a.video_nv_fruc_grid_size
        ));
    }

    if !a.video_tmix_frames.trim().is_empty() {
        b.push(format!("动态模糊连续混合帧数：{}", a.video_tmix_frames));
        b.push(format!("动态模糊每帧权重：{}", a.video_tmix_weights));
        b.push(format!("动态模糊输出缩放系数：{}", a.video_tmix_scale));
        b.push(format!("动态模糊处理颜色平面：{}", a.video_tmix_planes));
    }

    if !a.video_sr_strategy_group.is_empty() {
        let mut index = 1;
        for panel in &a.video_sr_strategy_group {
            let text = format_sr_panel(panel);
            if !text.is_empty() {
                b.push(format!("超分 {index}：{text}"));
                index += 1;
            }
        }
    } else if sr_panel_configured(&a.video_sr_direct_panel) {
        b.push(format!(
            "超分：{}",
            format_sr_panel(&a.video_sr_direct_panel)
        ));
    }

    if a.video_denoise_method.as_i32() != 0 {
        b.push(format!(
            "降噪方式：{}",
            enum_name(a.video_denoise_method.as_3fui_name())
        ));
        b.push(format!("降噪参数1：{}", a.video_denoise_param1));
        b.push(format!("降噪参数2：{}", a.video_denoise_param2));
        b.push(format!("降噪参数3：{}", a.video_denoise_param3));
        b.push(format!("降噪参数4：{}", a.video_denoise_param4));
    }
    if a.video_sharpen_method.as_i32() != 0 {
        b.push(format!(
            "锐化方式：{}",
            enum_name(a.video_sharpen_method.as_3fui_name())
        ));
        b.push(format!("锐化参数1：{}", a.video_sharpen_param1));
        b.push(format!("锐化参数2：{}", a.video_sharpen_param2));
        b.push(format!("锐化参数3：{}", a.video_sharpen_param3));
    }
    if a.video_film_grain_method.as_i32() != 0 {
        b.push(format!(
            "胶片颗粒方式：{}",
            enum_name(a.video_film_grain_method.as_3fui_name())
        ));
        b.push(format!("胶片颗粒参数1：{}", a.video_film_grain_param1));
        b.push(format!("胶片颗粒参数2：{}", a.video_film_grain_param2));
        b.push(format!("胶片颗粒参数3：{}", a.video_film_grain_param3));
        b.push(format!("胶片颗粒参数4：{}", a.video_film_grain_param4));
    }
    if a.video_deband_method.as_i32() != 0 {
        b.push(format!(
            "平滑断层方式：{}",
            enum_name(a.video_deband_method.as_3fui_name())
        ));
        b.push(format!("平滑断层参数1：{}", a.video_deband_param1));
        b.push(format!("平滑断层参数2：{}", a.video_deband_param2));
        b.push(format!("平滑断层参数3：{}", a.video_deband_param3));
        b.push(format!("平滑断层参数4：{}", a.video_deband_param4));
    }
    if a.video_scan_method.as_i32() != 0 {
        b.push(format!(
            "扫描方式：{}",
            enum_name(a.video_scan_method.as_3fui_name())
        ));
    }
    if a.video_flip_rotation.as_i32() != 0 {
        b.push(format!(
            "角度翻转：{}",
            enum_name(a.video_flip_rotation.as_3fui_name())
        ));
    }
    if a.video_flip_mirror.as_i32() != 0 {
        b.push(format!(
            "镜像翻转：{}",
            enum_name(a.video_flip_mirror.as_3fui_name())
        ));
    }

    // ---- 烧录字幕 ----
    if a.subtitle_burn_filter.as_i32() != 0 || !a.subtitle_custom_filter.is_empty() {
        let mut parts: Vec<String> = Vec::new();
        if a.subtitle_burn_filter.as_i32() != 0 {
            parts.push(format!(
                "滤镜：{}",
                enum_name(a.subtitle_burn_filter.as_3fui_name())
            ));
        }
        if a.subtitle_source.as_i32() != 0 {
            parts.push(format!(
                "字幕来源：{}",
                enum_name(a.subtitle_source.as_3fui_name())
            ));
        }
        let formats: Vec<String> = a
            .subtitle_format_priority
            .iter()
            .filter(|format| format.as_i32() != 0)
            .map(|format| enum_name(format.as_3fui_name()))
            .filter(|name| !name.is_empty())
            .collect();
        if !formats.is_empty() {
            parts.push(format!("字幕格式优先级：{}", formats.join("，")));
        }
        if !a.subtitle_external_file_name.is_empty() {
            parts.push(format!("外部字幕文件名：{}", a.subtitle_external_file_name));
        }
        if !a.subtitle_external_folder.is_empty() {
            parts.push(format!(
                "外部字幕文件夹位置：{}",
                a.subtitle_external_folder
            ));
        }
        if !a.subtitle_embedded_stream.is_empty() {
            parts.push(format!("指定内嵌的流：{}", a.subtitle_embedded_stream));
        }
        if !a.subtitle_fonts_dir.is_empty() {
            parts.push(format!("字体文件夹：{}", a.subtitle_fonts_dir));
        }
        if !a.subtitle_style_name.is_empty() {
            parts.push(format!("字体：{}", a.subtitle_style_name));
        }
        if a.subtitle_style_size > 0.0 {
            parts.push(format!("大小：{}", a.subtitle_style_size));
        }
        if a.subtitle_style_bold {
            parts.push("粗体".to_owned());
        }
        if a.subtitle_style_italic {
            parts.push("斜体".to_owned());
        }
        if a.subtitle_style_underline {
            parts.push("下划线".to_owned());
        }
        if a.subtitle_style_strikeout {
            parts.push("删除线".to_owned());
        }
        if a.subtitle_border_style.as_i32() != 0 {
            parts.push(format!(
                "边框样式：{}",
                enum_name(a.subtitle_border_style.as_3fui_name())
            ));
        }
        if !a.subtitle_outline_width.is_empty() {
            parts.push(format!("描边宽度：{}", a.subtitle_outline_width));
        }
        if !a.subtitle_shadow_distance.is_empty() {
            parts.push(format!("阴影距离：{}", a.subtitle_shadow_distance));
        }
        push_subtitle_color(&mut parts, "主要颜色", &a.subtitle_primary_color);
        push_subtitle_color(&mut parts, "次要颜色", &a.subtitle_secondary_color);
        push_subtitle_color(&mut parts, "描边颜色", &a.subtitle_outline_color);
        push_subtitle_color(&mut parts, "背景颜色", &a.subtitle_background_color);
        if a.subtitle_alignment.as_i32() != 0 {
            parts.push(format!(
                "对齐方位：{}",
                enum_name(a.subtitle_alignment.as_3fui_name())
            ));
        }
        if !a.subtitle_margin_vertical.is_empty() {
            parts.push(format!("垂直边距：{}", a.subtitle_margin_vertical));
        }
        if !a.subtitle_margin_left.is_empty() {
            parts.push(format!("左边距：{}", a.subtitle_margin_left));
        }
        if !a.subtitle_margin_right.is_empty() {
            parts.push(format!("右边距：{}", a.subtitle_margin_right));
        }
        if !a.subtitle_spacing.is_empty() {
            parts.push(format!("字距：{}", a.subtitle_spacing));
        }
        if !a.subtitle_line_spacing.is_empty() {
            parts.push(format!("行距：{}", a.subtitle_line_spacing));
        }
        if !a.subtitle_extra_style.is_empty() {
            parts.push(format!("补充样式：{}", a.subtitle_extra_style));
        }
        if !a.subtitle_custom_filter.is_empty() {
            parts.push(format!("自己写滤镜：{}", a.subtitle_custom_filter));
        }
        if !parts.is_empty() {
            b.push(format!("烧录字幕：{}", parts.join("；")));
        }
        if builtin_subtitle_missing_source(a) {
            b.push("警告：烧录字幕未指定可用字幕来源；内置 subtitles/ass 滤镜不会写入命令");
        }
    }

    // ---- 质量 / 码率 ----
    if a.video_quality_control_mode.as_i32() != 0 {
        b.push(format!(
            "质量/比特率控制方法：{}",
            format_quality_mode(a.video_quality_control_mode)
        ));
    }
    if a.video_quality_control_mode.as_i32() == 6 && global_quality_set(a) {
        b.push("警告：二次编码不兼容 CRF/CQ/QP/global_quality 等全局质量参数；实际命令会忽略这些参数，请使用基础码率",
        );
    }
    if a.video_quality_control_mode.as_i32() == 6 && a.video_bitrate_base.trim().is_empty() {
        b.push("警告：二次编码需要填写基础码率；未填写时会按普通单次编码生成命令");
    }
    if a.video_quality_control_mode.as_i32() == 6 && two_pass_obviously_incompatible(a) {
        b.push(
            "警告：二次编码需要实际重编码视频流；复制流、禁用视频或图片编码不会生成二次编码命令",
        );
    }
    if !a.video_quality_param_name.trim().is_empty() {
        let name = a.video_quality_param_name.trim_start_matches('-');
        if !a.video_quality_value.trim().is_empty() {
            b.push(format!("质量控制参数：{name} = {}", a.video_quality_value));
        } else {
            b.push(format!("警告：质量控制参数 {name} 未填写值"));
        }
    } else if !a.video_quality_value.trim().is_empty() {
        b.push(format!("质量控制值：{}", a.video_quality_value));
    }
    b.push(format!("基础码率：{}", a.video_bitrate_base));
    b.push(format!("最低码率：{}", a.video_bitrate_min));
    b.push(format!("最高码率：{}", a.video_bitrate_max));
    b.push(format!("缓冲区大小：{}", a.video_bitrate_buffer));
    b.push(format!("进阶质量控制：{}", a.video_quality_advanced_params));

    // ---- 色彩管理 ----
    b.push(format!("像素格式：{}", a.color_pixel_format));
    b.push(format!(
        "预先转换像素格式：{}",
        a.color_pixel_format_preconvert
    ));
    b.push(format!("色彩转换滤镜：{}", a.color_filter_choice));
    b.push(format!("矩阵系数 & 颜色格式：{}", a.color_matrix));
    b.push(format!("色域：{}", a.color_primaries));
    b.push(format!("传输特性：{}", a.color_transfer));
    b.push(format!("色彩范围：{}", a.color_range));
    b.push(format!("色调映射算法：{}", a.color_tonemap_algorithm));
    b.push(format!("色彩管理处理方式：{}", a.color_process_mode));
    for (enabled, label, value) in [
        (
            a.color_adjust_brightness_enabled,
            "亮度调整",
            &a.color_brightness,
        ),
        (
            a.color_adjust_contrast_enabled,
            "对比度调整",
            &a.color_contrast,
        ),
        (
            a.color_adjust_saturation_enabled,
            "饱和度调整",
            &a.color_saturation,
        ),
        (a.color_adjust_gamma_enabled, "伽马调整", &a.color_gamma),
    ] {
        if enabled {
            b.push(format!(
                "{label}：{}",
                if value.is_empty() {
                    "已启用"
                } else {
                    value.as_str()
                }
            ));
        }
    }

    // ---- 音频 ----
    b.set_category(OverviewCategory::Audio);
    b.push(format!(
        "音频编码器：{}",
        audio_encoder_display_name(&a.audio_encoder_id)
    ));
    b.push(format!("音频比特率：{}", a.audio_bitrate));
    push_audio_quality(
        &mut b,
        "音频质量控制",
        &a.audio_quality_param_name,
        &a.audio_quality_value,
    );
    push_audio_quality(
        &mut b,
        "音频质量控制 2",
        &a.audio_quality_param_name2,
        &a.audio_quality_value2,
    );
    b.push(format!("声道布局：{}", a.audio_channels));
    b.push(format!("音频位深度：{}", a.audio_bit_depth));
    b.push(format!("采样率：{}", a.audio_sample_rate));
    if a.loudnorm_target_enabled {
        b.push(format!(
            "响度标准化目标：{}",
            if a.loudnorm_target.is_empty() {
                "已启用"
            } else {
                a.loudnorm_target.as_str()
            }
        ));
    }
    if a.loudnorm_range_enabled {
        b.push(format!(
            "响度动态范围：{}",
            if a.loudnorm_range.is_empty() {
                "已启用"
            } else {
                a.loudnorm_range.as_str()
            }
        ));
    }
    if a.loudnorm_peak_enabled {
        b.push(format!(
            "响度峰值电平：{}",
            if a.loudnorm_peak.is_empty() {
                "已启用"
            } else {
                a.loudnorm_peak.as_str()
            }
        ));
    }
    b.set_category(OverviewCategory::Other);
    push_copy_stream_warnings(&mut b, a);
    push_cuda_warnings(&mut b, a);
    push_av_container_warnings(&mut b, a);

    // ---- 剪辑 ----
    if a.clip_method.as_i32() != 0 {
        b.push(format!(
            "剪辑区间方法：{}",
            format_edit_method(a.clip_method)
        ));
    }
    if a.clip_method.as_i32() == 0 && (!a.clip_start.is_empty() || !a.clip_end.is_empty()) {
        b.push("警告：指定了剪辑范围却没有指定剪辑方法，不会进行剪辑");
    }
    b.push(format!("剪辑入点：{}", a.clip_start));
    b.push(format!("剪辑出点：{}", a.clip_end));
    if !a.clip_decode_seconds.trim().is_empty() {
        b.push(format!(
            "快速响应的精剪向前解码：{} 秒",
            a.clip_decode_seconds
        ));
    }

    // ---- 自定义参数 ----
    b.push(format!("自定义开头参数：{}", a.custom_leading_params));
    b.push(format!("自定义之前参数：{}", a.custom_before_input_params));
    b.push_with_category(
        format!("自定义视频滤镜：{}", a.custom_video_filters),
        OverviewCategory::Video,
    );
    b.push_with_category(
        format!("自定义音频滤镜：{}", a.custom_audio_filters),
        OverviewCategory::Audio,
    );
    b.push_with_category(
        format!("自定义视频参数：{}", a.custom_video_params),
        OverviewCategory::Video,
    );
    b.push_with_category(
        format!("自定义音频参数：{}", a.custom_audio_params),
        OverviewCategory::Audio,
    );
    b.push(format!("自定义之后参数：{}", a.custom_after_params));
    b.push(format!("自定义最后参数：{}", a.custom_trailing_params));

    // ---- 流控制 ----
    if !a.stream_video_map.is_empty() {
        b.push_with_category(
            format!(
                "应用视频参数到流：{}",
                format_string_array(&a.stream_video_map)
            ),
            OverviewCategory::Video,
        );
    }
    if a.stream_keep_other_video {
        b.push_with_category("保留其他视频流：已启用", OverviewCategory::Video);
    }
    if !a.stream_audio_map.is_empty() {
        b.push_with_category(
            format!(
                "应用音频参数到流：{}",
                format_string_array(&a.stream_audio_map)
            ),
            OverviewCategory::Audio,
        );
    }
    if a.stream_keep_other_audio {
        b.push_with_category("保留其他音频流：已启用", OverviewCategory::Audio);
    }
    if !a.stream_subtitle_map.is_empty() {
        b.push(format!(
            "使用这些文件的这些字幕：{}",
            format_string_array(&a.stream_subtitle_map)
        ));
        if a.stream_subtitle_operation.as_i32() != 0 {
            b.push(format!(
                "字幕操作：{}",
                format_subtitle_operation(a.stream_subtitle_operation)
            ));
        }
    }
    if a.stream_keep_other_subtitle {
        b.push("保留其他字幕流：已启用");
    }
    if a.stream_auto_mux_srt {
        b.push("自动混流同名 SRT 字幕文件：已启用");
    }
    if a.stream_auto_mux_ass {
        b.push("自动混流同名 ASS 字幕文件：已启用");
    }
    if a.stream_auto_mux_ssa {
        b.push("自动混流同名 SSA 字幕文件：已启用");
    }
    if a.stream_auto_mux_to_movtext {
        b.push("自动混流的字幕转码：mov_text");
    }
    push_subtitle_container_warnings(&mut b, a);
    if a.metadata_option.as_i32() != 0 {
        b.push(format!(
            "元数据选项：{}",
            format_metadata_option(a.metadata_option)
        ));
    }
    if a.chapter_option.as_i32() != 0 {
        b.push(format!(
            "章节选项：{}",
            format_chapter_option(a.chapter_option)
        ));
    }
    if a.attachment_option.as_i32() != 0 {
        b.push(format!(
            "附件选项：{}",
            format_attachment_option(a.attachment_option)
        ));
    }

    // ---- 元数据 / 章节 / 附件 ----
    let metadata_text = format_metadata_items(a);
    if !metadata_text.is_empty() {
        b.push(format!("写入元数据：{metadata_text}"));
    }
    if a.chapter_source.as_i32() != 0 {
        b.push(format!(
            "章节来源：{}",
            enum_name(a.chapter_source.as_3fui_name())
        ));
    }
    b.push(format!("章节文件：{}", a.chapter_file_path));
    let attachment_text = format_attachment_items(a);
    if !attachment_text.is_empty() {
        b.push(format!("写入附件：{attachment_text}"));
    }
    push_attachment_container_warnings(&mut b, a);

    // ---- 滤镜排序 ----
    let mut index = 1;
    for item in &a.filter_order {
        if !item.is_custom && item.filter_identifier == FilterIdentifier::Unset {
            continue;
        }
        // 3FUI：显示名称非空时原样使用（不替换下划线）；否则格式化枚举名。
        let name = if !item.display_name.is_empty() {
            item.display_name.clone()
        } else {
            enum_name(item.filter_identifier.as_3fui_name())
        };
        let fragment = build_filter_item(a, item, INPUT_PLACEHOLDER, OUTPUT_PLACEHOLDER, true)
            .unwrap_or_default();
        let stream_type = if item.target_stream_type == FilterStreamType::Unset {
            String::new()
        } else {
            format!(" [{}]", enum_name(item.target_stream_type.as_3fui_name()))
        };
        let category = match item.target_stream_type {
            FilterStreamType::Video => OverviewCategory::Video,
            FilterStreamType::Audio => OverviewCategory::Audio,
            FilterStreamType::Unset | FilterStreamType::Unknown(_) => OverviewCategory::Other,
        };
        b.push_with_category(
            format!("滤镜排序 {index}：{name}{stream_type} {fragment}"),
            category,
        );
        index += 1;
    }

    b.finish()
}

/// 生成命令行模板（`ffmpeg`/`ffprobe` 进程名 + 多阶段空行分隔）。
///
/// - `input_placeholder`：输入占位符（空 = `<输入文件>`）；
/// - `output_placeholder`：输出占位符（空 = `<输出文件>`）；
/// - `duration_placeholder`：媒体总时长占位符；可解析为数字时按已知时长直接生成完整命令，
///   否则按「时长未知」生成（掐头去尾/剔除中间会插入 FFprobe 获取时长阶段）。
///
/// 无阶段时返回空串（3FUI `生成命令行展示文本`）。
pub fn render_command_template(
    preset: &PresetV6,
    input_placeholder: &str,
    output_placeholder: &str,
    duration_placeholder: &str,
) -> String {
    render_command_template_with_programs(
        preset,
        input_placeholder,
        output_placeholder,
        duration_placeholder,
        "ffmpeg",
        "ffprobe",
    )
}

/// 同 [`render_command_template`]，但使用设置中的 ffmpeg/ffprobe 进程文件名。
///
/// 3FUI `预设命令行核心_v6.vb:71-87`：空名回退 `ffmpeg`；含空白时整体加引号
/// （已用双引号包住的名字保持原样）。
pub fn render_command_template_with_programs(
    preset: &PresetV6,
    input_placeholder: &str,
    output_placeholder: &str,
    duration_placeholder: &str,
    ffmpeg_program: &str,
    ffprobe_program: &str,
) -> String {
    let input = placeholder_or(input_placeholder, "<输入文件>");
    let output = placeholder_or(output_placeholder, "<输出文件>");
    let duration = duration_placeholder.trim().parse::<f64>().ok();
    let plan = generate_preview_plan(preset, Path::new(&input), Path::new(&output), duration, "");
    let text = display_plan(
        &plan,
        &format_process_name(ffmpeg_program),
        &format_process_name(ffprobe_program),
    );
    if text.trim().is_empty() {
        String::new()
    } else {
        text
    }
}

/// 参数总览的纯文本形式（UI 复制按钮用，行间 `\n`）。
pub fn overview_text(lines: &[OverviewLine]) -> String {
    lines
        .iter()
        .map(|line| line.text.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// 供队列/查看参数使用：逐行总览 + 空文档回退文本“未设置参数”。
pub fn render_overview_document(preset: &PresetV6, dry_run: bool) -> OverviewDocument {
    OverviewDocument::from_lines(render_overview(preset, dry_run), "未设置参数")
}

/// 生成期警告判定：只认四个前缀（`警告：` 与三个特定缺省提示）。
///
/// 仅用于总览生成器与测试；UI 必须消费 [`OverviewLine::warning`]，不得用文本猜测着色。
pub fn is_overview_warning_line(line: &str) -> bool {
    line.starts_with("警告：")
        || line.starts_with("没有指定 AviSynth 模板")
        || line.starts_with("没有指定 VapourSynth 模板")
        || line.starts_with("必须指定解码硬件的参数")
}

// ---------------------------------------------------------------------------
// 行格式化（对应 `预设面板总览_兼容性_v6.vb`）
// ---------------------------------------------------------------------------

/// 将 CRLF/CR 归一化为 `\n`（与上游 `ReplaceLineEndings` 一致）。
fn normalize_line_endings(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// 首行首个全角冒号（含冒号）之前的 UTF-8 字节长度；无冒号为 0。
fn label_len_of(text: &str) -> usize {
    let first_line = text.split(['\r', '\n']).next().unwrap_or("");
    first_line
        .find('：')
        .map_or(0, |index| index + '：'.len_utf8())
}

/// `格式化枚举名称`：成员名中的下划线替换为空格。
fn enum_name(name: &str) -> String {
    name.replace('_', " ")
}

fn format_quality_mode(mode: QualityControlMode) -> String {
    match mode.normalized() {
        QualityControlMode::Crf => "CRF".to_owned(),
        QualityControlMode::Vbr => "VBR".to_owned(),
        QualityControlMode::Cqp => "CQP".to_owned(),
        QualityControlMode::Cbr => "CBR".to_owned(),
        QualityControlMode::Tpe => "TPE".to_owned(),
        _ => String::new(),
    }
}

fn format_edit_method(method: EditMethod) -> String {
    match method {
        EditMethod::Rough => "粗剪 (立即响应)".to_owned(),
        EditMethod::PreciseFromStart => "精剪 (从头解码)".to_owned(),
        EditMethod::PreciseSeek => "精剪 (快速响应)".to_owned(),
        EditMethod::TrimFilter => "Trim 滤镜".to_owned(),
        EditMethod::CutBothEnds => "掐头去尾".to_owned(),
        EditMethod::RemoveMiddle => "剔除中间".to_owned(),
        _ => String::new(),
    }
}

fn format_subtitle_operation(operation: SubtitleOperation) -> String {
    match operation {
        SubtitleOperation::Copy => "复制流".to_owned(),
        SubtitleOperation::ToMovText => "转为 mov_text 编码".to_owned(),
        SubtitleOperation::ToSrt => "转为 srt 编码".to_owned(),
        SubtitleOperation::ToAss => "转为 ass 编码".to_owned(),
        SubtitleOperation::ToSsa => "转为 ssa 编码".to_owned(),
        _ => enum_name(operation.as_3fui_name()),
    }
}

fn format_metadata_option(option: MetadataOption) -> String {
    match option {
        MetadataOption::Keep => "保留元数据".to_owned(),
        MetadataOption::Clear => "清除元数据".to_owned(),
        MetadataOption::KeepMore => "保留更多元数据".to_owned(),
        _ => enum_name(option.as_3fui_name()),
    }
}

fn format_chapter_option(option: ChapterOption) -> String {
    match option {
        ChapterOption::Keep => "保留章节".to_owned(),
        ChapterOption::Clear => "清除章节".to_owned(),
        _ => enum_name(option.as_3fui_name()),
    }
}

fn format_attachment_option(option: AttachmentOption) -> String {
    match option {
        AttachmentOption::Keep => "保留附件".to_owned(),
        AttachmentOption::Clear => "清除附件".to_owned(),
        _ => enum_name(option.as_3fui_name()),
    }
}

fn audio_encoder_display_name(private_id: &str) -> String {
    let text = private_id.trim();
    if text.is_empty() {
        return String::new();
    }
    if let Some(audio) = find_audio_encoder(text)
        && !audio.display_name.is_empty()
    {
        return audio.display_name.clone();
    }
    text.to_owned()
}

fn push_audio_quality(b: &mut OverviewBuilder, title: &str, param_name: &str, param_value: &str) {
    if !param_name.trim().is_empty() {
        let value = if param_value.is_empty() {
            "（未填写值）".to_owned()
        } else {
            format!("={param_value}")
        };
        b.push(format!("{title}：{param_name}{value}"));
    } else if !param_value.trim().is_empty() {
        b.push(format!("{}：{}", title.replace("控制", "值"), param_value));
    }
}

fn push_subtitle_color(parts: &mut Vec<String>, name: &str, color: &crate::preset::SubtitleColor) {
    if !subtitle_color_is_set(color) {
        return;
    }
    parts.push(format!(
        "{name}：&H{:02X}{:02X}{:02X}{:02X}",
        color.a, color.b, color.g, color.r
    ));
}

fn any_set(values: &[&String]) -> bool {
    values.iter().any(|value| !value.trim().is_empty())
}

fn join_named(delimiter: &str, values: &[(&str, &String)]) -> String {
    values
        .iter()
        .filter(|(_, value)| !value.trim().is_empty())
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join(delimiter)
}

fn sr_panel_configured(panel: &crate::preset::SrPanel) -> bool {
    any_set(&[
        &panel.target_width,
        &panel.target_height,
        &panel.upscale_algorithm,
        &panel.downscale_algorithm,
        &panel.antiringing_strength,
        &panel.shader_path,
    ])
}

/// `格式化超分单片`：空值跳过，`；` 连接。
fn format_sr_panel(panel: &crate::preset::SrPanel) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !panel.target_width.is_empty() {
        parts.push(format!("目标宽度：{}", panel.target_width));
    }
    if !panel.target_height.is_empty() {
        parts.push(format!("目标高度：{}", panel.target_height));
    }
    if !panel.upscale_algorithm.is_empty() {
        parts.push(format!("上采样算法：{}", panel.upscale_algorithm));
    }
    if !panel.downscale_algorithm.is_empty() {
        parts.push(format!("下采样算法：{}", panel.downscale_algorithm));
    }
    if !panel.antiringing_strength.is_empty() {
        parts.push(format!("抗振铃强度：{}", panel.antiringing_strength));
    }
    if !panel.shader_path.is_empty() {
        parts.push(format!("着色器：{}", panel.shader_path));
    }
    parts.join("；")
}

/// 插帧选项显示文本（3FUI `插帧模式显示文本` 等）：先按显示文本/参数值归一，
/// 再返回显示文本；未识别时原样返回归一值。
fn interp_display(value: &str, options: &[(&str, &str)]) -> String {
    let text = value.trim();
    if text.is_empty() {
        return String::new();
    }
    let mut normalized = text.to_owned();
    for (display, raw) in options {
        if text == *display || text.eq_ignore_ascii_case(raw) {
            normalized = (*raw).to_owned();
            break;
        }
    }
    for (display, raw) in options {
        if normalized.eq_ignore_ascii_case(raw) {
            return (*display).to_owned();
        }
    }
    normalized
}

/// `格式化字符串数组`：逐项 trim、丢空、`,` 连接。
fn format_string_array(values: &[String]) -> String {
    values
        .iter()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

fn format_metadata_items(preset: &PresetV6) -> String {
    let mut parts: Vec<String> = Vec::new();
    for item in &preset.metadata_items {
        if item.field_name.trim().is_empty() && item.value.trim().is_empty() {
            continue;
        }
        if item.field_name.trim().is_empty() {
            parts.push(item.value.clone());
        } else if item.value.trim().is_empty() {
            parts.push(item.field_name.clone());
        } else {
            parts.push(format!("{}={}", item.field_name, item.value));
        }
    }
    parts.join("；")
}

fn format_attachment_items(preset: &PresetV6) -> String {
    let mut parts: Vec<String> = Vec::new();
    for item in &preset.attachment_items {
        if item.attachment_type == AttachmentType::NotSelected && item.file_path.trim().is_empty() {
            continue;
        }
        let kind = if item.attachment_type == AttachmentType::NotSelected {
            String::new()
        } else {
            enum_name(item.attachment_type.as_3fui_name())
        };
        if !kind.is_empty() && !item.file_path.is_empty() {
            parts.push(format!("{kind}：{}", item.file_path));
        } else if !kind.is_empty() {
            parts.push(kind);
        } else {
            parts.push(item.file_path.clone());
        }
    }
    parts.join("；")
}

fn global_quality_set(preset: &PresetV6) -> bool {
    !preset.video_quality_param_name.trim().is_empty()
        || !preset.video_quality_value.trim().is_empty()
}

fn two_pass_obviously_incompatible(preset: &PresetV6) -> bool {
    if preset.video_encoder_type.as_i32() == 2 {
        return true;
    }
    let encoder = find_video_encoder(&preset.video_encoder_codec);
    let data = encoder.data();
    data.is_copy || data.is_disabled
}

/// `内置烧字幕缺少必要来源设置`（3FUI `预设区段_画面效果字幕_v6.vb:177-189`）。
fn builtin_subtitle_missing_source(preset: &PresetV6) -> bool {
    if !preset.subtitle_custom_filter.trim().is_empty() {
        return false;
    }
    if preset.subtitle_burn_filter.as_i32() == 0 {
        return false;
    }
    match preset.subtitle_source {
        SubtitleSource::ExternalFile => false,
        SubtitleSource::EmbeddedStream => preset.subtitle_embedded_stream.trim().is_empty(),
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// 兼容性警告（`预设面板总览_兼容性_v6.vb`）
// ---------------------------------------------------------------------------

fn push_copy_stream_warnings(b: &mut OverviewBuilder, preset: &PresetV6) {
    let video = find_video_encoder(&preset.video_encoder_codec);
    let video = video.data();
    if video.is_copy && video_filter_parameters_set(preset) {
        b.push("警告：视频选择复制流但配置了视频滤镜；过滤后的流不能直接复制，命令会交给 FFmpeg 选择默认视频编码器",
        );
    }
    if video.is_copy && video_copy_skips_reencode_params(preset) {
        b.push("警告：视频选择复制流，编码预设、配置文件、像素格式、码率/质量、GPU 和线程等重编码参数不会写入命令",
        );
    }

    if let Some(audio) = find_audio_encoder(&preset.audio_encoder_id) {
        if audio.is_copy && audio_filter_parameters_set(preset) {
            b.push("警告：音频选择复制流但配置了音频滤镜；过滤后的流不能直接复制，命令会交给 FFmpeg 选择默认音频编码器",
            );
        }
        if audio.is_copy && audio_copy_skips_reencode_params(preset) {
            b.push("警告：音频选择复制流，音频比特率、质量参数、位深度和采样率不会写入命令");
        }
    }
}

fn push_cuda_warnings(b: &mut OverviewBuilder, preset: &PresetV6) {
    let filters = cuda_video_filter_names(preset);
    if filters.is_empty() {
        return;
    }
    b.push(format!(
            "警告：已选择 CUDA 滤镜（{}），请确保输入视频帧位于 CUDA 硬件帧域；与普通 CPU 滤镜混用时需要自行处理 hwupload_cuda/hwdownload/format",
            filters.join("、")
        ),
    );
    if !cuda_hardware_input_configured(preset) {
        b.push("警告：当前未设置 -hwaccel_output_format cuda，也没有在自定义视频滤镜中显式使用 hwupload_cuda，CUDA 滤镜可能因输入不是 CUDA 硬件帧而失败",
        );
    }
}

fn cuda_video_filter_names(preset: &PresetV6) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    if preset.video_denoise_method == crate::preset::DenoiseMethod::BilateralCuda {
        push_unique_filter_name(&mut names, "bilateral_cuda");
    }
    match preset.video_scan_method {
        crate::preset::ScanMethod::YadifCudaAuto => {
            push_unique_filter_name(&mut names, "yadif_cuda")
        }
        crate::preset::ScanMethod::BwdifCudaAuto => {
            push_unique_filter_name(&mut names, "bwdif_cuda")
        }
        _ => {}
    }
    for filter_text in video_filter_texts(preset) {
        for name in ["bilateral_cuda", "yadif_cuda", "bwdif_cuda"] {
            if filter_text.to_lowercase().contains(name) {
                push_unique_filter_name(&mut names, name);
            }
        }
    }
    names
}

fn push_unique_filter_name(names: &mut Vec<String>, name: &str) {
    if !names
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(name))
    {
        names.push(name.to_owned());
    }
}

fn cuda_hardware_input_configured(preset: &PresetV6) -> bool {
    if preset
        .decode_data_format
        .trim()
        .eq_ignore_ascii_case("cuda")
    {
        return true;
    }
    video_filter_texts(preset)
        .iter()
        .any(|text| text.to_lowercase().contains("hwupload_cuda"))
}

fn video_filter_texts(preset: &PresetV6) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    if !preset.custom_video_filters.trim().is_empty() {
        result.push(preset.custom_video_filters.clone());
    }
    for item in &preset.filter_order {
        if item.target_stream_type != FilterStreamType::Video {
            continue;
        }
        if !item.custom_filter_content.trim().is_empty() {
            result.push(item.custom_filter_content.clone());
        }
    }
    result
}

fn video_filter_parameters_set(preset: &PresetV6) -> bool {
    !preset.video_resolution.trim().is_empty()
        || !preset.video_resolution_auto_width.trim().is_empty()
        || !preset.video_resolution_auto_height.trim().is_empty()
        || !preset.video_resolution_crop_params.trim().is_empty()
        || mpdecimate_set(preset)
        || !preset.video_interp_target_fps.trim().is_empty()
        || !preset.video_nv_fruc_target_fps.trim().is_empty()
        || !preset.video_tmix_frames.trim().is_empty()
        || sr_panel_configured(&preset.video_sr_direct_panel)
        || !preset.video_sr_strategy_group.is_empty()
        || preset.video_denoise_method.as_i32() != 0
        || preset.video_sharpen_method.as_i32() != 0
        || preset.video_film_grain_method.as_i32() != 0
        || preset.video_deband_method.as_i32() != 0
        || preset.video_scan_method.as_i32() != 0
        || preset.video_flip_rotation.as_i32() != 0
        || preset.video_flip_mirror.as_i32() != 0
        || crate::command::filters::build_builtin_filter(
            preset,
            FilterIdentifier::SubtitleBurn,
            INPUT_PLACEHOLDER,
            OUTPUT_PLACEHOLDER,
            true,
        )
        .is_some()
        || !preset.color_pixel_format_preconvert.trim().is_empty()
        || crate::command::filters::build_builtin_filter(
            preset,
            FilterIdentifier::ColorConvert,
            INPUT_PLACEHOLDER,
            OUTPUT_PLACEHOLDER,
            true,
        )
        .is_some()
        || preset.color_adjust_brightness_enabled
        || preset.color_adjust_contrast_enabled
        || preset.color_adjust_saturation_enabled
        || preset.color_adjust_gamma_enabled
        || preset.filter_order.iter().any(|item| {
            item.target_stream_type == FilterStreamType::Video
                && !item.custom_filter_content.trim().is_empty()
        })
}

fn mpdecimate_set(preset: &PresetV6) -> bool {
    any_set(&[
        &preset.video_mpdecimate_max,
        &preset.video_mpdecimate_keep,
        &preset.video_mpdecimate_hi,
        &preset.video_mpdecimate_lo,
        &preset.video_mpdecimate_frac,
    ])
}

fn video_copy_skips_reencode_params(preset: &PresetV6) -> bool {
    !preset.video_encoder_preset.trim().is_empty()
        || !preset.video_encoder_profile.trim().is_empty()
        || !preset.video_encoder_tune.trim().is_empty()
        || !preset.video_encoder_image_quality.trim().is_empty()
        || !preset.color_pixel_format.trim().is_empty()
        || !preset.video_encoder_gpu.trim().is_empty()
        || !preset.video_encoder_threads.trim().is_empty()
        || preset.video_quality_control_mode.as_i32() != 0
        || !preset.video_bitrate_base.trim().is_empty()
        || !preset.video_bitrate_min.trim().is_empty()
        || !preset.video_bitrate_max.trim().is_empty()
        || !preset.video_bitrate_buffer.trim().is_empty()
        || global_quality_set(preset)
        || !preset.video_quality_advanced_params.trim().is_empty()
}

fn audio_filter_parameters_set(preset: &PresetV6) -> bool {
    preset.loudnorm_target_enabled
        || preset.loudnorm_range_enabled
        || preset.loudnorm_peak_enabled
        || !preset.audio_channels.trim().is_empty()
        || preset.filter_order.iter().any(|item| {
            item.target_stream_type == FilterStreamType::Audio
                && !item.custom_filter_content.trim().is_empty()
        })
}

fn audio_copy_skips_reencode_params(preset: &PresetV6) -> bool {
    !preset.audio_bitrate.trim().is_empty()
        || !preset.audio_quality_param_name.trim().is_empty()
        || !preset.audio_quality_value.trim().is_empty()
        || !preset.audio_quality_param_name2.trim().is_empty()
        || !preset.audio_quality_value2.trim().is_empty()
        || !preset.audio_bit_depth.trim().is_empty()
        || !preset.audio_sample_rate.trim().is_empty()
}

fn push_av_container_warnings(b: &mut OverviewBuilder, preset: &PresetV6) {
    let ext = normalize_extension(&preset.output_container);
    if ext != "webm" {
        return;
    }
    let caps = capabilities(&ext);
    let video = find_video_encoder(&preset.video_encoder_codec);
    let video = video.data();
    if !video.is_disabled {
        if video.is_copy {
            b.push(
                "警告：WebM 复制视频流要求源视频本身为 VP8、VP9 或 AV1，否则 FFmpeg 可能封装失败",
            );
        } else if !video.command_name.is_empty() && !caps.video_encoder_allowed(&video.command_name)
        {
            b.push(format!(
                "警告：WebM 不支持视频编码器 {}，请选择 VP8、VP9 或 AV1 编码",
                first_command_word(&video.command_name)
            ));
        }
    }
    if let Some(audio) = find_audio_encoder(&preset.audio_encoder_id)
        && !audio.is_disabled
    {
        if audio.is_copy {
            b.push(
                "警告：WebM 复制音频流要求源音频本身为 Opus 或 Vorbis，否则 FFmpeg 可能封装失败",
            );
        } else if !audio.command_name.is_empty() && !caps.audio_encoder_allowed(&audio.command_name)
        {
            b.push(format!(
                "警告：WebM 不支持音频编码器 {}，请选择 Opus 或 Vorbis 编码",
                first_command_word(&audio.command_name)
            ));
        }
    }
}

fn first_command_word(value: &str) -> String {
    value.split_whitespace().next().unwrap_or("").to_lowercase()
}

fn push_subtitle_container_warnings(b: &mut OverviewBuilder, preset: &PresetV6) {
    if preset.output_container.trim().is_empty() {
        return;
    }
    let ext = normalize_extension(&preset.output_container);
    let caps = capabilities(&ext);
    let mov_text = caps.subtitle_codec == crate::encoder::SubtitleCodecPolicy::MovText;
    let webvtt = caps.subtitle_codec == crate::encoder::SubtitleCodecPolicy::WebVtt;
    let auto_mux =
        preset.stream_auto_mux_srt || preset.stream_auto_mux_ass || preset.stream_auto_mux_ssa;
    if auto_mux {
        if mov_text && !preset.stream_auto_mux_to_movtext {
            b.push("提示：当前输出容器使用 mov_text 字幕，自动混流字幕不会直接复制为 SRT/ASS/SSA");
        } else if webvtt {
            b.push("提示：当前输出容器使用 webvtt 字幕，自动混流字幕会转为 webvtt");
        } else if preset.stream_auto_mux_to_movtext && !mov_text {
            b.push("警告：当前输出容器不支持 mov_text，自动混流字幕不会按 mov_text 写入");
        }
    }

    let requested = subtitle_operation_codec(preset.stream_subtitle_operation);
    if requested == "copy" && (mov_text || webvtt) {
        b.push(format!(
            "警告：当前输出容器 {ext} 复制字幕要求源字幕本身已兼容容器，否则 FFmpeg 可能封装失败"
        ));
    } else if !requested.is_empty() && requested != "copy" {
        let actual = compatible_subtitle_codec(&ext, requested, false);
        if actual != requested {
            b.push(format!(
                "警告：当前输出容器 {ext} 不支持 {requested} 字幕，指定字幕操作会改用 {actual}"
            ));
        }
    }
}

fn push_attachment_container_warnings(b: &mut OverviewBuilder, preset: &PresetV6) {
    if preset.output_container.trim().is_empty() {
        return;
    }
    let ext = normalize_extension(&preset.output_container);
    let caps = capabilities(&ext);
    let has_regular_attachment = preset.attachment_items.iter().any(attachment_is_regular);
    let has_mp4_cover = preset.attachment_items.iter().any(|item| {
        item.attachment_type == AttachmentType::Mp4Cover && !item.file_path.trim().is_empty()
    });
    if preset.attachment_option == AttachmentOption::Keep && !caps.attachments {
        b.push("警告：当前输出容器不支持常规附件，保留附件不会写入命令");
    }
    if has_mp4_cover && !caps.attached_pic {
        b.push("警告：当前输出容器不支持 attached_pic 封面图，已配置的 MP4 封面图会被跳过");
    }
    if preset.stream_keep_other_video && has_mp4_cover {
        b.push("警告：保留其他视频流时无法静态确定 attached_pic 封面图的输出流序号，已配置的 MP4 封面图会被跳过",
        );
    }
    if has_regular_attachment && !caps.attachments {
        b.push("警告：当前输出容器不支持 -attach 附件，已配置的图片、字体或文档附件会被跳过");
    }
}

fn attachment_is_regular(item: &crate::preset::AttachmentItem) -> bool {
    if item.file_path.trim().is_empty() {
        return false;
    }
    matches!(
        item.attachment_type,
        AttachmentType::MkvCover
            | AttachmentType::Image
            | AttachmentType::FontFile
            | AttachmentType::TextFile
    )
}

fn placeholder_or(value: &str, fallback: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// 3FUI `格式化命令行进程名`：trim；空 → `ffmpeg`；含空白且未加引号 → 加双引号。
fn format_process_name(value: &str) -> String {
    let mut name = value.trim().to_owned();
    if name.is_empty() {
        name = "ffmpeg".to_owned();
    }
    if name.chars().any(char::is_whitespace) && !(name.starts_with('"') && name.ends_with('"')) {
        return crate::command::args::quote_windows(&name);
    }
    name
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;
    use crate::preset::{
        AttachmentItem, AutoNamingOption, ChapterSource, FilterOrderItem, MetadataItem,
        OutputFileParamUsage, SubtitleBurnFilter, SubtitleOperation, SubtitleSource,
    };

    fn base() -> PresetV6 {
        let mut preset = PresetV6::default();
        preset.output_container = ".mkv".to_owned();
        preset.video_encoder_codec = "libx264".to_owned();
        preset
    }

    fn texts(lines: &[OverviewLine]) -> Vec<&str> {
        lines.iter().map(|line| line.text.as_str()).collect()
    }

    #[test]
    fn empty_preset_only_reports_missing_container() {
        let preset = PresetV6::default();
        let lines = render_overview(&preset, true);
        assert_eq!(
            texts(&lines),
            vec!["警告：没有指定输出后缀/输出容器，常规输出文件无法生成正确扩展名"]
        );
        assert!(lines[0].warning);
    }

    #[test]
    fn empty_colon_lines_are_suppressed_and_no_invented_text() {
        let mut preset = PresetV6::default();
        preset.output_container = ".mkv".to_owned();
        // 空的开头/替代/结尾文本行以 `：` 结尾 → 不输出。
        let lines = render_overview(&preset, true);
        assert!(
            !lines
                .iter()
                .any(|line| line.text.contains("输出文件开头文本"))
        );
        // 完全自己写以外不应出现自造的危险提示。
        assert!(!lines.iter().any(|line| line.text.contains("【危险】")));
        assert!(
            !lines
                .iter()
                .any(|line| line.text.contains("没有选择视频编码器"))
        );
    }

    #[test]
    fn full_custom_command_short_circuits_with_3fui_text() {
        let mut preset = PresetV6::default();
        preset.custom_full_command = "-i in.mp4 out.mkv".to_owned();
        let lines = render_overview(&preset, true);
        assert_eq!(
            texts(&lines),
            vec![
                "正在使用完全自己写参数模式，其他参数均不会生效",
                "完全自己写参数：-i in.mp4 out.mkv",
            ]
        );
        assert!(lines.iter().all(|line| !line.warning));
    }

    #[test]
    fn output_settings_lines_match_3fui() {
        let mut preset = base();
        preset.output_mp4_faststart = true;
        preset.output_container = ".MP4".to_owned();
        preset.auto_naming_option = AutoNamingOption::AppendIncrementNumber;
        preset.naming_prefix_text = "pre_".to_owned();
        preset.naming_keep_modification_time = true;
        preset.output_location = "/out".to_owned();
        preset.output_location_structure_root = "/root".to_owned();
        let lines = render_overview(&preset, true);
        let text = overview_text(&lines);
        assert!(text.contains("输出容器：.MP4"));
        assert!(text.contains("MP4 索引前置：将 moov 元数据移至文件头"));
        assert!(text.contains("自动命名方式：附加 递增数字"));
        assert!(text.contains("输出文件开头文本：pre_"));
        assert!(text.contains("输出命名：保留修改时间"));
        assert!(text.contains("输出位置：/out"));
        assert!(text.contains("保留子文件夹结构起始点：/root"));

        // 非 `.mp4`、丢弃输出、未勾选 → 无该行。
        preset.output_container = "mp4".to_owned();
        assert!(!overview_text(&render_overview(&preset, true)).contains("MP4 索引前置"));
        preset.output_container = ".mp4".to_owned();
        preset.output_file_param_usage = OutputFileParamUsage::DeclareDiscardOutput;
        assert!(!overview_text(&render_overview(&preset, true)).contains("MP4 索引前置"));
        preset.output_file_param_usage = OutputFileParamUsage::Normal;
        preset.output_mp4_faststart = false;
        assert!(!overview_text(&render_overview(&preset, true)).contains("MP4 索引前置"));
    }

    #[test]
    fn filter_order_lines_use_real_snippets() {
        let mut preset = base();
        preset.video_resolution = "1920:1080".to_owned();
        preset.filter_order.push(FilterOrderItem {
            display_name: "我的滤镜".to_owned(),
            is_custom: true,
            custom_filter_content: "eq=brightness=0.1".to_owned(),
            target_stream_type: FilterStreamType::Video,
            ..FilterOrderItem::default()
        });
        let lines = render_overview(&preset, true);
        let text = overview_text(&lines);
        // 3FUI `获取内置滤镜插入位置`：用户自定义项先于其后插入的内置项。
        assert!(
            text.contains("滤镜排序 1：我的滤镜 [视频] eq=brightness=0.1"),
            "{text}"
        );
        assert!(
            text.contains("滤镜排序 2：缩放 [视频] scale=1920:1080"),
            "{text}"
        );
        // 自定义滤镜内容为空时仍按 3FUI 输出（无自造危险行）。
        preset.filter_order[0].custom_filter_content.clear();
        let text = overview_text(&render_overview(&preset, true));
        assert!(text.contains("滤镜排序 1：我的滤镜 [视频]"));
        assert!(!text.contains("自定义滤镜内容为空"));
    }

    #[test]
    fn builtin_subtitle_preview_and_external_source_rule() {
        let mut preset = base();
        preset.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
        preset.subtitle_source = SubtitleSource::ExternalFile;
        let text = overview_text(&render_overview(&preset, true));
        // 外部字幕来源即使文件名/目录为空也视为已配置，总览使用真实构造器预览。
        assert!(text.contains("烧录字幕：滤镜：subtitles；字幕来源：外部字幕文件"));
        assert!(text.contains("subtitles=filename='<字幕文件 | 预览模式专用字符>'"));
        assert!(!text.contains("警告：烧录字幕未指定可用字幕来源"));

        // 内嵌流未填写 → 警告。
        preset.subtitle_source = SubtitleSource::EmbeddedStream;
        let text = overview_text(&render_overview(&preset, true));
        assert!(
            text.contains("警告：烧录字幕未指定可用字幕来源；内置 subtitles/ass 滤镜不会写入命令")
        );
    }

    #[test]
    fn subtitle_color_line_uses_five_condition_check() {
        let mut preset = base();
        preset.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
        preset.subtitle_source = SubtitleSource::EmbeddedStream;
        preset.subtitle_embedded_stream = "2".to_owned();
        // 已设置 = false，但 R 非 0 → 仍输出颜色行。
        preset.subtitle_primary_color.r = 255;
        let text = overview_text(&render_overview(&preset, true));
        assert!(text.contains("主要颜色：&HFF0000FF"), "{text}");

        // 默认颜色（未设置、A=255、RGB=0）不输出。
        preset.subtitle_primary_color = crate::preset::SubtitleColor::default();
        let text = overview_text(&render_overview(&preset, true));
        assert!(!text.contains("主要颜色："));
    }

    #[test]
    fn compatibility_warnings_match_3fui() {
        // WebM + libx264 → 编码器警告。
        let mut preset = PresetV6::default();
        preset.output_container = ".webm".to_owned();
        preset.video_encoder_codec = "libx264".to_owned();
        let text = overview_text(&render_overview(&preset, true));
        assert!(text.contains("警告：WebM 不支持视频编码器 libx264，请选择 VP8、VP9 或 AV1 编码"));

        // 复制流 + 滤镜 → 警告。
        let mut copy = base();
        copy.video_encoder_codec = "copy".to_owned();
        copy.video_resolution = "1280:720".to_owned();
        let text = overview_text(&render_overview(&copy, true));
        assert!(text.contains("警告：视频选择复制流但配置了视频滤镜"));

        // CUDA 滤镜未配置硬件帧输入 → 两条警告。
        let mut cuda = base();
        cuda.video_scan_method = crate::preset::ScanMethod::YadifCudaAuto;
        let text = overview_text(&render_overview(&cuda, true));
        assert!(text.contains("警告：已选择 CUDA 滤镜（yadif_cuda）"));
        assert!(text.contains("没有在自定义视频滤镜中显式使用 hwupload_cuda"));

        // 附件容器不支持 -attach（MP4 不支持常规附件）。
        let mut attachments = base();
        attachments.output_container = ".mp4".to_owned();
        attachments.attachment_items.push(AttachmentItem {
            attachment_type: AttachmentType::FontFile,
            file_path: "/tmp/font.ttf".to_owned(),
        });
        let text = overview_text(&render_overview(&attachments, true));
        assert!(text.contains("警告：当前输出容器不支持 -attach 附件"));

        // 字幕容器改写警告。
        let mut subtitles = PresetV6::default();
        subtitles.output_container = ".mp4".to_owned();
        subtitles.video_encoder_codec = "libx264".to_owned();
        subtitles.stream_subtitle_map = vec!["2".to_owned()];
        subtitles.stream_subtitle_operation = SubtitleOperation::ToSrt;
        let text = overview_text(&render_overview(&subtitles, true));
        assert!(text.contains("当前输出容器 mp4 不支持 srt 字幕，指定字幕操作会改用 mov_text"));
    }

    #[test]
    fn metadata_chapter_attachment_lines_match_3fui() {
        let mut preset = base();
        preset.metadata_items = vec![MetadataItem {
            field_name: "title".to_owned(),
            value: "演示".to_owned(),
        }];
        preset.chapter_source = ChapterSource::TextFile;
        preset.chapter_file_path = "/videos/ch.txt".to_owned();
        preset.attachment_items = vec![AttachmentItem {
            attachment_type: AttachmentType::MkvCover,
            file_path: "/videos/cover.jpg".to_owned(),
        }];
        let text = overview_text(&render_overview(&preset, true));
        assert!(text.contains("写入元数据：title=演示"));
        assert!(text.contains("章节来源：文本文档"));
        assert!(text.contains("章节文件：/videos/ch.txt"));
        assert!(text.contains("写入附件：MKV封面图：/videos/cover.jpg"));
    }

    #[test]
    fn command_template_contains_placeholders_and_stage_separator() {
        let mut preset = PresetV6::default();
        preset.output_container = ".mkv".to_owned();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.clip_method = crate::preset::EditMethod::CutBothEnds;
        preset.clip_start = "10".to_owned();
        preset.clip_end = "20".to_owned();
        let text = render_command_template(&preset, "<输入文件>", "<输出文件>", "");
        assert!(text.contains("ffprobe"), "未知时长应插入 FFprobe 阶段");
        assert!(text.contains("<输入文件>"));
        assert!(text.contains("<输出文件>"));
        assert!(text.contains("\n\n"), "多阶段应以空行分隔");
        // 已知时长（数字占位符）时不再插入 ffprobe 阶段。
        let known = render_command_template(&preset, "<输入文件>", "<输出文件>", "30");
        assert!(!known.contains("show_entries format=duration"));
        assert!(known.contains("ffmpeg"));
    }

    #[test]
    fn command_template_process_names_follow_settings() {
        let mut preset = PresetV6::default();
        preset.output_container = ".mkv".to_owned();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.clip_method = crate::preset::EditMethod::CutBothEnds;
        preset.clip_start = "10".to_owned();
        preset.clip_end = "20".to_owned();
        let text = render_command_template_with_programs(
            &preset,
            "<输入文件>",
            "<输出文件>",
            "",
            "/opt/ffmpeg bin/ffmpeg",
            "C:\\Program Files\\ffprobe.exe",
        );
        assert!(
            text.contains("\"/opt/ffmpeg bin/ffmpeg\" -hide_banner"),
            "{text}"
        );
        assert!(
            text.starts_with("\"C:\\Program Files\\ffprobe.exe\" "),
            "{text}"
        );
        // 空进程名回退 ffmpeg（3FUI 格式化命令行进程名）。
        let empty = render_command_template_with_programs(
            &preset,
            "<输入文件>",
            "<输出文件>",
            "30",
            "",
            "",
        );
        assert!(empty.starts_with("ffmpeg "));
        // 空结果返回空串（不再自造文案）。
        let mut full_custom = preset.clone();
        full_custom.custom_full_command = "-x".to_owned();
        assert!(!render_command_template(&full_custom, "", "", "").is_empty());
    }

    #[test]
    fn command_template_custom_full_command_short_circuits() {
        let mut preset = PresetV6::default();
        preset.custom_full_command = "-hide_banner -y -i <输入文件> <输出文件>".to_owned();
        let text = render_command_template(&preset, "", "", "");
        assert!(text.starts_with("ffmpeg "));
        assert!(text.contains("<输入文件>"));
        assert!(!text.contains("ffprobe"), "完全自己写不应生成多阶段");
    }

    fn line_with_prefix<'a>(lines: &'a [OverviewLine], prefix: &str) -> &'a OverviewLine {
        lines
            .iter()
            .find(|line| line.text.starts_with(prefix))
            .unwrap_or_else(|| panic!("缺少以「{prefix}」开头的总览行：{:?}", texts(lines)))
    }

    #[test]
    fn overview_lines_carry_category_label_len_and_warning() {
        let mut preset = base();
        preset.frameserver_use_avisynth = true;
        preset.audio_bitrate = "128k".to_owned();
        preset.custom_before_input_params = "before".to_owned();
        preset.custom_video_params = "v".to_owned();
        preset.custom_audio_params = "a".to_owned();
        preset.custom_after_params = "after".to_owned();
        preset.stream_keep_other_video = true;
        preset.stream_keep_other_audio = true;
        preset.stream_keep_other_subtitle = true;
        preset.stream_auto_mux_srt = true;
        for (name, target) in [
            ("视频滤镜", FilterStreamType::Video),
            ("音频滤镜", FilterStreamType::Audio),
            ("未定滤镜", FilterStreamType::Unset),
        ] {
            preset.filter_order.push(FilterOrderItem {
                display_name: name.to_owned(),
                is_custom: true,
                custom_filter_content: "eq=1".to_owned(),
                target_stream_type: target,
                ..FilterOrderItem::default()
            });
        }
        let lines = render_overview(&preset, true);

        // 其它/未设定区段。
        let output = line_with_prefix(&lines, "输出容器：");
        assert_eq!(output.category, OverviewCategory::Other);
        assert_eq!(output.label_len, "输出容器：".len());
        assert!(!output.warning);
        let before = line_with_prefix(&lines, "自定义之前参数：");
        assert_eq!(before.category, OverviewCategory::Other);
        assert_eq!(before.label_len, "自定义之前参数：".len());
        let after = line_with_prefix(&lines, "自定义之后参数：");
        assert_eq!(after.category, OverviewCategory::Other);

        // 帧服务器与解码/视频/画面/质量/色彩区段：视频类别。
        let avs_warning = line_with_prefix(&lines, "没有指定 AviSynth 模板");
        assert_eq!(avs_warning.category, OverviewCategory::Video);
        assert_eq!(avs_warning.label_len, 0);
        assert!(avs_warning.warning);
        let video = line_with_prefix(&lines, "视频编码器：");
        assert_eq!(video.category, OverviewCategory::Video);
        assert_eq!(video.label_len, "视频编码器：".len());

        // 音频区段。
        let audio = line_with_prefix(&lines, "音频比特率：");
        assert_eq!(audio.category, OverviewCategory::Audio);
        assert_eq!(audio.label_len, "音频比特率：".len());

        // 自定义视频/音频参数显式覆盖当前类别（当前类别仍为其它）。
        let custom_video = line_with_prefix(&lines, "自定义视频参数：");
        assert_eq!(custom_video.category, OverviewCategory::Video);
        let custom_audio = line_with_prefix(&lines, "自定义音频参数：");
        assert_eq!(custom_audio.category, OverviewCategory::Audio);

        // 流控制：视频/音频显式类别，字幕/其它沿用其它类别。
        assert_eq!(
            line_with_prefix(&lines, "保留其他视频流：").category,
            OverviewCategory::Video
        );
        assert_eq!(
            line_with_prefix(&lines, "保留其他音频流：").category,
            OverviewCategory::Audio
        );
        assert_eq!(
            line_with_prefix(&lines, "保留其他字幕流：").category,
            OverviewCategory::Other
        );
        assert_eq!(
            line_with_prefix(&lines, "自动混流同名 SRT 字幕文件：").category,
            OverviewCategory::Other
        );

        // 滤镜排序按目标的流类型着色：视频→Video、音频→Audio、未设定→Other。
        let filter_of = |needle: &str| {
            lines
                .iter()
                .find(|line| line.text.starts_with("滤镜排序 ") && line.text.contains(needle))
                .unwrap_or_else(|| panic!("缺少滤镜排序行 {needle}：{:?}", texts(&lines)))
        };
        let video_filter = filter_of("视频滤镜 [视频]");
        assert_eq!(video_filter.category, OverviewCategory::Video);
        assert_eq!(
            video_filter.label_len,
            video_filter.text.find('：').expect("应含冒号") + '：'.len_utf8()
        );
        assert_eq!(
            filter_of("音频滤镜 [音频]").category,
            OverviewCategory::Audio
        );
        assert_eq!(filter_of("未定滤镜 ").category, OverviewCategory::Other);

        // 完全自己写短路位于类别切换之前：所有行均为其它类别且非警告。
        let mut full = PresetV6::default();
        full.custom_full_command = "-c copy".to_owned();
        let full_lines = render_overview(&full, true);
        assert_eq!(full_lines.len(), 2);
        assert!(
            full_lines
                .iter()
                .all(|line| line.category == OverviewCategory::Other && !line.warning)
        );
        assert_eq!(
            full_lines[1].label_len,
            "完全自己写参数：".len(),
            "名称长度应为含全角冒号的 UTF-8 字节长度"
        );
    }

    #[test]
    fn overview_multiline_values_split_to_lines() {
        let mut preset = base();
        preset.custom_leading_params = "第一行\r\n第二行\r第三行\n\n第四行".to_owned();
        let lines = render_overview(&preset, true);
        let start = lines
            .iter()
            .position(|line| line.text.starts_with("自定义开头参数："))
            .expect("应输出自定义开头参数行");
        let block = &lines[start..start + 5];
        assert_eq!(
            block
                .iter()
                .map(|line| line.text.as_str())
                .collect::<Vec<_>>(),
            vec!["自定义开头参数：第一行", "第二行", "第三行", "", "第四行"],
            "CRLF/CR 归一化并逐行拆分，内部空行保留"
        );
        assert_eq!(block[0].label_len, "自定义开头参数：".len());
        assert!(!block[0].warning);
        for continuation in &block[1..] {
            assert_eq!(continuation.label_len, 0, "续行不计算名称长度");
            assert!(!continuation.warning, "续行不继承警告");
            assert_eq!(continuation.category, OverviewCategory::Other);
        }

        // 多行警告项：仅首行 warning=true，续行保留类别但为普通行。
        let mut warning_preset = base();
        warning_preset.video_quality_param_name = "-crf\n下一行".to_owned();
        warning_preset.video_quality_value.clear();
        let lines = render_overview(&warning_preset, true);
        let start = lines
            .iter()
            .position(|line| line.text.starts_with("警告：质量控制参数 crf"))
            .expect("应输出质量控制参数警告首行");
        assert_eq!(lines[start].text, "警告：质量控制参数 crf");
        assert!(lines[start].warning);
        assert_eq!(lines[start].label_len, "警告：".len());
        assert_eq!(lines[start].category, OverviewCategory::Video);
        assert_eq!(lines[start + 1].text, "下一行 未填写值");
        assert_eq!(lines[start + 1].label_len, 0);
        assert!(!lines[start + 1].warning);
        assert_eq!(lines[start + 1].category, OverviewCategory::Video);
    }

    #[test]
    fn overview_warning_predicate_only_four_prefixes() {
        assert!(is_overview_warning_line("警告：没有指定输出后缀/输出容器"));
        assert!(is_overview_warning_line("没有指定 AviSynth 模板"));
        assert!(is_overview_warning_line("没有指定 VapourSynth 模板"));
        assert!(is_overview_warning_line(
            "必须指定解码硬件的参数，那不是选了就能用的"
        ));

        for line in [
            "没有指定输出容器",
            "没有指定输出后缀",
            "错误：ffmpeg 路径无效",
            "视频编码器：libx264",
            "",
        ] {
            assert!(
                !is_overview_warning_line(line),
                "旧规则不应再判为警告：{line:?}"
            );
        }

        // 生成期只由四个前缀决定 warning；旧文本包含规则不再生效。
        let lines = render_overview(&PresetV6::default(), true);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].warning);
        assert_eq!(lines[0].label_len, "警告：".len());
        assert_eq!(lines[0].category, OverviewCategory::Other);

        let mut hardware = base();
        hardware.decode_hw_param_name = "hwaccel".to_owned();
        hardware.decode_hw_param_value.clear();
        let lines = render_overview(&hardware, true);
        let warning = line_with_prefix(&lines, "必须指定解码硬件的参数");
        assert!(warning.warning);
        assert_eq!(warning.category, OverviewCategory::Video);
        assert_eq!(warning.label_len, 0);
    }

    #[test]
    fn overview_neutral_copy_updates() {
        let mut preset = base();
        preset.video_quality_param_name = "-crf".to_owned();
        preset.video_quality_value.clear();
        preset.stream_keep_other_video = true;
        preset.stream_keep_other_audio = true;
        preset.stream_keep_other_subtitle = true;
        preset.stream_auto_mux_srt = true;
        preset.stream_auto_mux_ass = true;
        preset.stream_auto_mux_ssa = true;
        preset.stream_auto_mux_to_movtext = true;
        preset.clip_decode_seconds = "5".to_owned();

        let lines = render_overview(&preset, true);
        let text = overview_text(&lines);
        assert!(text.contains("警告：质量控制参数 crf 未填写值"), "{text}");
        assert!(!text.contains("值没写"), "旧情绪化文案必须移除：{text}");
        assert!(text.contains("保留其他视频流：已启用"), "{text}");
        assert!(text.contains("保留其他音频流：已启用"), "{text}");
        assert!(text.contains("保留其他字幕流：已启用"), "{text}");
        assert!(text.contains("自动混流同名 SRT 字幕文件：已启用"), "{text}");
        assert!(text.contains("自动混流同名 ASS 字幕文件：已启用"), "{text}");
        assert!(text.contains("自动混流同名 SSA 字幕文件：已启用"), "{text}");
        assert!(text.contains("自动混流的字幕转码：mov_text"), "{text}");
        assert!(text.contains("快速响应的精剪向前解码：5 秒"), "{text}");
        assert!(
            !text.contains("已选择保留"),
            "旧启用状态文案必须移除：{text}"
        );
        assert!(
            !text.contains("自动混流的字幕转为 mov_text 编码"),
            "旧自动混流转码文案必须移除：{text}"
        );

        let warning = line_with_prefix(&lines, "警告：质量控制参数 crf");
        assert!(warning.warning);
        assert_eq!(warning.category, OverviewCategory::Video);
        assert_eq!(
            line_with_prefix(&lines, "保留其他视频流：").category,
            OverviewCategory::Video
        );
        assert_eq!(
            line_with_prefix(&lines, "保留其他音频流：").category,
            OverviewCategory::Audio
        );
        assert_eq!(
            line_with_prefix(&lines, "保留其他字幕流：").category,
            OverviewCategory::Other
        );
        assert_eq!(
            line_with_prefix(&lines, "快速响应的精剪向前解码：").category,
            OverviewCategory::Other
        );
    }

    #[test]
    fn overview_document_fallback_and_plain_text() {
        // 空文档回退由调用方决定；队列/查看参数使用“未设置参数”。
        let empty = OverviewDocument::from_lines(Vec::new(), "未设置参数");
        assert!(empty.is_empty());
        assert!(empty.lines().is_empty());
        assert_eq!(empty.text(), "未设置参数");
        assert_eq!(empty.fallback, "未设置参数");

        let plain = OverviewDocument::from_plain("命令行任务：名称\r\n第二行");
        assert_eq!(plain.lines().len(), 2);
        assert_eq!(plain.text(), "命令行任务：名称\n第二行");
        assert!(plain.lines().iter().all(|line| {
            line.category == OverviewCategory::Other && line.label_len == 0 && !line.warning
        }));
        assert!(OverviewDocument::from_plain("").is_empty());

        let preset = base();
        let lines = render_overview(&preset, true);
        let document = render_overview_document(&preset, true);
        assert_eq!(document.lines, lines);
        assert_eq!(document.fallback, "未设置参数");
        assert_eq!(document.text(), overview_text(&lines));

        // 便捷构造器：plain 计算含全角冒号的前缀字节长度，warning 置警告标记。
        let plain_line = OverviewLine::plain("名称：值");
        assert_eq!(plain_line.label_len, "名称：".len());
        assert!(!plain_line.warning);
        assert_eq!(plain_line.category, OverviewCategory::Other);
        let warning_line = OverviewLine::warning("警告：示例");
        assert!(warning_line.warning);
        assert_eq!(warning_line.label_len, "警告：".len());
    }

    #[test]
    fn segment_overview_two_video_lines_when_enabled_without_conflict() {
        let mut preset = base();
        preset.video_segment_minutes = 10;
        let lines = render_overview(&preset, true);

        assert_eq!(lines[0].text, "分段编码：每 10 分钟，任何长度");
        assert_eq!(lines[0].category, OverviewCategory::Video);
        assert_eq!(lines[0].label_len, "分段编码：".len());
        assert!(!lines[0].warning);

        assert_eq!(lines[1].text, "音频在合并时一次处理");
        assert_eq!(lines[1].category, OverviewCategory::Video);
        assert_eq!(lines[1].label_len, 0);
        assert!(!lines[1].warning);
        assert!(
            !lines.iter().any(|line| line.text.starts_with("警告：")),
            "无冲突时不应出现分段警告：{:?}",
            texts(&lines)
        );
        // 分段块位于输出/帧服务器等其它行之前。
        assert!(
            lines
                .iter()
                .position(|line| line.text == "分段编码：每 10 分钟，任何长度")
                .unwrap()
                < lines
                    .iter()
                    .position(|line| line.text.starts_with("输出容器："))
                    .unwrap()
        );
    }

    #[test]
    fn segment_overview_min_input_uses_minutes_text_including_sixty() {
        for (min_minutes, expected) in [
            (0, "任何长度"),
            (10, "原片 ≥ 10 分钟"),
            (20, "原片 ≥ 20 分钟"),
            (30, "原片 ≥ 30 分钟"),
            (60, "原片 ≥ 60 分钟"),
        ] {
            let mut preset = base();
            preset.video_segment_minutes = 15;
            preset.video_segment_min_minutes = min_minutes;
            let lines = render_overview(&preset, true);
            assert_eq!(
                lines[0].text,
                format!("分段编码：每 15 分钟，{expected}"),
                "最低分钟 {min_minutes}"
            );
            assert_eq!(lines[1].text, "音频在合并时一次处理");
        }
    }

    #[test]
    fn segment_overview_conflict_appends_warning_prefix_and_flag() {
        let mut preset = base();
        preset.video_segment_minutes = 10;
        preset.video_segment_min_minutes = 15; // 非法输入要求
        let lines = render_overview(&preset, true);
        assert_eq!(lines[0].text, "分段编码：每 10 分钟，原片 ≥ 15 分钟");
        assert_eq!(lines[1].text, "音频在合并时一次处理");
        let warning = &lines[2];
        assert!(warning.text.starts_with("警告："), "{}", warning.text);
        assert!(warning.text.contains("分段时长") || warning.text.contains("输入要求"));
        assert!(warning.warning, "警告行必须携带 warning 标记");
        assert!(is_overview_warning_line(&warning.text));
        assert_eq!(
            warning.category,
            OverviewCategory::Video,
            "警告沿用当前视频类别"
        );
    }

    #[test]
    fn segment_overview_precedes_custom_full_command_short_circuit() {
        let mut preset = base();
        preset.video_segment_minutes = 10;
        preset.custom_full_command = "-hide_banner -i x y".to_owned();
        let lines = render_overview(&preset, true);
        assert_eq!(lines[0].text, "分段编码：每 10 分钟，任何长度");
        assert_eq!(lines[1].text, "音频在合并时一次处理");
        assert!(
            lines[2].text.starts_with("警告："),
            "完全自己写命中位置参数冲突：{:?}",
            texts(&lines)
        );
        assert!(lines[2].warning);
        assert_eq!(
            lines[3].text,
            "正在使用完全自己写参数模式，其他参数均不会生效"
        );
        assert!(lines[4].text.starts_with("完全自己写参数："));
    }

    #[test]
    fn segment_overview_absent_when_disabled_even_with_invalid_min_input() {
        let mut preset = base();
        preset.video_segment_minutes = 0;
        preset.video_segment_min_minutes = 15;
        let lines = render_overview(&preset, true);
        assert!(
            !lines
                .iter()
                .any(|line| line.text.starts_with("分段编码：")
                    || line.text == "音频在合并时一次处理"),
            "{:?}",
            texts(&lines)
        );
    }
}
