//! 窗口缩放协调器。
//!
//! 目标：UI 缩放变化时保持**逻辑工作区**（客户区 egui 点 1184×661）。
//!
//! - 普通窗口：目标倍率经 `theme.apply` 生效后的下一帧，按新倍率把物理窗口调为
//!   「normal workspace × 新 zoom × native DPI」，物理左上角保持不变（Wayland 无外框位置时
//!   只能尽力而为）；最小内尺寸随新倍率重发 `MinInnerSize(1184×661 逻辑点)`。
//! - 最大化/全屏：不当场改尺寸/最小尺寸；记录挂起目标，还原为普通窗口后一次性套用，
//!   不覆盖 OS 还原的位置。
//! - 启动：窗口在 eframe 创建时 zoom 仍是 1，故 `startup_plan` 让 app 在 `ViewportBuilder`
//!   预乘初始/最小尺寸；首帧由本协调器再发一次校准（含位置恢复与旧压缩布局夹紧）。
//! - 工作区夹紧：优先使用平台工作区（Windows 精确）；其它平台用 `monitor_size` 近似。
//!   能从当前左上角向右/下容纳时保持逻辑工作区；容纳不下但 ≥ 最小逻辑工作区时缩小内尺寸
//!   且不移动窗口；连最小逻辑工作区都放不下时保持最小逻辑工作区并允许窗口超出工作区
//!   （通过 [`WindowScale::take_min_workspace_conflict`] 只提示一次）。
//! - 持久化：只在普通、稳定、非过渡帧通过 [`WindowScale::persistable`] 提供逻辑尺寸与
//!   物理外框位置；最大化/全屏与过渡帧不写。
//! - 截图模式：不预乘、不发窗口命令、不持久化窗口布局，保持既有截图基线。
//!
//! 本模块是纯状态机：不读取全局、不直接发送窗口命令；`app` 负责采集 [`ViewportMetrics`]
//! 并执行 [`ScaleAction`]。

use eframe::egui;

use crate::theme::sanitize_scale;
use crate::ui_layout::WindowLayout;

/// 默认逻辑工作区（客户区，egui 点）：3FUI 主窗口客户区 1184×661。
pub(crate) const DEFAULT_WORKSPACE: egui::Vec2 = egui::vec2(1184.0, 661.0);
/// 最小逻辑工作区（egui 点）：普通窗口缩放不得把逻辑区压到该值以下。
pub(crate) const MIN_WORKSPACE: egui::Vec2 = egui::vec2(1184.0, 661.0);

/// 判定 zoom 是否已生效的容差。
const ZOOM_EPSILON: f32 = 0.001;
/// 判定窗口 resize 是否完成的尺寸容差（egui 点）。
const SIZE_EPSILON: f32 = 2.0;
/// 发出 `ApplyWindow` 后等待平台回报的帧数；超时后按实际尺寸收敛，绝不重复发命令。
const TRANSITION_FRAMES: u8 = 30;
/// 窗口比工作区大时，恢复位置至少保留的标题栏可见宽度（物理像素）。
const MIN_VISIBLE_TITLE_WIDTH: f32 = 160.0;
/// 窗口比工作区大时，恢复位置至少保留的标题栏可见高度（物理像素）。
const MIN_VISIBLE_TITLE_HEIGHT: f32 = 48.0;

/// 主窗口当前状态（平台未知按 `Normal` 处理）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowMode {
    /// 普通窗口。
    Normal,
    /// 最大化（含 `--fullscreen` 启动的无边框最大化）。
    Maximized,
    /// 全屏。
    Fullscreen,
}

/// 一帧内从 egui/eframe 观测到的窗口几何与缩放。
///
/// 所有点值都是当前 `ppp` 下的 egui 点；物理值是屏幕物理像素。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ViewportMetrics {
    /// 客户区尺寸（egui 点）。
    pub inner_points: egui::Vec2,
    /// 外框尺寸（egui 点）；`None` 表示平台未提供（例如 Wayland 无外框矩形），按无装饰处理。
    pub outer_size_points: Option<egui::Vec2>,
    /// 外框左上角物理屏幕坐标；`None` 表示平台未提供（Wayland/未知）。
    pub outer_origin_physical: Option<egui::Vec2>,
    /// 物理像素 / egui 点 = zoom × native DPI。
    pub ppp: f32,
    /// 原生 DPI 缩放（不含 UI zoom）。
    pub native_ppp: f32,
    /// 当前生效的 UI zoom（`ctx.zoom_factor()`）。
    pub zoom: f32,
    /// 窗口当前模式。
    pub mode: WindowMode,
    /// 当前显示器尺寸（egui 点）；平台未提供时为 `None`。
    pub monitor_points: Option<egui::Vec2>,
    /// 当前窗口所在显示器的工作区（物理像素，屏幕坐标）；仅 Windows 等精确平台提供。
    pub work_area_physical: Option<egui::Rect>,
}

/// 启动计划：`ViewportBuilder` 预乘尺寸与初始缩放。
///
/// 窗口在 eframe creator 设置 zoom 之前创建，故初始/最小尺寸必须以启动缩放预乘，
/// 这样 creator 设置 zoom 后首帧逻辑工作区/最小尺寸仍为 1184×661。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct StartupPlan {
    /// 启动 UI 缩放（已 `sanitize_scale`）。
    pub scale: f32,
    /// 逻辑工作区候选（旧压缩布局夹到最小逻辑工作区；无效布局回退默认）。
    pub initial_inner_points: egui::Vec2,
    /// 逻辑最小工作区。
    pub initial_min_points: egui::Vec2,
    /// 截图模式：不预乘、不接管窗口尺寸（保持既有截图基线）。
    screenshot: bool,
}

impl StartupPlan {
    /// 交给 `ViewportBuilder::with_inner_size` 的尺寸（winit 逻辑点，已按启动缩放预乘）。
    ///
    /// 截图模式返回未预乘的逻辑工作区；app 截图模式实际使用 `FFMPEGFREEUI_RS_SCREENSHOT_SIZE`
    /// 原语义，不采用本值。
    #[must_use]
    pub(crate) fn builder_inner_size(&self) -> egui::Vec2 {
        self.initial_inner_points * self.premultiply_scale()
    }

    /// 交给 `ViewportBuilder::with_min_inner_size` 的最小尺寸（winit 逻辑点，已预乘）。
    #[must_use]
    pub(crate) fn builder_min_size(&self) -> egui::Vec2 {
        self.initial_min_points * self.premultiply_scale()
    }

    fn premultiply_scale(&self) -> f32 {
        if self.screenshot { 1.0 } else { self.scale }
    }
}

/// 设置提交时的缩放请求（保留当前 normal workspace，只更新目标 zoom）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ScaleRequest {
    /// 当前普通窗口逻辑工作区（请求时保持不变）。
    pub workspace: egui::Vec2,
    /// 目标 UI zoom（已 `sanitize_scale` 前）。
    pub target_zoom: f32,
}

