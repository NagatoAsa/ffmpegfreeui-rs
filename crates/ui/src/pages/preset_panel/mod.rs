//! 参数面板：左侧二级导航 + 全部子页（总览/预设管理/输出/解码/编码器/质量/画面帧/色彩/
//! 音频/剪辑/滤镜排序/自定义参数/流控制/附加内容/帧服务器）。
//!
//! 容器与二级导航（本文件只做路由与各页共用的小工具）；各子页由对应模块实现。

pub mod audio;
pub mod clip;
pub mod color;
pub mod custom_args;
pub mod decode;
pub mod extras;
pub mod filter_order;
pub mod filters_dialogs;
pub mod frame;
pub mod frame_server;
pub mod manager;
pub mod output;
pub mod overview;
pub mod quality;
pub mod stream_control;
pub mod stream_selector;
pub mod video_encoder;

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::events::UiCommand;
use crate::pages::{sub_nav, sub_nav_panel};
use crate::state::{AppState, ParamPage, PARAM_NAV};
use crate::widgets;

/// 参数面板容器：二级导航 210px + 子页内容。
pub fn show(state: &mut AppState, ui: &mut egui::Ui, cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    sub_nav_panel("param-subnav", theme.subnav_width, &theme).show(ui, |ui| {
        let filter = state.nav_filter.clone();
        if let Some(page) = sub_nav(
            ui,
            "param-subnav-scroll",
            PARAM_NAV,
            state.param_page,
            &filter,
            ParamPage::title,
        ) {
            state.param_page = page;
        }
    });

    egui::Frame::NONE
        .inner_margin(egui::Margin::same(20))
        .show(ui, |ui| {
            render_param_page(state, ui, cmd_tx);
        });
}

/// 子页路由。
fn render_param_page(state: &mut AppState, ui: &mut egui::Ui, cmd_tx: &Sender<UiCommand>) {
    match state.param_page {
        ParamPage::Overview => overview::render(state, ui, cmd_tx),
        ParamPage::Manager => manager::render(state, ui, cmd_tx),
        ParamPage::Output => output::render(state, ui, cmd_tx),
        ParamPage::Decode => decode::render(state, ui, cmd_tx),
        ParamPage::VideoEncoder => video_encoder::render(state, ui, cmd_tx),
        ParamPage::Frame => frame::render(state, ui, cmd_tx),
        ParamPage::Quality => quality::render(state, ui, cmd_tx),
        ParamPage::Color => color::render(state, ui, cmd_tx),
        ParamPage::Audio => audio::render(state, ui, cmd_tx),
        ParamPage::Clip => clip::render(state, ui, cmd_tx),
        ParamPage::FilterOrder => filter_order::render(state, ui, cmd_tx),
        ParamPage::CustomArgs => custom_args::render(state, ui, cmd_tx),
        ParamPage::StreamControl => stream_control::render(state, ui, cmd_tx),
        ParamPage::Extras => extras::render(state, ui, cmd_tx),
        ParamPage::FrameServer => frame_server::render(state, ui, cmd_tx),
    }
}

// ---------------------------------------------------------------------------
// 子页共用小工具
// ---------------------------------------------------------------------------

/// 本机 ffmpeg 是否支持该视频编码器（能力未探测完成时视为支持，避免启动瞬间全灰）。
///
/// `is_sentinel`：该条目是 3FUI 的哨兵项（`copy` 复制流 / `-vn` 禁用视频），
/// 它们不是真实编码器、不会出现在 `ffmpeg -encoders` 中，但永远可用。
#[must_use]
pub fn video_encoder_available(state: &AppState, command_name: &str, is_sentinel: bool) -> bool {
    if is_sentinel {
        return true;
    }
    match &state.capabilities {
        Some(capabilities) => {
            capabilities.encoders.contains(command_name)
                || capabilities
                    .encoders
                    .contains(&command_name.to_ascii_lowercase())
        }
        None => true,
    }
}

/// 本机 ffmpeg 是否支持该音频编码器（`is_sentinel` 同视频侧：`copy` / `-an` 永远可用）。
#[must_use]
pub fn audio_encoder_available(state: &AppState, command_name: &str, is_sentinel: bool) -> bool {
    if is_sentinel {
        return true;
    }
    match &state.capabilities {
        Some(capabilities) => capabilities.encoders.contains(command_name),
        None => true,
    }
}

/// 缩放滤镜候选。
#[must_use]
pub fn scale_filter_options() -> &'static [&'static str] {
    &["", "scale", "scale_cuda", "zscale", "libplacebo"]
}

