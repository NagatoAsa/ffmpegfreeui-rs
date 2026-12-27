//! 预设参数预览（总览 + 命令行高亮）。
//!
//! [`preview_from_preset`] 只调用 core：
//! - 总览 = `render_overview_document(preset, true)` 的行 → `{text, category}`；警告行
//!   （`OverviewLine.warning == true`）额外进入 `warnings`（DTO 行不含 warning 标记）；
//! - 命令行 `text` = `render_command_template(preset, "<输入文件>", "<输出文件>", "<媒体总时长>")`；
//! - `spans` 逐行生成：每行（保留换行）调用 core `highlight_spans` 得到 token 片段，未命中的
//!   间隙与换行按 `classify_line` 回落为 `output`（空行/超长行同样回落），并合并相邻同类别
//!   片段；因此 `spans[].text` 按顺序拼接**逐字等于** `command.text`（含空行/多阶段分隔）。

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::overview::{
    OverviewCategory, OverviewLine, render_command_template, render_overview_document,
};
use ffmpegfreeui_rs_core::queue::log::{LineKind, TokenKind, classify_line, highlight_spans};

use crate::api::presets::{
    HighlightSpan, OverviewLineDto, PresetCommandPreviewDto, PresetPreviewDto,
};

/// 命令行模板输入占位符（与桌面 `preset_command_preview` 一致）。
pub const COMMAND_INPUT_PLACEHOLDER: &str = "<输入文件>";
/// 命令行模板输出占位符。
pub const COMMAND_OUTPUT_PLACEHOLDER: &str = "<输出文件>";
/// 命令行模板媒体总时长占位符（未知时长 → 插入 ffprobe 阶段）。
pub const COMMAND_DURATION_PLACEHOLDER: &str = "<媒体总时长>";

/// 生成预设参数预览（总览 + 命令行高亮 + 警告；只调用 core）。
#[must_use]
pub fn preview_from_preset(preset: &PresetV6) -> PresetPreviewDto {
    let document = render_overview_document(preset, true);
    let overview: Vec<OverviewLineDto> = document
        .lines()
        .iter()
        .map(|line| OverviewLineDto {
            text: line.text.clone(),
            category: overview_category_name(line.category).to_owned(),
        })
        .collect();
    let warnings = overview_warnings(document.lines());
    let text = render_command_template(
        preset,
        COMMAND_INPUT_PLACEHOLDER,
        COMMAND_OUTPUT_PLACEHOLDER,
        COMMAND_DURATION_PLACEHOLDER,
    );
    let spans = command_highlight_spans(&text);
    PresetPreviewDto {
        overview,
        command: PresetCommandPreviewDto { text, spans },
        warnings,
    }
}

fn overview_category_name(category: OverviewCategory) -> &'static str {
    match category {
        OverviewCategory::Video => "video",
        OverviewCategory::Audio => "audio",
        OverviewCategory::Other => "other",
    }
}

fn overview_warnings(lines: &[OverviewLine]) -> Vec<String> {
    lines
        .iter()
        .filter(|line| line.warning)
        .map(|line| line.text.clone())
        .collect()
}

/// 逐行生成高亮片段（拼接逐字等于 `text`）。
fn command_highlight_spans(text: &str) -> Vec<HighlightSpan> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    for segment in text.split_inclusive('\n') {
        let (line, newline) = match segment.strip_suffix('\n') {
            Some(line) => (line, "\n"),
            None => (segment, ""),
        };
        append_line_spans(line, newline, &mut spans);
    }
    spans
}

fn append_line_spans(line: &str, newline: &str, out: &mut Vec<HighlightSpan>) {
    let color_spans = highlight_spans(line);
    if color_spans.is_empty() {
        // 独立空行、超长行（core 16 KiB 守卫返回空）或无 token 行：按行分类整行着色。
        if !line.is_empty() {
            push_span_text(out, line.to_owned(), line_kind_name(classify_line(line)));
        }
    } else {
        let mut cursor = 0usize;
        for color in &color_spans {
            let start = color.start.min(line.len());
            let end = color.end().min(line.len());
            if start < cursor || end <= start {
                continue;
            }
            if !line.is_char_boundary(start) || !line.is_char_boundary(end) {
                continue;
            }
            if start > cursor {
                push_span_text(out, line[cursor..start].to_owned(), "output");
            }
            push_span_text(
                out,
                line[start..end].to_owned(),
                token_kind_name(color.kind),
            );
            cursor = end;
        }
        if cursor < line.len() {
            push_span_text(out, line[cursor..].to_owned(), "output");
        }
    }
    if !newline.is_empty() {
        // 换行作为基础片段保留；与相邻同类片段合并后拼接仍然逐字相等。
        push_span_text(out, newline.to_owned(), "output");
    }
}

