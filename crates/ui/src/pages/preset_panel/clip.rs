//! 剪辑区间：粗剪/精剪/Trim 滤镜/掐头去尾/剔除中间 + 入点/出点/向前解码秒数。
//!
//! 逐字对齐 3FUI 6.5.2 `Form_v6_参数面板_剪辑区间`：剪辑模式 7 项文案、
//! 三组标题/提示原文、向前解码秒数候选表按 Designer 原样；不添加逐模式说明或警告。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::EditMethod;

use crate::events::UiCommand;
use crate::state::AppState;
use crate::theme::Theme;
use crate::widgets;

/// 剪辑模式下拉候选（3FUI `MCB_剪辑模式.Items`，Designer:287-293，逐字一致）。
///
/// 首项为空字符串（3FUI 的「未选择」），枚举值顺序与 `EditMethod` 一致。
fn edit_method_options() -> [(EditMethod, &'static str); 7] {
    [
        (EditMethod::UnknownMethod, ""),
        (EditMethod::Rough, "粗剪（立即响应，最快，取关键帧）"),
        (
            EditMethod::PreciseFromStart,
            "精剪（从头解码，需要等，重编码才准）",
        ),
        (
            EditMethod::PreciseSeek,
            "精剪（空降解码，不怎么等，重编码才准）",
        ),
        (
            EditMethod::TrimFilter,
            "Trim 滤镜（从头解码，必须重编码，最准，可剪掉要烧的字幕）",
        ),
        (
            EditMethod::CutBothEnds,
            "掐头去尾（额外需要 ffprobe，重编码才准）",
        ),
        (
            EditMethod::RemoveMiddle,
            "剔除中间（保留两边并拼接，重编码才准）",
        ),
    ]
}

/// 向前解码秒数候选（3FUI `MCB_向前解码秒数.Items`，Designer:99-106）。
const DECODE_SECONDS_OPTIONS: &[&str] = &["", "10", "20", "30", "60", "120", "360", "600"];

/// 下拉框水印（3FUI `MCB_剪辑模式.WaterText` / `MCB_向前解码秒数.WaterText`）。
const CLIP_MODE_WATER: &str = "选择剪辑模式";
const DECODE_SECONDS_WATER: &str = "秒";

/// 3FUI 标题 / 提示原文（Designer:332、:318、:257、:243、:132）。
const TITLE_CLIP_MODE: &str = "剪辑模式";
const NOTE_CLIP_MODE: &str = "仅供简单剪辑，高级需求去用剪辑软件";
const NOTE_RECODE: &str = "所有模式 必须重编码才能精确到帧，ffmpeg 复制流只能取关键帧";
const TITLE_TIME_POINT: &str = "时间点";
const NOTE_TIME_FORMAT: &str = "时间格式：秒、分:秒、时:分:秒（可带小数）";
const NOTE_ONE_POINT: &str = "可以 只写一个 来表示 从指定时间到末尾 或 从开头到指定时间";
const TITLE_DECODE: &str = "向前解码";
const NOTE_DECODE: &str = "仅限快速响应的精简，其他模式无效";

/// 命名高亮色（深色为 3FUI 原值，浅色为同色相可读变体）。
const YELLOW_GREEN_DARK: egui::Color32 = egui::Color32::from_rgb(154, 205, 50);
const YELLOW_GREEN_LIGHT: egui::Color32 = egui::Color32::from_rgb(63, 107, 0);
const GAINSBORO_DARK: egui::Color32 = egui::Color32::from_rgb(220, 220, 220);
const GAINSBORO_LIGHT: egui::Color32 = egui::Color32::from_rgb(31, 35, 40);

fn named_yellow_green(theme: &Theme) -> egui::Color32 {
    if theme.is_light() {
        YELLOW_GREEN_LIGHT
    } else {
        YELLOW_GREEN_DARK
    }
}

fn named_gainsboro(theme: &Theme) -> egui::Color32 {
    if theme.is_light() {
        GAINSBORO_LIGHT
    } else {
        GAINSBORO_DARK
    }
}

/// 重编码提示中需要单独着色的唯一短语。
const RECODE_HIGHLIGHT: &str = "必须重编码才能精确到帧";
/// 时间说明中需要单独着色的三个短语。
const TIME_HIGHLIGHTS: [&str; 3] = ["只写一个", "从指定时间到末尾", "从开头到指定时间"];

/// 构造支持 CJK 自动换行的多色 `LayoutJob`（不依赖 UI 上下文，便于测试实际 runs）。
fn rich_text_job(
    spans: &[(&str, egui::Color32)],
    font_size: f32,
    wrap_width: f32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let font = egui::FontId::proportional(font_size);
    for (text, color) in spans {
        if text.is_empty() {
            continue;
        }
        job.append(text, 0.0, egui::TextFormat::simple(font.clone(), *color));
    }
    job.wrap.max_width = wrap_width.max(1.0);
    job.wrap.break_anywhere = false;
    job.wrap.max_rows = usize::MAX;
    job
}

fn show_wrapped_job(ui: &mut egui::Ui, job: egui::text::LayoutJob) -> egui::Response {
    ui.add(egui::Label::new(job).wrap())
}

/// 重编码提示：仅“必须重编码才能精确到帧”为 YellowGreen，其余正文灰。
fn recode_note_job(theme: &Theme, wrap_width: f32) -> egui::text::LayoutJob {
    let gray = theme.text_secondary;
    let accent = named_yellow_green(theme);
    let mut spans = Vec::with_capacity(3);
    if let Some((before, after)) = NOTE_RECODE.split_once(RECODE_HIGHLIGHT) {
        spans.push((before, gray));
        spans.push((RECODE_HIGHLIGHT, accent));
        spans.push((after, gray));
    } else {
        spans.push((NOTE_RECODE, gray));
    }
    rich_text_job(&spans, theme.font_body, wrap_width)
}

/// 时间说明：仅三个时间写法为 Gainsboro，其余正文灰。
fn time_note_job(theme: &Theme, wrap_width: f32) -> egui::text::LayoutJob {
    let gray = theme.text_secondary;
    let accent = named_gainsboro(theme);
    let mut spans = Vec::with_capacity(6);
    let mut rest = NOTE_ONE_POINT;
    for needle in TIME_HIGHLIGHTS {
        if let Some((before, after)) = rest.split_once(needle) {
            if !before.is_empty() {
                spans.push((before, gray));
            }
            spans.push((needle, accent));
            rest = after;
        }
    }
    if !rest.is_empty() {
        spans.push((rest, gray));
    }
    rich_text_job(&spans, theme.font_small, wrap_width)
}

/// 渲染一段「标题 + 小号说明」（3FUI `HCL_*` 分组标题的等价形式）。
fn group_heading(ui: &mut egui::Ui, title: &str, note: &str) {
    let _ = widgets::inline_title_description(ui, title, note);
}

/// 剪辑模式下拉：首项空字符串显示为空白行，未选择时显示 3FUI 水印文本。
fn clip_method_combo(ui: &mut egui::Ui, current: &mut EditMethod) -> bool {
    let theme = crate::theme::current(ui.ctx());
    let options = edit_method_options();
    let selected = options
        .iter()
        .find(|(value, _)| value == current)
        .map_or("", |(_, label)| *label);
    let mut changed = false;
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = theme.control_height;
        let selected_text = if selected.is_empty() {
            egui::RichText::new(CLIP_MODE_WATER).color(theme.text_weak)
        } else {
            egui::RichText::new(selected).color(theme.text)
        };
        egui::ComboBox::from_id_salt("clip-method")
            .width(500.0)
            .selected_text(selected_text)
            .show_ui(ui, |ui| {
                widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                ui.set_min_width(500.0);
                for (value, label) in options {
                    if label.is_empty() {
                        // 3FUI 首项为空字符串：保留空白行（点击即清除选择）。
                        let clicked = ui
                            .add_sized(
                                egui::vec2(ui.available_width().max(120.0), 20.0),
                                egui::Button::selectable(*current == value, ""),
                            )
                            .clicked();
                        if clicked && *current != value {
                            *current = value;
                            changed = true;
                        }
                    } else if ui.selectable_value(current, value, label).changed() {
                        changed = true;
                    }
                }
            });
    });
    changed
}

