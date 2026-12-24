//! 任务日志文本视图：虚拟化逐行渲染 + 选择模式整块可选文本。
//!
//! 行为对齐上游任务日志长文本控件 `ModernTextBox` 的「可选文本 / 行缓存」语义：
//! - **虚拟化模式（默认）**：`ScrollArea::show_rows` 只布局/绘制可见行，固定行高；
//!   长行不换行（`TextWrapMode::Extend`），由外层滚动区横向滚动查看；
//!   时间/阶段/高亮着色数据保留在 [`LogLineView`] 行缓存中（3FUI 只显示原始文本，
//!   不添加时间/阶段前缀，见 `queue_log` 模块文档）；
//! - **选择模式**：整块日志拼成一个 `LayoutJob`，由单个 `Label::selectable(true)`
//!   承载，支持跨行选择与 Ctrl+C，着色与虚拟化模式完全一致；选择模式暂停自动滚动，
//!   切回虚拟化后恢复原滚动位置；
//! - **选择模式冻结快照**：进入选择模式后的首帧按当时行缓存冻结整块文本，之后即使
//!   调用方传入追加后的新行（新日志版本）也继续渲染冻结内容——选区不会因日志追加
//!   而失效，也不会每帧重建整块 `LayoutJob`；退出选择模式即释放冻结，下次进入按最新
//!   行缓存重新冻结；
//! - 两种模式使用不同 `ScrollArea` id：滚动位置由 egui 记忆、互不覆盖；
//! - 选择模式 `ScrollArea` 固定滚动条可见性（`AlwaysVisible`）：应用主题使用 solid
//!   滚动条（按可见性分配内容宽度），自动隐藏会让进入选择模式时占宽逐帧动画，
//!   换行宽度随之逐帧变化，整块 galley 反复重排（性能残留）；固定可见后换行宽度
//!   从首帧起恒定、galley 缓存命中，同时保留可拖动滚动条与位置指示，不裁切内容
//!   （宽度语义 = 可用宽 − 滚动条占位，与原「滚动条已出现」时一致）；
//! - 行级 `LayoutJob` 小缓存（容量有限）避免每帧重新拼接高亮片段；
//! - 不引新依赖。
//!
//! 测试钩子：[`LogViewOutput::rendered_rows`] 记录一帧实际布局的行数，
//! 供 headless 测试断言「5 万行只渲染可见行（< 200）」。

use std::collections::{HashMap, VecDeque};

use eframe::egui;

use super::LogLineView;
use crate::highlight::append_spans;
use crate::theme::Theme;

/// 可见行 `LayoutJob` 缓存容量（约 2–3 屏；滚动时少量重建）。
const ROW_CACHE_CAPACITY: usize = 256;

/// 日志文本视图模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LogViewMode {
    /// 虚拟化逐行渲染（默认）。
    #[default]
    Virtualized,
    /// 整块可选文本（跨行选择 + Ctrl+C）。
    Selectable,
}

impl LogViewMode {
    /// 是否选择模式。
    #[must_use]
    pub fn is_selectable(self) -> bool {
        matches!(self, Self::Selectable)
    }

    /// 自动滚动是否生效：选择模式暂停，避免新日志滚动打断选区。
    #[must_use]
    pub fn auto_scroll_active(self, auto_scroll: bool) -> bool {
        auto_scroll && !self.is_selectable()
    }
}

/// 一帧视图渲染结果（测试/诊断钩子）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct LogViewOutput {
    /// 本帧交给布局的行数：虚拟化模式 = 可见行数；选择模式 = 冻结快照的行数。
    pub rendered_rows: usize,
    /// 本帧滚动区偏移（`0` 表示顶部）。
    pub scroll_offset: egui::Vec2,
}

/// 单个日志 Tab 的文本视图状态（模式 / 行缓存 / 选择整块冻结快照）。
#[derive(Debug, Clone, Default)]
pub struct LogView {
    mode: LogViewMode,
    rows: RowLayoutCache,
    /// 选择模式冻结快照（进入选择模式首帧按当时行缓存构建；退出时释放）。
    selection: Option<SelectionJob>,
    /// 选择模式整块 `LayoutJob` 构建次数（冻结有效性回归测试钩子）。
    #[cfg(test)]
    selection_builds: usize,
}

