//! 参数面板「画面帧」页的滤镜弹窗（13 种，含动态模糊与画面裁剪交互）。
//!
//! 结构：
//! - [`FilterDialogKind`]：弹窗注册表（抽帧/插帧/NV FRUC/动态模糊/超分/降噪/锐化/颗粒/
//!   平滑断层/扫描/翻转/烧字幕/画面裁剪）；
//! - 每个弹窗一个子模块（`frame_extract.rs` … `crop.rs`），导入 `show(ui, preset)`：
//!   **直接在当前预设上修改**（3FUI 子窗体即时生效，无「应用/取消」，B-83）；
//! - 页面（`frame.rs`）按钮调用 [`open`]，并在 `render` 末尾调用 [`show`]；
//! - 状态存全局 `Mutex`（单窗口 UI；避免修改 `AppState`），支持 `FFMPEGFREEUI_RS_DIALOG_DEMO=<key>`
//!   环境变量在截图/演示时自动打开指定弹窗（关闭后不重开）。
//!
//! 3FUI 对齐要点：
//! - 窗口标题逐字使用子窗体 `Text`（Designer），不再追加自造的「· 滤镜参数」；
//! - 总开关行只显示 3FUI 原文（如「抽帧总开关 / 勾选才会使用」），不再加「已启用/未启用」chip；
//! - 已移除自造的「滤镜预览（core 生成结果）」卡（B-84）。

use std::sync::{Mutex, OnceLock};

use eframe::egui;
use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::state::AppState;
use crate::theme;
use crate::widgets;

pub mod burn_subtitles;
pub mod crop;
pub mod deband;
pub mod denoise;
pub mod flip;
pub mod frame_extract;
pub mod fruc;
pub mod grain;
pub mod interlace;
pub mod interp;
pub mod motion_blur;
pub mod sharpen;
pub mod superres;

/// 画面帧页滤镜弹窗注册表。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterDialogKind {
    /// 抽帧参数（mpdecimate，3FUI 子窗体标题「视频抽帧」）。
    FrameExtract,
    /// CPU 简易插帧（minterpolate）。
    Interp,
    /// NV FRUC。
    Fruc,
    /// 动态模糊（tmix）。
    MotionBlur,
    /// 着色器超分 / 策略组（libplacebo）。
    Superres,
    /// 传统降噪。
    Denoise,
    /// 传统锐化。
    Sharpen,
    /// 胶片颗粒。
    Grain,
    /// 平滑断层。
    Deband,
    /// 扫描方式。
    Interlace,
    /// 画面翻转。
    Flip,
    /// 烧录字幕。
    BurnSubtitles,
    /// 画面裁剪交互（画面区域选择窗口）。
    Crop,
}

impl FilterDialogKind {
    /// 全部弹窗（与画面帧页「内容」9 + 「增强」3 的按钮顺序一致，画面裁剪单独入口）。
    pub const ALL: [Self; 13] = [
        Self::FrameExtract,
        Self::Interp,
        Self::Fruc,
        Self::MotionBlur,
        Self::Superres,
        Self::Denoise,
        Self::Sharpen,
        Self::Grain,
        Self::Deband,
        Self::Interlace,
        Self::Flip,
        Self::BurnSubtitles,
        Self::Crop,
    ];