fn push_span_text(out: &mut Vec<HighlightSpan>, text: String, kind: &'static str) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut()
        && last.kind == kind
    {
        last.text.push_str(&text);
    } else {
        out.push(HighlightSpan {
            text,
            kind: kind.to_owned(),
        });
    }
}

fn line_kind_name(kind: LineKind) -> &'static str {
    match kind {
        LineKind::Error => "error",
        LineKind::Warning => "warning",
        LineKind::System => "system",
        LineKind::Progress => "progress",
        LineKind::Output | LineKind::Empty => "output",
    }
}

fn token_kind_name(kind: TokenKind) -> &'static str {
    match kind {
        TokenKind::Error => "error",
        TokenKind::Warning => "warning",
        TokenKind::System => "system",
        TokenKind::Input => "input",
        TokenKind::Output => "output",
        TokenKind::StreamNumber => "stream_number",
        TokenKind::StreamType => "stream_type",
        TokenKind::Key => "key",
        TokenKind::Value => "value",
        TokenKind::Format => "format",
        TokenKind::Path => "path",
        TokenKind::Option => "option",
        TokenKind::Progress => "progress",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::preset::overview::{
        OverviewCategory, render_command_template, render_overview, render_overview_document,
    };
    use ffmpegfreeui_rs_core::preset::{
        EditMethod, PresetV6, QualityControlMode, VideoEncoderType,
    };

    /// `command.spans[].kind` 允许值（与 `api::presets::HighlightSpan` 文档一致）。
    const HIGHLIGHT_SPAN_KINDS: [&str; 13] = [
        "error",
        "warning",
        "system",
        "input",
        "output",
        "stream_number",
        "stream_type",
        "key",
        "value",
        "format",
        "path",
        "option",
        "progress",
    ];

    fn rich_preset() -> PresetV6 {
        PresetV6 {
            preset_note: "预览测试".to_owned(),
            output_container: ".mkv".to_owned(),
            video_encoder_type: VideoEncoderType::Video,
            video_encoder_codec: "libx264".to_owned(),
            video_quality_control_mode: QualityControlMode::Crf,
            video_quality_param_name: "crf".to_owned(),
            video_quality_value: "23".to_owned(),
            audio_bitrate: "128k".to_owned(),
            custom_video_params: "-tune film".to_owned(),
            custom_audio_params: "-ac 2".to_owned(),
            clip_method: EditMethod::CutBothEnds,
            clip_start: "10".to_owned(),
            clip_end: "20".to_owned(),
            ..PresetV6::default()
        }
    }

    fn custom_full_preset() -> PresetV6 {
        PresetV6 {
            custom_full_command: "-hide_banner -y -i <输入文件> -c:v libx264 <输出文件>".to_owned(),
            ..PresetV6::default()
        }
    }

    fn category_name(category: OverviewCategory) -> &'static str {
        match category {
            OverviewCategory::Video => "video",
            OverviewCategory::Audio => "audio",
            OverviewCategory::Other => "other",
        }
    }

    #[test]
    fn preview_overview_matches_core_render_overview_document() {
        let presets = [rich_preset(), PresetV6::default(), custom_full_preset()];
        for preset in &presets {
            let preview = preview_from_preset(preset);
            let document = render_overview_document(preset, true);
            assert_eq!(
                preview.overview.len(),
                document.lines().len(),
                "总览行数应等于 core render_overview_document 的行数"
            );
            for (line, dto) in document.lines().iter().zip(&preview.overview) {
                assert_eq!(dto.text, line.text);
                assert_eq!(dto.category, category_name(line.category));
                assert!(
                    !dto.text.contains('\n') && !dto.text.contains('\r'),
                    "单行文本不得含换行：{:?}",
                    dto.text
                );
            }
            // 警告行抽取到 warnings（OverviewLine.warning 的结构化对应，前端无需文本猜测）。
            let expected_warnings: Vec<String> = document
                .lines()
                .iter()
                .filter(|line| line.warning)
                .map(|line| line.text.clone())
                .collect();
            assert_eq!(
                preview.warnings, expected_warnings,
                "warnings 应来自 core 总览的警告行"
            );
            // 与 UI 参数总览页使用的 `render_overview(preset, true)` 逐行一致。
            let ui_lines = render_overview(preset, true);
            assert_eq!(
                preview
                    .overview
                    .iter()
                    .map(|line| line.text.clone())
                    .collect::<Vec<_>>(),
                ui_lines
                    .iter()
                    .map(|line| line.text.clone())
                    .collect::<Vec<_>>(),
                "service 总览应与桌面参数总览页逐行等价"
            );
        }

        let preview = preview_from_preset(&rich_preset());
        assert!(
            preview.overview.iter().any(|line| line.category == "video"),
            "应包含视频类别行：{:?}",
            preview.overview
        );
        assert!(
            preview.overview.iter().any(|line| line.category == "audio"),
            "应包含音频类别行：{:?}",
            preview.overview
        );
        assert!(
            preview.overview.iter().any(|line| line.category == "other"),
            "应包含其它类别行：{:?}",
            preview.overview
        );
        assert!(
            preview
                .overview
                .iter()
                .any(|line| line.text == "音频比特率：128k"),
            "音频总览行：{:?}",
            preview.overview
        );

        // 默认预设缺少输出容器 → core 警告进入 warnings，且不再作为 DTO 行丢失 warning 标记。
        let default_preview = preview_from_preset(&PresetV6::default());
        assert!(
            !default_preview.warnings.is_empty(),
            "默认预设警告应进入 warnings"
        );
        assert!(
            default_preview.warnings[0].starts_with("警告："),
            "{:?}",
            default_preview.warnings
        );
        assert!(default_preview.overview.iter().any(|line| {
            line.category == "other" && default_preview.warnings.iter().any(|w| w == &line.text)
        }));
    }

    #[test]
    fn preview_command_text_matches_core_render_command_template() {
        let presets = [rich_preset(), PresetV6::default(), custom_full_preset()];
        for preset in &presets {
            let preview = preview_from_preset(preset);
            let expected =
                render_command_template(preset, "<输入文件>", "<输出文件>", "<媒体总时长>");
            assert_eq!(
                preview.command.text, expected,
                "命令行模板必须逐字等于 core render_command_template"
            );
        }

        let rich = preview_from_preset(&rich_preset());
        let text = &rich.command.text;
        assert!(text.contains("ffmpeg"), "{text}");
        assert!(text.contains("<输入文件>"), "{text}");
        assert!(text.contains("<输出文件>"), "{text}");
        assert!(
            text.contains("\n\n"),
            "多阶段命令应以空行分隔（未知时长插入 ffprobe 阶段）：{text}"
        );
        assert!(
            text.contains("ffprobe"),
            "未知时长应含 ffprobe 阶段：{text}"
        );

        let full = preview_from_preset(&custom_full_preset());
        assert!(
            full.command.text.starts_with("ffmpeg "),
            "完全自己写应生成单阶段 ffmpeg 命令：{}",
            full.command.text
        );
        assert!(full.command.text.contains("<输入文件>"));
        assert!(!full.command.text.contains("ffprobe"));
    }

    #[test]
    fn preview_spans_concatenate_to_command_text() {
        let presets = [rich_preset(), custom_full_preset(), PresetV6::default()];
        for preset in &presets {
            let preview = preview_from_preset(preset);
            let text = &preview.command.text;
            let joined: String = preview
                .command
                .spans
                .iter()
                .map(|span| span.text.as_str())
                .collect();
            assert_eq!(
                joined, *text,
                "spans 拼接必须逐字等于 command.text（含换行与空行）"
            );
            if text.is_empty() {
                assert!(preview.command.spans.is_empty(), "空命令行不得产生片段");
                continue;
            }
            assert!(
                !preview.command.spans.is_empty(),
                "非空命令行必须有高亮片段"
            );
            for span in &preview.command.spans {
                assert!(!span.text.is_empty(), "不得产生空片段");
                assert!(
                    HIGHLIGHT_SPAN_KINDS.contains(&span.kind.as_str()),
                    "未知片段类别 {:?}（片段 {:?}）",
                    span.kind,
                    span.text
                );
            }
        }

        // 正常命令行：核心 highlight_spans 命中的选项为 option，其余 gap 为 output。
        let rich = preview_from_preset(&rich_preset());
        let spans = &rich.command.spans;
        assert!(
            spans.iter().any(|span| span.kind == "option"),
            "命令行选项应有 option 高亮：{spans:?}"
        );
        assert!(
            spans.iter().any(|span| span.kind == "output"),
            "未命中 token 的文本应作为 output 片段：{spans:?}"
        );
        assert!(
            spans
                .iter()
                .any(|span| span.kind == "output" && span.text.contains("ffmpeg")),
            "首行进程名应为 output 片段：{spans:?}"
        );
        let joined: String = spans.iter().map(|span| span.text.as_str()).collect();
        let non_whitespace: String = joined.chars().filter(|ch| !ch.is_whitespace()).collect();
        let original: String = rich
            .command
            .text
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert_eq!(non_whitespace, original);

        // 完全自己写：多段 token 同样可拼接。
        let full = preview_from_preset(&custom_full_preset());
        let joined: String = full
            .command
            .spans
            .iter()
            .map(|span| span.text.as_str())
            .collect();
        assert_eq!(joined, full.command.text);
        assert!(full.command.spans.iter().any(|span| span.kind == "option"));
    }
}
