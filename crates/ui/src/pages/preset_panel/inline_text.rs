//! 参数面板页私有的行内富文本工具。
//!
//! 3FUI 的 `HtmlColorLabel` 允许在同一个标签里混合字号/颜色并用标签自带的
//! 基线排版；用多个横向 `Label` 拼接会在片段之间额外插入布局间距，换行时
//! 也容易让说明掉到错误的左缘。这里统一生成一个可换行的 `LayoutJob`，
//! 片段间距只来自文案本身，不把布局间距重复叠进文字。

use eframe::egui;

use crate::theme::Theme;

/// 参数页使用的命名强调色角色（不是运行/暂停/完成一类状态色）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NamedAccent {
    Orange,
    Goldenrod,
    OliveDrab,
    YellowGreen,
    CornflowerBlue,
    MediumPurple,
    MediumSeaGreen,
    IndianRed,
    Gainsboro,
    Violet,
}

impl NamedAccent {
    /// 全部角色，用于调色板对比度/唯一性回归。
    #[cfg(test)]
    pub(super) const ALL: [Self; 10] = [
        Self::Orange,
        Self::Goldenrod,
        Self::OliveDrab,
        Self::YellowGreen,
        Self::CornflowerBlue,
        Self::MediumPurple,
        Self::MediumSeaGreen,
        Self::IndianRed,
        Self::Gainsboro,
        Self::Violet,
    ];
}

/// 3FUI 原版命名色（深色主题逐项保留）。
const DARK_ORANGE: egui::Color32 = egui::Color32::from_rgb(255, 165, 0);
const DARK_GOLDENROD: egui::Color32 = egui::Color32::from_rgb(218, 165, 32);
const DARK_OLIVE_DRAB: egui::Color32 = egui::Color32::from_rgb(107, 142, 35);
const DARK_YELLOW_GREEN: egui::Color32 = egui::Color32::from_rgb(154, 205, 50);
const DARK_CORNFLOWER_BLUE: egui::Color32 = egui::Color32::from_rgb(100, 149, 237);
const DARK_MEDIUM_PURPLE: egui::Color32 = egui::Color32::from_rgb(147, 112, 219);
const DARK_MEDIUM_SEA_GREEN: egui::Color32 = egui::Color32::from_rgb(60, 179, 113);
const DARK_INDIAN_RED: egui::Color32 = egui::Color32::from_rgb(205, 92, 92);
const DARK_GAINSBORO: egui::Color32 = egui::Color32::from_rgb(220, 220, 220);
const DARK_VIOLET: egui::Color32 = egui::Color32::from_rgb(238, 130, 238);

/// 浅色主题同色相可读变体：在浅色页面白底、面板/控件表面及卡片表面
/// 上均保持 WCAG 对比度 >= 4.5；深色主题不使用这些替换值。
const LIGHT_ORANGE: egui::Color32 = egui::Color32::from_rgb(154, 79, 0);
const LIGHT_GOLDENROD: egui::Color32 = egui::Color32::from_rgb(122, 90, 0);
const LIGHT_OLIVE_DRAB: egui::Color32 = egui::Color32::from_rgb(80, 108, 24);
const LIGHT_YELLOW_GREEN: egui::Color32 = egui::Color32::from_rgb(63, 107, 0);
const LIGHT_CORNFLOWER_BLUE: egui::Color32 = egui::Color32::from_rgb(36, 87, 166);
const LIGHT_MEDIUM_PURPLE: egui::Color32 = egui::Color32::from_rgb(103, 64, 176);
const LIGHT_MEDIUM_SEA_GREEN: egui::Color32 = egui::Color32::from_rgb(20, 108, 66);
const LIGHT_INDIAN_RED: egui::Color32 = egui::Color32::from_rgb(163, 58, 58);
const LIGHT_GAINSBORO: egui::Color32 = egui::Color32::from_rgb(55, 55, 55);
const LIGHT_VIOLET: egui::Color32 = egui::Color32::from_rgb(122, 34, 132);