    /// 3FUI 按钮短名（画面帧页 `MB_*.Text` 原文，B-39）。
    pub fn label(self) -> &'static str {
        match self {
            Self::FrameExtract => "抽帧设置",
            Self::Interp => "CPU 简易插帧",
            Self::Fruc => "NV FRUC 插帧",
            Self::MotionBlur => "动态模糊",
            Self::Superres => "着色器超分",
            Self::Denoise => "传统降噪",
            Self::Sharpen => "传统锐化",
            Self::Grain => "胶片颗粒",
            Self::Deband => "平滑断层",
            Self::Interlace => "扫描方式",
            Self::Flip => "画面翻转",
            Self::BurnSubtitles => "烧录字幕",
            Self::Crop => "画面裁剪交互",
        }
    }

    /// 弹窗窗口标题：逐字使用 3FUI 子窗体 `Text`（Designer）。
    pub fn title(self) -> &'static str {
        match self {
            Self::FrameExtract => "视频抽帧",
            Self::Interp => "简易插帧",
            Self::Fruc => "NVIDIA Vulkan FRUC 光流加速插帧",
            Self::MotionBlur => "动态模糊",
            Self::Superres => "着色器超分",
            Self::Denoise => "降噪",
            Self::Sharpen => "锐化",
            Self::Grain => "胶片颗粒",
            Self::Deband => "平滑断层",
            Self::Interlace => "扫描方式",
            Self::Flip => "画面翻转",
            Self::BurnSubtitles => "烧录字幕",
            Self::Crop => "画面区域选择",
        }
    }

    /// `FFMPEGFREEUI_RS_DIALOG_DEMO` 环境变量使用的 key。
    pub fn env_key(self) -> &'static str {
        match self {
            Self::FrameExtract => "frame_extract",
            Self::Interp => "interp",
            Self::Fruc => "fruc",
            Self::MotionBlur => "motion_blur",
            Self::Superres => "superres",
            Self::Denoise => "denoise",
            Self::Sharpen => "sharpen",
            Self::Grain => "grain",
            Self::Deband => "deband",
            Self::Interlace => "interlace",
            Self::Flip => "flip",
            Self::BurnSubtitles => "burn_subtitles",
            Self::Crop => "crop",
        }
    }

    /// 由 demo key 反查（兼容连字符/大小写）。
    pub fn from_env_key(value: &str) -> Option<Self> {
        let key = value.trim().to_ascii_lowercase().replace('-', "_");
        Self::ALL
            .into_iter()
            .find(|kind| kind.env_key() == key || kind.label() == value.trim())
    }

    /// 弹窗底部关闭按钮文字：3FUI 画面区域选择窗口的 `MB_完成`，其余子窗体即时生效、
    /// egui 模态需要一个显式关闭入口（B-83）。
    pub fn close_label(self) -> &'static str {
        match self {
            Self::Crop => "完成",
            _ => "关闭",
        }
    }

    /// 弹窗尺寸表：逐项对齐 3FUI `Form_v6_参数面板_*.Designer.vb` 的 ClientSize
    /// （96 DPI = egui points；来源 alignment-report §4.1）。
    fn default_size(self) -> [f32; 2] {
        match self {
            // 烧录字幕 1184×611（+344 高相对旧 720→按 Designer 611，含最小高度修正）。
            Self::BurnSubtitles => [1184.0, 611.0],
            // 超分 684×561。
            Self::Superres => [684.0, 561.0],
            // 插帧_简易 634×511。
            Self::Interp => [634.0, 511.0],
            // 动态模糊 584×441。
            Self::MotionBlur => [584.0, 441.0],
            // 画面区域选择窗口 772×588。
            Self::Crop => [772.0, 588.0],
            // 抽帧参数 984×561（相对旧 560 宽 +424）。
            Self::FrameExtract => [984.0, 561.0],
            // 插帧_NV_FRUC 584×411。
            Self::Fruc => [584.0, 411.0],
            // 降噪/平滑断层/胶片颗粒 584×521。
            Self::Denoise | Self::Deband | Self::Grain => [584.0, 521.0],
            // 锐化 584×421。
            Self::Sharpen => [584.0, 421.0],
            // 扫描方式 584×116（相对旧 460 高 -344）。
            Self::Interlace => [584.0, 116.0],
            // 画面翻转 384×241（相对旧 460 高 -219）。
            Self::Flip => [384.0, 241.0],
        }
    }

    /// 弹窗最小尺寸：按 Designer ClientSize 的 90%（扫描方式/画面翻转等小窗体
    /// 不能被统一的 420 最小宽撑大），至少 320×116。
    fn min_size(self) -> [f32; 2] {
        let [width, height] = self.default_size();
        [(width * 0.9).max(320.0), (height * 0.9).max(116.0)]
    }
}