impl LogView {
    /// 是否选择模式。
    #[must_use]
    pub fn is_selectable(&self) -> bool {
        self.mode.is_selectable()
    }

    /// 是否已冻结选择快照（选择模式下首帧渲染后为真，退出选择模式后清除）。
    #[must_use]
    pub fn is_selection_frozen(&self) -> bool {
        self.selection.is_some()
    }

    /// 切换视图模式。
    ///
    /// 进入/退出选择模式都会清掉整块冻结快照：进入时由下一次渲染按**当时**行缓存
    /// 重新冻结，退出时释放内存；虚拟化的行级缓存不受影响（切回直接复用）。
    pub fn set_mode(&mut self, mode: LogViewMode) {
        if self.mode != mode {
            self.selection = None;
        }
        self.mode = mode;
    }

    /// 日志行缓存失效（版本/显示模式/主题变化后由 `LogTab::rebuild` 调用）。
    ///
    /// 同时清掉选择模式冻结快照（退出选择模式后的初次重建）。
    pub fn reset_lines(&mut self) {
        self.rows.clear();
        self.selection = None;
    }

    /// 选择模式整块 `LayoutJob` 的累计构建次数（测试钩子）。
    #[cfg(test)]
    #[must_use]
    pub fn selection_builds(&self) -> usize {
        self.selection_builds
    }

    /// 渲染当前激活 Tab 的日志。
    ///
    /// - `lines`：按显示模式过滤后的渲染缓存行；
    /// - `auto_scroll`：是否自动滚动到底部（选择模式暂停）；
    /// - `id_salt`：本 Tab 的滚动区 id 源（每任务独立；两种模式再派生不同后缀）。
    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        theme: Theme,
        lines: &[LogLineView],
        auto_scroll: bool,
        id_salt: impl egui::AsIdSalt,
    ) -> LogViewOutput {
        match self.mode {
            LogViewMode::Virtualized => self.show_virtualized(
                ui,
                theme,
                lines,
                self.mode.auto_scroll_active(auto_scroll),
                id_salt,
            ),
            LogViewMode::Selectable => self.show_selectable(ui, theme, lines, id_salt),
        }
    }

    /// 虚拟化：仅布局/绘制可见行，固定行高，长行横向滚动。
    fn show_virtualized(
        &mut self,
        ui: &mut egui::Ui,
        theme: Theme,
        lines: &[LogLineView],
        auto_scroll: bool,
        id_salt: impl egui::AsIdSalt,
    ) -> LogViewOutput {
        if lines.is_empty() {
            return LogViewOutput::default();
        }
        let mono = egui::FontId::monospace(theme.font_mono.max(11.0));
        // 固定行高 = 等宽字体的行高；`show_rows` 会在行高上再加 `item_spacing.y`，
        // 与 Label 逐行堆叠时的间距一致，保证虚拟行位置对齐。
        let row_height = ui.fonts_mut(|fonts| fonts.row_height(&mono));
        let row_spacing = ui.spacing().item_spacing.y;
        let mut rendered_rows = 0usize;
        let scroll = egui::ScrollArea::both()
            .id_salt(egui::IdSalt::new((id_salt, "virtualized")))
            .auto_shrink([false, false])
            .stick_to_bottom(auto_scroll)
            .show_rows(ui, row_height, lines.len(), |ui, range| {
                rendered_rows = range.len();
                for index in range {
                    let Some(line) = lines.get(index) else {
                        continue;
                    };
                    let job = self.rows.job(index, line, &mono, theme);
                    // `Extend`：长行不换行（固定行高），由外层 `ScrollArea::both`
                    // 提供横向滚动；虚拟化模式下不可选择（选择模式另走整块 Label）。
                    ui.add(
                        egui::Label::new(job)
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(false),
                    );
                }
            });
        crate::wheel::record_scroll_target(
            ui,
            &scroll,
            crate::wheel::TargetKind::Text,
            row_height + row_spacing,
        );
        LogViewOutput {
            rendered_rows,
            scroll_offset: scroll.state.clamped_offset(),
        }
    }

    /// 选择模式：整块日志一个可选 `Label`（跨行选择 + Ctrl+C），暂停自动滚动。
    ///
    /// **冻结快照**：进入选择模式后的首帧按传入的 `lines` 构建一次整块 `LayoutJob`
    /// 并冻结；此后即使 `lines` 因日志追加而变化，也继续渲染冻结内容（不重建、
    /// 不改变选区），直到退出选择模式。
    ///
    /// **固定滚动条可见性**：solid 滚动条会按可见性分配内容宽度。若用默认
    /// `VisibleWhenNeeded`，进入选择模式的首帧无滚动条、随后滚动条以动画占宽，
    /// 换行宽度逐帧变化（如 900→896→…→890），egui galley 缓存会在两套宽度间
    /// 反复失效、整块数 MB 文本逐帧重排（性能残留）。改用 `AlwaysVisible` 后
    /// 首帧即按「含滚动条」的稳定宽度布局，缓存命中；也避免 `AlwaysHidden` 失去
    /// 超长日志的滚动条拖动/位置指示。内容宽度语义与滚动条已出现时一致，无裁切。
    fn show_selectable(
        &mut self,
        ui: &mut egui::Ui,
        theme: Theme,
        lines: &[LogLineView],
        id_salt: impl egui::AsIdSalt,
    ) -> LogViewOutput {
        let mono = egui::FontId::monospace(theme.font_mono.max(11.0));
        if self.selection.is_none() {
            #[cfg(test)]
            {
                self.selection_builds += 1;
            }
            self.selection = Some(SelectionJob {
                line_count: lines.len(),
                job: selection_layout_job(lines, theme, &mono),
            });
        }
        let frozen = self.selection.as_ref().expect("选择模式布局在上一行已冻结");
        let frozen_rows = frozen.line_count;
        let job = frozen.job.clone();
        if frozen_rows == 0 {
            // 冻结时日志为空：保持空内容（不渲染空 Label），日志追加也不改变冻结快照。
            return LogViewOutput::default();
        }
        let mono_row_height = ui.fonts_mut(|fonts| fonts.row_height(&mono));
        let scroll = egui::ScrollArea::vertical()
            .id_salt(egui::IdSalt::new((id_salt, "selectable")))
            .auto_shrink([false, false])
            // 固定滚动条可见性：稳定换行宽度、让整块 galley 命中缓存（见方法文档）。
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
            // 选择模式不 `stick_to_bottom`：暂停自动滚动，避免打断跨行选择。
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(job)
                        .wrap_mode(egui::TextWrapMode::Wrap)
                        .selectable(true),
                );
            });
        crate::wheel::record_scroll_target(
            ui,
            &scroll,
            crate::wheel::TargetKind::Text,
            mono_row_height,
        );
        LogViewOutput {
            rendered_rows: frozen_rows,
            scroll_offset: scroll.state.clamped_offset(),
        }
    }
}

