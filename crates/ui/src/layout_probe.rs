//! 布局越界自动回归探针（**仅测试路径**）。
//!
//! 目标：把「窄窗/高缩放时参数控件被挤出水平视口」从人眼审查截图变成 headless 断言。
//!
//! 组成：
//! 1. 线程局部记录器：测试线程内 `enable` 后，[`crate::widgets`] 的关键参数控件
//!    (`text_field` / `editable_combo` / `secondary_button` / `labeled_row`)在渲染时
//!    记录自身矩形与当时的水平视口(`Ui::clip_rect`)；`take` 取走本帧记录。
//!    未启用时所有钩子只做一次布尔检查，不影响正常渲染。
//! 2. AccessKit 节点通道（[`NodeRecord`]）：对没有 `widgets` 钩子的页面（队列/准备）、
//!    二级窗口（查看参数）与错误引导模态，读取 egui 无障碍树节点的 bounding rect；
//!    仍 opt-in、共用测试锁，断言节点不超出屏幕水平范围（浮层另检垂直范围）。
//! 3. 逐页 harness [`ProbeSession`]：用 `AppState` + 临时 `DataPaths`，按真实 app 外壳
//!    几何（标题栏 42 + 左侧导航 200 + 页面内容区 padding）渲染整页。
//!    缩放矩阵：[`SCALES`]（0.75–2.0，含 1.75）× 15 个参数页 × 5 窗（矩阵 A，
//!    450 次）；[`CONSTRAINED_WINDOWS`]（1280×800@1.25、1066×667@1.5、960×540@2.0）×
//!    15 个参数页（矩阵 B，45 次）；新页面/浮层定向覆盖见 `new_pages_zoom_coverage`。
//! 4. 断言 [`assert_no_horizontal_overflow`]：控件矩形不得超出水平视口（垂直越界允许，
//!    参数页本来就是纵向滚动）。失败信息包含页面、窗口尺寸、缩放、控件标识、rect、视口。
//!
//! 约定：表格内容（`dyn_table` 行内控件）不记录——表格自身可能横向滚动/裁剪，
//! 记录行内控件会产生误报（见 `pause_recording` 的使用点）。

use std::cell::{Cell, RefCell};
use std::sync::{Mutex, MutexGuard};

use eframe::egui;

use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

use crate::events::UiCommand;
use crate::state::{AppState, Page, ParamPage};

/// 水平方向允许的亚像素误差（egui 布局取整）。
const HORIZONTAL_TOLERANCE: f32 = 0.5;

/// UI 缩放矩阵：0.75 下限、1.0 基线、1.25/1.5/2.0 与 1.75 上游可选档。
///
/// 1.75 仅纳入 headless 探针，不新增截图。
pub(crate) const SCALES: &[f32] = &[0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

/// 物理窗口受限时的逻辑尺寸 + 当前缩放（矩阵 B）。
///
/// 对应物理窗口：1600×1000@1.25、1600×1000@1.5（既有 150% 截图基线）、
/// 1920×1080@2.0 → 逻辑 960×540（压缩保证下限）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ConstrainedWindow {
    /// 有效逻辑宽（点）。
    pub(crate) width: f32,
    /// 有效逻辑高（点）。
    pub(crate) height: f32,
    /// 当前 UI 缩放。
    pub(crate) scale: f32,
}

/// 压缩窗口矩阵（矩阵 B）：15 个参数页 × 3 档 = 45 次渲染。
pub(crate) const CONSTRAINED_WINDOWS: &[ConstrainedWindow] = &[
    ConstrainedWindow {
        width: 1280.0,
        height: 800.0,
        scale: 1.25,
    },
    ConstrainedWindow {
        width: 1066.0,
        height: 667.0,
        scale: 1.5,
    },
    ConstrainedWindow {
        width: 960.0,
        height: 540.0,
        scale: 2.0,
    },
];

/// 与 `app.rs::page_content_padding` 同口径的页面内容区留白：
/// 起始 15；队列/参数面板/集成工具/软件设置 0（导航与页面内部自行加 20）；其余 20。
fn page_content_padding(page: Page) -> f32 {
    match page {
        Page::Start => 15.0,
        Page::Queue | Page::ParameterPanel | Page::Tools | Page::Settings => 0.0,
        _ => 20.0,
    }
}

/// 次按钮的控件种类标识。
pub(crate) const KIND_SECONDARY_BUTTON: &str = "secondary_button";
/// 单行文本输入的控件种类标识。
pub(crate) const KIND_TEXT_FIELD: &str = "text_field";
/// 可编辑下拉框的控件种类标识。
pub(crate) const KIND_EDITABLE_COMBO: &str = "editable_combo";
/// 表单行的控件种类标识。
pub(crate) const KIND_LABELED_ROW: &str = "labeled_row";

/// 一次渲染中记录的控件矩形。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ControlRecord {
    /// 控件种类（见 `KIND_*` 常量）。
    pub(crate) kind: &'static str,
    /// 控件标识：按钮文案 / 输入框水印 + id_salt / 行标签。
    pub(crate) label: String,
    /// 控件实际矩形（逻辑点）。
    pub(crate) rect: egui::Rect,
    /// 记录时的水平视口（滚动区为可视区域；用于判断是否被挤出）。
    pub(crate) viewport: egui::Rect,
}

/// 串行化所有使用探针的测试（含跨页矩阵与各页面布局测试）。
///
/// 探针静态槽位是**进程级**可变状态：页面布局测试在渲染后读取页面静态槽位，而
/// `ProbeSession` 跨页矩阵会在另一个测试线程渲染同一页面并写入同一槽位。
/// 因此全局锁必须覆盖**所有写者**；`enable` 返回的守卫同时持有该锁。
static PAGE_TEST_LOCK: Mutex<()> = Mutex::new(());