/// 弹窗运行状态（全局，单窗口 UI）。
#[derive(Default)]
struct DialogUiState {
    open: Option<FilterDialogKind>,
    /// 演示注入是否已尝试（关闭后不再自动打开）。
    demo_done: bool,
}

fn dialog_state() -> &'static Mutex<DialogUiState> {
    static STATE: OnceLock<Mutex<DialogUiState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(DialogUiState::default()))
}

/// 打开指定弹窗（画面帧页按钮调用）；弹窗直接编辑当前预设。
pub fn open(_state: &AppState, kind: FilterDialogKind) {
    if let Ok(mut guard) = dialog_state().lock() {
        guard.open = Some(kind);
        guard.demo_done = true;
    }
}

/// 是否已有弹窗打开。
pub fn is_open() -> bool {
    dialog_state()
        .lock()
        .map(|guard| guard.open.is_some())
        .unwrap_or(false)
}

/// 关闭当前弹窗（修改已即时写入预设，无需回滚）。
pub fn close() {
    if let Ok(mut guard) = dialog_state().lock() {
        guard.open = None;
    }
}

/// 画面帧页末尾调用：渲染当前弹窗（即时生效，仅保留关闭入口）。
///
/// ui-dev 接线方式（frame.rs `render` 末尾一行）：
/// `filters_dialogs::show(ui.ctx(), state);`
pub fn show(ctx: &egui::Context, state: &mut AppState) {
    demo_inject(state);

    let kind = {
        let Ok(guard) = dialog_state().lock() else {
            return;
        };
        match guard.open {
            Some(kind) => kind,
            None => return,
        }
    };

    let before = state.preset.clone();
    let mut window_open = true;
    let mut close = false;

    widgets::secondary_window(
        egui::Id::unique("ffmpegfreeui-rs-filter-dialog"),
        kind.title(),
    )
    .open(&mut window_open)
    .resizable(true)
    .default_size(kind.default_size())
    .min_size(egui::vec2(kind.min_size()[0], kind.min_size()[1]))
    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
    .show(ctx, |ui| {
        egui::ScrollArea::vertical()
            .id_salt(("filter-dialog-scroll", kind.env_key()))
            .max_height(kind.default_size()[1] - 110.0)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                show_dialog_body(kind, ui, &mut state.preset);
            });
        ui.separator();
        ui.horizontal(|ui| {
            if widgets::secondary_button(ui, kind.close_label()).clicked() {
                close = true;
            }
        });
    });

    // 3FUI 子窗体即时生效：任何字段变化都立即写回当前预设（无「应用」按钮）。
    if state.preset != before {
        state.preset_modified = true;
    }

    if close || !window_open {
        if let Ok(mut guard) = dialog_state().lock() {
            guard.open = None;
        }
    }
}

/// `FFMPEGFREEUI_RS_DIALOG_DEMO=<key>`：截图/演示时自动打开一次弹窗。
fn demo_inject(state: &mut AppState) {
    let Ok(mut guard) = dialog_state().lock() else {
        return;
    };
    if guard.demo_done || guard.open.is_some() {
        return;
    }
    guard.demo_done = true;
    let Ok(value) = std::env::var("FFMPEGFREEUI_RS_DIALOG_DEMO") else {
        return;
    };
    if let Some(kind) = FilterDialogKind::from_env_key(&value) {
        apply_demo_patch(kind, &mut state.preset);
        guard.open = Some(kind);
    }
}