/// 选择模式冻结快照：进入选择模式首帧的整块 `LayoutJob` 与行数。
///
/// 冻结期间不随主题/字号/行数变化重建（内容稳定优先）；退出选择模式时由
/// [`LogView::set_mode`] 清空，下次进入按最新行缓存重新冻结。
#[derive(Debug, Clone)]
struct SelectionJob {
    line_count: usize,
    job: egui::text::LayoutJob,
}

/// 可见行 `LayoutJob` 缓存（FIFO 淘汰，容量 [`ROW_CACHE_CAPACITY`]）。
#[derive(Debug, Clone, Default)]
struct RowLayoutCache {
    theme: Option<Theme>,
    font_size: f32,
    jobs: HashMap<usize, egui::text::LayoutJob>,
    order: VecDeque<usize>,
}

impl RowLayoutCache {
    fn clear(&mut self) {
        self.jobs.clear();
        self.order.clear();
    }

    /// 取某行的单行 `LayoutJob`（未命中时按高亮片段重建并缓存）。
    fn job(
        &mut self,
        index: usize,
        line: &LogLineView,
        mono: &egui::FontId,
        theme: Theme,
    ) -> egui::text::LayoutJob {
        if self.theme != Some(theme) || self.font_size != mono.size {
            self.clear();
            self.theme = Some(theme);
            self.font_size = mono.size;
        }
        if let Some(job) = self.jobs.get(&index) {
            return job.clone();
        }
        let job = line_layout_job(line, theme, mono);
        if self.jobs.len() >= ROW_CACHE_CAPACITY
            && let Some(oldest) = self.order.pop_front()
        {
            self.jobs.remove(&oldest);
        }
        self.order.push_back(index);
        self.jobs.insert(index, job.clone());
        job
    }
}

