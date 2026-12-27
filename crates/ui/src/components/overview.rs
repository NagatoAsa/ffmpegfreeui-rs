//! 参数总览唯一渲染器：行号、固定行号槽、类别前缀色、警告整行、20px 行距、CJK 换行与回退文本。
//!
//! 页面（预设参数总览、查看任务参数、预设管理预览）只通过本组件渲染总览文本；
//! 类别/警告/名称长度全部来自 core [`OverviewLine`] 元数据，UI 不按文本猜测颜色。
//! 组件不持有全局状态；滚动位置由 egui 按 `id_salt` 记忆。文本只读（复制按钮由页面提供）。
//!
//! 几何约定：`List` 表面占满组件当前可用区域；行号槽固定贴左/顶/底（不随滚动），
//! 仅左上/左下圆角；正文位于槽右侧并整体滚动；每逻辑行一个行号（含视觉换行时只在首行
//! 显示一次），续行不重复编号。

use eframe::egui;
use ffmpegfreeui_rs_core::preset::overview::{OverviewCategory, OverviewDocument, OverviewLine};

use crate::theme::Theme;

/// 行号槽内左右最小内边距（与预设参数总览页既有几何一致）。
const LINE_NUMBER_H_PADDING: f32 = 4.0;
/// 可用高度非有限时的回退高度（逻辑点）。
const FALLBACK_HEIGHT: f32 = 240.0;
/// `List` 表面的正文右内边距（逻辑点）：与左侧 10px 对称；即使调用方把
/// `config.padding.right` 留 0（历史配置/查看参数窗口），也保证文字不贴框右缘。
const OVERVIEW_LIST_RIGHT_PADDING: i8 = 10;

/// 总览表面：`List` 自绘 `list_surface` 圆角表面；`None` 复用外层已有 frame。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverviewSurface {
    /// 自绘圆角 `list_surface` 表面（预设参数总览/查看参数）。
    List,
    /// 不自绘表面（预设管理预览外层已有 `list_shell_frame`）。
    None,
}

/// 共享总览视图配置（页面只配布局，不碰颜色规则）。
#[derive(Clone)]
pub struct OverviewViewConfig {
    /// 是否显示固定行号槽（预设总览/查看参数 true；预设管理预览 false）。
    pub show_line_numbers: bool,
    /// 表面绘制方式。
    pub surface: OverviewSurface,
    /// 内容内边距；显示行号时正文左缘为 `gutter_width + gutter_gap`，否则用 `padding.left`。
    pub padding: egui::Margin,
    /// 正文字体（预设总览 `theme.font_body`；管理预览可沿用 `theme.font_small`）。
    pub font: egui::FontId,
    /// 固定视觉行高（逻辑点）；预设总览/查看参数 `Some(20.0)`，管理预览 `None`。
    pub line_height: Option<f32>,
    /// 是否启用 CJK 自动换行。
    pub wrap: bool,
    /// 行号槽最小宽度（逻辑点，默认 29.0）。
    pub gutter_min_width: f32,
    /// 行号槽右缘与正文首行之间的固定间隔（逻辑点，默认 10.0）。
    pub gutter_gap: f32,
}

impl Default for OverviewViewConfig {
    fn default() -> Self {
        Self {
            show_line_numbers: true,
            surface: OverviewSurface::List,
            padding: egui::Margin {
                left: 10,
                // 右侧与左侧对称保留内容内边距：滚动条不一定出现（内容较短时），
                // 不能只依赖 `bar_inner_margin`，否则文字会贴住框右缘。
                right: OVERVIEW_LIST_RIGHT_PADDING,
                top: 8,
                bottom: 10,
            },
            // 与 `Theme` 默认 `font_body` 一致；页面通常按自身既有字号显式覆盖。
            font: egui::FontId::proportional(13.3),
            line_height: Some(20.0),
            wrap: true,
            gutter_min_width: 29.0,
            gutter_gap: 10.0,
        }
    }
}