/// 演示/截图注入：给指定弹窗填入一组有代表性的启用参数（仅 `FFMPEGFREEUI_RS_DIALOG_DEMO` 路径使用）。
fn apply_demo_patch(kind: FilterDialogKind, preset: &mut PresetV6) {
    use ffmpegfreeui_rs_core::preset::{
        DebandMethod, DenoiseMethod, FilmGrainMethod, FlipMirror, FlipRotation, ScanMethod,
        SharpenMethod, SrPanel, SubtitleAlignment, SubtitleBorderStyle, SubtitleBurnFilter,
        SubtitleFormat, SubtitleSource,
    };
    match kind {
        FilterDialogKind::FrameExtract => {
            preset.video_mpdecimate_max = "16".to_owned();
            preset.video_mpdecimate_keep = "3".to_owned();
            preset.video_mpdecimate_hi = "768".to_owned();
            preset.video_mpdecimate_lo = "320".to_owned();
            preset.video_mpdecimate_frac = "0.33".to_owned();
        }
        FilterDialogKind::Interp => {
            preset.video_interp_target_fps = "60".to_owned();
            preset.video_interp_mode = "mci".to_owned();
            preset.video_interp_me_mode = "bidir".to_owned();
            preset.video_interp_me_algorithm = "umh".to_owned();
            preset.video_interp_mc_mode = "obmc".to_owned();
            preset.video_interp_variable_block = true;
            preset.video_interp_block_size = "16".to_owned();
            preset.video_interp_search_range = "32".to_owned();
            preset.video_interp_scene_change_strength = "10".to_owned();
        }
        FilterDialogKind::Fruc => {
            preset.video_nv_fruc_target_fps = "60".to_owned();
            preset.video_nv_fruc_quality_speed = "medium".to_owned();
            preset.video_nv_fruc_grid_size = "4".to_owned();
        }
        FilterDialogKind::MotionBlur => {
            preset.video_tmix_frames = "3".to_owned();
            preset.video_tmix_weights = "1 1 1".to_owned();
            preset.video_tmix_scale = "0".to_owned();
            preset.video_tmix_planes = "15".to_owned();
        }
        FilterDialogKind::Superres => {
            preset.video_sr_direct_panel = SrPanel {
                target_width: "1920".to_owned(),
                target_height: "1080".to_owned(),
                upscale_algorithm: "ewa_lanczossharp".to_owned(),
                downscale_algorithm: "bicubic".to_owned(),
                antiringing_strength: "0.8".to_owned(),
                shader_path: String::new(),
            };
            preset.video_sr_strategy_group = vec![
                SrPanel {
                    target_width: "3840".to_owned(),
                    target_height: "2160".to_owned(),
                    upscale_algorithm: "ewa_lanczos".to_owned(),
                    ..SrPanel::default()
                },
                SrPanel {
                    upscale_algorithm: "ewa_lanczossharp".to_owned(),
                    antiringing_strength: "1.0".to_owned(),
                    ..SrPanel::default()
                },
            ];
        }
        FilterDialogKind::Denoise => {
            preset.video_denoise_method = DenoiseMethod::Nlmeans;
            preset.video_denoise_param1 = "4".to_owned();
            preset.video_denoise_param2 = "3".to_owned();
            preset.video_denoise_param3 = "3".to_owned();
            preset.video_denoise_param4 = "15".to_owned();
        }
        FilterDialogKind::Sharpen => {
            preset.video_sharpen_method = SharpenMethod::Unsharp;
            preset.video_sharpen_param1 = "5".to_owned();
            preset.video_sharpen_param2 = "5".to_owned();
            preset.video_sharpen_param3 = "1.0".to_owned();
        }
        FilterDialogKind::Grain => {
            preset.video_film_grain_method = FilmGrainMethod::NoiseLumaDynamic;
            preset.video_film_grain_param1 = "10".to_owned();
            preset.video_film_grain_param2 = "7".to_owned();
            preset.video_film_grain_param3 = "42".to_owned();
        }
        FilterDialogKind::Deband => {
            preset.video_deband_method = DebandMethod::DebandStandard;
            preset.video_deband_param1 = "16".to_owned();
            preset.video_deband_param2 = "48".to_owned();
            preset.video_deband_param3 = "2".to_owned();
            preset.video_deband_param4 = "16".to_owned();
        }
        FilterDialogKind::Interlace => {
            preset.video_scan_method = ScanMethod::NtscStandardIvTc;
        }
        FilterDialogKind::Flip => {
            preset.video_flip_rotation = FlipRotation::Clockwise180;
            preset.video_flip_mirror = FlipMirror::Horizontal;
        }
        FilterDialogKind::BurnSubtitles => {
            use ffmpegfreeui_rs_core::preset::SubtitleColor;
            preset.subtitle_burn_filter = SubtitleBurnFilter::Subtitles;
            preset.subtitle_source = SubtitleSource::ExternalFile;
            preset.subtitle_external_file_name = "movie.zh.srt".to_owned();
            preset.subtitle_external_folder = "/videos".to_owned();
            preset.subtitle_format_priority = vec![SubtitleFormat::Srt, SubtitleFormat::Ass];
            preset.subtitle_fonts_dir = "/videos/fonts".to_owned();
            preset.subtitle_style_name = "思源黑体".to_owned();
            preset.subtitle_style_size = 42.0;
            preset.subtitle_style_bold = true;
            preset.subtitle_border_style = SubtitleBorderStyle::OutlineShadow;
            preset.subtitle_outline_width = "2".to_owned();
            preset.subtitle_shadow_distance = "1".to_owned();
            preset.subtitle_primary_color = SubtitleColor {
                is_set: true,
                a: 0,
                r: 255,
                g: 255,
                b: 255,
            };
            preset.subtitle_outline_color = SubtitleColor {
                is_set: true,
                a: 0,
                r: 0,
                g: 0,
                b: 0,
            };
            preset.subtitle_alignment = SubtitleAlignment::BottomCenter;
            preset.subtitle_margin_vertical = "24".to_owned();
            preset.subtitle_margin_left = "20".to_owned();
            preset.subtitle_margin_right = "20".to_owned();
            preset.subtitle_spacing = "0.5".to_owned();
            preset.subtitle_line_spacing = "0.2".to_owned();
            preset.subtitle_extra_style = "BorderStyle=1,Shadow=1".to_owned();
        }
        FilterDialogKind::Crop => {
            preset.video_resolution_crop_params = "1280:720:0:0".to_owned();
        }
    }
}