/// 每帧协调结果；由 app 转成 egui 窗口命令。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum ScaleAction {
    /// 本帧不发送窗口命令。
    None,
    /// 依次发送 `InnerSize(inner_points)`、`MinInnerSize(min_points)`；
    /// `outer_origin_physical` 为 `Some` 时再发送补偿后的 `OuterPosition`。
    ApplyWindow {
        /// 目标客户区尺寸（egui 点，在当前 zoom 生效后的帧使用）。
        inner_points: egui::Vec2,
        /// 最小客户区尺寸（逻辑点 1184×661）。
        min_points: egui::Vec2,
        /// 需保持/恢复的外框左上角物理坐标；还原帧为 `None`（交给 OS）。
        outer_origin_physical: Option<egui::Vec2>,
    },
}

/// 发出 resize 后等待平台回报的过渡状态。
#[derive(Clone, Copy, Debug)]
struct Transition {
    expected: egui::Vec2,
    zoom: f32,
    frames_left: u8,
}

/// 窗口缩放协调器（纯状态机）。
#[derive(Debug)]
pub(crate) struct WindowScale {
    /// 最近一次普通、稳定状态的逻辑工作区（缩放变化时的唯一目标来源）。
    normal_workspace: egui::Vec2,
    /// 目标 UI zoom。
    target_zoom: f32,
    /// 截图模式：不参与窗口缩放/持久化。
    screenshot: bool,
    /// 最近一次已把布局套用到窗口的 zoom。
    applied_zoom: Option<f32>,
    /// 是否需要在 zoom 生效后的普通帧发送一次 `ApplyWindow`。
    needs_apply: bool,
    /// 首帧启动校准是否尚未执行。
    startup_pending: bool,
    /// 启动时保存的布局（仅用于恢复位置；首帧后清空）。
    startup_layout: Option<WindowLayout>,
    /// 上一帧处于最大化/全屏；还原到普通窗口后需发一次 `ApplyWindow`（不覆盖位置）。
    was_non_normal: bool,
    /// 当前处于最大化/全屏：等待还原再套用挂起目标（不忙等重绘）。
    deferred: bool,
    /// 进行中的 resize 过渡。
    transition: Option<Transition>,
    /// 工作区不足以容纳最小逻辑工作区：待 app 取走并记录一次诊断。
    min_conflict_pending: bool,
}

impl WindowScale {
    /// 启动计划（关联入口，等价于模块级 [`startup_plan`]）。
    #[must_use]
    pub(crate) fn startup_plan(
        layout: Option<WindowLayout>,
        saved_scale: f32,
        screenshot: bool,
    ) -> StartupPlan {
        startup_plan(layout, saved_scale, screenshot)
    }

    /// 创建协调器。
    ///
    /// `layout` 为启动时读取的 `ui-layout.json`（旧压缩尺寸会夹到最小逻辑工作区）；
    /// `saved_scale` 为设置中的 UI 缩放；`screenshot` 为截图模式。
    #[must_use]
    pub(crate) fn new(layout: Option<WindowLayout>, saved_scale: f32, screenshot: bool) -> Self {
        Self {
            normal_workspace: startup_workspace(layout),
            target_zoom: sanitize_scale(saved_scale),
            screenshot,
            applied_zoom: None,
            needs_apply: !screenshot,
            startup_pending: !screenshot,
            startup_layout: if screenshot { None } else { layout },
            was_non_normal: false,
            deferred: false,
            transition: None,
            min_conflict_pending: false,
        }
    }

    /// 当前普通窗口逻辑工作区（egui 点）。
    #[must_use]
    pub(crate) fn normal_workspace(&self) -> egui::Vec2 {
        self.normal_workspace
    }

    /// 缩放设置提交时调用：保留当前 normal workspace，记录新的目标 zoom。
    ///
    /// `request.workspace` 是调用方读取的 [`Self::normal_workspace`]；这里只接受有效的工作区，
    /// 目标 zoom 变化后等待其在下一 pass 生效，再统一发一次窗口命令。
    pub(crate) fn request_scale(&mut self, request: ScaleRequest) {
        if request.workspace.x.is_finite()
            && request.workspace.y.is_finite()
            && request.workspace.x >= MIN_WORKSPACE.x
            && request.workspace.y >= MIN_WORKSPACE.y
        {
            self.normal_workspace = request.workspace;
        }
        self.request_zoom(request.target_zoom);
    }

    /// 记录目标 zoom 变更（不立即发命令）。
    ///
    /// 无论目标是否与上次相同，都把本次调用视为一次显式缩放请求（设置提交/漂移纠正）：
    /// 标记待处理并放弃进行中的过渡，等新 zoom 生效后的普通帧统一套用一次窗口命令。
    pub(crate) fn request_zoom(&mut self, target_zoom: f32) {
        self.target_zoom = sanitize_scale(target_zoom);
        self.needs_apply = true;
        self.transition = None;
    }