/// 缩放算法候选（对应 `scale` 的 `flags`）。
#[must_use]
pub fn scale_algorithm_options() -> &'static [&'static str] {
    &[
        "",
        "fast_bilinear",
        "bilinear",
        "bicubic",
        "experimental",
        "neighbor",
        "area",
        "bicublin",
        "gauss",
        "sinc",
        "lanczos",
        "spline",
    ]
}

/// 声道数候选。
#[must_use]
pub fn audio_channels_options() -> &'static [&'static str] {
    &[
        "",
        "mono",
        "stereo",
        "2.1",
        "4.0",
        "5.0",
        "5.1",
        "6.1",
        "7.1",
        "hexagonal",
        "octagonal",
    ]
}

/// 位深候选。
#[must_use]
pub fn audio_bit_depth_options() -> &'static [&'static str] {
    &["", "s8", "s16", "s24", "s32", "s64"]
}

/// 采样率候选。
#[must_use]
pub fn audio_sample_rate_options() -> &'static [&'static str] {
    &[
        "", "192000", "96000", "48000", "44100", "32000", "24000", "22050", "16000", "11025",
        "8000",
    ]
}

/// 带中文显示文本的下拉框（选项为「值 → 显示文本」对；值写入预设，显示中文）。
pub fn combo_labeled_field(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash + std::fmt::Debug,
    selected: &mut String,
    options: &[(String, String)],
    width: f32,
    tooltip: Option<&str>,
) -> widgets::FieldResponse {
    let theme = crate::theme::current(ui.ctx());
    let mut changed = false;
    let response = ui
        .push_id(id_salt, |ui| {
            ui.scope(|ui| {
                ui.spacing_mut().interact_size.y = theme.control_height;
                let selected_text = options
                    .iter()
                    .find(|(value, _)| value == selected)
                    .map(|(_, label)| label.clone())
                    .unwrap_or_else(|| {
                        if selected.trim().is_empty() {
                            "（空）".to_owned()
                        } else {
                            selected.clone()
                        }
                    });
                egui::ComboBox::from_id_salt("labeled-field")
                    .width(width)
                    .selected_text(selected_text)
                    .show_ui(ui, |ui| {
                        widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                        ui.set_min_width(width);
                        for (value, label) in options {
                            if ui
                                .selectable_value(selected, value.clone(), label)
                                .changed()
                            {
                                changed = true;
                            }
                        }
                    })
                    .response
            })
            .inner
        })
        .inner;
    let response = match tooltip {
        Some(tooltip) => response.on_hover_text(tooltip),
        None => response,
    };
    widgets::FieldResponse { response, changed }
}

/// 复制一行文本 + 「复制」按钮（参数总览/预设管理共用）。
pub fn copy_line(ui: &mut egui::Ui, state: &mut AppState, label: &str, text: &str) {
    ui.horizontal(|ui| {
        let copy = widgets::secondary_button(ui, "复制");
        if copy.clicked() {
            ui.ctx().copy_text(text.to_owned());
            state.info_at(copy.rect, format!("已复制{label}到剪贴板"));
        }
        ui.label(
            egui::RichText::new(format!("复制{label}"))
                .size(state.theme.font_small)
                .color(state.theme.text_secondary),
        );
    });
}

/// 由字符串解析 f64（失败返回 `fallback`）。
#[must_use]
pub fn parse_f64(text: &str, fallback: f64) -> f64 {
    text.trim().parse::<f64>().unwrap_or(fallback)
}

/// 写入 f64 为预设字符串（去掉多余的 `.0`）。
#[must_use]
pub fn format_number(value: f64, decimals: usize) -> String {
    if value.fract().abs() < 1e-9 {
        format!("{}", value as i64)
    } else {
        let mut text = format!("{value:.decimals$}");
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
        text
    }
}

// ---------------------------------------------------------------------------
// 参数总览 / 命令行模板（core::preset::overview 实现，UI 只做适配）
// ---------------------------------------------------------------------------

/// 一行参数总览文本（core `OverviewLine` 的 UI 别名；`danger` = 红色警告行）。
pub use ffmpegfreeui_rs_core::preset::overview::OverviewLine as PreviewLine;

/// 生成参数总览行（调用 core `render_overview`；`dry_run = true` 跳过文件存在性检查，
/// 避免参数面板实时刷新时对「尚未选择外部文件」产生误导警告）。
#[must_use]
pub fn preset_overview_lines(preset: &PresetV6) -> Vec<PreviewLine> {
    ffmpegfreeui_rs_core::preset::overview::render_overview(preset, true)
}