/// 共享总览视图（构建器）。
#[derive(Clone)]
pub struct OverviewView<'a> {
    /// 滚动区/子 UI 的稳定 id 源（每个页面/窗口唯一）。
    pub id_salt: &'a str,
    /// 当前主题（唯一颜色来源）。
    pub theme: Theme,
    /// 已拆行的总览行。
    pub lines: &'a [OverviewLine],
    /// 无行时显示的文本（回退文本不参与类别着色/编号）。
    pub fallback: &'a str,
    /// 布局与字体配置。
    pub config: OverviewViewConfig,
}

/// 一帧渲染输出（布局/滚动测试钩子）。
#[derive(Debug, Clone, Copy)]
pub struct OverviewViewOutput {
    /// 滚动区 id。
    pub scroll_id: egui::Id,
    /// 滚动视口矩形（含滚动条占位之外的可见内容区）。
    pub inner_rect: egui::Rect,
    /// 滚动内容总高度（逻辑点，按 20px 行距/换行后高度累加）。
    pub content_height: f32,
    /// 本帧渲染的逻辑行数（含回退文本行；空回退文本为 0）。
    pub rendered_lines: usize,
}

/// 类别色映射：视频→`overview_video`，音频→`overview_audio`，其它→`overview_other`。
#[must_use]
pub fn category_color(theme: &Theme, category: OverviewCategory) -> egui::Color32 {
    match category {
        OverviewCategory::Video => theme.overview_video,
        OverviewCategory::Audio => theme.overview_audio,
        OverviewCategory::Other => theme.overview_other,
    }
}

/// 警告整行色：`overview_warning`（独立于 `theme.error`，满足深/浅对比度）。
#[must_use]
pub fn warning_color(theme: &Theme) -> egui::Color32 {
    theme.overview_warning
}

/// 从 core 文档渲染（把 lines + fallback 一起传入，避免页面各取字段）。
pub fn show_document(
    ui: &mut egui::Ui,
    theme: Theme,
    doc: &OverviewDocument,
    id_salt: &str,
    config: OverviewViewConfig,
) -> OverviewViewOutput {
    OverviewView {
        id_salt,
        theme,
        lines: doc.lines(),
        fallback: &doc.fallback,
        config,
    }
    .show(ui)
}

/// 行号槽底色：深色用 `list_header_separator`，浅色在列表底与分隔色间取可读中间色。
fn gutter_fill(theme: &Theme) -> egui::Color32 {
    if theme.is_light() {
        theme
            .list_surface
            .lerp_to_gamma(theme.list_header_separator, 0.25)
    } else {
        theme.list_header_separator
    }
}

/// 行号槽只保留左侧圆角，贴合列表表面左缘。
fn gutter_corners(theme: &Theme) -> egui::CornerRadius {
    let radius = theme.corner_lg();
    egui::CornerRadius {
        nw: radius.nw,
        ne: 0,
        sw: radius.sw,
        se: 0,
    }
}

/// 逻辑像素内留白收敛到 egui `Margin` 的整数点值。
fn margin_px(value: f32) -> i8 {
    value.round().clamp(0.0, f32::from(i8::MAX)) as i8
}

/// 以 egui 实测的最宽行号确定统一行号槽宽；各行共享同一槽宽，正文左缘不随位数跳动。
fn number_gutter_width(
    ui: &egui::Ui,
    line_count: usize,
    font: &egui::FontId,
    color: egui::Color32,
    min_width: f32,
) -> f32 {
    let widest = (1..=line_count)
        .map(|number| {
            ui.painter()
                .layout_no_wrap(number.to_string(), font.clone(), color)
                .size()
                .x
        })
        .fold(0.0_f32, f32::max);
    (widest.ceil() + 2.0 * LINE_NUMBER_H_PADDING).max(min_width)
}

fn text_format(font: &egui::FontId, color: egui::Color32) -> egui::TextFormat {
    egui::TextFormat {
        font_id: font.clone(),
        color,
        ..Default::default()
    }
}