    /// 每帧在 `app::ui` 开头调用；只有必要时返回窗口命令。
    ///
    /// `target_zoom` 是设置中的目标缩放（`state.scale`）；`screenshot` 为截图模式。
    pub(crate) fn observe(
        &mut self,
        m: ViewportMetrics,
        target_zoom: f32,
        screenshot: bool,
    ) -> ScaleAction {
        if self.screenshot || screenshot {
            return ScaleAction::None;
        }
        // 外部目标缩放也同步进来（app 已通过 request 记录时这里是幂等的）。
        let target = sanitize_scale(target_zoom);
        if (self.target_zoom - target).abs() > ZOOM_EPSILON {
            self.target_zoom = target;
            self.needs_apply = true;
            self.transition = None;
        }
        let ppp = if m.ppp.is_finite() && m.ppp > 0.0 {
            m.ppp
        } else {
            (m.zoom * m.native_ppp).max(0.01)
        };

        // 最大化/全屏：不改尺寸/最小尺寸/位置，也不改写 normal workspace；挂起等到还原。
        if m.mode != WindowMode::Normal {
            self.deferred = true;
            self.was_non_normal = true;
            // 启动即最大化/全屏：位置交给系统，还原后不恢复保存的普通窗口位置。
            self.startup_layout = None;
            self.transition = None;
            return ScaleAction::None;
        }
        self.deferred = false;

        // zoom 尚未生效：等待下一 pass，不用旧 ppp 发 InnerSize。
        if (m.zoom - self.target_zoom).abs() > ZOOM_EPSILON {
            return ScaleAction::None;
        }

        // 从最大化/全屏还原：发一次 InnerSize/MinInnerSize；不覆盖 OS 还原的位置。
        if self.was_non_normal {
            self.was_non_normal = false;
            self.startup_pending = false;
            self.startup_layout = None;
            self.needs_apply = false;
            self.applied_zoom = Some(self.target_zoom);
            let target_workspace = workspace_floor(self.normal_workspace);
            let (inner, conflict) = clamp_workspace(&m, target_workspace, None, ppp);
            self.min_conflict_pending |= conflict;
            self.transition = Some(Transition {
                expected: inner,
                zoom: self.target_zoom,
                frames_left: TRANSITION_FRAMES,
            });
            return ScaleAction::ApplyWindow {
                inner_points: inner,
                min_points: MIN_WORKSPACE,
                outer_origin_physical: None,
            };
        }

        // 稳定普通帧：没有待处理缩放/过渡时，以实际内尺寸作为最新 normal workspace。
        if self.transition.is_none()
            && !self.needs_apply
            && !self.startup_pending
            && self.applied_zoom == Some(self.target_zoom)
        {
            self.calibrate(m.inner_points);
            return ScaleAction::None;
        }

        // 过渡中：等待平台回报；完成或超时后校准，绝不在同一目标上重复发命令。
        if let Some(mut transition) = self.transition {
            let matches = size_close(m.inner_points, transition.expected)
                && (m.zoom - transition.zoom).abs() <= ZOOM_EPSILON;
            if matches {
                self.calibrate(m.inner_points);
                self.transition = None;
                return ScaleAction::None;
            }
            if transition.frames_left > 0 {
                transition.frames_left -= 1;
                self.transition = Some(transition);
                return ScaleAction::None;
            }
            // 平台未按请求完成（或用户中途改尺寸）：收敛到实际尺寸，不死循环。
            self.calibrate(m.inner_points);
            self.transition = None;
            return ScaleAction::None;
        }

        // 启动校准或缩放变化：在新 zoom 已生效的普通帧发一次窗口命令。
        let needs_apply =
            self.needs_apply || self.startup_pending || self.applied_zoom != Some(self.target_zoom);
        if !needs_apply {
            return ScaleAction::None;
        }

        let target_workspace = workspace_floor(self.normal_workspace);
        let chrome = chrome_physical(&m, ppp);
        let saved_origin = if self.startup_pending {
            self.startup_layout
                .map(|layout| saved_origin_physical(&layout, ppp))
                .filter(|origin| origin.x.is_finite() && origin.y.is_finite())
        } else {
            None
        };
        // 启动恢复：先按目标外框把保存位置夹进工作区（至少标题栏可见，能容纳时完整可见），
        // 再按该左上角可用范围夹紧内尺寸；普通缩放只保持当前物理左上角、不夹紧位置。
        let rough_outer = egui::vec2(
            target_workspace.x * ppp + chrome.x,
            target_workspace.y * ppp + chrome.y,
        );
        let saved_origin = saved_origin.map(|origin| clamp_restore_origin(&m, origin, rough_outer));
        let clamp_origin = saved_origin.or(m.outer_origin_physical);
        let (inner, conflict) = clamp_workspace(&m, target_workspace, clamp_origin, ppp);
        self.min_conflict_pending |= conflict;
        let final_outer = egui::vec2(inner.x * ppp + chrome.x, inner.y * ppp + chrome.y);
        let outer_origin_physical = match saved_origin {
            Some(origin) => Some(clamp_restore_origin(&m, origin, final_outer)),
            None => m.outer_origin_physical,
        };

        self.startup_pending = false;
        self.startup_layout = None;
        self.needs_apply = false;
        self.applied_zoom = Some(self.target_zoom);
        self.transition = Some(Transition {
            expected: inner,
            zoom: self.target_zoom,
            frames_left: TRANSITION_FRAMES,
        });
        ScaleAction::ApplyWindow {
            inner_points: inner,
            min_points: MIN_WORKSPACE,
            outer_origin_physical,
        }
    }

    /// 用于 `ui-layout.json`：只在普通、稳定、非过渡/非挂起时返回逻辑工作区与物理位置。
    ///
    /// 位置为 `None`（Wayland/未知）时调用方只更新尺寸、不改写已有 `x/y`。
    #[must_use]
    pub(crate) fn persistable(
        &self,
        m: &ViewportMetrics,
    ) -> Option<(egui::Vec2, Option<egui::Vec2>)> {
        if self.screenshot
            || self.deferred
            || self.was_non_normal
            || m.mode != WindowMode::Normal
            || self.needs_apply
            || self.startup_pending
            || self.transition.is_some()
            || self.applied_zoom != Some(self.target_zoom)
            || (m.zoom - self.target_zoom).abs() > ZOOM_EPSILON
        {
            return None;
        }
        valid_size(self.normal_workspace)
            .then_some((self.normal_workspace, m.outer_origin_physical))
    }

    /// 是否需要尽快重绘（正在进行 resize 过渡或等待 apply）。
    ///
    /// 处于最大化/全屏且只是挂起目标时返回 `false`，避免在最大化期间忙等重绘。
    #[must_use]
    pub(crate) fn is_busy(&self) -> bool {
        if self.screenshot {
            return false;
        }
        if self.transition.is_some() {
            return true;
        }
        if self.deferred {
            return false;
        }
        self.needs_apply
            || self.startup_pending
            || self.was_non_normal
            || self.applied_zoom != Some(self.target_zoom)
    }

    /// 取走「工作区放不下最小逻辑工作区」的待记录标志（只提示一次）。
    pub(crate) fn take_min_workspace_conflict(&mut self) -> bool {
        std::mem::take(&mut self.min_conflict_pending)
    }

    fn calibrate(&mut self, inner: egui::Vec2) {
        if valid_size(inner) {
            self.normal_workspace = inner;
        }
    }
}

/// 启动逻辑工作区：旧压缩值夹到最小逻辑工作区，无效值回退默认。
fn startup_workspace(layout: Option<WindowLayout>) -> egui::Vec2 {
    match layout {
        Some(layout)
            if layout.w.is_finite() && layout.h.is_finite() && layout.w > 0.0 && layout.h > 0.0 =>
        {
            egui::vec2(layout.w.max(MIN_WORKSPACE.x), layout.h.max(MIN_WORKSPACE.y))
        }
        _ => DEFAULT_WORKSPACE,
    }
}

/// 启动计划：预乘初始/最小尺寸、夹紧保存布局、截图模式不预乘。
#[must_use]
pub(crate) fn startup_plan(
    layout: Option<WindowLayout>,
    saved_scale: f32,
    screenshot: bool,
) -> StartupPlan {
    StartupPlan {
        scale: sanitize_scale(saved_scale),
        initial_inner_points: if screenshot {
            DEFAULT_WORKSPACE
        } else {
            startup_workspace(layout)
        },
        initial_min_points: MIN_WORKSPACE,
        screenshot,
    }
}

fn workspace_floor(workspace: egui::Vec2) -> egui::Vec2 {
    egui::vec2(
        workspace.x.max(MIN_WORKSPACE.x),
        workspace.y.max(MIN_WORKSPACE.y),
    )
}

