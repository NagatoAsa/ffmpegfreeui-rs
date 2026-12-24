//! 共享语法高亮 UI 原语：把 core 的 [`ColorSpan`] 转成 egui `LayoutJob`/可选文本块。
//!
//! 唯一颜色入口 [`span_color`] 只读 [`Theme::log_colors`]；唯一拼接入口 [`append_spans`]
//! 做边界/字符边界/重叠校验并补齐默认色，保证 `job.text == text`；[`syntax_job`] 面向
//! 命令行/关键日志等单块只读文本；[`HighlightedText`] 提供单块缓存（实例由页面状态持有）。
//! 日志虚拟化/选择冻结/行缓存仍由 `pages::queue_log::LogView` 负责，本模块不含滚动语义。

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use eframe::egui;
use ffmpegfreeui_rs_core::queue::log::{ColorSpan, TokenKind, highlight_spans};

use crate::theme::Theme;

/// 高亮文本的布局样式（字体/基础色/换行宽度/行高/是否可选）。
#[derive(Clone, Debug, PartialEq)]
pub struct HighlightedTextStyle {
    /// 文本字体。
    pub font: egui::FontId,
    /// 普通文本（非高亮片段）的基础色。
    pub base_color: egui::Color32,
    /// 换行宽度（逻辑点）；`f32::INFINITY` 表示不换行。
    pub wrap_width: f32,
    /// 固定行高（逻辑点）；`None` 由字体决定。
    pub line_height: Option<f32>,
    /// 是否允许文本选择。
    pub selectable: bool,
}

/// Token 语义色：按 [`Theme::log_colors`] 的 13 色顺序映射，不新增颜色。
#[must_use]
pub fn span_color(theme: &Theme, kind: TokenKind) -> egui::Color32 {
    let colors = theme.log_colors();
    match kind {
        TokenKind::Error => colors[0],
        TokenKind::Warning => colors[1],
        TokenKind::System => colors[2],
        TokenKind::Input => colors[3],
        TokenKind::Output => colors[4],
        TokenKind::StreamNumber => colors[5],
        TokenKind::StreamType => colors[6],
        TokenKind::Key => colors[7],
        TokenKind::Value => colors[8],
        TokenKind::Format => colors[9],
        TokenKind::Path => colors[10],
        TokenKind::Option => colors[11],
        TokenKind::Progress => colors[12],
    }
}

/// 把高亮片段追加到 `LayoutJob`。
///
/// 越界、溢出、非字符边界、零长度片段跳过；重叠片段按起点先到先得（同起点保留输入顺序）。
/// 剩余文本始终用 `base_color` 补齐，保证拼接结果不丢字、不改变原文、不 panic。
pub fn append_spans(
    job: &mut egui::text::LayoutJob,
    text: &str,
    spans: &[ColorSpan],
    font: &egui::FontId,
    theme: &Theme,
    base_color: egui::Color32,
) {
    if text.is_empty() {
        return;
    }
    let base_format = || egui::TextFormat {
        font_id: font.clone(),
        color: base_color,
        ..Default::default()
    };
    if spans.is_empty() {
        job.append(text, 0.0, base_format());
        return;
    }
    let mut valid: Vec<(usize, usize, TokenKind)> = spans
        .iter()
        .filter_map(|span| {
            let end = span.start.checked_add(span.len)?;
            if span.start >= end || end > text.len() {
                return None;
            }
            if !text.is_char_boundary(span.start) || !text.is_char_boundary(end) {
                return None;
            }
            Some((span.start, end, span.kind))
        })
        .collect();
    // 稳定按起点排序；同起点保留输入顺序（先到先得），重叠片段由 cursor 过滤。
    valid.sort_by_key(|&(start, _, _)| start);
    let mut cursor = 0usize;
    for (start, end, kind) in valid {
        if start < cursor {
            continue;
        }
        if cursor < start {
            job.append(&text[cursor..start], 0.0, base_format());
        }
        job.append(
            &text[start..end],
            0.0,
            egui::TextFormat {
                font_id: font.clone(),
                color: span_color(theme, kind),
                ..Default::default()
            },
        );
        cursor = end;
        if cursor >= text.len() {
            break;
        }
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0, base_format());
    }
}