fn show_dialog_body(kind: FilterDialogKind, ui: &mut egui::Ui, preset: &mut PresetV6) {
    match kind {
        FilterDialogKind::FrameExtract => frame_extract::show(ui, preset),
        FilterDialogKind::Interp => interp::show(ui, preset),
        FilterDialogKind::Fruc => fruc::show(ui, preset),
        FilterDialogKind::MotionBlur => motion_blur::show(ui, preset),
        FilterDialogKind::Superres => superres::show(ui, preset),
        FilterDialogKind::Denoise => denoise::show(ui, preset),
        FilterDialogKind::Sharpen => sharpen::show(ui, preset),
        FilterDialogKind::Grain => grain::show(ui, preset),
        FilterDialogKind::Deband => deband::show(ui, preset),
        FilterDialogKind::Interlace => interlace::show(ui, preset),
        FilterDialogKind::Flip => flip::show(ui, preset),
        FilterDialogKind::BurnSubtitles => burn_subtitles::show(ui, preset),
        FilterDialogKind::Crop => crop::show(ui, preset),
    }
}

// ---------------------------------------------------------------------------
// 抽帧（mpdecimate）总开关语义
// ---------------------------------------------------------------------------

/// `抽帧参数已设置`：5 个 mpdecimate 参数任一非空
/// （3FUI `预设面板总览_兼容性_v6.vb:55-59`）。
///
/// 供抽帧弹窗/滤镜排序后续复用；当前抽帧弹窗自带同语义实现。
#[allow(dead_code)]
pub(crate) fn mpdecimate_configured(preset: &PresetV6) -> bool {
    [
        &preset.video_mpdecimate_max,
        &preset.video_mpdecimate_keep,
        &preset.video_mpdecimate_hi,
        &preset.video_mpdecimate_lo,
        &preset.video_mpdecimate_frac,
    ]
    .iter()
    .any(|value| !value.trim().is_empty())
}

/// 关闭抽帧总开关：清空 5 个参数（3FUI `预设区段_画面帧_v6.vb:67-79`）。
#[allow(dead_code)]
pub(crate) fn clear_mpdecimate(preset: &mut PresetV6) {
    preset.video_mpdecimate_max.clear();
    preset.video_mpdecimate_keep.clear();
    preset.video_mpdecimate_hi.clear();
    preset.video_mpdecimate_lo.clear();
    preset.video_mpdecimate_frac.clear();
}