/// 主题感知的命名强调色：深色保留 3FUI 命名色，浅色取同色相深色可读变体。
pub(super) fn named(theme: &Theme, accent: NamedAccent) -> egui::Color32 {
    if theme.is_light() {
        match accent {
            NamedAccent::Orange => LIGHT_ORANGE,
            NamedAccent::Goldenrod => LIGHT_GOLDENROD,
            NamedAccent::OliveDrab => LIGHT_OLIVE_DRAB,
            NamedAccent::YellowGreen => LIGHT_YELLOW_GREEN,
            NamedAccent::CornflowerBlue => LIGHT_CORNFLOWER_BLUE,
            NamedAccent::MediumPurple => LIGHT_MEDIUM_PURPLE,
            NamedAccent::MediumSeaGreen => LIGHT_MEDIUM_SEA_GREEN,
            NamedAccent::IndianRed => LIGHT_INDIAN_RED,
            NamedAccent::Gainsboro => LIGHT_GAINSBORO,
            NamedAccent::Violet => LIGHT_VIOLET,
        }
    } else {
        match accent {
            NamedAccent::Orange => DARK_ORANGE,
            NamedAccent::Goldenrod => DARK_GOLDENROD,
            NamedAccent::OliveDrab => DARK_OLIVE_DRAB,
            NamedAccent::YellowGreen => DARK_YELLOW_GREEN,
            NamedAccent::CornflowerBlue => DARK_CORNFLOWER_BLUE,
            NamedAccent::MediumPurple => DARK_MEDIUM_PURPLE,
            NamedAccent::MediumSeaGreen => DARK_MEDIUM_SEA_GREEN,
            NamedAccent::IndianRed => DARK_INDIAN_RED,
            NamedAccent::Gainsboro => DARK_GAINSBORO,
            NamedAccent::Violet => DARK_VIOLET,
        }
    }
}

/// 标题与同行说明的固定间距（逻辑像素，沿用参数页 10px 标题说明间距）。
pub(super) const HEADING_NOTE_GAP: f32 = 10.0;

/// 行内富文本片段。
#[derive(Clone, Debug)]
pub(super) struct Piece {
    text: String,
    color: egui::Color32,
    font: egui::FontId,
    leading_space: f32,
}

impl Piece {
    /// 正文字号的普通片段。
    pub(super) fn body(text: impl Into<String>, color: egui::Color32, theme: &Theme) -> Self {
        Self {
            text: text.into(),
            color,
            font: egui::FontId::proportional(theme.font_body),
            leading_space: 0.0,
        }
    }

    /// 分组标题字号片段。
    pub(super) fn heading(text: impl Into<String>, color: egui::Color32, theme: &Theme) -> Self {
        Self {
            text: text.into(),
            color,
            font: egui::FontId::proportional(theme.font_section),
            leading_space: 0.0,
        }
    }

    /// 等宽代码/命令片段：用于 `-map`、`-crf` 一类命令行开关。
    pub(super) fn code(text: impl Into<String>, color: egui::Color32, theme: &Theme) -> Self {
        Self {
            text: text.into(),
            color,
            font: egui::FontId::monospace(theme.font_mono),
            leading_space: 0.0,
        }
    }

    /// 调整片段字号（保留比例字体）。
    pub(super) fn with_size(mut self, size: f32) -> Self {
        self.font = egui::FontId::proportional(size);
        self
    }

    /// 设置该片段之前的固定逻辑间距（不写入文本，不会产生连续空格）。
    pub(super) fn with_gap(mut self, gap: f32) -> Self {
        self.leading_space = gap;
        self
    }
}

/// 把多个片段排成一个可换行的富文本标签。
///
/// `leading_space` 只由调用方显式设置（如标题到说明的 10px），其余片段紧邻
/// 拼接；文案中的中英文/命令空格由调用方按原文放入片段。换行沿用 epaint
/// 的 CJK 断行规则（`break_anywhere = false`），每行左缘回到标签左轴。
pub(super) fn rich_line(ui: &mut egui::Ui, pieces: Vec<Piece>) -> egui::Response {
    let wrap_width = ui.available_width().max(1.0);
    let mut job = egui::text::LayoutJob::default();
    for piece in pieces {
        if piece.text.is_empty() {
            continue;
        }
        job.append(
            &piece.text,
            piece.leading_space,
            egui::TextFormat {
                font_id: piece.font,
                color: piece.color,
                ..Default::default()
            },
        );
    }
    job.wrap.max_width = wrap_width;
    job.wrap.break_anywhere = false;
    job.wrap.max_rows = usize::MAX;
    ui.add(egui::Label::new(job).wrap())
}