/// 构造只读高亮文本的 `LayoutJob`（内部调用 core `highlight_spans` + [`append_spans`]）。
///
/// 超长文本由 core 的 16 KiB UTF-16 守卫返回空片段，此处自动回落纯文本（完整保留原文）。
/// 不缓存；需要跨帧缓存时使用 [`HighlightedText`]。
#[must_use]
pub fn syntax_job(
    text: &str,
    theme: &Theme,
    font: &egui::FontId,
    base_color: egui::Color32,
    wrap_width: f32,
    line_height: Option<f32>,
) -> egui::text::LayoutJob {
    let spans = highlight_spans(text);
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = if wrap_width.is_finite() {
        wrap_width.max(1.0)
    } else {
        f32::INFINITY
    };
    job.wrap.break_anywhere = false;
    job.wrap.max_rows = usize::MAX;
    append_spans(&mut job, text, &spans, font, theme, base_color);
    if let Some(line_height) = line_height {
        for section in &mut job.sections {
            section.format.line_height = Some(line_height);
            section.format.valign = egui::Align::TOP;
        }
    }
    job
}

/// 单块高亮文本的缓存键（文本/主题/字体/换行宽/行高/可选/基础色任一变化都重建）。
#[derive(PartialEq)]
struct HighlightCacheKey {
    text_hash: u64,
    text_len: usize,
    theme: Theme,
    font: egui::FontId,
    wrap_width_bits: u32,
    line_height_bits: Option<u32>,
    selectable: bool,
    base_color: egui::Color32,
}

impl HighlightCacheKey {
    fn new(text: &str, theme: &Theme, style: &HighlightedTextStyle, wrap_width: f32) -> Self {
        let mut hasher = DefaultHasher::new();
        text.hash(&mut hasher);
        Self {
            text_hash: hasher.finish(),
            text_len: text.len(),
            theme: *theme,
            font: style.font.clone(),
            wrap_width_bits: wrap_width.to_bits(),
            line_height_bits: style.line_height.map(f32::to_bits),
            selectable: style.selectable,
            base_color: style.base_color,
        }
    }
}

struct HighlightCache {
    key: HighlightCacheKey,
    job: egui::text::LayoutJob,
}

/// 可选缓存/可选文本的只读高亮块（实例由页面状态持有；缓存最多保留当前一项）。
#[derive(Default)]
pub struct HighlightedText {
    cache: Option<HighlightCache>,
    #[cfg(test)]
    builds: usize,
}