// ---------------------------------------------------------------------------
// 弹窗共用小部件
// ---------------------------------------------------------------------------

/// 弱化提示文字。
pub(crate) fn hint(ui: &mut egui::Ui, text: impl Into<String>) {
    let theme = theme::current(ui.ctx());
    widgets::wrapped_label(ui, text, theme.text_weak, theme.font_small);
}

/// 顶部「总开关」行：返回是否切换（由调用方据此清空/恢复对应字段）。
///
/// `text` 必须逐字使用 3FUI 子窗体 `MCK_*.Text` 原文，例如
/// 「抽帧总开关 / 勾选才会使用」「动态模糊总开关 / 勾选才会启用」；
/// 不再附加 3FUI 没有的「已启用/未启用」chip（B-82）。
pub(crate) fn master_switch(
    ui: &mut egui::Ui,
    id: &'static str,
    text: &str,
    enabled: &mut bool,
) -> bool {
    let theme = theme::current(ui.ctx());
    let mut changed = false;
    egui::Frame::NONE
        .fill(theme.translucent_panel())
        .corner_radius(theme.corner_md())
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let response = widgets::switch_field(ui, id, enabled, text);
                changed = response.changed();
            });
        });
    ui.add_space(6.0);
    changed
}

/// 文本参数行（带命令行键名注解）。
pub(crate) fn text_row(
    ui: &mut egui::Ui,
    label: &str,
    option: &'static str,
    value: &mut String,
    placeholder: &str,
) {
    widgets::labeled_row(ui, widgets::RowLabel::new(label).param(option), |ui| {
        widgets::text_field(ui, ("filter-dialog", label), value, placeholder, 220.0);
    });
}

/// 路径参数行（带系统文件/文件夹选择器）。
pub(crate) fn path_text_row(
    ui: &mut egui::Ui,
    label: &str,
    option: &'static str,
    value: &mut String,
    placeholder: &str,
    mode: widgets::PathPickMode,
) {
    widgets::labeled_row(ui, widgets::RowLabel::new(label).param(option), |ui| {
        widgets::path_field(
            ui,
            ("filter-dialog-path", label),
            value,
            placeholder,
            320.0,
            mode,
            label,
        );
    });
}

/// 在（值, 显示名）选项表中查找当前值对应的显示名（兼容值、显示名、大小写）。
fn find_option_label<'a>(
    current: &str,
    options: &'a [(&'static str, &'static str)],
) -> Option<&'a str> {
    options.iter().find_map(|(value, display)| {
        (current.eq_ignore_ascii_case(value) || current == *value || current == *display)
            .then_some(*display)
    })
}

