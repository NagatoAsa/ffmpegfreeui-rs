//! 画面区域选择 / 画面裁剪交互弹窗。
//!
//! 3FUI 6.5.2 的 `Form_v6_参数面板_画面区域选择窗口` 需要视频截帧预览 + 鼠标框选 +
//! 缩放/拖动；本移植暂不包含预览与框选，只提供同一裁剪参数（`宽:高:左上X:左上Y`）
//! 的编辑与示意预览（`Form_v6_参数面板_画面区域选择窗口.vb:342-357` 的解析规则）。
//! 差异已记录在交付报告：B-38 以「小窗口 + 参数编辑/示意」形态落地，拖拽框选待排期。

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::theme;
use crate::widgets;
use crate::widgets::RowLabel;

use super::hint;

/// 3FUI 裁剪参数（`Rectangle`：宽、高、左上 X、左上 Y）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CropRect {
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
}

/// 逐字复刻 3FUI `尝试解析裁剪参数`（`.vb:342-357`）：冒号分隔 4 段整数，
/// 宽/高必须 > 0，X/Y 必须 >= 0。
pub(crate) fn parse_crop_params(text: &str) -> Option<CropRect> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    if parts.len() != 4 {
        return None;
    }
    let width = parts[0].trim().parse::<i32>().ok()?;
    let height = parts[1].trim().parse::<i32>().ok()?;
    let x = parts[2].trim().parse::<i32>().ok()?;
    let y = parts[3].trim().parse::<i32>().ok()?;
    if width <= 0 || height <= 0 || x < 0 || y < 0 {
        return None;
    }
    Some(CropRect {
        width,
        height,
        x,
        y,
    })
}

/// 3FUI `同步框选到裁剪参数`: `$"{宽度}:{高度}:{X}:{Y}"`（`.vb:324`）。
///
/// 当前预览不做框选写回，保留给后续移植鼠标框选时复用。
#[allow(dead_code)]
pub(crate) fn format_crop_params(rect: CropRect) -> String {
    format!("{}:{}:{}:{}", rect.width, rect.height, rect.x, rect.y)
}

fn source_size_memory_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-crop-dialog-source-size")
}

/// 示意预览的源分辨率（对话框本地状态，不写入预设）。
fn source_size(ui: &egui::Ui) -> (String, String) {
    ui.data(|data| data.get_temp::<(String, String)>(source_size_memory_id()))
        .unwrap_or_else(|| ("1920".to_owned(), "1080".to_owned()))
}

fn parse_source_size(width: &str, height: &str) -> Option<(i32, i32)> {
    let width = width.trim().parse::<i32>().ok()?;
    let height = height.trim().parse::<i32>().ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// 示意预览：按源分辨率缩放到的矩形里画出裁剪区域。
fn preview(ui: &mut egui::Ui, theme: theme::Theme, source: (i32, i32), crop: Option<CropRect>) {
    let width = ui.available_width().clamp(160.0, 520.0);
    let aspect = source.1 as f32 / source.0 as f32;
    let size = egui::vec2(width, (width * aspect).clamp(80.0, 320.0));
    let (response, painter) = ui.allocate_painter(size, egui::Sense::hover());
    let rect = response.rect;
    painter.rect_filled(rect, 4.0, theme.input_bg);
    painter.rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0, theme.border),
        egui::StrokeKind::Inside,
    );

    if let Some(crop) = crop {
        let scale_x = rect.width() / source.0 as f32;
        let scale_y = rect.height() / source.1 as f32;
        let x = (crop.x as f32 * scale_x).clamp(0.0, rect.width());
        let y = (crop.y as f32 * scale_y).clamp(0.0, rect.height());
        let w = (crop.width as f32 * scale_x).clamp(1.0, rect.width() - x);
        let h = (crop.height as f32 * scale_y).clamp(1.0, rect.height() - y);
        let crop_rect = egui::Rect::from_min_size(rect.min + egui::vec2(x, y), egui::vec2(w, h));
        painter.rect_filled(crop_rect, 2.0, theme.accent.gamma_multiply(0.25));
        painter.rect_stroke(
            crop_rect,
            2.0,
            egui::Stroke::new(1.5, theme.accent),
            egui::StrokeKind::Inside,
        );
    }

    painter.text(
        rect.left_bottom() + egui::vec2(6.0, -6.0),
        egui::Align2::LEFT_BOTTOM,
        format!("源 {}×{}", source.0, source.1),
        egui::FontId::proportional(theme.font_small),
        theme.text_weak,
    );
}