fn valid_size(size: egui::Vec2) -> bool {
    size.x.is_finite() && size.y.is_finite() && size.x >= 1.0 && size.y >= 1.0
}

fn size_close(a: egui::Vec2, b: egui::Vec2) -> bool {
    (a.x - b.x).abs() <= SIZE_EPSILON && (a.y - b.y).abs() <= SIZE_EPSILON
}

/// 已保存位置换算为物理屏幕坐标：新文件直接是物理像素；旧文件是 egui 点（按当前 ppp 解释一次）。
fn saved_origin_physical(layout: &WindowLayout, ppp: f32) -> egui::Vec2 {
    let origin = egui::vec2(layout.x, layout.y);
    if layout.pos_physical {
        origin
    } else {
        origin * ppp
    }
}

/// 外框−内框的物理差（装饰占位）；平台未提供外框时按 0（无边框/未知）。
fn chrome_physical(m: &ViewportMetrics, ppp: f32) -> egui::Vec2 {
    m.outer_size_points
        .map(|outer| (outer - m.inner_points).max(egui::Vec2::ZERO) * ppp)
        .unwrap_or(egui::Vec2::ZERO)
}

/// 工作区参考矩形：Windows 精确 `rcWork`；其它平台用 `monitor_size × ppp` 近似。
fn effective_area(m: &ViewportMetrics, ppp: f32) -> Option<egui::Rect> {
    if let Some(area) = m.work_area_physical
        && area.width().is_finite()
        && area.height().is_finite()
        && area.width() > 0.0
        && area.height() > 0.0
    {
        return Some(area);
    }
    m.monitor_points
        .filter(|monitor| {
            monitor.x.is_finite() && monitor.y.is_finite() && monitor.x > 0.0 && monitor.y > 0.0
        })
        .map(|monitor| egui::Rect::from_min_size(egui::Pos2::ZERO, monitor * ppp))
}

/// 从目标左上角算可用物理宽高：有精确工作区且有位置时用「工作区右下 − 当前位置」，
/// 否则用整块区域尺寸（未知位置/近似显示器）。
fn available_physical(
    m: &ViewportMetrics,
    area: egui::Rect,
    origin_physical: Option<egui::Vec2>,
) -> (f32, f32) {
    if m.work_area_physical.is_some()
        && let Some(origin) = origin_physical
    {
        (
            (area.max.x - origin.x).max(0.0),
            (area.max.y - origin.y).max(0.0),
        )
    } else {
        (area.width().max(0.0), area.height().max(0.0))
    }
}

/// 按工作区/显示器上限夹紧内尺寸；返回 `(内尺寸, 是否放不下最小逻辑工作区)`。
///
/// - 能容纳目标工作区：保持逻辑工作区；
/// - 容纳不下但可容纳最小逻辑工作区：缩小内尺寸（不移动窗口）；
/// - 连最小逻辑工作区都放不下：保持最小逻辑工作区并允许窗口超出工作区（`conflict = true`）。
fn clamp_workspace(
    m: &ViewportMetrics,
    workspace: egui::Vec2,
    origin_physical: Option<egui::Vec2>,
    ppp: f32,
) -> (egui::Vec2, bool) {
    let workspace = workspace_floor(workspace);
    let Some(area) = effective_area(m, ppp) else {
        return (workspace, false);
    };
    let chrome = chrome_physical(m, ppp);
    let (avail_w, avail_h) = available_physical(m, area, origin_physical);
    let target_outer_w = workspace.x * ppp + chrome.x;
    let target_outer_h = workspace.y * ppp + chrome.y;
    if target_outer_w <= avail_w + 0.5 && target_outer_h <= avail_h + 0.5 {
        return (workspace, false);
    }
    let fit_w = ((avail_w - chrome.x) / ppp).max(0.0);
    let fit_h = ((avail_h - chrome.y) / ppp).max(0.0);
    let inner = egui::vec2(
        workspace.x.min(fit_w).max(MIN_WORKSPACE.x),
        workspace.y.min(fit_h).max(MIN_WORKSPACE.y),
    );
    let conflict = fit_w < MIN_WORKSPACE.x || fit_h < MIN_WORKSPACE.y;
    (inner, conflict)
}