/// 3FUI 没有「滤镜预览（core 生成结果）」卡（B-84）；保留空壳以免逐弹窗文件同时改动，
/// 待 per-dialog 对齐完成后再删除调用点。
pub(crate) fn filter_preview(_ui: &mut egui::Ui, _preset: &PresetV6, _kind: FilterDialogKind) {}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    #[test]
    fn dialog_kinds_have_unique_env_keys_and_labels() {
        let mut keys = std::collections::HashSet::new();
        for kind in FilterDialogKind::ALL {
            assert!(
                keys.insert(kind.env_key()),
                "env key 重复：{}",
                kind.env_key()
            );
            assert!(!kind.label().is_empty());
            assert!(!kind.title().is_empty());
            assert_eq!(FilterDialogKind::from_env_key(kind.env_key()), Some(kind));
            assert_eq!(FilterDialogKind::from_env_key(kind.label()), Some(kind));
        }
        assert_eq!(FilterDialogKind::ALL.len(), 13);
    }

    #[test]
    fn dialog_titles_match_3fui_child_form_text() {
        // 逐个对应 3FUI `Form_v6_参数面板_*.Designer.vb` 的 `Text`。
        assert_eq!(FilterDialogKind::FrameExtract.title(), "视频抽帧");
        assert_eq!(FilterDialogKind::Interp.title(), "简易插帧");
        assert_eq!(
            FilterDialogKind::Fruc.title(),
            "NVIDIA Vulkan FRUC 光流加速插帧"
        );
        assert_eq!(FilterDialogKind::MotionBlur.title(), "动态模糊");
        assert_eq!(FilterDialogKind::Superres.title(), "着色器超分");
        assert_eq!(FilterDialogKind::Denoise.title(), "降噪");
        assert_eq!(FilterDialogKind::Sharpen.title(), "锐化");
        assert_eq!(FilterDialogKind::Grain.title(), "胶片颗粒");
        assert_eq!(FilterDialogKind::Deband.title(), "平滑断层");
        assert_eq!(FilterDialogKind::Interlace.title(), "扫描方式");
        assert_eq!(FilterDialogKind::Flip.title(), "画面翻转");
        assert_eq!(FilterDialogKind::BurnSubtitles.title(), "烧录字幕");
        assert_eq!(FilterDialogKind::Crop.title(), "画面区域选择");
    }

    #[test]
    fn only_crop_dialog_uses_finish_button() {
        // 3FUI 画面区域选择窗口有「完成」；其余滤镜子窗体即时生效，egui 仅补「关闭」。
        assert_eq!(FilterDialogKind::Crop.close_label(), "完成");
        for kind in FilterDialogKind::ALL {
            if kind != FilterDialogKind::Crop {
                assert_eq!(kind.close_label(), "关闭");
            }
        }
    }

    #[test]
    fn mpdecimate_switch_semantics_match_3fui() {
        let mut preset = PresetV6::default();
        assert!(!mpdecimate_configured(&preset));

        // 3FUI `已设置` 用 IsNullOrWhiteSpace：纯空白不算配置。
        preset.video_mpdecimate_hi = "   ".to_owned();
        assert!(!mpdecimate_configured(&preset));

        preset.video_mpdecimate_keep = "3".to_owned();
        assert!(mpdecimate_configured(&preset));

        // 关闭总开关清空全部 5 个字段（`预设区段_画面帧_v6.vb:67-79`）。
        clear_mpdecimate(&mut preset);
        assert!(!mpdecimate_configured(&preset));
        assert!(preset.video_mpdecimate_max.is_empty());
        assert!(preset.video_mpdecimate_keep.is_empty());
        assert!(preset.video_mpdecimate_hi.is_empty());
        assert!(preset.video_mpdecimate_lo.is_empty());
        assert!(preset.video_mpdecimate_frac.is_empty());
    }

    #[test]
    fn all_dialog_bodies_render_headless_without_panic() {
        for kind in FilterDialogKind::ALL {
            let mut preset = PresetV6::default();
            // 给每种弹窗填入一组“已启用但未完整”的字段，覆盖各分支渲染路径。
            match kind {
                FilterDialogKind::FrameExtract => {
                    preset.video_mpdecimate_max = "16".to_owned();
                }
                FilterDialogKind::Interp => {
                    preset.video_interp_target_fps = "60".to_owned();
                    preset.video_interp_mode = "mci".to_owned();
                }
                FilterDialogKind::Fruc => {
                    preset.video_nv_fruc_target_fps = "60".to_owned();
                    preset.video_nv_fruc_quality_speed = "medium".to_owned();
                }
                FilterDialogKind::MotionBlur => {
                    preset.video_tmix_frames = "3".to_owned();
                    preset.video_tmix_weights = "1 1 1".to_owned();
                }
                FilterDialogKind::Superres => {
                    preset.video_sr_direct_panel.target_width = "1920".to_owned();
                    preset
                        .video_sr_strategy_group
                        .push(preset.video_sr_direct_panel.clone());
                }
                FilterDialogKind::Denoise => {
                    preset.video_denoise_method =
                        ffmpegfreeui_rs_core::preset::DenoiseMethod::Nlmeans;
                    preset.video_denoise_param1 = "4".to_owned();
                }
                FilterDialogKind::Sharpen => {
                    preset.video_sharpen_method =
                        ffmpegfreeui_rs_core::preset::SharpenMethod::Unsharp;
                }
                FilterDialogKind::Grain => {
                    preset.video_film_grain_method =
                        ffmpegfreeui_rs_core::preset::FilmGrainMethod::NoiseLumaDynamic;
                }
                FilterDialogKind::Deband => {
                    preset.video_deband_method =
                        ffmpegfreeui_rs_core::preset::DebandMethod::GradfunFast;
                }
                FilterDialogKind::Interlace => {
                    preset.video_scan_method =
                        ffmpegfreeui_rs_core::preset::ScanMethod::PalHighQualityDeinterlace;
                }
                FilterDialogKind::Flip => {
                    preset.video_flip_rotation =
                        ffmpegfreeui_rs_core::preset::FlipRotation::Clockwise180;
                    preset.video_flip_mirror = ffmpegfreeui_rs_core::preset::FlipMirror::Horizontal;
                }
                FilterDialogKind::BurnSubtitles => {
                    preset.subtitle_burn_filter =
                        ffmpegfreeui_rs_core::preset::SubtitleBurnFilter::Subtitles;
                    preset.subtitle_source =
                        ffmpegfreeui_rs_core::preset::SubtitleSource::ExternalFile;
                    preset.subtitle_format_priority =
                        vec![ffmpegfreeui_rs_core::preset::SubtitleFormat::Srt];
                }
                FilterDialogKind::Crop => {
                    preset.video_resolution_crop_params = "1280:720:0:0".to_owned();
                }
            }
            render_headless(kind, &mut preset);
        }

        // 再以默认预设（全部总开关关闭）渲染一遍，覆盖禁用分支。
        for kind in FilterDialogKind::ALL {
            let mut preset = PresetV6::default();
            render_headless(kind, &mut preset);
        }
    }

    /// 无渲染后端时手动清空纹理增量，避免 TexturesDelta 析构断言。
    fn render_headless(kind: FilterDialogKind, preset: &mut PresetV6) {
        let ctx = egui::Context::default();
        let mut raw = egui::RawInput::default();
        raw.screen_rect = Some(egui::Rect::from_min_size(
            egui::pos2(0.0, 0.0),
            egui::vec2(1200.0, 900.0),
        ));
        let mut output = ctx.run_ui(raw, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                show_dialog_body(kind, ui, preset);
            });
        });
        output.textures_delta.clear();
    }

    #[test]
    fn find_option_label_matches_values_and_display_names() {
        let options = &[("mci", "运动补偿插值"), ("blend", "两帧加权平均")];
        assert_eq!(find_option_label("mci", options), Some("运动补偿插值"));
        assert_eq!(find_option_label("MCI", options), Some("运动补偿插值"));
        assert_eq!(
            find_option_label("运动补偿插值", options),
            Some("运动补偿插值")
        );
        assert_eq!(find_option_label("unknown", options), None);
        assert_eq!(find_option_label("", options), None);
    }

    #[test]
    fn dialog_kinds_accept_hyphen_and_case_variants() {
        assert_eq!(
            FilterDialogKind::from_env_key("Burn-Subtitles"),
            Some(FilterDialogKind::BurnSubtitles)
        );
        assert_eq!(
            FilterDialogKind::from_env_key("FRAME_EXTRACT"),
            Some(FilterDialogKind::FrameExtract)
        );
        assert_eq!(
            FilterDialogKind::from_env_key("motion-blur"),
            Some(FilterDialogKind::MotionBlur)
        );
        assert_eq!(FilterDialogKind::from_env_key("nope"), None);
    }

    #[test]
    fn dialog_window_renders_headless_with_secondary_style() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-filter-dialog-window-test-{}",
            std::process::id()
        ));
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        let ctx = egui::Context::default();
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        for kind in FilterDialogKind::ALL {
            open(&state, kind);
            assert!(is_open(), "弹窗应处于打开状态");
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 900.0),
                    )),
                    ..egui::RawInput::default()
                };
                let mut output = ctx.run_ui(input, |_ui| show(&ctx, &mut state));
                output.textures_delta.clear();
            }
            close();
            assert!(!is_open(), "关闭后应清空弹窗状态");
        }
    }
}
