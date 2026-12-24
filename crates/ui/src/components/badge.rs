//! 统一状态徽标：保留 `widgets::chip` 的 20px 高/圆角/α40 填充视觉，颜色按主题语义映射。
//!
//! 用于版本/组件状态、诊断严重度、定位失败提示等新代码；
//! 既有 `widgets::chip(ui, text, color)` 调用点不批量迁移。文本必须自带含义，不能只靠颜色。

use eframe::egui;

use crate::theme::Theme;

/// 状态语义色档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatusTone {
    /// 中性（次要文本色）。
    Neutral,
    /// 信息（强调色）。
    Info,
    /// 成功。
    Success,
    /// 警告。
    Warning,
    /// 危险/错误。
    Danger,
}

impl StatusTone {
    fn color(self, theme: &Theme) -> egui::Color32 {
        match self {
            Self::Neutral => theme.text_secondary,
            Self::Info => theme.accent,
            Self::Success => theme.success,
            Self::Warning => theme.warning,
            Self::Danger => theme.error,
        }
    }
}

/// 统一状态徽标（复用 `widgets::chip` 视觉；颜色取当前主题语义 token）。
pub fn status_badge(ui: &mut egui::Ui, text: &str, tone: StatusTone) -> egui::Response {
    let theme = crate::theme::current(ui.ctx());
    crate::widgets::chip(ui, text, tone.color(&theme))
}

#[cfg(test)]
mod tests {
    use super::*;

    use eframe::egui;

    use crate::theme::Theme;

    fn collect_texts(output: &egui::FullOutput) -> Vec<(String, Vec<egui::Color32>)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, Vec<egui::Color32>)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    text.galley
                        .job
                        .sections
                        .iter()
                        .map(|section| section.format.color)
                        .collect(),
                )),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn status_badge_tones() {
        let tones = [
            (StatusTone::Neutral, "中性"),
            (StatusTone::Info, "信息"),
            (StatusTone::Success, "成功"),
            (StatusTone::Warning, "警告"),
            (StatusTone::Danger, "危险"),
        ];
        for theme in [Theme::dark(), Theme::light()] {
            let label = if theme.is_light() { "light" } else { "dark" };
            let ctx = egui::Context::default();
            theme.apply(&ctx, 1.0);
            let mut heights = Vec::new();
            let mut texts = Vec::new();
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(400.0, 300.0),
                    )),
                    ..egui::RawInput::default()
                };
                let mut frame = ctx.run_ui(input, |ui| {
                    heights.clear();
                    for (tone, text) in tones {
                        let response = status_badge(ui, text, tone);
                        heights.push(response.rect.height());
                    }
                });
                texts = collect_texts(&frame);
                frame.textures_delta.clear();
            }
            for (tone, text) in tones {
                let expected = match tone {
                    StatusTone::Neutral => theme.text_secondary,
                    StatusTone::Info => theme.accent,
                    StatusTone::Success => theme.success,
                    StatusTone::Warning => theme.warning,
                    StatusTone::Danger => theme.error,
                };
                let (painted, colors) = texts
                    .iter()
                    .find(|(painted, _)| painted == text)
                    .unwrap_or_else(|| panic!("{label} 未绘制徽标 {text}: {texts:?}"));
                assert_eq!(painted, text);
                assert!(
                    colors.iter().all(|color| *color == expected),
                    "{label} {text} 颜色应为 {expected:?}，实际 {colors:?}"
                );
            }
            assert_eq!(heights.len(), tones.len());
            assert!(
                heights.iter().all(|height| (*height - 20.0).abs() < 0.01),
                "{label} 状态徽标应保持 20px 高度：{heights:?}"
            );
        }
    }
}