/// 剪辑区间页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    widgets::page_scroll(ui, "param-clip", |ui| {
        widgets::param_flat_card(ui, |ui| {
            group_heading(ui, TITLE_CLIP_MODE, NOTE_CLIP_MODE);
            let recode_width = ui.available_width().max(1.0);
            let recode_job = recode_note_job(&theme, recode_width);
            show_wrapped_job(ui, recode_job);
            ui.add_space(4.0);
            // 3FUI `Panel2`：42 高行内放 500 宽剪辑模式下拉。
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), theme.row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    if clip_method_combo(ui, &mut state.preset.clip_method) {
                        state.preset_modified = true;
                    }
                },
            );
        });
        ui.add_space(6.0);

        widgets::param_flat_card(ui, |ui| {
            group_heading(ui, TITLE_TIME_POINT, NOTE_TIME_FORMAT);
            let time_width = ui.available_width().max(1.0);
            let time_job = time_note_job(&theme, time_width);
            show_wrapped_job(ui, time_job);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.vertical(|ui| {
                    ui.label("入点");
                    widgets::text_field(
                        ui,
                        "clip-start",
                        &mut state.preset.clip_start,
                        "入点",
                        150.0,
                    );
                });
                ui.add_space(10.0);
                ui.vertical(|ui| {
                    ui.label("出点");
                    widgets::text_field(ui, "clip-end", &mut state.preset.clip_end, "出点", 150.0);
                });
            });
        });
        ui.add_space(6.0);

        widgets::param_flat_card(ui, |ui| {
            group_heading(ui, TITLE_DECODE, NOTE_DECODE);
            ui.add_space(2.0);
            let options: Vec<String> = DECODE_SECONDS_OPTIONS
                .iter()
                .map(|value| (*value).to_owned())
                .collect();
            // 3FUI `Panel1`：42 高行内放 100 宽向前解码秒数下拉。
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), theme.row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    if widgets::editable_combo(
                        ui,
                        "clip-decode-seconds",
                        &mut state.preset.clip_decode_seconds,
                        &options,
                        100.0,
                        DECODE_SECONDS_WATER,
                    )
                    .changed()
                    {
                        state.preset_modified = true;
                    }
                },
            );
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    #[test]
    fn edit_method_labels_match_3fui_designer_verbatim() {
        let options = edit_method_options();
        assert_eq!(
            options.map(|(_, label)| label),
            [
                "",
                "粗剪（立即响应，最快，取关键帧）",
                "精剪（从头解码，需要等，重编码才准）",
                "精剪（空降解码，不怎么等，重编码才准）",
                "Trim 滤镜（从头解码，必须重编码，最准，可剪掉要烧的字幕）",
                "掐头去尾（额外需要 ffprobe，重编码才准）",
                "剔除中间（保留两边并拼接，重编码才准）",
            ]
        );
        // 枚举顺序必须与 3FUI `剪辑方法` 一致(0..6)。
        assert_eq!(options[0].0, EditMethod::UnknownMethod);
        assert_eq!(options[4].0, EditMethod::TrimFilter);
        assert_eq!(options[6].0, EditMethod::RemoveMiddle);
    }

    #[test]
    fn decode_seconds_options_match_3fui_designer() {
        assert_eq!(
            DECODE_SECONDS_OPTIONS,
            ["", "10", "20", "30", "60", "120", "360", "600"]
        );
        assert_eq!(CLIP_MODE_WATER, "选择剪辑模式");
        assert_eq!(DECODE_SECONDS_WATER, "秒");
    }

    #[test]
    fn hint_texts_match_3fui_designer() {
        assert_eq!(TITLE_CLIP_MODE, "剪辑模式");
        assert_eq!(NOTE_CLIP_MODE, "仅供简单剪辑，高级需求去用剪辑软件");
        assert_eq!(
            NOTE_RECODE,
            "所有模式 必须重编码才能精确到帧，ffmpeg 复制流只能取关键帧"
        );
        assert_eq!(TITLE_TIME_POINT, "时间点");
        assert_eq!(
            NOTE_ONE_POINT,
            "可以 只写一个 来表示 从指定时间到末尾 或 从开头到指定时间"
        );
        assert_eq!(TITLE_DECODE, "向前解码");
        assert_eq!(NOTE_DECODE, "仅限快速响应的精简，其他模式无效");
    }

    #[test]
    fn clip_hint_lists_seconds_and_clock_formats() {
        assert_eq!(
            NOTE_TIME_FORMAT,
            "时间格式：秒、分:秒、时:分:秒（可带小数）"
        );
        assert!(NOTE_TIME_FORMAT.contains("秒"));
        assert!(NOTE_TIME_FORMAT.contains("分:秒"));
        assert!(NOTE_TIME_FORMAT.contains("时:分:秒"));
        assert!(NOTE_TIME_FORMAT.contains("可带小数"));
        assert!(!NOTE_TIME_FORMAT.contains("毫秒"));
    }

    fn section_texts(job: &egui::text::LayoutJob) -> Vec<&str> {
        job.sections
            .iter()
            .map(|section| &job.text[section.byte_range.start.0..section.byte_range.end.0])
            .collect()
    }

    fn contrast_ratio(foreground: egui::Color32, background: egui::Color32) -> f32 {
        fn channel(value: u8) -> f32 {
            let c = f32::from(value) / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        fn luminance(color: egui::Color32) -> f32 {
            0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
        }
        let a = luminance(foreground);
        let b = luminance(background);
        let (lighter, darker) = if a >= b { (a, b) } else { (b, a) };
        (lighter + 0.05) / (darker + 0.05)
    }

    #[test]
    fn recode_note_highlights_only_exact_phrase() {
        for (theme, accent) in [
            (Theme::dark(), egui::Color32::from_rgb(154, 205, 50)),
            (Theme::light(), egui::Color32::from_rgb(63, 107, 0)),
        ] {
            let job = recode_note_job(&theme, 300.0);
            assert_eq!(job.text, NOTE_RECODE);
            assert_eq!(
                section_texts(&job),
                vec![
                    "所有模式 ",
                    "必须重编码才能精确到帧",
                    "，ffmpeg 复制流只能取关键帧",
                ]
            );
            let colors: Vec<_> = job.sections.iter().map(|s| s.format.color).collect();
            assert_eq!(
                colors,
                vec![theme.text_secondary, accent, theme.text_secondary]
            );
            for section in &job.sections {
                assert_eq!(
                    section.format.font_id,
                    egui::FontId::proportional(theme.font_body)
                );
                assert_eq!(section.leading_space, 0.0);
            }
            assert_eq!(job.wrap.max_width, 300.0);
            assert!(!job.wrap.break_anywhere);
            assert_eq!(job.wrap.max_rows, usize::MAX);
        }
        assert_eq!(
            named_yellow_green(&Theme::dark()),
            egui::Color32::from_rgb(154, 205, 50)
        );
        assert_ne!(named_yellow_green(&Theme::light()), Theme::light().running);
    }

    #[test]
    fn time_note_highlights_only_three_time_phrases() {
        for (theme, accent) in [
            (Theme::dark(), egui::Color32::from_rgb(220, 220, 220)),
            (Theme::light(), egui::Color32::from_rgb(31, 35, 40)),
        ] {
            let job = time_note_job(&theme, 260.0);
            assert_eq!(job.text, NOTE_ONE_POINT);
            assert_eq!(
                section_texts(&job),
                vec![
                    "可以 ",
                    "只写一个",
                    " 来表示 ",
                    "从指定时间到末尾",
                    " 或 ",
                    "从开头到指定时间",
                ]
            );
            let colors: Vec<_> = job.sections.iter().map(|s| s.format.color).collect();
            assert_eq!(
                colors,
                vec![
                    theme.text_secondary,
                    accent,
                    theme.text_secondary,
                    accent,
                    theme.text_secondary,
                    accent,
                ]
            );
            for section in &job.sections {
                assert_eq!(
                    section.format.font_id,
                    egui::FontId::proportional(theme.font_small)
                );
            }
            assert_eq!(job.wrap.max_width, 260.0);
            assert!(!job.wrap.break_anywhere);
            assert_eq!(job.wrap.max_rows, usize::MAX);
        }
        assert_eq!(
            named_gainsboro(&Theme::dark()),
            egui::Color32::from_rgb(220, 220, 220)
        );
        assert_ne!(
            named_gainsboro(&Theme::light()),
            Theme::light().text_secondary
        );
    }

    #[test]
    fn light_named_highlights_keep_readable_contrast() {
        let theme = Theme::light();
        for (name, color) in [
            ("YellowGreen", named_yellow_green(&theme)),
            ("Gainsboro", named_gainsboro(&theme)),
        ] {
            for (surface, background) in [
                ("bg", theme.bg),
                ("panel", theme.panel),
                ("card", theme.card),
            ] {
                let ratio = contrast_ratio(color, background);
                assert!(
                    ratio >= 4.5,
                    "{name} on {surface} 对比度 {ratio:.2} 低于 4.5"
                );
            }
        }
    }

    /// 关键控件顺序/宽度：3FUI Panel5/Panel3 的入点/出点为并排两列（各 150 宽、间隔 10），
    /// Panel1 的向前解码秒数下拉 100 宽；时间点两列在向前解码之上。
    #[test]
    fn clip_control_widths_and_row_alignment_match_designer() {
        use crate::layout_probe::{KIND_EDITABLE_COMBO, KIND_TEXT_FIELD, ProbeSession};
        use crate::state::{Page, ParamPage};

        let session = ProbeSession::new(1.0);
        let mut state = AppState::new(
            DataPaths::from_root(
                std::env::temp_dir()
                    .join(format!("ffmpegfreeui-rs-clip-probe-{}", std::process::id())),
            ),
            Settings::default(),
        );
        state.page = Page::ParameterPanel;
        state.param_page = ParamPage::Clip;
        for window in [(1184.0, 661.0), (1920.0, 1080.0)] {
            let records = session.render(&mut state, window.0, window.1);
            let find = |kind: &str, needle: &str| -> &crate::layout_probe::ControlRecord {
                records
                    .iter()
                    .find(|record| record.kind == kind && record.label.contains(needle))
                    .unwrap_or_else(|| panic!("缺少控件 {kind}/{needle}：{records:#?}"))
            };
            let start = find(KIND_TEXT_FIELD, "clip-start").rect;
            let end = find(KIND_TEXT_FIELD, "clip-end").rect;
            assert!(
                (start.width() - 150.0).abs() <= 1.5,
                "入点宽度应为 150：{start:?}"
            );
            assert!(
                (end.width() - 150.0).abs() <= 1.5,
                "出点宽度应为 150：{end:?}"
            );
            assert!(
                (start.center().y - end.center().y).abs() <= 2.0,
                "入点/出点应并排：{start:?} vs {end:?}"
            );
            assert!(start.left() < end.left(), "入点应在出点左侧");
            let decode = find(KIND_EDITABLE_COMBO, "clip-decode-seconds").rect;
            // 3FUI `MCB_向前解码秒数` 宽 100；`widgets::editable_combo` 有 120 的最小宽
            // widgets.rs 的固定链路占位符宽度，故可达宽度为 120+2 边框。
            assert!(
                (120.0..=122.5).contains(&decode.width()),
                "向前解码秒数下拉应为可编辑下拉的最小可达宽 120(+2)：{decode:?}"
            );
            assert!(
                decode.top() > start.bottom(),
                "向前解码应位于时间点之后：{decode:?} vs {start:?}"
            );
        }
    }

    #[test]
    fn renders_clip_page_without_panic() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-clip-ui-test")),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            output.textures_delta.clear();
        }
    }
}