thread_local! {
    static ENABLED: Cell<bool> = const { Cell::new(false) };
    static PAUSED: Cell<u32> = const { Cell::new(0) };
    static RECORDS: RefCell<Vec<ControlRecord>> = const { RefCell::new(Vec::new()) };
}

/// 探针启用守卫：`Drop` 时自动关闭并释放全局测试锁，测试 panic 也不会把记录器/锁
/// 泄漏给后续用例。
pub(crate) struct ProbeGuard {
    _lock: MutexGuard<'static, ()>,
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        ENABLED.with(|enabled| enabled.set(false));
        PAUSED.with(|paused| paused.set(0));
    }
}

/// 获取「探针测试全局锁」（所有写者/读者共用；供不使用 `enable` 但读写页面静态槽位的
/// 测试显式串行化，例如未启用探针却会写 `TEST_SCROLL_TARGET` 的总览页测试）。
pub(crate) fn lock_page_tests() -> MutexGuard<'static, ()> {
    PAGE_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 启用本线程的记录器并清空旧记录；同时持有全局测试锁直到守卫释放。
pub(crate) fn enable() -> ProbeGuard {
    let lock = lock_page_tests();
    ENABLED.with(|enabled| enabled.set(true));
    PAUSED.with(|paused| paused.set(0));
    reset();
    ProbeGuard { _lock: lock }
}

/// 当前线程是否处于「记录中且未被暂停」状态。
#[inline]
pub(crate) fn is_enabled() -> bool {
    ENABLED.with(Cell::get) && PAUSED.with(Cell::get) == 0
}

/// 清空本帧记录。
pub(crate) fn reset() {
    RECORDS.with(|records| records.borrow_mut().clear());
}

/// 取走本帧记录（取出后清空）。
pub(crate) fn take() -> Vec<ControlRecord> {
    RECORDS.with(|records| std::mem::take(&mut *records.borrow_mut()))
}

/// 记录一个控件矩形；`label` 只在启用时才构建（避免未启用用例的字符串开销）。
pub(crate) fn record_response(
    kind: &'static str,
    label: impl FnOnce() -> String,
    response: &egui::Response,
    ui: &egui::Ui,
) {
    if !is_enabled() {
        return;
    }
    let record = ControlRecord {
        kind,
        label: label(),
        rect: response.rect,
        viewport: ui.clip_rect(),
    };
    RECORDS.with(|records| records.borrow_mut().push(record));
}

struct PauseGuard;

impl Drop for PauseGuard {
    fn drop(&mut self) {
        PAUSED.with(|paused| paused.set(paused.get().saturating_sub(1)));
    }
}

/// 在闭包执行期间暂停记录（用于表格/滚动列表内容，避免水平滚动误报）。
pub(crate) fn pause_recording<R>(add_contents: impl FnOnce() -> R) -> R {
    PAUSED.with(|paused| paused.set(paused.get().saturating_add(1)));
    let _guard = PauseGuard;
    add_contents()
}

/// 收集超出水平视口的记录（矩形左右两侧都检查，容差 [`HORIZONTAL_TOLERANCE`]）。
pub(crate) fn horizontal_overflow(records: &[ControlRecord]) -> Vec<&ControlRecord> {
    records
        .iter()
        .filter(|record| {
            record.rect.right() > record.viewport.right() + HORIZONTAL_TOLERANCE
                || record.rect.left() < record.viewport.left() - HORIZONTAL_TOLERANCE
        })
        .collect()
}

/// 生成失败信息（页面/窗口/缩放/控件标识/rect/视口）。
pub(crate) fn overflow_report(
    page: &str,
    size: (f32, f32),
    scale: f32,
    violations: &[&ControlRecord],
) -> String {
    let mut report = format!(
        "布局越界（页面={page}，窗口={:.0}×{:.0}，缩放={scale}）：{} 个控件超出水平视口",
        size.0,
        size.1,
        violations.len()
    );
    const MAX_DETAILS: usize = 12;
    for record in violations.iter().take(MAX_DETAILS) {
        report.push_str(&format!(
            "\n  - {}「{}」rect=({:.1}..{:.1}, {:.1}..{:.1}) 视口水平=({:.1}..{:.1})",
            record.kind,
            record.label,
            record.rect.left(),
            record.rect.right(),
            record.rect.top(),
            record.rect.bottom(),
            record.viewport.left(),
            record.viewport.right(),
        ));
    }
    if violations.len() > MAX_DETAILS {
        report.push_str(&format!(
            "\n  … 其余 {} 个越界控件已省略",
            violations.len() - MAX_DETAILS
        ));
    }
    report
}

/// 断言记录中没有控件超出水平视口（垂直越界允许：参数页纵向滚动是正常行为）。
pub(crate) fn assert_no_horizontal_overflow(
    page: &str,
    size: (f32, f32),
    scale: f32,
    records: &[ControlRecord],
) {
    let violations = horizontal_overflow(records);
    if !violations.is_empty() {
        panic!("{}", overflow_report(page, size, scale, &violations));
    }
}

/// AccessKit 节点记录（坐标=逻辑点）。
///
/// 用于未接入 `widgets` 控件钩子的页面、二级窗口与模态（队列/准备/错误弹窗等）：
/// 仍走同一测试锁、opt-in 与错误报告语义，补足「新页面不得漏测」门槛。
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NodeRecord {
    /// 无障碍角色（`Button` / `Label` / `TextInput` 等）。
    pub(crate) role: String,
    /// 节点文本（按钮文案/标签/输入值）。
    pub(crate) label: String,
    /// 节点矩形（逻辑点）。
    pub(crate) rect: egui::Rect,
}