/// 生成命令行模板（core `render_command_template`：`generate_plan` + `display_plan`，
/// 占位符为 `<输入文件>` / `<输出文件>` / `<媒体总时长>`）。
#[must_use]
pub fn preset_command_preview(preset: &PresetV6) -> String {
    ffmpegfreeui_rs_core::preset::overview::render_command_template(
        preset,
        "<输入文件>",
        "<输出文件>",
        "<媒体总时长>",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
    use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegVersion};
    use std::collections::HashSet;
    use std::path::PathBuf;

    fn state_with_encoders(names: &[&str]) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-encoder-avail-test-{}",
            std::process::id()
        ));
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        state.capabilities = Some(FfmpegCapabilities {
            version: FfmpegVersion::new(8, 1, 0),
            raw_version: String::new(),
            encoders: names.iter().map(|name| (*name).to_owned()).collect(),
            filters: HashSet::new(),
            hwaccels: HashSet::new(),
            formats: HashSet::new(),
            probed_at: 0,
            executable: PathBuf::from("ffmpeg"),
        });
        state
    }

    /// 回归（用户反馈）：`copy` / `-vn` / `-an` 是哨兵命令而非真实编码器，
    /// `ffmpeg -encoders` 列表里没有它们，但永远应该可用（流复制/禁用）。
    #[test]
    fn copy_and_disabled_sentinels_are_always_available() {
        let state = state_with_encoders(&[]);
        assert!(video_encoder_available(&state, "copy", true));
        assert!(video_encoder_available(&state, "-vn", true));
        assert!(audio_encoder_available(&state, "copy", true));
        assert!(audio_encoder_available(&state, "-an", true));
        // 未标记为特殊项时仍按真实编码器能力判定（防止误把所有项放行）。
        assert!(!video_encoder_available(&state, "copy", false));
    }

    #[test]
    fn real_encoders_follow_capability_probe() {
        let state = state_with_encoders(&["libx264", "aac"]);
        assert!(video_encoder_available(&state, "libx264", false));
        assert!(!video_encoder_available(&state, "libx265", false));
        assert!(!video_encoder_available(&state, "hevc_nvenc", false));
        assert!(audio_encoder_available(&state, "aac", false));
        assert!(!audio_encoder_available(&state, "libopus", false));
        // 大小写容错（视频侧原有行为）。
        assert!(video_encoder_available(&state, "LIBX264", false));
    }

    #[test]
    fn unknown_capabilities_treat_encoders_as_available() {
        let mut state = state_with_encoders(&[]);
        state.capabilities = None;
        assert!(video_encoder_available(&state, "libsvtav1", false));
        assert!(audio_encoder_available(&state, "libopus", false));
    }

    /// 参数面板路由/二级导航：与 3FUI `Form_v6_参数面板.ModernTabListControl1.Items`
    /// 的 20 项（15 页 + 5 分隔符）顺序完全一致；15 个 ParamPage 全部可达且只出现一次。
    ///
    /// 依据：inventory-3fui.json `Form_v6_参数面板` items(6.5.2)与 6.6.8 §5.0
    /// 「参数面板框架（标签页顺序）」一致（6.6.8 未改标签顺序）。
    #[test]
    fn param_nav_matches_3fui_tab_list_order() {
        use crate::state::NavEntry;

        let expected = [
            "参数总览",
            "预设管理",
            "—",
            "输出文件设置",
            "解码设置",
            "—",
            "视频参数 | 编码器",
            "视频参数 | 画面帧",
            "视频参数 | 质量",
            "视频参数 | 色彩管理",
            "—",
            "音频参数",
            "—",
            "剪辑区间",
            "滤镜排序",
            "自定义参数",
            "流控制",
            "—",
            "附加内容",
            "视频帧服务器",
        ];
        let actual: Vec<&str> = PARAM_NAV
            .iter()
            .map(|entry| match entry {
                NavEntry::Page(page) => page.title(),
                NavEntry::Separator => "—",
                NavEntry::Section(_) => "##",
            })
            .collect();
        assert_eq!(
            actual, expected,
            "参数面板二级导航顺序必须与 3FUI 标签页一致"
        );
        assert_eq!(
            PARAM_NAV
                .iter()
                .filter(|entry| matches!(entry, NavEntry::Separator))
                .count(),
            5,
            "3FUI 用 5 个不可点击分隔符分组"
        );

        let routed: Vec<ParamPage> = PARAM_NAV
            .iter()
            .filter_map(|entry| match entry {
                NavEntry::Page(page) => Some(*page),
                _ => None,
            })
            .collect();
        let mut unique = routed.clone();
        unique.sort_by_key(|page| page.id());
        unique.dedup();
        assert_eq!(unique.len(), 15, "15 个参数页都应可达且不重复");
        assert_eq!(
            routed.first().copied(),
            Some(ParamPage::Overview),
            "默认/首个标签应为参数总览"
        );

        let state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-nav-default")),
            Settings::default(),
        );
        assert_eq!(
            state.param_page,
            ParamPage::Overview,
            "参数面板默认选中参数总览（3FUI Designer 默认页）"
        );
    }
}