/// 单行 `LayoutJob`（与选择模式共用同一套着色规则）。
fn line_layout_job(line: &LogLineView, theme: Theme, mono: &egui::FontId) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    append_line(&mut job, line, theme, mono);
    job
}

/// 把一行文本（含语法高亮）追加到 `LayoutJob`；不追加换行。
fn append_line(
    job: &mut egui::text::LayoutJob,
    line: &LogLineView,
    theme: Theme,
    mono: &egui::FontId,
) {
    if line.spans.is_empty() {
        job.append(&line.text, 0.0, text_format(mono, line.color));
    } else {
        append_spans(job, &line.text, &line.spans, mono, &theme, theme.text);
    }
}

/// 选择模式整块文本：全部行按 `\n` 连接，与「复制当前视图」文本一致（无末尾换行）。
fn selection_layout_job(
    lines: &[LogLineView],
    theme: Theme,
    mono: &egui::FontId,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 {
            job.append("\n", 0.0, text_format(mono, theme.text));
        }
        append_line(&mut job, line, theme, mono);
    }
    job
}

/// 等宽文本格式。
fn text_format(mono: &egui::FontId, color: egui::Color32) -> egui::TextFormat {
    egui::TextFormat {
        font_id: mono.clone(),
        color,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use ffmpegfreeui_rs_core::queue::log::{TokenKind, highlight_spans};

    use super::*;
    use crate::highlight::span_color;

    /// 合成日志行（虚拟化测试用；不跑语法高亮以单测渲染路径本身）。
    fn synthetic_lines(count: usize) -> Vec<LogLineView> {
        (0..count)
            .map(|index| LogLineView {
                text: format!(
                    "frame={index:>6} fps= 25 q=28.0 size= {index:>6}KiB time=00:00:{:02}.00",
                    index % 60
                ),
                time_text: format!("12:{:02}:{:02}", (index / 60) % 60, index % 60),
                stage: "编码".to_owned(),
                color: egui::Color32::from_rgb(220, 220, 220),
                is_error: false,
                spans: Vec::new(),
            })
            .collect()
    }

    fn line_with_highlight(text: &str, is_error: bool) -> LogLineView {
        let theme = Theme::dark();
        LogLineView {
            text: text.to_owned(),
            time_text: "12:00:00".to_owned(),
            stage: "编码".to_owned(),
            color: if is_error { theme.error } else { theme.text },
            is_error,
            spans: highlight_spans(text),
        }
    }

    /// 收集绘制出的文本形状（含每个 section 的颜色，用于断言高亮保留）。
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

    /// 无头渲染日志视图 `passes` 帧（第一帧只做准备，文本形状从第二帧才可收集）。
    ///
    /// 同一测试内复用同一个 `Context`，滚动位置等 egui 记忆才能跨帧/跨模式保留。
    fn render_view(
        ctx: &egui::Context,
        view: &mut LogView,
        lines: &[LogLineView],
        auto_scroll: bool,
        salt: egui::IdSalt,
        passes: usize,
    ) -> (LogViewOutput, Vec<(String, Vec<egui::Color32>)>) {
        let mut output = LogViewOutput::default();
        let mut texts = Vec::new();
        for _ in 0..passes {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 500.0),
                )),
                ..egui::RawInput::default()
            };
            let mut frame = ctx.run_ui(input, |ui| {
                output = view.show(ui, Theme::dark(), lines, auto_scroll, salt);
            });
            texts = collect_texts(&frame);
            frame.textures_delta.clear();
        }
        (output, texts)
    }

    fn text_of(texts: &[(String, Vec<egui::Color32>)]) -> String {
        texts
            .iter()
            .map(|(text, _)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn mode_reports_selectable_and_pauses_auto_scroll() {
        assert!(!LogViewMode::Virtualized.is_selectable());
        assert!(LogViewMode::Selectable.is_selectable());
        assert!(LogViewMode::Virtualized.auto_scroll_active(true));
        assert!(!LogViewMode::Virtualized.auto_scroll_active(false));
        // 选择模式：即便 Tab 的自动滚动开关为开，也暂停滚动。
        assert!(!LogViewMode::Selectable.auto_scroll_active(true));
        assert!(!LogViewMode::Selectable.auto_scroll_active(false));
        assert_eq!(LogViewMode::default(), LogViewMode::Virtualized);
    }

    #[test]
    fn five_myriads_lines_only_render_visible_rows() {
        let lines = synthetic_lines(50_000);
        let ctx = egui::Context::default();
        let mut view = LogView::default();
        let started = Instant::now();
        let (output, texts) =
            render_view(&ctx, &mut view, &lines, true, egui::IdSalt::new("50k"), 3);
        let elapsed = started.elapsed();
        assert!(
            output.rendered_rows < 200,
            "5 万行只应渲染可见行，实际 {}",
            output.rendered_rows
        );
        assert!(
            texts.len() < 200,
            "5 万行只应绘制可见行，实际文本形状 {}",
            texts.len()
        );
        // 自动滚动开启：末行应已进入绘制范围（贴底）。
        assert!(
            text_of(&texts).contains("frame= 49999"),
            "贴底时应绘制末行：{}",
            text_of(&texts)
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "5 万行虚拟化 3 帧耗时过高：{elapsed:?}"
        );
        eprintln!(
            "[log_view] 5 万行虚拟化 3 帧：{:?}，可见行 {}，文本形状 {}",
            elapsed,
            output.rendered_rows,
            texts.len()
        );
    }

    #[test]
    fn selection_job_contains_all_lines_and_keeps_highlight_spans() {
        let theme = Theme::dark();
        let mono = egui::FontId::monospace(theme.font_mono.max(11.0));
        let mut lines = synthetic_lines(50_000);
        let error_text =
            "Error while decoding stream #0:0: Invalid data found when processing input";
        lines[25_000] = line_with_highlight(error_text, true);
        let started = Instant::now();
        let job = selection_layout_job(&lines, theme, &mono);
        let elapsed = started.elapsed();
        assert_eq!(
            job.text.lines().count(),
            50_000,
            "选择模式 LayoutJob 必须包含全部行"
        );
        assert!(job.text.starts_with(&lines[0].text));
        assert!(job.text.ends_with(&lines[49_999].text));
        assert!(!job.text.ends_with('\n'), "与复制当前视图一致：无末尾换行");
        // 高亮 span 保留：错误行整行使用错误 token 颜色。
        let error_offset = job.text.find(error_text).expect("错误行应存在于整块文本中");
        let error_section = job
            .sections
            .iter()
            .find(|section| section.byte_range.start.0 == error_offset)
            .expect("错误行应有独立着色的 section");
        assert_eq!(
            error_section.format.color,
            span_color(&theme, TokenKind::Error)
        );
        assert_eq!(
            error_section.byte_range.end.0 - error_section.byte_range.start.0,
            error_text.len()
        );
        assert!(
            elapsed < Duration::from_millis(1500),
            "5 万行选择布局耗时过高：{elapsed:?}"
        );
        eprintln!(
            "[log_view] 5 万行选择模式 LayoutJob 构建：{:?}（{} 字节）",
            elapsed,
            job.text.len()
        );
    }

    #[test]
    fn selectable_mode_renders_one_full_text_label() {
        let lines = synthetic_lines(60);
        let ctx = egui::Context::default();
        let mut view = LogView::default();
        assert!(!view.is_selectable());
        view.set_mode(LogViewMode::Selectable);
        let (output, texts) = render_view(
            &ctx,
            &mut view,
            &lines,
            true,
            egui::IdSalt::new("select"),
            2,
        );
        let expected = lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(output.rendered_rows, lines.len(), "选择模式整块布局全部行");
        assert_eq!(texts.len(), 1, "选择模式应只有一个整块文本形状");
        assert_eq!(texts[0].0, expected);
        // 自动滚动开关为开时，选择模式仍停在顶部（暂停自动滚动）。
        assert_eq!(output.scroll_offset.y, 0.0);
    }

    #[test]
    fn selectable_mode_freezes_snapshot_and_refreezes_after_exit() {
        let ctx = egui::Context::default();
        let mut view = LogView::default();
        let salt = egui::IdSalt::new("freeze");
        let first = synthetic_lines(60);
        view.set_mode(LogViewMode::Selectable);
        assert!(!view.is_selection_frozen(), "首帧渲染前尚未冻结");
        let (output, texts) = render_view(&ctx, &mut view, &first, true, salt, 2);
        assert_eq!(output.rendered_rows, 60, "冻结快照行数 = 进入时行数");
        assert!(view.is_selection_frozen());
        assert_eq!(view.selection_builds(), 1);
        assert!(text_of(&texts).contains("frame=    59"));
        assert!(!text_of(&texts).contains("frame=    60"));

        // 模拟日志实时追加（60 → 90 行）：选择模式继续渲染冻结内容，不重建整块 Job。
        let appended = synthetic_lines(90);
        let (output, texts) = render_view(&ctx, &mut view, &appended, true, salt, 2);
        assert_eq!(output.rendered_rows, 60, "冻结期间行数不变");
        assert_eq!(view.selection_builds(), 1, "冻结期间不得重建整块 LayoutJob");
        assert!(text_of(&texts).contains("frame=    59"));
        assert!(
            !text_of(&texts).contains("frame=    89"),
            "冻结期间不得渲染追加的新行"
        );

        // 退出选择模式：释放冻结；重新进入时按最新行缓存重新冻结一次。
        view.set_mode(LogViewMode::Virtualized);
        assert!(!view.is_selection_frozen(), "退出选择模式即释放冻结快照");
        let (output, _) = render_view(&ctx, &mut view, &appended, false, salt, 1);
        assert!(output.rendered_rows < 200, "退出后恢复虚拟化可见行渲染");
        view.set_mode(LogViewMode::Selectable);
        let (output, texts) = render_view(&ctx, &mut view, &appended, true, salt, 2);
        assert_eq!(output.rendered_rows, 90, "重新进入按最新 90 行冻结");
        assert_eq!(view.selection_builds(), 2, "重新进入只重建一次整块布局");
        assert!(text_of(&texts).contains("frame=    89"));
    }

    /// 接近换行边界的合成日志行（50k 行、每行唯一、约 118 字符）：用于回归
    /// 滚动条占宽变化导致的整块 galley 重排（性能残留）。每行内容唯一，
    /// 避免 egui 按段落缓存复用同一行而低估重排成本。
    fn near_wrap_lines(count: usize) -> Vec<LogLineView> {
        (0..count)
            .map(|index| {
                let mut text = format!(
                    "perf-{index:06} frame={index:>6} fps=25 q=28.0 size={index:>6}KiB time=00:00:12.34 speed=1.00x"
                );
                while text.chars().count() < 118 {
                    text.push('.');
                }
                LogLineView {
                    text,
                    time_text: "12:00:00".to_owned(),
                    stage: "编码".to_owned(),
                    color: egui::Color32::from_rgb(220, 220, 220),
                    is_error: false,
                    spans: Vec::new(),
                }
            })
            .collect()
    }

    /// 渲染单帧并提取选择模式整块文本的 `(galley 行数, 换行宽度)`。
    fn render_frame_metrics(
        ctx: &egui::Context,
        view: &mut LogView,
        lines: &[LogLineView],
        auto_scroll: bool,
        salt: egui::IdSalt,
    ) -> (LogViewOutput, (usize, f32)) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(900.0, 500.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = LogViewOutput::default();
        let mut metrics = (0usize, 0.0f32);
        let mut frame = ctx.run_ui(input, |ui| {
            output = view.show(ui, Theme::dark(), lines, auto_scroll, salt);
        });
        fn walk(shape: &egui::Shape, out: &mut (usize, f32)) {
            match shape {
                egui::Shape::Text(text) => {
                    if text.galley.rows.len() > out.0 {
                        *out = (text.galley.rows.len(), text.galley.job.wrap.max_width);
                    }
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in &frame.shapes {
            walk(&clipped.shape, &mut metrics);
        }
        frame.textures_delta.clear();
        (output, metrics)
    }

    #[test]
    fn selectable_mode_fifty_thousand_frozen_frames_stay_fast() {
        let lines = near_wrap_lines(50_000);
        let ctx = egui::Context::default();
        // 与真实窗口一致：主题启用 solid 滚动条（滚动条占宽影响换行宽度）。
        Theme::dark().apply(&ctx, 1.0);
        let mut view = LogView::default();
        view.set_mode(LogViewMode::Selectable);
        let salt = egui::IdSalt::new("freeze-perf");

        let mut metrics = Vec::new();
        let mut frame_times = Vec::new();
        for _ in 0..5 {
            let started = Instant::now();
            let (output, metric) = render_frame_metrics(&ctx, &mut view, &lines, true, salt);
            frame_times.push(started.elapsed());
            assert_eq!(output.rendered_rows, 50_000);
            assert_eq!(view.selection_builds(), 1, "冻结帧不得重建整块 LayoutJob");
            metrics.push(metric);
        }
        // 固定滚动条可见性：换行宽度从首帧起恒定（不再随滚动条入场动画逐帧变化），
        // galley 缓存命中，整块文本不再反复重排。
        let (first_rows, first_width) = metrics[0];
        eprintln!(
            "[log_view] 5 万行选择模式逐帧：{frame_times:?}（首帧换行宽度 {first_width}，galley 行 {first_rows}，metrics {metrics:?}）"
        );
        assert!(
            first_rows > 0 && first_width.is_finite(),
            "首帧应已渲染选择模式整块文本：{metrics:?}"
        );
        for (frame, &(rows, width)) in metrics.iter().enumerate() {
            assert_eq!(
                width, first_width,
                "冻结帧 {frame} 换行宽度变化（滚动条占宽抖动）：{metrics:?}"
            );
            assert_eq!(
                rows, first_rows,
                "冻结帧 {frame} galley 行数变化（整块文本被重排）：{metrics:?}"
            );
        }
        // 性能回归门槛：除首帧建布局外，连续 3 帧（debug）远低于 300ms，
        // 拦住「每帧重排数 MB 文本」的秒级退化。
        let measured: Duration = frame_times[1..4].iter().sum();
        assert!(
            measured < Duration::from_millis(300),
            "5 万行选择模式连续 3 帧耗时过高（冻结帧不应重排整块文本）：{measured:?}"
        );
    }

    #[test]
    fn virtualized_mode_keeps_highlight_colors() {
        let lines = vec![
            line_with_highlight("frame=  120 fps= 24 q=32.0", false),
            line_with_highlight("Error while decoding stream #0:0", true),
        ];
        let ctx = egui::Context::default();
        let mut view = LogView::default();
        let (output, texts) = render_view(
            &ctx,
            &mut view,
            &lines,
            false,
            egui::IdSalt::new("colors"),
            2,
        );
        assert_eq!(output.rendered_rows, 2);
        let error_red = span_color(&Theme::dark(), TokenKind::Error);
        let painted = text_of(&texts);
        assert!(painted.contains("Error while decoding stream #0:0"));
        assert!(
            texts
                .iter()
                .any(|(text, colors)| text.contains("Error while decoding")
                    && colors.contains(&error_red)),
            "虚拟化行应保留错误高亮色：{texts:#?}"
        );
    }

    #[test]
    fn scroll_position_is_per_view_and_restored_after_mode_switch() {
        let lines = synthetic_lines(400);
        let ctx = egui::Context::default();
        let mut view = LogView::default();
        let tab_a = egui::IdSalt::new("tab-a");
        let tab_b = egui::IdSalt::new("tab-b");
        // 虚拟化 + 自动滚动：贴底。
        let (output, _) = render_view(&ctx, &mut view, &lines, true, tab_a, 3);
        assert!(
            output.scroll_offset.y > 1000.0,
            "自动滚动应在底部：{:?}",
            output.scroll_offset
        );
        let bottom = output.scroll_offset.y;
        // 关闭自动滚动：位置保留。
        let (output, _) = render_view(&ctx, &mut view, &lines, false, tab_a, 1);
        assert!((output.scroll_offset.y - bottom).abs() < 1.0);
        // 选择模式：暂停自动滚动（开与不开都停在顶部）。
        view.set_mode(LogViewMode::Selectable);
        let (output, _) = render_view(&ctx, &mut view, &lines, true, tab_a, 2);
        assert_eq!(output.scroll_offset.y, 0.0, "选择模式应暂停自动滚动");
        // 切回虚拟化：恢复切换前的滚动位置。
        view.set_mode(LogViewMode::Virtualized);
        let (output, _) = render_view(&ctx, &mut view, &lines, false, tab_a, 1);
        assert!(
            (output.scroll_offset.y - bottom).abs() < 1.0,
            "切回虚拟化应恢复滚动位置：{} vs {}",
            output.scroll_offset.y,
            bottom
        );
        // 另一 Tab 的滚动位置独立（同一视图、不同 id）。
        let (output, _) = render_view(&ctx, &mut view, &lines, false, tab_b, 1);
        assert_eq!(output.scroll_offset.y, 0.0, "新 Tab 应从头开始");
    }

    #[test]
    fn empty_and_very_long_lines_do_not_panic() {
        // 空日志：两种模式都不渲染、不 panic。
        let ctx = egui::Context::default();
        let mut view = LogView::default();
        let (output, texts) =
            render_view(&ctx, &mut view, &[], true, egui::IdSalt::new("empty"), 2);
        assert_eq!(output.rendered_rows, 0);
        assert!(texts.is_empty());
        view.set_mode(LogViewMode::Selectable);
        let (output, texts) =
            render_view(&ctx, &mut view, &[], true, egui::IdSalt::new("empty"), 2);
        assert_eq!(output.rendered_rows, 0);
        assert!(texts.is_empty());
        view.set_mode(LogViewMode::Virtualized);

        // 超长单行（20 000 字符）+ 空文本行：虚拟化固定行高、选择模式换行，均不 panic。
        let long = "x".repeat(20_000);
        let lines = vec![
            line_with_highlight(&long, false),
            line_with_highlight("", false),
        ];
        let (output, _) = render_view(&ctx, &mut view, &lines, false, egui::IdSalt::new("long"), 2);
        assert_eq!(output.rendered_rows, 2);
        view.set_mode(LogViewMode::Selectable);
        let (output, _) = render_view(&ctx, &mut view, &lines, false, egui::IdSalt::new("long"), 2);
        assert_eq!(output.rendered_rows, 2);
        view.set_mode(LogViewMode::Virtualized);

        // 无时间戳/阶段（空字段）同样不 panic。
        let lines = vec![LogLineView {
            text: "no timestamp line".to_owned(),
            time_text: String::new(),
            stage: String::new(),
            color: egui::Color32::WHITE,
            is_error: false,
            spans: Vec::new(),
        }];
        let (output, _) = render_view(
            &ctx,
            &mut view,
            &lines,
            false,
            egui::IdSalt::new("plain"),
            2,
        );
        assert_eq!(output.rendered_rows, 1);
    }

    #[test]
    fn overlong_line_renders_full_text_without_highlight_sections() {
        let long = "x".repeat(16 * 1024 + 8);
        let lines = vec![line_with_highlight(&long, false)];
        assert!(lines[0].spans.is_empty(), "超长非错误行 core 应返回空片段");
        let ctx = egui::Context::default();
        let mut view = LogView::default();
        let (output, texts) = render_view(
            &ctx,
            &mut view,
            &lines,
            false,
            egui::IdSalt::new("overlong"),
            2,
        );
        assert_eq!(output.rendered_rows, 1);
        assert_eq!(texts.len(), 1, "超长行应保持单行纯文本形状");
        assert_eq!(texts[0].0, long, "超长行原文必须完整保留");
        assert_eq!(
            texts[0].1,
            vec![Theme::dark().text],
            "超长行不应出现高亮颜色片段"
        );
    }

    #[test]
    fn row_cache_is_bounded_and_reset_clears_it() {
        let lines = synthetic_lines(400);
        let ctx = egui::Context::default();
        let mut view = LogView::default();
        let (_, _) = render_view(
            &ctx,
            &mut view,
            &lines,
            false,
            egui::IdSalt::new("cache"),
            2,
        );
        assert!(!view.rows.jobs.is_empty());
        assert!(view.rows.jobs.len() <= ROW_CACHE_CAPACITY);
        view.reset_lines();
        assert!(view.rows.jobs.is_empty());
        assert!(view.selection.is_none());
    }
}
