//! 画面翻转弹窗（transpose 角度 + hflip/vflip 镜像）。

use ffmpegfreeui_rs_core::preset::{FlipMirror, FlipRotation, PresetV6};

use crate::widgets;

use super::{group_block, master_switch, record_layout};

/// 3FUI `Form_v6_参数面板_画面翻转.Designer.vb:78-80,135-141` 原文（首项为空）。
const ROTATION_OPTIONS: [(FlipRotation, &str); 7] = [
    (FlipRotation::NotSelected, ""),
    (FlipRotation::Clockwise90, "顺时针旋转 90°"),
    (FlipRotation::Clockwise180, "顺时针旋转 180°"),
    (FlipRotation::Clockwise270, "顺时针旋转 270°"),
    (FlipRotation::CounterClockwise90, "逆时针旋转 90°"),
    (FlipRotation::CounterClockwise180, "逆时针旋转 180°"),
    (FlipRotation::CounterClockwise270, "逆时针旋转 270°"),
];

const MIRROR_OPTIONS: [(FlipMirror, &str); 3] = [
    (FlipMirror::NotSelected, ""),
    (FlipMirror::Horizontal, "水平镜像"),
    (FlipMirror::Vertical, "垂直镜像"),
];

fn rotation_label(rotation: FlipRotation) -> &'static str {
    ROTATION_OPTIONS
        .iter()
        .find(|(value, _)| *value == rotation)
        .map_or("", |(_, label)| *label)
}

fn mirror_label(mirror: FlipMirror) -> &'static str {
    MIRROR_OPTIONS
        .iter()
        .find(|(value, _)| *value == mirror)
        .map_or("", |(_, label)| *label)
}

fn is_enabled(preset: &PresetV6) -> bool {
    preset.video_flip_rotation != FlipRotation::NotSelected
        || preset.video_flip_mirror != FlipMirror::NotSelected
}

fn set_enabled(preset: &mut PresetV6, enabled: bool) {
    if !enabled {
        preset.video_flip_rotation = FlipRotation::NotSelected;
        preset.video_flip_mirror = FlipMirror::NotSelected;
    } else {
        if preset.video_flip_rotation == FlipRotation::NotSelected
            && preset.video_flip_mirror == FlipMirror::NotSelected
        {
            preset.video_flip_rotation = FlipRotation::Clockwise90;
        }
    }
}

/// 渲染画面翻转弹窗内容（草稿 preset）。
///
/// 3FUI 顺序（`Form_v6_参数面板_画面翻转.Designer.vb`）：总开关 →
/// `HCL_角度翻转`(13 Silver)→ `MCB_角度翻转` 220×32 →
/// `HCL_镜像翻转` → `MCB_镜像翻转` 180×32；没有额外说明段落。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    let mut enabled = is_enabled(preset);
    if master_switch(
        ui,
        "dialog-flip-enable",
        "画面翻转总开关 / 勾选才会启用",
        &mut enabled,
    ) {
        set_enabled(preset, enabled);
    }
    ui.add_enabled_ui(enabled, |ui| {
        group_block(ui, "角度翻转", "");
        let response = egui::ComboBox::from_id_salt("dialog-flip-rotation")
            .selected_text(rotation_label(preset.video_flip_rotation))
            .width(220.0) // Designer `MCB_角度翻转` 220×32。
            .show_ui(ui, |ui| {
                widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                for (rotation, label) in ROTATION_OPTIONS {
                    ui.selectable_value(&mut preset.video_flip_rotation, rotation, label);
                }
            })
            .response;
        record_layout("combo", "角度翻转", Some(220.0), &response);

        group_block(ui, "镜像翻转", "");
        let response = egui::ComboBox::from_id_salt("dialog-flip-mirror")
            .selected_text(mirror_label(preset.video_flip_mirror))
            .width(180.0) // Designer `MCB_镜像翻转` 180×32。
            .show_ui(ui, |ui| {
                widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                for (mirror, label) in MIRROR_OPTIONS {
                    ui.selectable_value(&mut preset.video_flip_mirror, mirror, label);
                }
            })
            .response;
        record_layout("combo", "镜像翻转", Some(180.0), &response);
    });
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试预设，可读性更好。

    use super::*;

    #[test]
    fn options_match_3fui_designer() {
        // 3FUI `Form_v6_参数面板_画面翻转.Designer.vb:78-80,135-141`。
        assert_eq!(
            ROTATION_OPTIONS,
            [
                (FlipRotation::NotSelected, ""),
                (FlipRotation::Clockwise90, "顺时针旋转 90°"),
                (FlipRotation::Clockwise180, "顺时针旋转 180°"),
                (FlipRotation::Clockwise270, "顺时针旋转 270°"),
                (FlipRotation::CounterClockwise90, "逆时针旋转 90°"),
                (FlipRotation::CounterClockwise180, "逆时针旋转 180°"),
                (FlipRotation::CounterClockwise270, "逆时针旋转 270°"),
            ]
        );
        assert_eq!(
            MIRROR_OPTIONS,
            [
                (FlipMirror::NotSelected, ""),
                (FlipMirror::Horizontal, "水平镜像"),
                (FlipMirror::Vertical, "垂直镜像"),
            ]
        );
    }

    #[test]
    fn layout_matches_3fui_control_order_and_widths() {
        // Designer：总开关 → HCL_角度翻转(220) → HCL_镜像翻转(180)，无额外说明段落。
        use super::super::{tests_support, FilterDialogKind};
        let mut preset = PresetV6::default();
        preset.video_flip_rotation = FlipRotation::Clockwise90;
        let trace = tests_support::trace(FilterDialogKind::Flip, &mut preset, 384.0);
        assert_eq!(
            tests_support::summary(&trace),
            vec![
                ("switch", "画面翻转总开关 / 勾选才会启用".to_owned(), None),
                ("heading", "角度翻转".to_owned(), None),
                ("combo", "角度翻转".to_owned(), Some(220)),
                ("heading", "镜像翻转".to_owned(), None),
                ("combo", "镜像翻转".to_owned(), Some(180)),
            ]
        );
    }

    #[test]
    fn enable_roundtrip_sets_default_rotation() {
        let mut preset = PresetV6::default();
        assert!(!is_enabled(&preset));
        set_enabled(&mut preset, true);
        assert_eq!(preset.video_flip_rotation, FlipRotation::Clockwise90);
        preset.video_flip_mirror = FlipMirror::Horizontal;
        set_enabled(&mut preset, false);
        assert_eq!(preset.video_flip_rotation, FlipRotation::NotSelected);
        assert_eq!(preset.video_flip_mirror, FlipMirror::NotSelected);
    }
}