/// 单个逻辑行的 `LayoutJob`：警告整行 → 类别色名称前缀 + 正文色；越界/非边界 `label_len`
/// 回退整行正文色；续行（`label_len=0`）整行正文色。
fn body_job(
    theme: &Theme,
    line: &OverviewLine,
    font: &egui::FontId,
    wrap_width: f32,
    line_height: Option<f32>,
) -> egui::text::LayoutJob {
    let mut job = new_line_job(wrap_width);
    let text = line.text.as_str();
    if !text.is_empty() {
        if line.warning {
            job.append(text, 0.0, text_format(font, warning_color(theme)));
        } else if line.label_len > 0
            && line.label_len <= text.len()
            && text.is_char_boundary(line.label_len)
        {
            job.append(
                &text[..line.label_len],
                0.0,
                text_format(font, category_color(theme, line.category)),
            );
            if line.label_len < text.len() {
                job.append(&text[line.label_len..], 0.0, text_format(font, theme.text));
            }
        } else {
            job.append(text, 0.0, text_format(font, theme.text));
        }
    }
    apply_line_height(&mut job, line_height);
    job
}

/// 纯文本行（行号/回退文本）的 `LayoutJob`。
fn plain_job(
    text: &str,
    font: &egui::FontId,
    color: egui::Color32,
    wrap_width: f32,
    line_height: Option<f32>,
) -> egui::text::LayoutJob {
    let mut job = new_line_job(wrap_width);
    if !text.is_empty() {
        job.append(text, 0.0, text_format(font, color));
    }
    apply_line_height(&mut job, line_height);
    job
}

fn new_line_job(wrap_width: f32) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = if wrap_width.is_finite() {
        wrap_width.max(1.0)
    } else {
        f32::INFINITY
    };
    // 优先在空格/中文边界换行；极端超长无空格路径由 epaint 兜底断点处理。
    job.wrap.break_anywhere = false;
    job.wrap.max_rows = usize::MAX;
    job
}

fn apply_line_height(job: &mut egui::text::LayoutJob, line_height: Option<f32>) {
    if let Some(line_height) = line_height {
        for section in &mut job.sections {
            section.format.line_height = Some(line_height);
            section.format.valign = egui::Align::TOP;
        }
    }
}