/// 标题 + 单色同行说明：共用同一个 `LayoutJob`，混排字号仍按基线对齐；
/// 宽窗同一行，窄窗自然换行且每行共用左轴。
pub(super) fn heading_toned(
    ui: &mut egui::Ui,
    title: &str,
    description: &str,
    description_color: egui::Color32,
) -> egui::Response {
    let theme = crate::theme::current(ui.ctx());
    let mut pieces = vec![Piece::heading(title, theme.text, &theme)];
    if !description.is_empty() {
        pieces.push(Piece::body(description, description_color, &theme).with_gap(HEADING_NOTE_GAP));
    }
    rich_line(ui, pieces)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::UiCommand;
    use crate::pages::preset_panel::{frame, quality, stream_control, video_encoder};
    use crate::state::AppState;
    use crate::theme;
    use eframe::egui;
    use ffmpegfreeui_rs_core::preset::VideoEncoderType;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn relative_luminance(color: egui::Color32) -> f64 {
        fn linear(channel: u8) -> f64 {
            let c = f64::from(channel) / 255.0;
            if c <= 0.04045 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
    }

    fn contrast_ratio(a: egui::Color32, b: egui::Color32) -> f64 {
        let la = relative_luminance(a);
        let lb = relative_luminance(b);
        let (lighter, darker) = if la >= lb { (la, lb) } else { (lb, la) };
        (lighter + 0.05) / (darker + 0.05)
    }

    #[test]
    fn dark_named_accents_keep_exact_3fui_palette() {
        let dark = theme::Theme::dark();
        let expected = [
            (NamedAccent::Orange, (255, 165, 0)),
            (NamedAccent::Goldenrod, (218, 165, 32)),
            (NamedAccent::OliveDrab, (107, 142, 35)),
            (NamedAccent::YellowGreen, (154, 205, 50)),
            (NamedAccent::CornflowerBlue, (100, 149, 237)),
            (NamedAccent::MediumPurple, (147, 112, 219)),
            (NamedAccent::MediumSeaGreen, (60, 179, 113)),
            (NamedAccent::IndianRed, (205, 92, 92)),
            (NamedAccent::Gainsboro, (220, 220, 220)),
            (NamedAccent::Violet, (238, 130, 238)),
        ];
        for (accent, (r, g, b)) in expected {
            assert_eq!(
                named(&dark, accent),
                egui::Color32::from_rgb(r, g, b),
                "深色主题必须保留 3FUI 命名色：{accent:?}"
            );
        }
    }

    #[test]
    fn light_named_accents_keep_distinct_roles_and_readability_on_real_surfaces() {
        let light = theme::Theme::light();
        let surfaces = [
            ("white", egui::Color32::WHITE),
            ("page_bg", light.bg),
            ("panel", light.panel),
            ("control_surface", light.control_surface),
            ("card", light.card),
        ];
        let mut seen = std::collections::HashSet::new();
        for accent in NamedAccent::ALL {
            let color = named(&light, accent);
            assert!(
                seen.insert((color.r(), color.g(), color.b())),
                "浅色命名角色 {accent:?} 与其它角色重复：{color:?}"
            );
            for (name, background) in surfaces {
                let ratio = contrast_ratio(color, background);
                assert!(
                    ratio >= 4.5,
                    "浅色命名色 {accent:?} {color:?} 在 {name} {background:?} 上对比度仅 {ratio:.2}"
                );
            }
        }
        let yellow_green = named(&light, NamedAccent::YellowGreen);
        let cornflower = named(&light, NamedAccent::CornflowerBlue);
        assert_ne!(yellow_green, cornflower, "编码器/流类型角色不能塌缩为同色");
        assert_ne!(yellow_green, light.running);
        assert_ne!(cornflower, light.completed);
        assert_ne!(
            named(&light, NamedAccent::Orange),
            named(&light, NamedAccent::Goldenrod)
        );
    }

    fn rendered_section_colors(
        page: fn(&mut AppState, &mut egui::Ui, &std::sync::mpsc::Sender<UiCommand>),
        configure: impl FnOnce(&mut AppState),
    ) -> Vec<egui::Color32> {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-inline-palette-{}-{}",
            std::process::id(),
            line!()
        ));
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        state.theme = theme::Theme::light();
        configure(&mut state);
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        theme::install_fonts(&ctx, "");
        state.theme.apply(&ctx, 1.0);
        let mut colors = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 2000.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(1400.0, 2000.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| page(&mut state, ui, &cmd_tx),
                );
            });
            colors.clear();
            fn walk(shape: &egui::Shape, colors: &mut Vec<egui::Color32>) {
                match shape {
                    egui::Shape::Text(text) => {
                        for section in &text.galley.job.sections {
                            if !colors.contains(&section.format.color) {
                                colors.push(section.format.color);
                            }
                        }
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, colors);
                        }
                    }
                    _ => {}
                }
            }
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut colors);
            }
            output.textures_delta.clear();
        }
        colors
    }

    #[test]
    fn light_theme_pages_render_named_roles_instead_of_dark_literals() {
        let light = theme::Theme::light();
        let dark = theme::Theme::dark();
        type PageRender = fn(&mut AppState, &mut egui::Ui, &std::sync::mpsc::Sender<UiCommand>);
        type PageConfigure = fn(&mut AppState);
        let cases: [(&str, PageRender, PageConfigure, &[NamedAccent]); 4] = [
            (
                "frame",
                frame::render,
                |state| {
                    state.preset.video_resolution_auto_scale_filter = "scale".to_owned();
                },
                &[
                    NamedAccent::Orange,
                    NamedAccent::Goldenrod,
                    NamedAccent::OliveDrab,
                    NamedAccent::MediumPurple,
                ],
            ),
            (
                "quality",
                quality::render,
                |_| {},
                &[
                    NamedAccent::Orange,
                    NamedAccent::Goldenrod,
                    NamedAccent::Gainsboro,
                    NamedAccent::YellowGreen,
                    NamedAccent::CornflowerBlue,
                    NamedAccent::IndianRed,
                    NamedAccent::MediumPurple,
                ],
            ),
            (
                "stream_control",
                stream_control::render,
                |_| {},
                &[
                    NamedAccent::CornflowerBlue,
                    NamedAccent::MediumSeaGreen,
                    NamedAccent::MediumPurple,
                    NamedAccent::Gainsboro,
                    NamedAccent::YellowGreen,
                    NamedAccent::IndianRed,
                ],
            ),
            (
                "video_encoder",
                video_encoder::render,
                |state| {
                    state.preset.video_encoder_type = VideoEncoderType::Video;
                    state.preset.video_encoder_category = "H.264/AVC".to_owned();
                    state.preset.video_encoder_codec = "libx264".to_owned();
                },
                &[
                    NamedAccent::Orange,
                    NamedAccent::MediumPurple,
                    NamedAccent::YellowGreen,
                    NamedAccent::CornflowerBlue,
                    NamedAccent::IndianRed,
                    NamedAccent::Violet,
                ],
            ),
        ];
        for (page_name, page, configure, expected) in cases {
            let colors = rendered_section_colors(page, configure);
            for accent in expected {
                let light_color = named(&light, *accent);
                assert!(
                    colors.contains(&light_color),
                    "浅色真实页面 {page_name} 未使用命名角色 {accent:?}={light_color:?}"
                );
                let dark_literal = named(&dark, *accent);
                assert!(
                    !colors.contains(&dark_literal),
                    "浅色真实页面 {page_name} 仍残留深色字面值 {accent:?}={dark_literal:?}"
                );
                for (surface_name, background) in [
                    ("bg", light.bg),
                    ("panel", light.panel),
                    ("control_surface", light.control_surface),
                    ("card", light.card),
                ] {
                    assert!(
                        contrast_ratio(light_color, background) >= 4.5,
                        "{page_name} 的 {accent:?} 在 {surface_name} 上对比不足"
                    );
                }
            }
        }
    }
}