impl HighlightedText {
    /// 渲染高亮文本（`selectable` 由 `style.selectable` 决定）。
    ///
    /// `id_salt` 用于隔离同页多个实例（仅取哈希，稳定且唯一即可）。缓存键包含最终换行宽度：
    /// 内容/主题/字体/可用宽度/行高/基础色/可选状态变化都会重建。
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        id_salt: impl std::hash::Hash,
        text: &str,
        theme: &Theme,
        style: &HighlightedTextStyle,
    ) -> egui::Response {
        let available_width = ui.available_width();
        let effective_wrap = if style.wrap_width.is_finite() {
            style.wrap_width.min(available_width.max(1.0)).max(1.0)
        } else {
            f32::INFINITY
        };
        let key = HighlightCacheKey::new(text, theme, style, effective_wrap);
        let rebuild = self.cache.as_ref().is_none_or(|cache| cache.key != key);
        if rebuild {
            let job = syntax_job(
                text,
                theme,
                &style.font,
                style.base_color,
                effective_wrap,
                style.line_height,
            );
            self.cache = Some(HighlightCache { key, job });
            #[cfg(test)]
            {
                self.builds += 1;
            }
        }
        let job = self.cache.as_ref().expect("缓存已在上方填充").job.clone();
        let mut hasher = DefaultHasher::new();
        id_salt.hash(&mut hasher);
        let salt = ("ffmpegfreeui-rs-highlighted-text", hasher.finish());
        ui.push_id(salt, |ui| {
            if effective_wrap.is_finite() {
                ui.set_max_width(effective_wrap);
                ui.add(
                    egui::Label::new(job)
                        .wrap_mode(egui::TextWrapMode::Wrap)
                        .selectable(style.selectable),
                )
            } else {
                ui.add(
                    egui::Label::new(job)
                        .wrap_mode(egui::TextWrapMode::Extend)
                        .selectable(style.selectable),
                )
            }
        })
        .inner
    }

    /// 清空缓存（主题/字体变更可由调用方主动调用；缓存键本身也包含这些维度）。
    pub fn invalidate(&mut self) {
        self.cache = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use eframe::egui;
    use ffmpegfreeui_rs_core::queue::log::{ColorSpan, TokenKind, highlight_spans};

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

    fn render_highlighted(
        ctx: &egui::Context,
        highlighted: &mut HighlightedText,
        text: &str,
        theme: &Theme,
        style: &HighlightedTextStyle,
    ) -> Vec<(String, Vec<egui::Color32>)> {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(700.0, 400.0),
            )),
            ..egui::RawInput::default()
        };
        let mut frame = ctx.run_ui(input, |ui| {
            highlighted.show(ui, "highlight-test", text, theme, style);
        });
        let texts = collect_texts(&frame);
        frame.textures_delta.clear();
        texts
    }

    #[test]
    fn syntax_highlight_spans_and_colors() {
        let dark = Theme::dark();
        let light = Theme::light();
        assert_eq!(
            span_color(&dark, TokenKind::Warning),
            egui::Color32::from_rgb(215, 174, 101)
        );
        assert_eq!(
            span_color(&dark, TokenKind::Option),
            egui::Color32::from_rgb(176, 158, 225)
        );
        let kinds = [
            TokenKind::Error,
            TokenKind::Warning,
            TokenKind::System,
            TokenKind::Input,
            TokenKind::Output,
            TokenKind::StreamNumber,
            TokenKind::StreamType,
            TokenKind::Key,
            TokenKind::Value,
            TokenKind::Format,
            TokenKind::Path,
            TokenKind::Option,
            TokenKind::Progress,
        ];
        for (theme, label) in [(&dark, "dark"), (&light, "light")] {
            let colors = theme.log_colors();
            for (index, kind) in kinds.iter().enumerate() {
                assert_eq!(
                    span_color(theme, *kind),
                    colors[index],
                    "{label} 的 {kind:?} 应映射到 log_colors[{index}]"
                );
            }
        }
        let spans = highlight_spans("Stream #0:0: Video: h264, yuv420p, 1920x1080");
        assert!(
            spans
                .iter()
                .any(|span| span.kind == TokenKind::StreamNumber)
        );
        assert!(spans.iter().any(|span| span.kind == TokenKind::StreamType));
        assert!(spans.iter().any(|span| span.kind == TokenKind::Format));
        // 错误整行优先。
        let error_spans = highlight_spans("Error while decoding");
        assert_eq!(error_spans.len(), 1);
        assert_eq!(error_spans[0].kind, TokenKind::Error);
    }

    #[test]
    fn append_spans_keeps_full_text_for_invalid_spans() {
        let theme = Theme::dark();
        let font = egui::FontId::proportional(14.0);
        let text = "视频编码器：libx264 emoji🙂 参数 -c:v libx264";
        let label = "视频编码器：";
        let label_len = label.len();
        let valid_start = text.find("libx264").expect("测试文本应包含 libx264");
        let valid_end = valid_start + "libx264".len();
        // 故意乱序并混入越界、切在中文/emoji 中间、重叠与溢出片段。
        let spans = vec![
            ColorSpan {
                start: valid_start,
                len: "libx264".len(),
                kind: TokenKind::Format,
            },
            ColorSpan {
                start: 0,
                len: label_len,
                kind: TokenKind::Key,
            },
            ColorSpan {
                start: text.len() + 8,
                len: 4,
                kind: TokenKind::Error,
            },
            ColorSpan {
                start: 1,
                len: 2,
                kind: TokenKind::Path,
            },
            ColorSpan {
                start: valid_start + 2,
                len: 10,
                kind: TokenKind::Warning,
            },
            ColorSpan {
                start: text.len() - 1,
                len: 4,
                kind: TokenKind::Option,
            },
            ColorSpan {
                start: usize::MAX,
                len: usize::MAX,
                kind: TokenKind::Error,
            },
            ColorSpan {
                start: valid_end,
                len: 0,
                kind: TokenKind::Value,
            },
        ];
        let mut job = egui::text::LayoutJob::default();
        append_spans(&mut job, text, &spans, &font, &theme, theme.text);
        assert_eq!(job.text, text, "非法/乱序片段不得丢字或改变原文");
        let color_at = |offset: usize| -> egui::Color32 {
            let section = job
                .sections
                .iter()
                .find(|section| {
                    section.byte_range.start.0 <= offset && offset < section.byte_range.end.0
                })
                .unwrap_or_else(|| panic!("偏移 {offset} 未被任何 section 覆盖"));
            section.format.color
        };
        assert_eq!(color_at(0), span_color(&theme, TokenKind::Key));
        let plain_offset = text.find("emoji").expect("测试文本应包含普通片段");
        assert_eq!(color_at(plain_offset), theme.text);
        assert_eq!(color_at(valid_start), span_color(&theme, TokenKind::Format));
        // 重叠片段不得覆盖先到的有效片段。
        assert_eq!(
            color_at(valid_start + 3),
            span_color(&theme, TokenKind::Format)
        );

        let mut empty = egui::text::LayoutJob::default();
        append_spans(&mut empty, "", &spans, &font, &theme, theme.text);
        assert_eq!(empty.text, "");

        let mut plain = egui::text::LayoutJob::default();
        append_spans(&mut plain, text, &[], &font, &theme, theme.text);
        assert_eq!(plain.text, text);
        assert!(
            plain
                .sections
                .iter()
                .all(|section| section.format.color == theme.text)
        );
    }

    #[test]
    fn syntax_job_highlights_command_and_respects_style() {
        let theme = Theme::dark();
        let font = egui::FontId::monospace(12.5);
        let text = "ffmpeg -hide_banner -i \"path/with space.mkv\" -c:v h264 -t 30s out.mp4";
        let job = syntax_job(text, &theme, &font, theme.text, 320.0, Some(20.0));
        assert_eq!(job.text, text);
        assert!((job.wrap.max_width - 320.0).abs() < f32::EPSILON);
        assert!(!job.wrap.break_anywhere);
        for section in &job.sections {
            assert_eq!(section.format.font_id, font);
            assert_eq!(section.format.line_height, Some(20.0));
            assert_eq!(section.format.valign, egui::Align::TOP);
        }
        let colors: Vec<egui::Color32> = job
            .sections
            .iter()
            .map(|section| section.format.color)
            .collect();
        assert!(colors.contains(&span_color(&theme, TokenKind::Option)));
        assert!(colors.contains(&span_color(&theme, TokenKind::Path)));
        assert!(colors.contains(&span_color(&theme, TokenKind::Format)));
        assert!(colors.contains(&span_color(&theme, TokenKind::Value)));

        let unwrapped = syntax_job(text, &theme, &font, theme.text, f32::INFINITY, None);
        assert!(unwrapped.wrap.max_width.is_infinite());
        assert!(
            unwrapped
                .sections
                .iter()
                .all(|section| section.format.line_height.is_none())
        );

        let error_job = syntax_job(
            "Error while decoding",
            &theme,
            &font,
            theme.text,
            200.0,
            None,
        );
        assert!(
            error_job
                .sections
                .iter()
                .all(|section| section.format.color == span_color(&theme, TokenKind::Error))
        );
    }

    #[test]
    fn syntax_job_oversized_non_error_text_stays_plain() {
        let theme = Theme::dark();
        let font = egui::FontId::monospace(12.5);
        let text = "x".repeat(16 * 1024 + 1);
        let job = syntax_job(&text, &theme, &font, theme.text, f32::INFINITY, None);
        assert_eq!(job.text, text, "超长文本必须完整保留");
        assert!(
            job.sections
                .iter()
                .all(|section| section.format.color == theme.text),
            "超长非错误文本不应有高亮色"
        );
    }

    #[test]
    fn highlighted_text_rebuilds_on_theme_font_width_change() {
        let ctx = egui::Context::default();
        let dark = Theme::dark();
        let light = Theme::light();
        let mut highlighted = HighlightedText::default();
        let text = "Stream #0:0: Video: h264";
        let mut style = HighlightedTextStyle {
            font: egui::FontId::proportional(14.0),
            base_color: dark.text,
            wrap_width: 300.0,
            line_height: Some(20.0),
            selectable: true,
        };

        // 相同输入连续渲染：缓存命中，只构建一次。
        let _ = render_highlighted(&ctx, &mut highlighted, text, &dark, &style);
        let _ = render_highlighted(&ctx, &mut highlighted, text, &dark, &style);
        let _ = render_highlighted(&ctx, &mut highlighted, text, &dark, &style);
        assert_eq!(highlighted.builds, 1, "相同输入应命中缓存");

        // 主题变化：重建，并按新主题颜色绘制。
        let texts = render_highlighted(&ctx, &mut highlighted, text, &light, &style);
        assert_eq!(highlighted.builds, 2, "主题变化应重建缓存");
        let (_, colors) = texts
            .iter()
            .find(|(painted, _)| painted == text)
            .expect("应绘制高亮文本");
        assert!(
            colors.contains(&span_color(&light, TokenKind::StreamNumber)),
            "主题切换后应使用浅色 token：{colors:?}"
        );

        // 字体变化。
        style.font = egui::FontId::proportional(15.0);
        let _ = render_highlighted(&ctx, &mut highlighted, text, &dark, &style);
        assert_eq!(highlighted.builds, 3, "字体变化应重建缓存");

        // 换行宽度变化。
        style.wrap_width = 260.0;
        let _ = render_highlighted(&ctx, &mut highlighted, text, &dark, &style);
        assert_eq!(highlighted.builds, 4, "换行宽度变化应重建缓存");

        // 文本内容变化。
        let other_text = "Stream #0:1: Audio: aac";
        let _ = render_highlighted(&ctx, &mut highlighted, other_text, &dark, &style);
        assert_eq!(highlighted.builds, 5, "文本变化应重建缓存");

        // 基础色 / 行高 / 可选状态变化。
        style.base_color = dark.text_secondary;
        let _ = render_highlighted(&ctx, &mut highlighted, other_text, &dark, &style);
        assert_eq!(highlighted.builds, 6, "基础色变化应重建缓存");
        style.line_height = None;
        let _ = render_highlighted(&ctx, &mut highlighted, other_text, &dark, &style);
        assert_eq!(highlighted.builds, 7, "行高变化应重建缓存");
        style.selectable = false;
        let _ = render_highlighted(&ctx, &mut highlighted, other_text, &dark, &style);
        assert_eq!(highlighted.builds, 8, "可选状态变化应重建缓存");

        // 再次相同输入命中；手动 invalidate 后重建。
        let _ = render_highlighted(&ctx, &mut highlighted, other_text, &dark, &style);
        assert_eq!(highlighted.builds, 8);
        highlighted.invalidate();
        let _ = render_highlighted(&ctx, &mut highlighted, other_text, &dark, &style);
        assert_eq!(highlighted.builds, 9, "invalidate 后应重建缓存");
    }
}