impl<'a> OverviewView<'a> {
    /// 在当前可用区域渲染总览（`List` 占满可用宽高；`None` 同样占用区域但仅铺内容）。
    ///
    /// 返回的 [`OverviewViewOutput`] 可用于页面记录滚动钩子/布局测试。
    pub fn show(self, ui: &mut egui::Ui) -> OverviewViewOutput {
        let OverviewView {
            id_salt,
            theme,
            lines,
            fallback,
            config,
        } = self;
        let available = ui.available_size();
        let width = available.x.max(1.0);
        let height = if available.y.is_finite() && available.y > 0.0 {
            available.y
        } else {
            FALLBACK_HEIGHT
        };
        let (editor_rect, _) =
            ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
        let show_line_numbers = config.show_line_numbers;
        let gutter_width = if show_line_numbers {
            number_gutter_width(
                ui,
                lines.len(),
                &config.font,
                theme.text,
                config.gutter_min_width,
            )
        } else {
            0.0
        };
        if matches!(config.surface, OverviewSurface::List) {
            ui.painter()
                .rect_filled(editor_rect, theme.corner_lg(), theme.list_surface);
        }
        if show_line_numbers {
            let gutter_rect = egui::Rect::from_min_max(
                editor_rect.min,
                egui::pos2(
                    (editor_rect.left() + gutter_width).min(editor_rect.right()),
                    editor_rect.bottom(),
                ),
            );
            ui.painter().with_clip_rect(editor_rect).rect_filled(
                gutter_rect,
                gutter_corners(&theme),
                gutter_fill(&theme),
            );
        }

        let padding = config.padding;
        let left_margin = if show_line_numbers {
            gutter_width + config.gutter_gap
        } else {
            f32::from(padding.left)
        };
        let margin = egui::Margin {
            left: margin_px(left_margin),
            right: if padding.right <= 0 && config.surface == OverviewSurface::List {
                OVERVIEW_LIST_RIGHT_PADDING
            } else {
                padding.right
            },
            top: padding.top,
            bottom: padding.bottom,
        };
        let mut editor_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(("ffmpegfreeui-rs-overview", id_salt))
                .max_rect(editor_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        editor_ui.set_clip_rect(editor_rect);

        let font = config.font.clone();
        let line_height = config.line_height;
        let effective_line_height =
            line_height.unwrap_or_else(|| editor_ui.fonts_mut(|fonts| fonts.row_height(&font)));
        let wrap = config.wrap;
        let gutter_left = editor_rect.left();
        let mut rendered_lines = 0usize;
        let mut content_height = 0.0_f32;
        let scroll_output = egui::ScrollArea::vertical()
            .id_salt(id_salt)
            .auto_shrink([false, false])
            .max_width(editor_rect.width().max(1.0))
            .max_height(editor_rect.height().max(1.0))
            .content_margin(margin)
            .show(&mut editor_ui, |ui| {
                let content_width = ui.available_width().max(1.0);
                let wrap_width = if wrap { content_width } else { f32::INFINITY };
                let empty_row_height =
                    line_height.unwrap_or_else(|| ui.fonts_mut(|fonts| fonts.row_height(&font)));
                let mut body_galleys = Vec::new();
                let mut number_galleys = Vec::new();
                let mut row_heights = Vec::new();
                let mut fallback_galley = None;
                if lines.is_empty() {
                    if !fallback.is_empty() {
                        let job = plain_job(
                            fallback,
                            &font,
                            theme.text_secondary,
                            wrap_width,
                            line_height,
                        );
                        let galley = ui.painter().layout_job(job);
                        row_heights.push(galley.size().y.max(empty_row_height));
                        fallback_galley = Some(galley);
                        rendered_lines = 1;
                    }
                } else {
                    for (index, line) in lines.iter().enumerate() {
                        let job = body_job(&theme, line, &font, wrap_width, line_height);
                        let body = ui.painter().layout_job(job);
                        if show_line_numbers {
                            let number_job = plain_job(
                                &(index + 1).to_string(),
                                &font,
                                theme.text,
                                f32::INFINITY,
                                line_height,
                            );
                            number_galleys.push(ui.painter().layout_job(number_job));
                        }
                        row_heights.push(if body.size().y > 0.0 {
                            body.size().y
                        } else {
                            empty_row_height
                        });
                        body_galleys.push(body);
                        rendered_lines += 1;
                    }
                }
                let total_height: f32 = row_heights.iter().sum();
                let (content_rect, _) = ui.allocate_exact_size(
                    egui::vec2(content_width, total_height),
                    egui::Sense::hover(),
                );
                let origin = content_rect.min;
                let mut y = origin.y;
                if let Some(galley) = fallback_galley.as_ref() {
                    ui.painter().galley(
                        egui::pos2(origin.x, y),
                        galley.clone(),
                        theme.text_secondary,
                    );
                    y += row_heights.first().copied().unwrap_or(0.0);
                } else {
                    for (index, (body, row_height)) in
                        body_galleys.iter().zip(row_heights.iter()).enumerate()
                    {
                        if let Some(number) = number_galleys.get(index) {
                            let number_x =
                                gutter_left + (gutter_width - number.size().x).max(0.0) * 0.5;
                            ui.painter().galley(
                                egui::pos2(number_x, y),
                                number.clone(),
                                theme.text,
                            );
                        }
                        ui.painter()
                            .galley(egui::pos2(origin.x, y), body.clone(), theme.text);
                        y += *row_height;
                    }
                }
                content_height = total_height;
                let _ = y;
            });
        crate::wheel::record_scroll_target(
            &editor_ui,
            &scroll_output,
            crate::wheel::TargetKind::Text,
            effective_line_height,
        );
        OverviewViewOutput {
            scroll_id: scroll_output.id,
            inner_rect: scroll_output.inner_rect,
            content_height,
            rendered_lines,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use eframe::egui;
    use ffmpegfreeui_rs_core::preset::overview::{
        OverviewCategory, OverviewDocument, OverviewLine,
    };

    use crate::theme::Theme;

    const EDITOR_SIZE: egui::Vec2 = egui::vec2(460.0, 300.0);

    #[derive(Debug, Clone)]
    struct PaintedText {
        text: String,
        colors: Vec<egui::Color32>,
        pos: egui::Pos2,
        rect: egui::Rect,
    }

    #[derive(Debug)]
    struct PaintedRect {
        rect: egui::Rect,
        fill: egui::Color32,
    }

    fn collect(output: &egui::FullOutput) -> (Vec<PaintedText>, Vec<PaintedRect>) {
        fn walk(shape: &egui::Shape, texts: &mut Vec<PaintedText>, rects: &mut Vec<PaintedRect>) {
            match shape {
                egui::Shape::Text(text) => texts.push(PaintedText {
                    text: text.galley.text().to_owned(),
                    colors: text
                        .galley
                        .job
                        .sections
                        .iter()
                        .map(|section| section.format.color)
                        .collect(),
                    pos: text.pos,
                    rect: text.galley.rect.translate(text.pos.to_vec2()),
                }),
                egui::Shape::Rect(rect) => rects.push(PaintedRect {
                    rect: rect.rect,
                    fill: rect.fill,
                }),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, texts, rects);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts, &mut rects);
        }
        (texts, rects)
    }

    /// 在固定 `editor_rect` 中渲染一次组件（跑两帧等字体/布局就绪）。
    fn render_overview(
        ctx: &egui::Context,
        theme: Theme,
        doc: &OverviewDocument,
        id_salt: &str,
        config: OverviewViewConfig,
    ) -> (
        OverviewViewOutput,
        Vec<PaintedText>,
        Vec<PaintedRect>,
        egui::Rect,
    ) {
        let editor_rect = egui::Rect::from_min_size(egui::pos2(20.0, 20.0), EDITOR_SIZE);
        let mut output = None;
        let mut texts = Vec::new();
        let mut rects = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 420.0),
                )),
                ..egui::RawInput::default()
            };
            let mut frame = ctx.run_ui(input, |ui| {
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(editor_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        output = Some(show_document(ui, theme, doc, id_salt, config.clone()));
                    },
                );
            });
            let (painted_texts, painted_rects) = collect(&frame);
            texts = painted_texts;
            rects = painted_rects;
            frame.textures_delta.clear();
        }
        (output.expect("渲染应产生输出"), texts, rects, editor_rect)
    }

    fn body_text(texts: &[PaintedText], needle: &str) -> PaintedText {
        texts
            .iter()
            .find(|painted| painted.text == needle)
            .unwrap_or_else(|| panic!("未绘制文本 {needle:?}：{texts:?}"))
            .clone()
    }

    #[test]
    fn overview_category_and_warning_colors_map_to_theme_tokens() {
        for theme in [Theme::dark(), Theme::light()] {
            assert_eq!(
                category_color(&theme, OverviewCategory::Video),
                theme.overview_video
            );
            assert_eq!(
                category_color(&theme, OverviewCategory::Audio),
                theme.overview_audio
            );
            assert_eq!(
                category_color(&theme, OverviewCategory::Other),
                theme.overview_other
            );
            assert_eq!(warning_color(&theme), theme.overview_warning);
        }
    }

    #[test]
    fn overview_view_default_config_uses_preset_overview_geometry() {
        let config = OverviewViewConfig::default();
        assert!(config.show_line_numbers);
        assert_eq!(config.surface, OverviewSurface::List);
        assert_eq!(config.line_height, Some(20.0));
        assert!(config.wrap);
        assert!((config.gutter_min_width - 29.0).abs() < f32::EPSILON);
        assert!((config.gutter_gap - 10.0).abs() < f32::EPSILON);
    }

    #[test]
    fn overview_view_renders_category_and_warning_colors() {
        let video_label = "视频编码器：";
        let audio_label = "音频编码器：";
        let other_label = "输出容器：";
        let warning_text = "警告：没有指定输出容器";
        let lines = vec![
            OverviewLine {
                text: format!("{video_label}libx264"),
                category: OverviewCategory::Video,
                label_len: video_label.len(),
                warning: false,
            },
            OverviewLine {
                text: "  续行值".to_owned(),
                category: OverviewCategory::Video,
                label_len: 0,
                warning: false,
            },
            OverviewLine {
                text: format!("{audio_label}aac"),
                category: OverviewCategory::Audio,
                label_len: audio_label.len(),
                warning: false,
            },
            OverviewLine {
                text: format!("{other_label}mp4"),
                category: OverviewCategory::Other,
                label_len: other_label.len(),
                warning: false,
            },
            OverviewLine {
                text: warning_text.to_owned(),
                category: OverviewCategory::Video,
                label_len: "警告：".len(),
                warning: true,
            },
        ];
        let doc = OverviewDocument::from_lines(lines, "未设置参数");
        for theme in [Theme::dark(), Theme::light()] {
            let label = if theme.is_light() { "light" } else { "dark" };
            let ctx = egui::Context::default();
            let config = OverviewViewConfig {
                font: egui::FontId::proportional(theme.font_body),
                ..OverviewViewConfig::default()
            };
            let (output, texts, _rects, _rect) =
                render_overview(&ctx, theme, &doc, "overview-colors", config);
            assert_eq!(output.rendered_lines, 5, "{label} 应渲染 5 个逻辑行");

            let video = body_text(&texts, &format!("{video_label}libx264"));
            assert_eq!(
                video.colors,
                vec![theme.overview_video, theme.text],
                "{label} 视频名称前缀与值颜色"
            );
            let continuation = body_text(&texts, "  续行值");
            assert_eq!(
                continuation.colors,
                vec![theme.text],
                "{label} 续行应继承正文色"
            );
            let audio = body_text(&texts, &format!("{audio_label}aac"));
            assert_eq!(
                audio.colors,
                vec![theme.overview_audio, theme.text],
                "{label} 音频名称前缀与值颜色"
            );
            let other = body_text(&texts, &format!("{other_label}mp4"));
            assert_eq!(
                other.colors,
                vec![theme.overview_other, theme.text],
                "{label} 其它名称前缀与值颜色"
            );
            let warning = body_text(&texts, warning_text);
            assert_eq!(
                warning.colors,
                vec![theme.overview_warning],
                "{label} 警告行整行警告色"
            );
            for number in 1..=5 {
                let painted = body_text(&texts, &number.to_string());
                assert_eq!(
                    painted.colors,
                    vec![theme.text],
                    "{label} 行号 {number} 颜色"
                );
            }
        }
    }

    #[test]
    fn overview_view_invalid_label_len_falls_back_to_body_color() {
        let theme = Theme::dark();
        let text = "视频编码器：libx264";
        let lines = vec![
            OverviewLine {
                text: text.to_owned(),
                category: OverviewCategory::Video,
                label_len: 10_000,
                warning: false,
            },
            OverviewLine {
                text: text.to_owned(),
                category: OverviewCategory::Video,
                label_len: 1,
                warning: false,
            },
            OverviewLine {
                text: text.to_owned(),
                category: OverviewCategory::Video,
                label_len: text.len(),
                warning: false,
            },
        ];
        let doc = OverviewDocument::from_lines(lines, "未设置参数");
        let ctx = egui::Context::default();
        let config = OverviewViewConfig {
            font: egui::FontId::proportional(theme.font_body),
            ..OverviewViewConfig::default()
        };
        let (_output, texts, _rects, _rect) =
            render_overview(&ctx, theme, &doc, "overview-invalid-label", config);
        let mut matching: Vec<PaintedText> = texts
            .into_iter()
            .filter(|painted| painted.text == text)
            .collect();
        assert_eq!(matching.len(), 3, "三行相同文本应分别绘制");
        matching.sort_by(|a, b| a.pos.y.total_cmp(&b.pos.y));
        assert!(
            matching[0].colors.iter().all(|color| *color == theme.text),
            "越界 label_len 应回退整行正文色：{:?}",
            matching[0].colors
        );
        assert!(
            matching[1].colors.iter().all(|color| *color == theme.text),
            "非字符边界 label_len 应回退整行正文色：{:?}",
            matching[1].colors
        );
        assert!(
            matching[2]
                .colors
                .iter()
                .all(|color| *color == theme.overview_video),
            "覆盖整行的 label_len 应使用类别色：{:?}",
            matching[2].colors
        );
    }

    #[test]
    fn overview_view_line_numbers_use_fixed_full_height_gutter_and_20px_rows() {
        let theme = Theme::dark();
        let lines: Vec<OverviewLine> = (0..120)
            .map(|index| {
                let label = format!("项目{index}：");
                OverviewLine {
                    text: format!("{label}值{index}"),
                    category: OverviewCategory::Other,
                    label_len: label.len(),
                    warning: false,
                }
            })
            .collect();
        let doc = OverviewDocument::from_lines(lines, "未设置参数");
        let ctx = egui::Context::default();
        let config = OverviewViewConfig {
            font: egui::FontId::proportional(theme.font_body),
            ..OverviewViewConfig::default()
        };
        let (output, texts, rects, editor_rect) =
            render_overview(&ctx, theme, &doc, "overview-geometry", config.clone());
        assert_eq!(output.rendered_lines, 120);
        assert!(
            output.content_height > output.inner_rect.height(),
            "长内容应超出视口可滚动：content={} viewport={}",
            output.content_height,
            output.inner_rect.height()
        );
        assert!(
            output.content_height >= 120.0 * 19.0,
            "内容高度应按 20px 行距累加：{}",
            output.content_height
        );
        assert_ne!(output.scroll_id, egui::Id::NULL);

        let surface = rects
            .iter()
            .find(|painted| painted.fill == theme.list_surface)
            .expect("List 表面应绘制 list_surface");
        assert_eq!(surface.rect, editor_rect, "List 表面应占满组件区域");

        let gutter = rects
            .iter()
            .find(|painted| painted.fill == gutter_fill(&theme))
            .expect("应绘制行号槽");
        assert_eq!(gutter.rect.left(), editor_rect.left());
        assert_eq!(gutter.rect.top(), editor_rect.top());
        assert_eq!(gutter.rect.bottom(), editor_rect.bottom());
        assert!(
            gutter.rect.width() > config.gutter_min_width,
            "三位数行号应扩宽槽：{}",
            gutter.rect.width()
        );

        let body_one = body_text(&texts, "项目0：值0");
        let body_two = body_text(&texts, "项目1：值1");
        let number_one = body_text(&texts, "1");
        let number_two = body_text(&texts, "2");
        assert!(
            (body_two.pos.y - body_one.pos.y - 20.0).abs() < 0.01,
            "总览行距应为 20 逻辑点：{}",
            body_two.pos.y - body_one.pos.y
        );
        assert!(
            (number_one.pos.y - body_one.pos.y).abs() < 0.01,
            "行号应与首行正文共轴：{} vs {}",
            number_one.pos.y,
            body_one.pos.y
        );
        assert!(
            (number_two.pos.y - body_two.pos.y).abs() < 0.01,
            "第二行行号应与第二行正文共轴"
        );
        let expected_body_left = gutter.rect.right() + config.gutter_gap;
        assert!(
            (body_one.pos.x - expected_body_left).abs() < 0.5,
            "正文左缘应为槽右缘 + gap：{} vs {}",
            body_one.pos.x,
            expected_body_left
        );
        let gutter_center = gutter.rect.center().x;
        assert!(
            (number_one.rect.center().x - gutter_center).abs() < 0.5,
            "行号应在槽内居中：{} vs {}",
            number_one.rect.center().x,
            gutter_center
        );
    }

    #[test]
    fn overview_view_empty_document_keeps_full_height_gutter_and_fallback() {
        let theme = Theme::dark();
        let doc = OverviewDocument {
            lines: Vec::new(),
            fallback: "未设置参数".to_owned(),
        };
        let ctx = egui::Context::default();
        let config = OverviewViewConfig {
            font: egui::FontId::proportional(theme.font_body),
            ..OverviewViewConfig::default()
        };
        let (output, texts, rects, editor_rect) =
            render_overview(&ctx, theme, &doc, "overview-empty", config.clone());
        let fallback = body_text(&texts, "未设置参数");
        assert_eq!(fallback.colors, vec![theme.text_secondary]);
        let gutter = rects
            .iter()
            .find(|painted| painted.fill == gutter_fill(&theme))
            .expect("空态应保留固定整高行号槽");
        assert_eq!(gutter.rect.top(), editor_rect.top());
        assert_eq!(gutter.rect.bottom(), editor_rect.bottom());
        assert!(
            gutter.rect.height() >= editor_rect.height() - 0.5,
            "空态行号槽应保持整高：{} vs {}",
            gutter.rect.height(),
            editor_rect.height()
        );
        assert_eq!(output.rendered_lines, 1);
        assert!(
            texts.iter().all(|painted| painted.text != "1"),
            "空态回退文本不编号"
        );

        let empty = OverviewDocument::default();
        let (output, texts, rects, _editor_rect) =
            render_overview(&ctx, theme, &empty, "overview-empty-2", config);
        assert_eq!(output.rendered_lines, 0);
        assert!(
            texts.iter().all(|painted| painted.text.is_empty()),
            "空回退文本不应绘制占位文字：{texts:?}"
        );
        assert!(
            rects
                .iter()
                .any(|painted| painted.fill == theme.list_surface),
            "空回退文本仍显示空表面"
        );
    }

    #[test]
    fn overview_view_supports_no_gutter_and_no_surface() {
        let theme = Theme::light();
        let doc = OverviewDocument::from_plain("没有可显示的任务参数");
        let ctx = egui::Context::default();
        let config = OverviewViewConfig {
            show_line_numbers: false,
            surface: OverviewSurface::None,
            font: egui::FontId::proportional(theme.font_small),
            line_height: None,
            ..OverviewViewConfig::default()
        };
        let (output, texts, rects, editor_rect) =
            render_overview(&ctx, theme, &doc, "overview-none", config);
        assert_eq!(output.rendered_lines, 1);
        let body = body_text(&texts, "没有可显示的任务参数");
        assert_eq!(
            body.colors,
            vec![theme.text],
            "from_plain 文档是普通正文行（非空态回退），使用正文色"
        );
        assert!(
            (body.pos.x - (editor_rect.left() + 10.0)).abs() < 0.5,
            "无行号时正文左缘应使用 padding.left：{} vs {}",
            body.pos.x,
            editor_rect.left() + 10.0
        );
        assert!(
            !rects
                .iter()
                .any(|painted| painted.fill == theme.list_surface),
            "surface=None 不应自绘 list_surface"
        );
        assert!(
            !rects
                .iter()
                .any(|painted| painted.fill == gutter_fill(&theme)),
            "无行号时不应绘制行号槽"
        );
        assert!(
            texts.iter().all(|painted| painted.text != "1"),
            "无行号时不应绘制数字"
        );
    }
}
