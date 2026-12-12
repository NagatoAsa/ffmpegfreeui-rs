//! 剪辑区间：粗剪/精剪/Trim 滤镜/掐头去尾/剔除中间 + 入点/出点/向前解码秒数。
//!
//! 逐字对齐 3FUI 6.5.2 `Form_v6_参数面板_剪辑区间`：剪辑模式 7 项文案、
//! 三组标题/提示原文、向前解码秒数候选表按 Designer 原样；不添加逐模式说明或警告。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::EditMethod;

use crate::events::UiCommand;
use crate::state::AppState;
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
const NOTE_TIME_FORMAT: &str = "时间格式：时:分:秒.毫秒";
const NOTE_ONE_POINT: &str = "可以 只写一个 来表示 从指定时间到末尾 或 从开头到指定时间";
const TITLE_DECODE: &str = "向前解码";
const NOTE_DECODE: &str = "仅限快速响应的精简，其他模式无效";

/// 渲染一段「标题 + 小号说明」（3FUI `HCL_*` 分组标题的等价形式）。
fn group_heading(ui: &mut egui::Ui, title: &str, note: &str) {
    let theme = crate::theme::current(ui.ctx());
    let _ = widgets::param_group_title(ui, title);
    if !note.is_empty() {
        widgets::wrapped_label(ui, note, theme.text_secondary, theme.font_small);
    }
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
        widgets::param_page_title(ui, "剪辑区间", "");

        widgets::param_flat_card(ui, |ui| {
            group_heading(ui, TITLE_CLIP_MODE, NOTE_CLIP_MODE);
            widgets::wrapped_label(ui, NOTE_RECODE, theme.text_secondary, theme.font_small);
            ui.add_space(6.0);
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
        ui.add_space(10.0);

        widgets::param_flat_card(ui, |ui| {
            group_heading(ui, TITLE_TIME_POINT, NOTE_TIME_FORMAT);
            widgets::wrapped_label(ui, NOTE_ONE_POINT, theme.text_secondary, theme.font_small);
            ui.add_space(6.0);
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
        ui.add_space(10.0);

        widgets::param_flat_card(ui, |ui| {
            group_heading(ui, TITLE_DECODE, NOTE_DECODE);
            ui.add_space(4.0);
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
        assert_eq!(NOTE_TIME_FORMAT, "时间格式：时:分:秒.毫秒");
        assert_eq!(
            NOTE_ONE_POINT,
            "可以 只写一个 来表示 从指定时间到末尾 或 从开头到指定时间"
        );
        assert_eq!(TITLE_DECODE, "向前解码");
        assert_eq!(NOTE_DECODE, "仅限快速响应的精简，其他模式无效");
    }

    /// 关键控件顺序/宽度：3FUI Panel5/Panel3 的入点/出点为并排两列（各 150 宽、间隔 10），
    /// Panel1 的向前解码秒数下拉 100 宽；时间点两列在向前解码之上。
    #[test]
    fn clip_control_widths_and_row_alignment_match_designer() {
        use crate::layout_probe::{ProbeSession, KIND_EDITABLE_COMBO, KIND_TEXT_FIELD};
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