/// 渲染画面裁剪弹窗内容（直接编辑当前预设）。
pub fn show(ui: &mut egui::Ui, preset: &mut PresetV6) {
    let theme = theme::current(ui.ctx());
    hint(
        ui,
        "画面预览与鼠标框选尚未移植；此处可直接编辑裁剪参数（宽:高:左上X:左上Y），并按源分辨率显示示意。",
    );
    ui.add_space(4.0);

    let (mut source_width, mut source_height) = source_size(ui);
    ui.horizontal(|ui| {
        let width_changed =
            widgets::text_field(ui, "crop-source-width", &mut source_width, "宽", 90.0).changed();
        ui.label("×");
        let height_changed =
            widgets::text_field(ui, "crop-source-height", &mut source_height, "高", 90.0).changed();
        hint(ui, "示意用源分辨率（不写入预设）");
        if width_changed || height_changed {
            ui.data_mut(|data| {
                data.insert_temp(
                    source_size_memory_id(),
                    (source_width.clone(), source_height.clone()),
                );
            });
        }
    });
    ui.add_space(4.0);

    widgets::labeled_row(ui, RowLabel::new("裁剪参数"), |ui| {
        widgets::text_field(
            ui,
            "crop-dialog-params",
            &mut preset.video_resolution_crop_params,
            "宽:高:左上X:左上Y",
            300.0,
        );
    });
    hint(ui, "格式应为 宽:高:左上X:左上Y；留空 = 不裁剪");

    let text = preset.video_resolution_crop_params.trim().to_owned();
    let parsed = parse_crop_params(&text);
    let source = parse_source_size(&source_width, &source_height);
    if !text.is_empty() && parsed.is_none() {
        hint(ui, "格式应为 宽:高:左上X:左上Y");
    }

    match (source, parsed) {
        (Some(source), parsed) => {
            if let Some(crop) = parsed {
                if crop.x + crop.width > source.0 || crop.y + crop.height > source.1 {
                    hint(ui, "裁剪区域超出源分辨率范围，示意将被裁到边界。");
                }
            }
            preview(ui, theme, source, parsed);
        }
        (None, _) => {
            hint(ui, "示意源分辨率必须是正整数；当前仅显示参数，不绘制示意。");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_params_parse_matches_3fui_rules() {
        // `.vb:342-357`：4 段整数，宽/高 > 0，X/Y >= 0。
        assert_eq!(
            parse_crop_params("1280:720:0:0"),
            Some(CropRect {
                width: 1280,
                height: 720,
                x: 0,
                y: 0
            })
        );
        assert_eq!(
            parse_crop_params(" 100 : 50 : 12 : 34 "),
            Some(CropRect {
                width: 100,
                height: 50,
                x: 12,
                y: 34
            })
        );
        assert_eq!(parse_crop_params(""), None);
        assert_eq!(parse_crop_params("1280:720:0"), None);
        assert_eq!(parse_crop_params("1280:720:0:0:1"), None);
        assert_eq!(parse_crop_params("a:720:0:0"), None);
        assert_eq!(parse_crop_params("0:720:0:0"), None);
        assert_eq!(parse_crop_params("1280:0:0:0"), None);
        assert_eq!(parse_crop_params("1280:720:-1:0"), None);
        assert_eq!(parse_crop_params("1280:720:0:-1"), None);
    }

    #[test]
    fn crop_params_format_roundtrips() {
        let rect = CropRect {
            width: 1280,
            height: 720,
            x: 10,
            y: 20,
        };
        assert_eq!(format_crop_params(rect), "1280:720:10:20");
        assert_eq!(parse_crop_params(&format_crop_params(rect)), Some(rect));
    }

    #[test]
    fn source_size_requires_positive_integers() {
        assert_eq!(parse_source_size("1920", "1080"), Some((1920, 1080)));
        assert_eq!(parse_source_size(" 0 ", "1080"), None);
        assert_eq!(parse_source_size("1920", "-1"), None);
        assert_eq!(parse_source_size("abc", "1080"), None);
    }
}