/// 取一帧 AccessKit 树中的带几何节点（需先 `ctx.enable_accesskit()`）。
fn collect_accesskit_nodes(output: &egui::FullOutput) -> Vec<NodeRecord> {
    let Some(update) = output.platform_output.accesskit_update.as_ref() else {
        return Vec::new();
    };
    update
        .nodes
        .iter()
        .filter_map(|(_, node)| {
            let bounds = node.bounds()?;
            Some(NodeRecord {
                role: format!("{:?}", node.role()),
                label: node.label().unwrap_or_default().to_owned(),
                rect: egui::Rect::from_min_max(
                    egui::pos2(bounds.x0 as f32, bounds.y0 as f32),
                    egui::pos2(bounds.x1 as f32, bounds.y1 as f32),
                ),
            })
        })
        .collect()
}

/// 收集超出屏幕水平范围的 AccessKit 节点（左右两侧都检查）。
pub(crate) fn nodes_horizontal_overflow(nodes: &[NodeRecord], width: f32) -> Vec<&NodeRecord> {
    nodes
        .iter()
        .filter(|node| {
            node.rect.right() > width + HORIZONTAL_TOLERANCE
                || node.rect.left() < -HORIZONTAL_TOLERANCE
        })
        .collect()
}

/// 生成 AccessKit 节点越界失败信息（页面/窗口/缩放/角色/文本/rect）。
pub(crate) fn node_overflow_report(
    page: &str,
    size: (f32, f32),
    scale: f32,
    violations: &[&NodeRecord],
) -> String {
    let mut report = format!(
        "布局越界（页面={page}，窗口={:.0}×{:.0}，缩放={scale}）：{} 个无障碍节点超出屏幕水平范围",
        size.0,
        size.1,
        violations.len()
    );
    const MAX_DETAILS: usize = 12;
    for node in violations.iter().take(MAX_DETAILS) {
        report.push_str(&format!(
            "\n  - {}「{}」rect=({:.1}..{:.1}, {:.1}..{:.1})",
            node.role,
            node.label,
            node.rect.left(),
            node.rect.right(),
            node.rect.top(),
            node.rect.bottom(),
        ));
    }
    if violations.len() > MAX_DETAILS {
        report.push_str(&format!(
            "\n  … 其余 {} 个越界节点已省略",
            violations.len() - MAX_DETAILS
        ));
    }
    report
}

/// 断言 AccessKit 节点没有超出屏幕水平范围。
pub(crate) fn assert_nodes_inside_screen(
    page: &str,
    size: (f32, f32),
    scale: f32,
    nodes: &[NodeRecord],
) {
    let violations = nodes_horizontal_overflow(nodes, size.0);
    if !violations.is_empty() {
        panic!("{}", node_overflow_report(page, size, scale, &violations));
    }
}

/// 逐页渲染 harness（一个实例对应一个缩放；可在实例上渲染多页/多尺寸）。
pub(crate) struct ProbeSession {
    ctx: egui::Context,
    cmd_tx: std::sync::mpsc::Sender<UiCommand>,
    _cmd_rx: std::sync::mpsc::Receiver<UiCommand>,
    titlebar_height: f32,
    sidebar_width: f32,
}

impl ProbeSession {
    /// 新建会话并安装与真实启动一致的主题/字体/缩放。
    pub(crate) fn new(scale: f32) -> Self {
        let ctx = egui::Context::default();
        // 与真实启动一致：安装捆绑中文字体。默认 egui 字体没有 CJK 字形，
        // 度量会与发布版不一致，越界判断不可信。
        crate::theme::install_fonts(&ctx, "");
        let theme = crate::theme::Theme::dark();
        theme.apply(&ctx, scale);
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        Self {
            ctx,
            cmd_tx,
            _cmd_rx: cmd_rx,
            titlebar_height: theme.titlebar_height,
            sidebar_width: theme.sidebar_width,
        }
    }