/// 启动位置恢复的夹紧（只用于启动恢复；普通缩放不移动位置）：
/// 窗口能完整放入工作区时保持完整可见；放不下时至少保留标题栏可见。
fn clamp_restore_origin(
    m: &ViewportMetrics,
    origin: egui::Vec2,
    outer_size_physical: egui::Vec2,
) -> egui::Vec2 {
    let Some(area) = m.work_area_physical else {
        // 无精确工作区（X11/Wayland/macOS）：不做位置夹紧，避免把多显示器窗口拉回主屏。
        return origin;
    };
    if !(area.width() > 0.0 && area.height() > 0.0) {
        return origin;
    }
    let outer_w = outer_size_physical.x.max(0.0);
    let outer_h = outer_size_physical.y.max(0.0);
    // 逐轴处理：能放下则完整可见；该轴放不下时至少保留标题栏可见长度。
    let visible_w = if outer_w <= area.width() {
        outer_w
    } else {
        outer_w.min(MIN_VISIBLE_TITLE_WIDTH)
    };
    let visible_h = if outer_h <= area.height() {
        outer_h
    } else {
        outer_h.min(MIN_VISIBLE_TITLE_HEIGHT)
    };
    let max_x = (area.max.x - visible_w).max(area.min.x);
    let max_y = (area.max.y - visible_h).max(area.min.y);
    egui::vec2(
        origin.x.clamp(area.min.x, max_x),
        origin.y.clamp(area.min.y, max_y),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: egui::Vec2, expected: egui::Vec2) {
        assert!(
            (actual.x - expected.x).abs() < 0.01 && (actual.y - expected.y).abs() < 0.01,
            "实际 {actual:?}，期望 {expected:?}"
        );
    }

    /// 构造普通窗口 metrics：无工作区/显示器、无外框装饰，外框位置固定。
    fn base_metrics(inner: egui::Vec2, zoom: f32) -> ViewportMetrics {
        ViewportMetrics {
            inner_points: inner,
            outer_size_points: None,
            outer_origin_physical: Some(egui::vec2(0.0, 0.0)),
            ppp: zoom,
            native_ppp: 1.0,
            zoom,
            mode: WindowMode::Normal,
            monitor_points: None,
            work_area_physical: None,
        }
    }

    fn layout(w: f32, h: f32, x: f32, y: f32, pos_physical: bool) -> WindowLayout {
        WindowLayout {
            w,
            h,
            x,
            y,
            pos_physical,
        }
    }

    /// 启动并完成首次校准（两帧：发命令帧 + 过渡完成帧）。
    fn settle_startup(ws: &mut WindowScale, zoom: f32, inner: egui::Vec2, origin: egui::Vec2) {
        let mut m = base_metrics(inner, zoom);
        m.outer_origin_physical = Some(origin);
        let first = ws.observe(m, zoom, false);
        assert!(
            matches!(first, ScaleAction::ApplyWindow { .. }),
            "启动首帧应发出校准命令"
        );
        let second = ws.observe(m, zoom, false);
        assert_eq!(second, ScaleAction::None, "已同步后不应再发命令");
    }

    #[test]
    fn startup_plan_premultiplies_scale_and_min_size() {
        for scale in [0.75, 1.0, 1.25, 1.5, 1.75, 2.0] {
            let plan = startup_plan(None, scale, false);
            assert!((plan.scale - scale).abs() < f32::EPSILON);
            assert_close(plan.initial_inner_points, DEFAULT_WORKSPACE);
            assert_close(plan.initial_min_points, MIN_WORKSPACE);
            // builder 拿到的是预乘后的 winit 逻辑点：creator 设 zoom 后首帧逻辑区仍为 1184×661。
            assert_close(plan.builder_inner_size(), DEFAULT_WORKSPACE * scale);
            assert_close(plan.builder_min_size(), MIN_WORKSPACE * scale);
        }

        // 有保存布局：逻辑工作区沿用保存尺寸，builder 预乘启动缩放。
        let saved = Some(layout(1400.0, 900.0, 10.0, 20.0, false));
        let plan = startup_plan(saved, 1.25, false);
        assert_close(plan.initial_inner_points, egui::vec2(1400.0, 900.0));
        assert_close(plan.builder_inner_size(), egui::vec2(1750.0, 1125.0));
        assert_close(plan.builder_min_size(), egui::vec2(1480.0, 826.25));

        // 旧实现压缩保存的 789×441：夹到最小逻辑工作区，不直接沿用。
        let compressed = Some(layout(789.0, 441.0, 0.0, 0.0, true));
        let plan = startup_plan(compressed, 1.5, false);
        assert_close(plan.initial_inner_points, MIN_WORKSPACE);
        assert_close(plan.builder_inner_size(), MIN_WORKSPACE * 1.5);

        // 无效布局值：回退默认工作区。
        let invalid = Some(layout(f32::NAN, 0.0, 0.0, 0.0, false));
        let plan = startup_plan(invalid, 1.0, false);
        assert_close(plan.initial_inner_points, DEFAULT_WORKSPACE);

        // 截图模式：不预乘（保留 FFMPEGFREEUI_RS_SCREENSHOT_SIZE 原语义）。
        let plan = startup_plan(None, 1.5, true);
        assert!(plan.screenshot);
        assert_close(plan.builder_inner_size(), DEFAULT_WORKSPACE);
        assert_close(plan.builder_min_size(), MIN_WORKSPACE);
    }

    #[test]
    fn observe_waits_for_zoom_to_apply() {
        let mut ws = WindowScale::new(None, 1.0, false);
        let m = base_metrics(DEFAULT_WORKSPACE, 1.0);
        // 启动校准：首帧发一次命令（启动无保存位置时保持当前物理位置）。
        assert_eq!(
            ws.observe(m, 1.0, false),
            ScaleAction::ApplyWindow {
                inner_points: DEFAULT_WORKSPACE,
                min_points: MIN_WORKSPACE,
                outer_origin_physical: Some(egui::vec2(0.0, 0.0)),
            }
        );
        assert_eq!(ws.observe(m, 1.0, false), ScaleAction::None);

        // 提交 1.5 倍：zoom 尚未生效（metrics.zoom 仍 1.0）时绝不发 InnerSize。
        ws.request_scale(ScaleRequest {
            workspace: ws.normal_workspace(),
            target_zoom: 1.5,
        });
        let stale_zoom = base_metrics(egui::vec2(789.0, 441.0), 1.0);
        assert_eq!(ws.observe(stale_zoom, 1.5, false), ScaleAction::None);
        assert!(ws.persistable(&stale_zoom).is_none());
        assert_eq!(ws.normal_workspace(), DEFAULT_WORKSPACE);

        // zoom 生效后的下一帧：窗口物理尺寸仍是旧值 → 新 ppp 下逻辑区 789×441；
        // 按 normal workspace 发 InnerSize/Max(MinInnerSize)，并保持物理左上角。
        let new_zoom = base_metrics(egui::vec2(789.0, 441.0), 1.5);
        assert_eq!(
            ws.observe(new_zoom, 1.5, false),
            ScaleAction::ApplyWindow {
                inner_points: DEFAULT_WORKSPACE,
                min_points: MIN_WORKSPACE,
                outer_origin_physical: Some(egui::vec2(0.0, 0.0)),
            }
        );
        assert!(
            ws.persistable(&new_zoom).is_none(),
            "resize 过渡中不得持久化"
        );

        // 平台完成 resize：过渡结束并校准，普通稳定帧可持久化。
        let done = base_metrics(DEFAULT_WORKSPACE, 1.5);
        assert_eq!(ws.observe(done, 1.5, false), ScaleAction::None);
        assert_eq!(ws.normal_workspace(), DEFAULT_WORKSPACE);
        assert!(ws.persistable(&done).is_some());
        assert!(!ws.is_busy());

        // 连续两次缩放请求合并到最新目标；中间 zoom 帧不提前 resize。
        ws.request_scale(ScaleRequest {
            workspace: ws.normal_workspace(),
            target_zoom: 1.25,
        });
        ws.request_scale(ScaleRequest {
            workspace: ws.normal_workspace(),
            target_zoom: 2.0,
        });
        let intermediate = base_metrics(egui::vec2(947.2, 528.8), 1.25);
        assert_eq!(ws.observe(intermediate, 2.0, false), ScaleAction::None);
        let final_zoom = base_metrics(egui::vec2(592.0, 330.5), 2.0);
        let action = ws.observe(final_zoom, 2.0, false);
        assert!(matches!(
            action,
            ScaleAction::ApplyWindow { inner_points, .. } if size_close(inner_points, DEFAULT_WORKSPACE)
        ));

        // 模拟平台拒绝 resize（始终保持 592×330.5）：超时后收敛到实际尺寸，不重复发命令。
        let mut extra_commands = 0_u32;
        for _ in 0..(usize::from(TRANSITION_FRAMES) + 5) {
            if matches!(
                ws.observe(final_zoom, 2.0, false),
                ScaleAction::ApplyWindow { .. }
            ) {
                extra_commands += 1;
            }
        }
        assert_eq!(extra_commands, 0, "平台拒绝 resize 时不得死循环重发命令");
        assert_close(ws.normal_workspace(), egui::vec2(592.0, 330.5));
        assert!(ws.persistable(&final_zoom).is_some());
        assert!(!ws.is_busy());
    }

    #[test]
    fn maximized_and_fullscreen_defer_resize_until_restore() {
        let mut ws = WindowScale::new(None, 1.0, false);
        settle_startup(&mut ws, 1.0, DEFAULT_WORKSPACE, egui::vec2(0.0, 0.0));

        // 普通窗口提交 1.5 倍后进入最大化/全屏：不当场发 InnerSize/MinInnerSize，不持久化。
        ws.request_scale(ScaleRequest {
            workspace: ws.normal_workspace(),
            target_zoom: 1.5,
        });
        for mode in [WindowMode::Maximized, WindowMode::Fullscreen] {
            let mut m = base_metrics(egui::vec2(1920.0, 1040.0), 1.5);
            m.mode = mode;
            m.outer_size_points = Some(egui::vec2(1920.0, 1040.0));
            assert_eq!(ws.observe(m, 1.5, false), ScaleAction::None);
            assert!(ws.persistable(&m).is_none(), "{mode:?} 不写普通布局");
            assert_eq!(ws.normal_workspace(), DEFAULT_WORKSPACE);
            assert!(!ws.is_busy(), "最大化挂起期间不应忙等重绘");
            // 持续处于最大化：仍不发命令、不覆盖 normal workspace。
            assert_eq!(ws.observe(m, 1.5, false), ScaleAction::None);
            assert_eq!(ws.normal_workspace(), DEFAULT_WORKSPACE);
        }

        // 还原为普通窗口：发一次 InnerSize(normal workspace)/MinInnerSize，不覆盖位置（None）。
        let restored = base_metrics(egui::vec2(789.0, 441.0), 1.5);
        assert_eq!(
            ws.observe(restored, 1.5, false),
            ScaleAction::ApplyWindow {
                inner_points: DEFAULT_WORKSPACE,
                min_points: MIN_WORKSPACE,
                outer_origin_physical: None,
            }
        );
        let done = base_metrics(DEFAULT_WORKSPACE, 1.5);
        assert_eq!(ws.observe(done, 1.5, false), ScaleAction::None);
        assert!(ws.persistable(&done).is_some());

        // 无挂起缩放时从最大化还原：仍补发一次最小尺寸/普通工作区校准。
        ws.request_scale(ScaleRequest {
            workspace: ws.normal_workspace(),
            target_zoom: 1.5,
        });
        let maxed = {
            let mut m = base_metrics(egui::vec2(1920.0, 1040.0), 1.5);
            m.mode = WindowMode::Maximized;
            m
        };
        assert_eq!(ws.observe(maxed, 1.5, false), ScaleAction::None);
        assert_eq!(
            ws.observe(base_metrics(DEFAULT_WORKSPACE, 1.5), 1.5, false),
            ScaleAction::ApplyWindow {
                inner_points: DEFAULT_WORKSPACE,
                min_points: MIN_WORKSPACE,
                outer_origin_physical: None,
            }
        );

        // 启动即最大化：不当场套用普通尺寸；normal workspace 保持默认，还原后套用。
        let mut ws = WindowScale::new(None, 1.5, false);
        let mut maxed = base_metrics(egui::vec2(1920.0, 1040.0), 1.5);
        maxed.mode = WindowMode::Maximized;
        assert_eq!(ws.observe(maxed, 1.5, false), ScaleAction::None);
        assert!(ws.persistable(&maxed).is_none());
        assert_eq!(ws.normal_workspace(), DEFAULT_WORKSPACE);
        assert_eq!(
            ws.observe(base_metrics(egui::vec2(1400.0, 800.0), 1.5), 1.5, false),
            ScaleAction::ApplyWindow {
                inner_points: DEFAULT_WORKSPACE,
                min_points: MIN_WORKSPACE,
                outer_origin_physical: None,
            }
        );
    }

    #[test]
    fn workspace_clamp_keeps_position() {
        // 能容纳：保持逻辑工作区（1184×661），位置不变。
        let mut ws = WindowScale::new(None, 1.0, false);
        settle_startup(&mut ws, 1.0, DEFAULT_WORKSPACE, egui::vec2(0.0, 0.0));
        ws.request_scale(ScaleRequest {
            workspace: ws.normal_workspace(),
            target_zoom: 1.25,
        });
        let mut m = base_metrics(egui::vec2(947.2, 528.8), 1.25);
        m.work_area_physical = Some(egui::Rect::from_min_max(
            egui::pos2(0.0, 0.0),
            egui::pos2(1920.0, 1040.0),
        ));
        let action = ws.observe(m, 1.25, false);
        assert_eq!(
            action,
            ScaleAction::ApplyWindow {
                inner_points: DEFAULT_WORKSPACE,
                min_points: MIN_WORKSPACE,
                outer_origin_physical: Some(egui::vec2(0.0, 0.0)),
            }
        );
        assert!(!ws.take_min_workspace_conflict());
        assert!(!ws.take_min_workspace_conflict(), "冲突提示只取走一次");

        // 不能容纳 1400×900 但可容纳最小逻辑：从当前左上角向右/下夹紧内尺寸，位置不变。
        let mut ws = WindowScale::new(Some(layout(1400.0, 900.0, 50.0, 20.0, true)), 1.0, false);
        settle_startup(
            &mut ws,
            1.0,
            egui::vec2(1400.0, 900.0),
            egui::vec2(50.0, 20.0),
        );
        ws.request_scale(ScaleRequest {
            workspace: ws.normal_workspace(),
            target_zoom: 1.5,
        });
        let mut m = base_metrics(egui::vec2(933.3, 600.0), 1.5);
        m.outer_origin_physical = Some(egui::vec2(50.0, 20.0));
        m.work_area_physical = Some(egui::Rect::from_min_max(
            egui::pos2(0.0, 0.0),
            egui::pos2(1920.0, 1040.0),
        ));
        let action = ws.observe(m, 1.5, false);
        let ScaleAction::ApplyWindow {
            inner_points,
            outer_origin_physical,
            ..
        } = action
        else {
            panic!("应收紧内尺寸");
        };
        // 可用范围：宽 1920−50=1870、高 1040−20=1020；物理内尺寸 1870×1020 / 1.5。
        assert_close(inner_points, egui::vec2(1870.0 / 1.5, 1020.0 / 1.5));
        assert!(inner_points.x >= MIN_WORKSPACE.x && inner_points.y >= MIN_WORKSPACE.y);
        assert_close(
            outer_origin_physical.expect("保持位置"),
            egui::vec2(50.0, 20.0),
        );
        assert!(!ws.take_min_workspace_conflict());

        // 三种合成工作区：2560×1440 能容纳；1920×1040 夹紧但 ≥ 最小；1366×728 放不下最小。
        for (area, workspace, expected, conflict) in [
            (
                egui::vec2(2560.0, 1440.0),
                DEFAULT_WORKSPACE,
                DEFAULT_WORKSPACE,
                false,
            ),
            (
                egui::vec2(1920.0, 1040.0),
                egui::vec2(1400.0, 900.0),
                egui::vec2(1920.0 / 1.5, 1040.0 / 1.5),
                false,
            ),
            (
                egui::vec2(1366.0, 728.0),
                DEFAULT_WORKSPACE,
                MIN_WORKSPACE,
                true,
            ),
        ] {
            let mut ws = WindowScale::new(
                Some(layout(workspace.x, workspace.y, 0.0, 0.0, true)),
                1.0,
                false,
            );
            settle_startup(&mut ws, 1.0, workspace, egui::vec2(0.0, 0.0));
            ws.request_scale(ScaleRequest {
                workspace: ws.normal_workspace(),
                target_zoom: 1.5,
            });
            let mut m = base_metrics(egui::vec2(789.0, 441.0), 1.5);
            m.work_area_physical = Some(egui::Rect::from_min_max(
                egui::pos2(0.0, 0.0),
                egui::pos2(area.x, area.y),
            ));
            let ScaleAction::ApplyWindow {
                inner_points,
                outer_origin_physical,
                ..
            } = ws.observe(m, 1.5, false)
            else {
                panic!("缩放后应发窗口命令");
            };
            assert_close(inner_points, expected);
            assert!(inner_points.x >= MIN_WORKSPACE.x && inner_points.y >= MIN_WORKSPACE.y);
            assert_close(
                outer_origin_physical.expect("位置不变"),
                egui::vec2(0.0, 0.0),
            );
            assert_eq!(ws.take_min_workspace_conflict(), conflict);
        }

        // 装饰占位（外框−内框）计入物理上限：高度超出时按可用高度夹紧，不低于最小逻辑。
        let mut ws = WindowScale::new(Some(layout(1400.0, 900.0, 0.0, 0.0, true)), 1.0, false);
        settle_startup(
            &mut ws,
            1.0,
            egui::vec2(1400.0, 900.0),
            egui::vec2(0.0, 0.0),
        );
        ws.request_scale(ScaleRequest {
            workspace: ws.normal_workspace(),
            target_zoom: 1.5,
        });
        let mut m = base_metrics(egui::vec2(789.0, 441.0), 1.5);
        m.inner_points = egui::vec2(789.0, 441.0);
        m.outer_size_points = Some(egui::vec2(789.0 + 20.0, 441.0 + 42.0));
        m.work_area_physical = Some(egui::Rect::from_min_max(
            egui::pos2(0.0, 0.0),
            egui::pos2(2400.0, 1300.0),
        ));
        let ScaleAction::ApplyWindow { inner_points, .. } = ws.observe(m, 1.5, false) else {
            panic!("带装饰的缩放应收缩");
        };
        // chrome 物理高 = 42×1.5 = 63；可用高 1300 => (1300−63)/1.5 ≈ 824.67 ≥ 661。
        // 宽度目标 1400×1.5+30 = 2130 ≤ 2400，无需收缩。
        assert_close(
            inner_points,
            egui::vec2(1400.0, (1300.0 - 42.0 * 1.5) / 1.5),
        );
        assert!(!ws.take_min_workspace_conflict());
    }

    #[test]
    fn persistable_skips_maximized_and_transition() {
        let mut ws = WindowScale::new(None, 1.0, false);
        let m = base_metrics(DEFAULT_WORKSPACE, 1.0);
        assert!(ws.persistable(&m).is_none(), "启动校准前不得持久化");
        assert_eq!(
            ws.observe(m, 1.0, false),
            ScaleAction::ApplyWindow {
                inner_points: DEFAULT_WORKSPACE,
                min_points: MIN_WORKSPACE,
                outer_origin_physical: Some(egui::vec2(0.0, 0.0)),
            }
        );
        assert!(ws.persistable(&m).is_none(), "启动过渡中不得持久化");
        assert_eq!(ws.observe(m, 1.0, false), ScaleAction::None);
        assert_eq!(
            ws.persistable(&m),
            Some((DEFAULT_WORKSPACE, Some(egui::vec2(0.0, 0.0))))
        );

        // 用户手动 resize 稳定后覆盖 normal workspace；新尺寸可持久化。
        let resized = base_metrics(egui::vec2(1300.0, 700.0), 1.0);
        assert_eq!(ws.observe(resized, 1.0, false), ScaleAction::None);
        assert_eq!(
            ws.persistable(&resized),
            Some((egui::vec2(1300.0, 700.0), Some(egui::vec2(0.0, 0.0))))
        );

        // 最大化：不持久化，且不改写 normal workspace。
        let mut maxed = base_metrics(egui::vec2(1920.0, 1040.0), 1.0);
        maxed.mode = WindowMode::Maximized;
        assert!(ws.persistable(&maxed).is_none());
        assert_eq!(ws.observe(maxed, 1.0, false), ScaleAction::None);
        assert!(ws.persistable(&maxed).is_none());
        assert_eq!(ws.normal_workspace(), egui::vec2(1300.0, 700.0));

        // 还原：过渡帧不持久化；完成后恢复持久化（逻辑工作区保持最大化前的普通值）。
        let restored = base_metrics(egui::vec2(1300.0, 700.0), 1.0);
        assert!(matches!(
            ws.observe(restored, 1.0, false),
            ScaleAction::ApplyWindow { .. }
        ));
        assert!(ws.persistable(&restored).is_none());
        assert_eq!(ws.observe(restored, 1.0, false), ScaleAction::None);
        assert_eq!(
            ws.persistable(&restored),
            Some((egui::vec2(1300.0, 700.0), Some(egui::vec2(0.0, 0.0))))
        );

        // Wayland/未知外框位置：只持久化尺寸，位置为 None（调用方不改写 x/y）。
        let mut wayland = base_metrics(egui::vec2(1300.0, 700.0), 1.0);
        wayland.outer_origin_physical = None;
        assert_eq!(
            ws.persistable(&wayland),
            Some((egui::vec2(1300.0, 700.0), None))
        );

        // 缩放等待/过渡期间不持久化。
        ws.request_scale(ScaleRequest {
            workspace: ws.normal_workspace(),
            target_zoom: 1.25,
        });
        let stale = base_metrics(egui::vec2(1300.0, 700.0), 1.0);
        assert!(ws.persistable(&stale).is_none());
        let zoomed = base_metrics(egui::vec2(1040.0, 560.0), 1.25);
        assert!(ws.persistable(&zoomed).is_none());
        assert!(matches!(
            ws.observe(zoomed, 1.25, false),
            ScaleAction::ApplyWindow { .. }
        ));
        assert!(ws.persistable(&zoomed).is_none());

        // 截图模式：不参与窗口缩放与持久化。
        let mut shot = WindowScale::new(None, 1.5, true);
        let m = base_metrics(DEFAULT_WORKSPACE, 1.5);
        assert_eq!(shot.observe(m, 1.5, true), ScaleAction::None);
        assert!(shot.persistable(&m).is_none());
        assert!(!shot.is_busy());
    }

    #[test]
    fn restore_position_units_and_work_area_clamp() {
        // 旧文件（无物理标记）：按当前 ppp 把 egui 点位置换算为物理坐标一次。
        let mut ws = WindowScale::new(Some(layout(1184.0, 661.0, 100.0, 50.0, false)), 1.5, false);
        let m = base_metrics(egui::vec2(1184.0, 661.0), 1.5);
        let ScaleAction::ApplyWindow {
            outer_origin_physical,
            ..
        } = ws.observe(m, 1.5, false)
        else {
            panic!("启动应恢复位置");
        };
        assert_close(
            outer_origin_physical.expect("旧逻辑点换算"),
            egui::vec2(150.0, 75.0),
        );

        // 新文件（物理标记）：直接按物理像素恢复，不随 ppp 漂移。
        let mut ws = WindowScale::new(Some(layout(1184.0, 661.0, 200.0, 100.0, true)), 1.5, false);
        let ScaleAction::ApplyWindow {
            outer_origin_physical,
            ..
        } = ws.observe(base_metrics(egui::vec2(1184.0, 661.0), 1.5), 1.5, false)
        else {
            panic!("启动应恢复位置");
        };
        assert_close(
            outer_origin_physical.expect("物理位置"),
            egui::vec2(200.0, 100.0),
        );

        // 工作区夹紧只发生在启动恢复：完全在屏幕外 → 夹到工作区内完整可见（可容纳时）。
        for (saved, expected) in [
            (egui::vec2(5000.0, 5000.0), egui::vec2(736.0, 379.0)),
            (egui::vec2(-5000.0, -5000.0), egui::vec2(0.0, 0.0)),
            (egui::vec2(100.0, 100.0), egui::vec2(100.0, 100.0)),
        ] {
            let mut ws = WindowScale::new(
                Some(layout(1184.0, 661.0, saved.x, saved.y, true)),
                1.0,
                false,
            );
            let mut m = base_metrics(egui::vec2(1184.0, 661.0), 1.0);
            m.work_area_physical = Some(egui::Rect::from_min_max(
                egui::pos2(0.0, 0.0),
                egui::pos2(1920.0, 1040.0),
            ));
            let ScaleAction::ApplyWindow {
                inner_points,
                outer_origin_physical,
                ..
            } = ws.observe(m, 1.0, false)
            else {
                panic!("启动应恢复位置");
            };
            assert_close(inner_points, DEFAULT_WORKSPACE);
            assert_close(outer_origin_physical.expect("恢复位置"), expected);
            assert!(!ws.take_min_workspace_conflict());
        }

        // 普通缩放过程不夹紧位置：只保持当前物理左上角（即使靠近工作区边缘）。
        let mut ws = WindowScale::new(None, 1.0, false);
        settle_startup(&mut ws, 1.0, DEFAULT_WORKSPACE, egui::vec2(1800.0, 900.0));
        ws.request_scale(ScaleRequest {
            workspace: ws.normal_workspace(),
            target_zoom: 1.5,
        });
        let mut m = base_metrics(egui::vec2(789.0, 441.0), 1.5);
        m.outer_origin_physical = Some(egui::vec2(1800.0, 900.0));
        m.work_area_physical = Some(egui::Rect::from_min_max(
            egui::pos2(0.0, 0.0),
            egui::pos2(1920.0, 1040.0),
        ));
        let ScaleAction::ApplyWindow {
            inner_points,
            outer_origin_physical,
            ..
        } = ws.observe(m, 1.5, false)
        else {
            panic!("缩放应发命令");
        };
        // 位置保持 1800,900（不拉回工作区）；可用范围只剩 120×140 物理，保持最小逻辑工作区并记录冲突。
        assert_close(
            outer_origin_physical.expect("保持位置"),
            egui::vec2(1800.0, 900.0),
        );
        assert_close(inner_points, MIN_WORKSPACE);
        assert!(ws.take_min_workspace_conflict());

        // 平台未提供外框位置（Wayland）：位置为 None，不发送 OuterPosition。
        let mut ws = WindowScale::new(None, 1.0, false);
        let mut m = base_metrics(egui::vec2(789.0, 441.0), 1.0);
        m.outer_origin_physical = None;
        let ScaleAction::ApplyWindow {
            outer_origin_physical,
            ..
        } = ws.observe(m, 1.0, false)
        else {
            panic!("启动应发命令");
        };
        assert_eq!(outer_origin_physical, None);

        // 最小逻辑工作区（200% 下 2368×1322 物理）大于工作区：保持最小逻辑并允许超出，
        // 恢复位置至少保留标题栏可见（160×48 物理）。
        let mut ws = WindowScale::new(
            Some(layout(1184.0, 661.0, 5000.0, 5000.0, true)),
            2.0,
            false,
        );
        let mut m = base_metrics(egui::vec2(1184.0, 661.0), 2.0);
        m.work_area_physical = Some(egui::Rect::from_min_max(
            egui::pos2(0.0, 0.0),
            egui::pos2(1920.0, 1040.0),
        ));
        let ScaleAction::ApplyWindow {
            inner_points,
            outer_origin_physical,
            ..
        } = ws.observe(m, 2.0, false)
        else {
            panic!("200% 启动应发命令");
        };
        assert_close(inner_points, MIN_WORKSPACE);
        assert_close(
            outer_origin_physical.expect("标题栏可见"),
            egui::vec2(1920.0 - 160.0, 1040.0 - 48.0),
        );
        assert!(ws.take_min_workspace_conflict());
    }

    #[test]
    fn compressed_saved_workspace_is_clamped_on_startup() {
        // 旧实现保存的 789×441 在新缩放 1.5 下启动：normal workspace 夹到 1184×661，
        // 首帧按新倍率套用并保持物理位置。
        let mut ws = WindowScale::new(Some(layout(789.0, 441.0, 100.0, 100.0, true)), 1.5, false);
        assert_close(ws.normal_workspace(), MIN_WORKSPACE);
        let m = base_metrics(egui::vec2(789.0, 441.0), 1.5);
        assert_eq!(
            ws.observe(m, 1.5, false),
            ScaleAction::ApplyWindow {
                inner_points: MIN_WORKSPACE,
                min_points: MIN_WORKSPACE,
                outer_origin_physical: Some(egui::vec2(100.0, 100.0)),
            }
        );
        assert!(ws.persistable(&m).is_none());
        let mut done = base_metrics(MIN_WORKSPACE, 1.5);
        done.outer_origin_physical = Some(egui::vec2(100.0, 100.0));
        assert_eq!(ws.observe(done, 1.5, false), ScaleAction::None);
        assert_eq!(
            ws.persistable(&done),
            Some((MIN_WORKSPACE, Some(egui::vec2(100.0, 100.0))))
        );
    }
}