    /// 渲染当前页面两帧，返回**最后一帧**记录的控件矩形。
    pub(crate) fn render(
        &self,
        state: &mut AppState,
        width: f32,
        height: f32,
    ) -> Vec<ControlRecord> {
        let _guard = enable();
        let ctx = &self.ctx;
        let cmd_tx = &self.cmd_tx;
        let titlebar_height = self.titlebar_height;
        let sidebar_width = self.sidebar_width;
        // 与 app 的内容区 padding 同口径：导航类页面（参数/队列/设置/工具）为 0，
        // 起始 15，其余（准备/监控等）20；避免非导航页的可用宽被高估。
        let page_padding = page_content_padding(state.page);
        let content_margin = if page_padding > 0.0 {
            egui::Margin::same(page_padding as i8)
        } else {
            egui::Margin::ZERO
        };
        let mut records = Vec::new();
        for _ in 0..2 {
            reset();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                // 复刻 app 外壳几何(`app.rs::ui`)：标题栏 42 + 一级导航 200 +
                // CentralPanel（内容区 padding 与 app 的 page_content_padding 同口径；
                // 参数面板自带 210 二级导航 + 20 内边距）。
                egui::Panel::top("layout-probe-titlebar")
                    .exact_size(titlebar_height)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::Panel::left("layout-probe-sidebar")
                    .exact_size(sidebar_width)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.inner_margin(content_margin))
                    .show(ui, |ui| {
                        crate::pages::render_page(state.page, state, ui, cmd_tx);
                    });
            });
            output.textures_delta.clear();
            records = take();
        }
        records
    }

    /// 启用 AccessKit 并渲染当前页面两帧，返回最后一帧的节点几何。
    ///
    /// 与 [`Self::render`] 同壳层几何（标题栏 + 侧栏 + CentralPanel）；用于没有 `widgets`
    /// 探针钩子的页面（队列/准备）补全新页面覆盖。
    pub(crate) fn render_nodes(
        &self,
        state: &mut AppState,
        width: f32,
        height: f32,
    ) -> Vec<NodeRecord> {
        self.ctx.enable_accesskit();
        let _guard = enable();
        let ctx = &self.ctx;
        let cmd_tx = &self.cmd_tx;
        let titlebar_height = self.titlebar_height;
        let sidebar_width = self.sidebar_width;
        let page_padding = page_content_padding(state.page);
        let content_margin = if page_padding > 0.0 {
            egui::Margin::same(page_padding as i8)
        } else {
            egui::Margin::ZERO
        };
        let mut nodes = Vec::new();
        for _ in 0..2 {
            reset();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                egui::Panel::top("layout-probe-titlebar")
                    .exact_size(titlebar_height)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::Panel::left("layout-probe-sidebar")
                    .exact_size(sidebar_width)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.inner_margin(content_margin))
                    .show(ui, |ui| {
                        crate::pages::render_page(state.page, state, ui, cmd_tx);
                    });
            });
            output.textures_delta.clear();
            nodes = collect_accesskit_nodes(&output);
        }
        nodes
    }

    /// 渲染二级窗口/模态等浮层（不画页面壳层），返回最后一帧 AccessKit 节点几何。
    ///
    /// 由调用方在每个 `overlay` 回调里从 `AppState` 取出/放回窗口状态并调用真实渲染入口
    /// （如 `queue_view_params::show` / `widgets::show_error_guide_modal`）。
    pub(crate) fn render_overlay_nodes(
        &self,
        state: &mut AppState,
        width: f32,
        height: f32,
        mut overlay: impl FnMut(&egui::Context, &mut AppState),
    ) -> Vec<NodeRecord> {
        self.ctx.enable_accesskit();
        let _guard = enable();
        let ctx = &self.ctx;
        let mut nodes = Vec::new();
        for _ in 0..3 {
            reset();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let ctx = ui.ctx().clone();
                overlay(&ctx, state);
            });
            output.textures_delta.clear();
            nodes = collect_accesskit_nodes(&output);
        }
        nodes
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 支持的最小窗口宽度（`MIN_INNER_SIZE` 1184×661）。
    const MIN_WINDOW: (f32, f32) = (1184.0, 661.0);
    /// 窗口尺寸矩阵（逻辑点；与 `FFMPEGFREEUI_RS_SCREENSHOT_SIZE` 口径一致）。
    const WINDOWS: &[(f32, f32)] = &[
        (1184.0, 661.0),
        (1280.0, 800.0),
        (1280.0, 960.0),
        (1440.0, 900.0),
        (1920.0, 1080.0),
    ];
    /// 默认状态下没有探针控件类型的子页（仍完整渲染，只是没有可断言控件）：
    /// `CustomArgs` 默认「自定义参数说明」子页只有说明文本（`wrapped_label` / 可选中
    /// `Label`），其余 3 个子页的切换状态是页面私有 egui 临时数据(`CustomTab`)，
    /// harness 在写作用域内无法注入；该页覆盖缺口见项目内部测试记录。
    const PAGES_WITHOUT_PROBED_CONTROLS: &[ParamPage] = &[ParamPage::CustomArgs];

    /// 参数面板全部 15 个子页（含预设管理）。
    const PARAM_PAGES: &[ParamPage] = &[
        ParamPage::Overview,
        ParamPage::Manager,
        ParamPage::Output,
        ParamPage::Decode,
        ParamPage::VideoEncoder,
        ParamPage::Frame,
        ParamPage::Quality,
        ParamPage::Color,
        ParamPage::Audio,
        ParamPage::Clip,
        ParamPage::FilterOrder,
        ParamPage::CustomArgs,
        ParamPage::StreamControl,
        ParamPage::Extras,
        ParamPage::FrameServer,
    ];

    /// 临时数据目录 + 默认 AppState（不读写用户数据目录）。
    fn probe_state(tag: &str) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-layout-probe-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        AppState::new(DataPaths::from_root(root), Settings::default())
    }

    /// 参数面板子页状态。
    fn param_page_state(tag: &str, page: ParamPage) -> AppState {
        let mut state = probe_state(tag);
        state.page = Page::ParameterPanel;
        state.param_page = page;
        state
    }

    /// 断言某个控件确实被记录（防止探针没接线却“通过”）。
    fn assert_recorded(records: &[ControlRecord], kind: &str, needle: &str) {
        assert!(
            records
                .iter()
                .any(|record| record.kind == kind && record.label.contains(needle)),
            "未记录到预期控件：{kind} 包含「{needle}」（共记录 {} 个控件）",
            records.len()
        );
    }

    /// 矩阵 A（逻辑工作区保持）：15 个参数页 × 5 个窗口 × 6 个缩放 = 450 次渲染，
    /// 已记录控件都不得超出水平视口。对应窗口缩放生效后的普通窗口。
    #[test]
    fn matrix_a_all_pages_no_horizontal_overflow() {
        let mut renders = 0usize;
        for &scale in SCALES {
            let session = ProbeSession::new(scale);
            for &page in PARAM_PAGES {
                for &(width, height) in WINDOWS {
                    let tag = format!(
                        "matrix-{}-{}x{}-{scale}",
                        page.id(),
                        width as u32,
                        height as u32
                    );
                    let mut state = param_page_state(&tag, page);
                    let records = session.render(&mut state, width, height);
                    // 说明页只有文本，没有探针控件类型；其余 14 页必须至少记录一个控件，
                    // 否则说明钩子/重建接线失效（防止“空断言通过”）。
                    if !PAGES_WITHOUT_PROBED_CONTROLS.contains(&page) {
                        assert!(
                            !records.is_empty(),
                            "页面「{}」在 {width}×{height}/缩放 {scale} 下未记录任何参数控件，\
                             探针接线可能失效",
                            page.id()
                        );
                    }
                    assert_no_horizontal_overflow(page.id(), (width, height), scale, &records);
                    renders += 1;
                }
            }
        }
        assert_eq!(
            renders,
            PARAM_PAGES.len() * WINDOWS.len() * SCALES.len(),
            "矩阵 A 渲染次数应为 15×5×6=450"
        );
        assert_eq!(renders, 450, "矩阵 A 渲染次数应为 450");
    }

    /// 矩阵 B（物理窗压缩）：15 个参数页 × 3 个受限窗口 = 45 次渲染。
    ///
    /// 覆盖 1080p 最大化/工作区不足到 2.0 的保证下限 960×540，并纳入既有 150%
    /// 截图基线 (1066×667)@1.5。
    #[test]
    fn matrix_b_constrained_pages() {
        let mut renders = 0usize;
        for &window in CONSTRAINED_WINDOWS {
            let session = ProbeSession::new(window.scale);
            for &page in PARAM_PAGES {
                let tag = format!(
                    "constrained-{}-{}x{}-{}",
                    page.id(),
                    window.width as u32,
                    window.height as u32,
                    window.scale
                );
                let mut state = param_page_state(&tag, page);
                let records = session.render(&mut state, window.width, window.height);
                if !PAGES_WITHOUT_PROBED_CONTROLS.contains(&page) {
                    assert!(
                        !records.is_empty(),
                        "页面「{}」在压缩窗 {}×{}@{} 下未记录任何参数控件，\
                         探针接线可能失效",
                        page.id(),
                        window.width,
                        window.height,
                        window.scale
                    );
                }
                assert_no_horizontal_overflow(
                    page.id(),
                    (window.width, window.height),
                    window.scale,
                    &records,
                );
                renders += 1;
            }
        }
        assert_eq!(renders, 45, "矩阵 B 渲染次数应为 15×3=45");
    }

    /// 新页面：先跑控件钩子（有接线者）再跑 AccessKit 节点，双通道断言。
    fn assert_new_page_hooks_and_nodes(
        session: &ProbeSession,
        id: &str,
        geometry_tag: &str,
        width: f32,
        height: f32,
        scale: f32,
        expect_records: bool,
    ) {
        let mut state = probe_state(&format!(
            "newpage-{}-{geometry_tag}-{scale}",
            id.replace('/', "-")
        ));
        assert!(state.apply_page_id(id), "页面 id 应可解析：{id}");
        let records = session.render(&mut state, width, height);
        if expect_records {
            assert!(
                !records.is_empty(),
                "新页面「{id}」在 {width}×{height}@{scale} 下未记录到探针控件"
            );
            assert_no_horizontal_overflow(id, (width, height), scale, &records);
        }
        let nodes = session.render_nodes(&mut state, width, height);
        assert!(
            !nodes.is_empty(),
            "新页面「{id}」在 {width}×{height}@{scale} 下未产生 AccessKit 节点"
        );
        assert_nodes_inside_screen(id, (width, height), scale, &nodes);
    }

    /// 浮层（二级窗口/错误模态）必须完整落在屏幕内（水平 + 垂直；页面滚动区才允许纵向越界）。
    fn assert_overlay_inside_screen(
        page: &str,
        size: (f32, f32),
        scale: f32,
        nodes: &[NodeRecord],
    ) {
        assert_nodes_inside_screen(page, size, scale, nodes);
        for node in nodes {
            assert!(
                node.rect.top() >= -HORIZONTAL_TOLERANCE
                    && node.rect.bottom() <= size.1 + HORIZONTAL_TOLERANCE,
                "浮层越界（页面={page}，窗口={:.0}×{:.0}，缩放={scale}）：{}「{}」\
                 rect=({:.1}..{:.1}, {:.1}..{:.1}) 超出屏幕垂直范围 0..{:.0}",
                size.0,
                size.1,
                node.role,
                node.label,
                node.rect.left(),
                node.rect.right(),
                node.rect.top(),
                node.rect.bottom(),
                size.1
            );
        }
    }

    /// 新页面、二级窗口与错误弹窗的 0.75–2.0 + 压缩下限定向覆盖。
    ///
    /// 页面（版本管理、编码队列自恢复、参数总览、队列、准备带演示文件）覆盖
    /// 6 档缩放 @ 最小逻辑工作区、3 个压缩窗口与 0.75 物理 1600×1000 的有效逻辑
    /// 2133×1333；浮层覆盖查看参数窗口与错误引导模态（队列任务失败/ffmpeg 缺失）。
    #[test]
    fn new_pages_zoom_coverage() {
        const NEW_PAGES: &[&str] = &[
            "settings/ffmpeg-versions",
            "settings/queue-recovery",
            "preset-panel/overview",
            "queue",
            "prepare-demo",
        ];
        // 有 widgets 探针控件的页面：设置子页按钮/下拉、参数总览复制按钮。
        // 队列/准备的按钮是页面私有控件（不走 widgets 钩子），由 AccessKit 节点覆盖。
        const PROBED_NEW_PAGES: &[&str] = &[
            "settings/ffmpeg-versions",
            "settings/queue-recovery",
            "preset-panel/overview",
        ];
        let mut geometries: Vec<(f32, f32, f32, &str)> = Vec::new();
        for &scale in SCALES {
            geometries.push((MIN_WINDOW.0, MIN_WINDOW.1, scale, "scale-min"));
        }
        for &window in CONSTRAINED_WINDOWS {
            geometries.push((window.width, window.height, window.scale, "constrained"));
        }
        // 0.75 截图档：1600×1000 物理窗 → 有效逻辑约 2133×1333。
        geometries.push((1600.0 / 0.75, 1000.0 / 0.75, 0.75, "dpi75-physical"));
        let mut cases = 0usize;
        for &(width, height, scale, tag) in &geometries {
            let session = ProbeSession::new(scale);
            for &id in NEW_PAGES {
                assert_new_page_hooks_and_nodes(
                    &session,
                    id,
                    tag,
                    width,
                    height,
                    scale,
                    PROBED_NEW_PAGES.contains(&id),
                );
                cases += 1;
            }
        }
        assert_eq!(
            cases,
            NEW_PAGES.len() * (SCALES.len() + CONSTRAINED_WINDOWS.len() + 1),
            "新页面定向覆盖次数应与缩放/压缩窗口配置一致"
        );

        // 查看参数二级窗口（固定 742×537；真实 demo 任务）：0.75 / 2.0 + 150% 基线 + 压缩下限。
        let overlay_geometries = [
            (MIN_WINDOW.0, MIN_WINDOW.1, 0.75),
            (MIN_WINDOW.0, MIN_WINDOW.1, 2.0),
            (
                CONSTRAINED_WINDOWS[1].width,
                CONSTRAINED_WINDOWS[1].height,
                CONSTRAINED_WINDOWS[1].scale,
            ),
            (
                CONSTRAINED_WINDOWS[2].width,
                CONSTRAINED_WINDOWS[2].height,
                CONSTRAINED_WINDOWS[2].scale,
            ),
        ];
        for &(width, height, scale) in &overlay_geometries {
            let session = ProbeSession::new(scale);
            let mut state = probe_state(&format!("newpage-params-window-{width}-{scale}"));
            assert!(state.apply_page_id("queue-view-params"));
            let nodes = session.render_overlay_nodes(&mut state, width, height, |ctx, state| {
                if let Some(mut window) = state.demo_queue_params_window.take() {
                    let task = state.demo_queue_params_task.clone();
                    let _ = crate::pages::queue_view_params::show(
                        ctx,
                        state.theme,
                        &mut window,
                        task.as_ref(),
                    );
                    state.demo_queue_params_window = Some(window);
                }
            });
            for label in ["复制参数总览", "复制实际命令行"] {
                assert!(
                    nodes.iter().any(|node| node.label == label),
                    "查看参数窗口在 {width}×{height}@{scale} 缺少按钮「{label}」：{nodes:#?}"
                );
            }
            assert_overlay_inside_screen("queue-view-params", (width, height), scale, &nodes);
        }

        // 错误引导模态（队列任务失败 / ffmpeg 缺失）：4 按钮齐全，0.75/2.0 与压缩下限不越界。
        let guides = [
            crate::events::ErrorGuide::queue_task_failed(
                Some("1"),
                "测试建议：检查编码参数与输入文件。",
            ),
            crate::events::ErrorGuide::ffmpeg_missing(Some("测试详情：未找到 ffmpeg")),
        ];
        let snooze_labels = ["关闭", "今日不再提示", "本月不再提示", "永久不再提示"];
        for (index, guide) in guides.iter().enumerate() {
            for &(width, height, scale) in &overlay_geometries {
                let session = ProbeSession::new(scale);
                let mut state =
                    probe_state(&format!("newpage-error-guide-{index}-{width}-{scale}"));
                let nodes = session.render_overlay_nodes(&mut state, width, height, |ctx, _| {
                    let _ = crate::widgets::show_error_guide_modal(ctx, guide);
                });
                assert!(
                    !nodes.is_empty(),
                    "错误引导模态在 {width}×{height}@{scale} 未产生 AccessKit 节点"
                );
                for label in snooze_labels {
                    assert!(
                        nodes.iter().any(|node| node.label == label),
                        "错误引导模态在 {width}×{height}@{scale} 缺少按钮「{label}」：{nodes:#?}"
                    );
                }
                assert_overlay_inside_screen("error-guide", (width, height), scale, &nodes);
            }
        }
    }

    /// 缩放截图脚本（0.75/1.25/2.0 × 6 页 × 深浅 = 36 张）契约。
    ///
    /// Unix 上实际执行 `--dry-run` 逐行核对文件名/页面/缩放/主题/窗口；非 Unix 平台用
    /// 脚本源码静态断言同一组页面/缩放/窗口（bash 在 Windows 不保证存在，不静默跳过校验）。
    #[test]
    fn scale_screenshot_matrix_36() {
        let source = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/screenshot-scale-matrix.sh"
        ));
        for needle in [
            "SCALE_TAGS=(dpi75 dpi125 dpi200)",
            "SCALE_VALUES=(0.75 1.25 2.0)",
            "SCALE_WINDOWS=(1600x1000 1600x1000 1920x1080)",
            "PAGE_IDS=(start queue preset-panel/quality settings tools/quality monitor)",
            "THEMES=(dark light)",
        ] {
            assert!(
                source.contains(needle),
                "缩放截图脚本缺少矩阵契约片段：{needle}"
            );
        }
        assert!(
            source.contains("$ROOT/docs"),
            "脚本应拒绝把输出目录指向公开 docs/（不写公开截图）"
        );
        #[cfg(unix)]
        {
            let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../scripts/screenshot-scale-matrix.sh");
            let output = std::process::Command::new("bash")
                .arg(&script)
                .arg("--dry-run")
                .output()
                .unwrap_or_else(|error| panic!("无法执行 {}：{error}", script.display()));
            assert!(
                output.status.success(),
                "脚本 --dry-run 应成功：{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8(output.stdout).expect("--dry-run 输出应为 UTF-8");
            let lines: Vec<&str> = stdout
                .lines()
                .filter(|line| !line.trim().is_empty())
                .collect();
            assert_eq!(lines.len(), 36, "缩放截图矩阵应为 36 张：\n{stdout}");
            let pages = [
                ("start", "start"),
                ("queue", "queue"),
                ("preset-panel/quality", "preset-panel-quality"),
                ("settings", "settings"),
                ("tools/quality", "tools-quality"),
                ("monitor", "monitor"),
            ];
            let scales = [
                ("dpi75", "0.75", "1600x1000"),
                ("dpi125", "1.25", "1600x1000"),
                ("dpi200", "2.0", "1920x1080"),
            ];
            let mut seen = std::collections::BTreeSet::new();
            for line in &lines {
                let fields: Vec<&str> = line.split('\t').collect();
                assert_eq!(fields.len(), 5, "计划行应为 5 字段：{line}");
                let (file, page, scale, theme, window) =
                    (fields[0], fields[1], fields[2], fields[3], fields[4]);
                assert!(seen.insert(file.to_owned()), "文件名重复：{file}");
                let scale_entry = scales
                    .iter()
                    .find(|(_, value, _)| *value == scale)
                    .unwrap_or_else(|| panic!("未知缩放档：{line}"));
                assert_eq!(window, scale_entry.2, "窗口参数不符：{line}");
                let (_, suffix) = pages
                    .iter()
                    .find(|(id, _)| *id == page)
                    .unwrap_or_else(|| panic!("未知页面：{line}"));
                let expected_file = match theme {
                    "dark" => format!("{}-{}.png", scale_entry.0, suffix),
                    "light" => format!("{}-light-{}.png", scale_entry.0, suffix),
                    other => panic!("未知主题：{other}（{line}）"),
                };
                assert_eq!(file, expected_file, "文件命名不符：{line}");
            }
            for (tag, _, _) in scales {
                for theme in ["dark", "light"] {
                    for (_, suffix) in pages {
                        let expected = match theme {
                            "dark" => format!("{tag}-{suffix}.png"),
                            "light" => format!("{tag}-light-{suffix}.png"),
                            _ => unreachable!(),
                        };
                        assert!(seen.contains(&expected), "缺少矩阵项：{expected}");
                    }
                }
            }
        }
    }

    /// 缩放矩阵与压缩窗口矩阵的接口契约。
    ///
    /// - `SCALES` 覆盖 [0.75, 1.0, 1.25, 1.5, 1.75, 2.0]（1.75 仅探针覆盖，不新增截图）；
    /// - `CONSTRAINED_WINDOWS` 覆盖 1080p 最大化/工作区不足时的压缩下限：
    ///   1600×1000@1.25 → 1280×800、1600×1000@1.5 → 1066×667（既有 150% 截图基线）、
    ///   1920×1080@2.0 → 960×540（压缩保证下限）。
    #[test]
    fn layout_probe_scales_and_constrained_windows() {
        assert_eq!(
            SCALES,
            &[0.75, 1.0, 1.25, 1.5, 1.75, 2.0],
            "缩放矩阵必须含 0.75/1.0/1.25/1.5/1.75/2.0"
        );
        let constrained: Vec<(f32, f32, f32)> = CONSTRAINED_WINDOWS
            .iter()
            .map(|window| (window.width, window.height, window.scale))
            .collect();
        assert_eq!(
            constrained,
            vec![
                (1280.0, 800.0, 1.25),
                (1066.0, 667.0, 1.5),
                (960.0, 540.0, 2.0)
            ],
            "压缩窗口矩阵必须含 1280×800@1.25、1066×667@1.5、960×540@2.0"
        );
        assert_eq!(
            PARAM_PAGES.len() * WINDOWS.len() * SCALES.len(),
            450,
            "矩阵 A 规模应为 450 次渲染"
        );
        assert_eq!(
            PARAM_PAGES.len() * CONSTRAINED_WINDOWS.len(),
            45,
            "矩阵 B 规模应为 45 次渲染"
        );
    }

    /// extras 页（默认元数据子页）必须记录到关键控件：JSON 路径输入框 + 「选择…」按钮。
    /// 防止表格行内控件被 pause 后整页“零记录”导致矩阵空断言通过。
    #[test]
    fn extras_records_key_controls_at_min_window() {
        for &scale in SCALES {
            let session = ProbeSession::new(scale);
            let mut state = param_page_state("extras-probe", ParamPage::Extras);
            let records = session.render(&mut state, MIN_WINDOW.0, MIN_WINDOW.1);
            assert_recorded(&records, KIND_TEXT_FIELD, "JSON 路径（元数据");
            assert_recorded(&records, KIND_SECONDARY_BUTTON, "选择…");
            assert_no_horizontal_overflow("extras（元数据关键控件）", MIN_WINDOW, scale, &records);
        }
    }

    /// 回归：预设管理行 B（覆盖保存当前 / 名称框 / 变更名称）在最小窗口下不越界。
    #[test]
    fn preset_manager_row_b_controls_stay_inside_min_window() {
        for &scale in SCALES {
            let session = ProbeSession::new(scale);
            let mut state = param_page_state("manager-row-b", ParamPage::Manager);
            let records = session.render(&mut state, MIN_WINDOW.0, MIN_WINDOW.1);
            // 先证明行 B 三个控件确实渲染了，再断言没有越界（否则空断言没有意义）。
            assert_recorded(&records, KIND_SECONDARY_BUTTON, "覆盖保存当前");
            assert_recorded(&records, KIND_SECONDARY_BUTTON, "变更名称");
            assert_recorded(&records, KIND_TEXT_FIELD, "preset-name");
            assert_no_horizontal_overflow(
                "manager（行 B：覆盖保存当前/预设名称/变更名称）",
                MIN_WINDOW,
                scale,
                &records,
            );
        }
    }

    /// 回归：音频质量两行（参数名 + 常驻值标签 + 质量值输入）在窄窗下不越界。
    #[test]
    fn audio_quality_rows_stay_inside_at_narrow_windows() {
        const NARROW_WINDOWS: &[(f32, f32)] = &[(1184.0, 661.0), (1280.0, 960.0)];
        for &scale in SCALES {
            let session = ProbeSession::new(scale);
            for &(width, height) in NARROW_WINDOWS {
                let mut state = param_page_state("audio-quality", ParamPage::Audio);
                let records = session.render(&mut state, width, height);
                assert_recorded(&records, KIND_EDITABLE_COMBO, "audio-quality-name-1");
                assert_recorded(&records, KIND_EDITABLE_COMBO, "audio-quality-name-2");
                assert_recorded(&records, KIND_TEXT_FIELD, "audio-quality-value-1");
                assert_recorded(&records, KIND_TEXT_FIELD, "audio-quality-value-2");
                assert_no_horizontal_overflow(
                    "audio（质量两行）",
                    (width, height),
                    scale,
                    &records,
                );
            }
        }
    }

    /// 回归：视频质量参数行（质量参数名 → 质量值 → ⓘ）在最小窗口下不越界。
    #[test]
    fn quality_param_row_stays_inside_at_min_window() {
        for &scale in SCALES {
            let session = ProbeSession::new(scale);
            let mut state = param_page_state("quality-param", ParamPage::Quality);
            let records = session.render(&mut state, MIN_WINDOW.0, MIN_WINDOW.1);
            assert_recorded(&records, KIND_EDITABLE_COMBO, "video-quality-param-name");
            assert_recorded(&records, KIND_TEXT_FIELD, "video-quality-value");
            assert_no_horizontal_overflow("quality（质量参数行）", MIN_WINDOW, scale, &records);
        }
    }

    /// 敏感度证明 1：窄视口里放一排不会换行的按钮 → 记录器必须报越界，
    /// 且失败信息包含页面/控件标识/rect/视口（本用例是断言机制的自检，不是回归）。
    #[test]
    fn probe_flags_controls_pushed_out_of_narrow_viewport() {
        let ctx = egui::Context::default();
        let _guard = enable();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(160.0, 200.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.inner_margin(egui::Margin::ZERO))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for index in 0..6 {
                            crate::widgets::secondary_button(ui, &format!("越界按钮{index}"));
                        }
                    });
                });
        });
        output.textures_delta.clear();
        let records = take();
        assert!(!records.is_empty(), "启用记录器后应记录到 secondary_button");
        let violations = horizontal_overflow(&records);
        assert!(
            !violations.is_empty(),
            "160px 视口内 6 个按钮应被判定越界；实际记录：{records:?}"
        );
        assert!(
            violations
                .iter()
                .any(|record| record.label.starts_with("越界按钮")),
            "越界记录应包含按钮文案：{violations:?}"
        );
        let report = overflow_report("synthetic", (160.0, 200.0), 1.0, &violations);
        assert!(
            report.contains("synthetic")
                && report.contains("160×200")
                && report.contains("rect=")
                && report.contains("视口水平="),
            "失败信息应包含页面/尺寸/rect/视口：{report}"
        );
    }

    /// 敏感度证明 2：把真实参数页放进「低于支持下限且小于控件固有宽度」的窄视口后，
    /// 同一套 harness/断言必须能报出越界——证明这类回归会被拦截，
    /// 而不是只在人造 UI 上有效。该尺寸低于 `MIN_INNER_SIZE`，不作为回归基线。
    /// 注：800×661 下质量页/输出页已改为控件内收窄与省略，不再越界（另有矩阵测试
    /// 守住最小窗口不变量）；这里用 420×661 证明探针在真实页面上仍有检出能力。
    #[test]
    fn probe_reports_real_page_overflow_below_min_window_width() {
        let session = ProbeSession::new(1.0);
        let mut state = param_page_state("below-min", ParamPage::Quality);
        let (width, height) = (420.0, 661.0);
        let records = session.render(&mut state, width, height);
        let violations = horizontal_overflow(&records);
        assert!(
            !violations.is_empty(),
            "{width}×{height}（远低于最小窗口 1184，且小于质量页控件固有宽度）下质量页应出现水平越界，\
             否则说明探针/断言已失效"
        );
        let report = overflow_report("quality（低于最小窗口）", (width, height), 1.0, &violations);
        assert!(
            report.contains("quality（低于最小窗口）") && report.contains("rect="),
            "真实页面越界报告应包含页面与控件几何：{report}"
        );
    }

    /// 未启用探针时控件钩子不得产生任何记录（不干扰其他 UI 测试）。
    #[test]
    fn probe_is_opt_in() {
        reset();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            crate::widgets::secondary_button(ui, "未启用");
        });
        output.textures_delta.clear();
        assert!(take().is_empty(), "未调用 enable() 时不应记录任何控件");
    }

    /// 表格内容不记录（任务要求：避免表格/横向滚动列表误报）。
    #[test]
    fn table_cell_controls_are_not_recorded() {
        let ctx = egui::Context::default();
        let _guard = enable();
        let columns = [crate::widgets::TableColumn::remainder("列")];
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            crate::widgets::dyn_table(ui, "probe-table", &columns, 1, 40.0, None, |_index, row| {
                row.col(|ui| {
                    crate::widgets::secondary_button(ui, "表内按钮");
                });
            });
        });
        output.textures_delta.clear();
        let records = take();
        assert!(
            records
                .iter()
                .all(|record| !record.label.contains("表内按钮")),
            "表格行内控件不应被记录（会与横向滚动混淆）：{records:?}"
        );
    }
}
