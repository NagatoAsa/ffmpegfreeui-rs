//! 滚轮策略与目标登记共享入口。
//!
//! 这是全站唯一的滚轮策略入口：页面/组件不得自行做行数换算或封装通用滚动行为。
//!
//! ## 严格原版策略
//!
//! - `Page` 目标（页面/面板/设置/参数/工具/弹窗页面滚动区）：每格固定
//!   **40 设备像素**，即 `40 / pixels_per_point` 逻辑点；不读取系统“每次滚动行数”，
//!   系统 `Disabled(0)`、负值、正值都不改变/不移除页面滚动；`Point` 事件原样保留。
//!   其 `hover_line_height` 仍提供主题表单行高 42，供质量值 Point→notch 折算使用
//!   （不用于 Page 滚动换算）。
//! - `Text` / `Rows`（文本、日志、列表、表格、文本框、下拉以及未登记弹层回退）：
//!   遵循系统设置 —— `Unknown` 原样交还 egui 默认；`Disabled(0)` 移除无修饰纯垂直
//!   滚轮；负值（按页）按目标视口高翻页；正值按 `N × 目标行高` 滚动；`Point` 原样。
//! - 含修饰键（Ctrl/Command/Shift/Alt）或带横向分量的滚轮事件一律不改写、不删除。
//!
//! ## 帧流程
//!
//! 1. 每帧 `raw_input_hook` 调用 [`process_raw_input`]：先快照本帧全部原始滚轮事件
//!    （供 [`take_hover_notches`] 在任意策略下读取），再把上一 UI 帧登记的
//!    目标表提升为当前命中表，最后按命中目标/策略改写或删除事件。
//! 2. UI 帧内滚动区用 [`record_scroll_target`] / [`record_scroll_target_rect`] 登记
//!    本帧目标（下一帧生效）；`record_scroll_target*` 不触发布局或重绘。
//! 3. 数值编辑控件用 [`take_hover_notches`] 读取原始 notch 并抑制对应 egui 滚动
//!    （`smooth_scroll_delta`，含后续平滑尾帧——调用方须在悬停有效的每一帧调用）；
//!    若某帧跳过调用（悬停丢失/文本非整数），下一帧累计前自动丢弃陈旧余量，
//!    也可用 [`clear_hover_notches`] 立即清空。

use std::hash::{Hash, Hasher};

use eframe::egui;
use ffmpegfreeui_rs_platform::input::WheelScrollLines;

/// `Page` 目标每格固定滚动的设备像素数（严格原版 `ModernPanel` 语义）。
pub const PAGE_SCROLL_DEVICE_PIXELS: f32 = 40.0;

/// 质量值 Point→notch 折算的容差（与既有实现一致的 ±0.002 步）。
const NOTCH_EPSILON: f32 = 0.002;

/// 滚动目标类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    /// 页面/面板/设置/参数/工具/弹窗页面滚动区：固定 40 设备像素/格，不读系统设置。
    Page,
    /// 文本、日志、总览、查看参数、文本框等：遵循系统设置，使用文本行高。
    Text,
    /// 列表、表格、下拉等：遵循系统设置，使用行/表格行高。
    Rows,
}

/// 登记并命中到的一个滚动目标。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HoverTarget {
    /// 目标类型。
    pub kind: TargetKind,
    /// 滚动区可见内区（egui 逻辑点坐标，与 `ui.layer_id()` 同一坐标系）。
    pub rect: egui::Rect,
    /// 手势行高：`Page` 恒为主题表单行高（42）；`Text`/`Rows` 为实际行高。
    pub line_height: f32,
    /// 目标视口高（逻辑点）；`Page` 滚动不使用，`Text`/`Rows` 按页滚动使用。
    pub page_height: f32,
    /// 目标所在 egui 层。
    pub layer_id: egui::LayerId,
    /// 本帧渲染顺序（后登记/后渲染优先）。
    pub seq: u64,
}

/// [`take_hover_notches`] 返回的整步增量与余量。
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WheelNotches {
    /// 本帧应应用的整步数：正数=滚轮向上/数值增大，负数=向下/减小。
    pub steps: i32,
    /// 扣除整步后保留的余量（跨帧累计，范围约为 `(-1, 1)`）。
    pub remainder: f32,
}

/// 处理一帧原始输入：快照滚轮事件、提升上一帧目标表，并按目标/策略改写或删除事件。
///
/// `policy` 来自 [`ffmpegfreeui_rs_platform::input::wheel_scroll_lines`]。
/// `Page` 目标忽略 `policy`（固定 40 设备像素/格）；`Text`/`Rows` 与未登记回退按系统设置处理。
pub fn process_raw_input(
    ctx: &egui::Context,
    raw_input: &mut egui::RawInput,
    policy: WheelScrollLines,
) {
    // 1. 先快照本帧全部原始滚轮事件（在任何改写/删除之前），供质量值微调读取。
    let snapshot = FrameSnapshot {
        events: raw_input
            .events
            .iter()
            .filter(|event| matches!(event, egui::Event::MouseWheel { .. }))
            .cloned()
            .collect(),
    };
    ctx.data_mut(|data| data.insert_temp(snapshot_id(), snapshot));

    // 2. 上一 UI 帧登记的目标表在本帧生效（每帧重建；无登记则清空，避免陈旧目标）。
    //    以 egui 帧号去重，保证同一帧内重复调用不会把已提升的目标表清空。
    let frame_nr = ctx.cumulative_frame_nr();
    let targets = ctx.data_mut(|data| {
        let registry = data.get_temp_mut_or_default::<TargetRegistry>(registry_id());
        if registry.active_frame != Some(frame_nr) {
            registry.active = std::mem::take(&mut registry.pending);
            registry.active_frame = Some(frame_nr);
        }
        registry.active.clone()
    });

    // 3. 指针位置取上一帧指针 + 本帧 PointerMoved/PointerGone 的最新值。
    let pointer = pointer_from_raw(ctx, raw_input);
    let target = pointer.and_then(|pos| {
        let layer = ctx.layer_id_at(pos)?;
        select_hover_target(&targets, layer, pos)
    });

    let ppp = raw_pixels_per_point(ctx, raw_input);
    let main_viewport_height = raw_input
        .screen_rect
        .map(|rect| rect.height())
        .filter(|height| height.is_finite() && *height > 0.0)
        .unwrap_or_else(|| ctx.content_rect().height());

    // 仅未登记回退 + Lines(n) + 可改写的 Line 事件才需要正文行高（避免首帧无字体）。
    let needs_fallback_line = target.is_none()
        && matches!(policy, WheelScrollLines::Lines(_))
        && raw_input.events.iter().any(|event| {
            matches!(
                event,
                egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Line, delta, modifiers, .. }
                    if is_unmodified_vertical(*delta, *modifiers)
            )
        });
    let fallback_line = if needs_fallback_line {
        if ctx.cumulative_frame_nr() == 0 {
            // 首帧 raw_input_hook 早于第一次 pass 的字体初始化；用正文字号估算。
            estimated_body_line_height(ctx)
        } else {
            base_line_height(ctx)
        }
    } else {
        0.0
    };

    // 4. 按目标/策略改写或删除无修饰纯垂直滚轮；其余事件原样保留。
    raw_input.events.retain_mut(|event| {
        rewrite_wheel_event(
            event,
            policy,
            target.as_ref(),
            ppp,
            fallback_line,
            main_viewport_height,
        )
    });
}

/// 用 `ScrollArea` 输出登记本帧滚动目标（下一帧生效）。
///
/// `rect` 取 `output.inner_rect`，`page_height` 取 `inner_rect.height()`；层取 `ui.layer_id()`。
pub fn record_scroll_target<R>(
    ui: &egui::Ui,
    output: &egui::scroll_area::ScrollAreaOutput<R>,
    kind: TargetKind,
    line_height: f32,
) {
    let rect = output.inner_rect;
    push_target(ui, rect, kind, line_height, rect.height());
}

/// 用显式矩形登记本帧滚动目标（下一帧生效）。
///
/// `Page` 的 `line_height` 统一归一化为当前主题表单行高（42），
/// `page_height` 为 `<= 0`/非有限值时回退 `rect.height()`。
pub fn record_scroll_target_rect(
    ui: &egui::Ui,
    rect: egui::Rect,
    kind: TargetKind,
    line_height: f32,
    page_height: f32,
) {
    push_target(ui, rect, kind, line_height, page_height);
}

/// 返回指针位置命中的上一帧目标。
///
/// 仅接受与 `ctx.layer_id_at(pointer_pos)` 同层且 `rect.contains(pointer_pos)` 的目标；
/// 同层嵌套目标取最内层（`ScrollArea::show` 返回后才登记，外层登记晚于内层，不能只看
/// `seq`）；非嵌套/同矩形目标取后登记（`seq` 最大）。该层没有目标（弹层/下拉/未登记）
/// 时返回 `None`，不向下层回退。
pub fn hover_target(ctx: &egui::Context, pointer_pos: egui::Pos2) -> Option<HoverTarget> {
    let layer = ctx.layer_id_at(pointer_pos)?;
    let targets = ctx
        .data(|data| data.get_temp::<TargetRegistry>(registry_id()))
        .map(|registry| registry.active)
        .unwrap_or_default();
    select_hover_target(&targets, layer, pointer_pos)
}

/// 返回指针位置命中目标的手势行高；无命中时回退 [`base_line_height`]。
pub fn hover_line_height(ctx: &egui::Context, pointer: impl Into<Option<egui::Pos2>>) -> f32 {
    if let Some(pointer) = pointer.into()
        && let Some(target) = hover_target(ctx, pointer)
    {
        return target.line_height;
    }
    base_line_height(ctx)
}

/// 当前主题正文文本行高（逻辑点），由 egui 字体度量得到，不硬编码 20/40。
pub fn base_line_height(ctx: &egui::Context) -> f32 {
    let font_id = body_font_id(ctx);
    ctx.fonts_mut(|fonts| fonts.row_height(&font_id))
}

fn body_font_id(ctx: &egui::Context) -> egui::FontId {
    let style = ctx.global_style();
    style
        .text_styles
        .get(&egui::TextStyle::Body)
        .or_else(|| style.text_styles.get(&egui::TextStyle::Button))
        .cloned()
        .unwrap_or_else(|| egui::FontId::proportional(14.0))
}

fn estimated_body_line_height(ctx: &egui::Context) -> f32 {
    (body_font_id(ctx).size * 1.2).max(1.0)
}

/// 读取本帧原始滚轮快照，累计悬停控件的 notch 并抑制 egui 滚动。
///
/// 调用方必须在悬停有效且可微调的每一帧调用（包括无新滚轮事件的平滑尾帧），
/// 以便持续清零 `smooth_scroll_delta.y`；本函数返回整步增量并保留余量。
/// 若跳过了一帧（悬停丢失/文本非整数），下一帧自动丢弃旧余量；也可显式调用
/// [`clear_hover_notches`] 立即清空。
pub fn take_hover_notches(ui: &mut egui::Ui, id: impl Hash) -> WheelNotches {
    let ctx = ui.ctx().clone();
    let key = notch_state_id(id);
    let pointer = ctx.input(|input| input.pointer.hover_pos());
    let line_height = hover_line_height(&ctx, pointer);
    let line_height = if line_height.is_finite() && line_height > 0.0 {
        line_height
    } else {
        base_line_height(&ctx).max(1.0)
    };

    // 读取本帧原始快照并清空（每个控件每帧只消费一次）；策略/改写不影响快照。
    let raw_events = ctx.data_mut(|data| {
        let mut snapshot = data
            .get_temp::<FrameSnapshot>(snapshot_id())
            .unwrap_or_default();
        let events = std::mem::take(&mut snapshot.events);
        data.insert_temp(snapshot_id(), snapshot);
        events
    });

    let mut accumulated = 0.0_f32;
    for event in raw_events {
        let egui::Event::MouseWheel {
            unit,
            delta,
            modifiers,
            ..
        } = event
        else {
            continue;
        };
        if !is_unmodified_vertical(delta, modifiers) {
            continue;
        }
        match unit {
            egui::MouseWheelUnit::Line => accumulated += delta.y,
            egui::MouseWheelUnit::Point => accumulated += delta.y / line_height,
            egui::MouseWheelUnit::Page => {}
        }
    }

    let frame_nr = ctx.cumulative_frame_nr();
    let (steps, remainder) = ctx.data_mut(|data| {
        let state = data.get_temp_mut_or_default::<NotchState>(key);
        // 若上一帧没有调用本控件（悬停丢失/文本变为非整数），丢弃陈旧余量；
        // 悬停有效时调用方应每帧调用（含无新事件的平滑尾帧），余量因此连续累计。
        if frame_nr > state.frame.saturating_add(1) {
            state.remainder = 0.0;
        }
        state.frame = frame_nr;
        state.remainder += accumulated;
        let steps = trunc_steps(state.remainder);
        state.remainder -= steps as f32;
        (steps, state.remainder)
    });

    // 登记消费者并抑制本帧 egui 滚动；调用方在悬停有效的后续帧继续调用即可抑制平滑尾帧。
    ctx.data_mut(|data| {
        data.insert_temp(consumer_id(), ConsumerState { id: Some(key) });
    });
    ctx.input_mut(|input| {
        input.smooth_scroll_delta.y = 0.0;
    });

    WheelNotches { steps, remainder }
}

/// 清空控件 `id` 的滚轮余量与消费者登记（悬停丢失或文本变为非整数时调用）。
pub fn clear_hover_notches(ui: &egui::Ui, id: impl Hash) {
    let key = notch_state_id(id);
    let ctx = ui.ctx();
    ctx.data_mut(|data| {
        data.remove_temp::<NotchState>(key);
        let consumer = data
            .get_temp::<ConsumerState>(consumer_id())
            .unwrap_or_default();
        if consumer.id == Some(key) {
            data.insert_temp(consumer_id(), ConsumerState::default());
        }
    });
}

const PAGE_LINE_HEIGHT_FALLBACK: f32 = 42.0;

fn registry_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-wheel-target-registry")
}

fn snapshot_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-wheel-frame-snapshot")
}

fn consumer_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-wheel-consumer")
}

/// 把任意 `Hash` 控件标识映射到独立命名空间内的 egui Id。
///
/// `egui::Id::unique` 需要 `Debug`，这里用包装类型保持对外 `id: impl Hash` 的宽松签名。
struct NotchKey<T>(T);

impl<T: Hash> Hash for NotchKey<T> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        "ffmpegfreeui-rs-wheel-notch-state".hash(state);
        self.0.hash(state);
    }
}

impl<T> std::fmt::Debug for NotchKey<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ffmpegfreeui-rs-wheel-notch-state")
    }
}

fn notch_state_id(id: impl Hash) -> egui::Id {
    egui::Id::unique(NotchKey(id))
}

#[derive(Debug, Clone, Default)]
struct FrameSnapshot {
    /// 原始 `Event::MouseWheel` 完整克隆（保留 unit/delta/phase/source/modifiers）。
    events: Vec<egui::Event>,
}

#[derive(Debug, Clone, Default)]
struct TargetRegistry {
    /// 当前 UI 帧登记、下一帧生效的目标。
    pending: Vec<HoverTarget>,
    /// 上一 UI 帧登记、当前帧使用的目标。
    active: Vec<HoverTarget>,
    /// `active` 已提升对应的 egui 帧号（防止同帧重复提升）。
    active_frame: Option<u64>,
    seq: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct NotchState {
    remainder: f32,
    frame: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct ConsumerState {
    id: Option<egui::Id>,
}

fn push_target(
    ui: &egui::Ui,
    rect: egui::Rect,
    kind: TargetKind,
    line_height: f32,
    page_height: f32,
) {
    let ctx = ui.ctx();
    let page_height = if page_height.is_finite() && page_height > 0.0 {
        page_height
    } else {
        rect.height()
    };
    let line_height = match kind {
        TargetKind::Page => {
            let row_height = crate::theme::current(ctx).row_height;
            if row_height.is_finite() && row_height > 0.0 {
                row_height
            } else {
                PAGE_LINE_HEIGHT_FALLBACK
            }
        }
        TargetKind::Text | TargetKind::Rows => {
            if line_height.is_finite() && line_height > 0.0 {
                line_height
            } else {
                base_line_height(ctx)
            }
        }
    };
    let layer_id = ui.layer_id();
    ctx.data_mut(|data| {
        let registry = data.get_temp_mut_or_default::<TargetRegistry>(registry_id());
        registry.seq = registry.seq.saturating_add(1);
        registry.pending.push(HoverTarget {
            kind,
            rect,
            line_height,
            page_height,
            layer_id,
            seq: registry.seq,
        });
    });
}

fn select_hover_target(
    targets: &[HoverTarget],
    layer: egui::LayerId,
    pointer_pos: egui::Pos2,
) -> Option<HoverTarget> {
    let matching: Vec<HoverTarget> = targets
        .iter()
        .copied()
        .filter(|target| target.layer_id == layer && target.rect.contains(pointer_pos))
        .collect();
    if matching.is_empty() {
        return None;
    }
    // 嵌套时内层 ScrollArea 先登记（show 返回才登记），外层后登记；因此先剔除“严格包含
    // 另一个命中目标”的外层，再在剩余（最内层/非嵌套）目标中取 seq 最大。
    matching
        .iter()
        .copied()
        .filter(|candidate| {
            !matching.iter().any(|other| {
                other.seq != candidate.seq && strictly_contains(candidate.rect, other.rect)
            })
        })
        .max_by_key(|target| target.seq)
}

fn strictly_contains(outer: egui::Rect, inner: egui::Rect) -> bool {
    outer.contains_rect(inner) && (outer.width() > inner.width() || outer.height() > inner.height())
}

fn pointer_from_raw(ctx: &egui::Context, raw_input: &egui::RawInput) -> Option<egui::Pos2> {
    let mut pointer = ctx.input(|input| input.pointer.hover_pos());
    for event in &raw_input.events {
        match event {
            egui::Event::PointerMoved(pos) => pointer = Some(*pos),
            egui::Event::PointerGone => pointer = None,
            _ => {}
        }
    }
    pointer
}

fn raw_pixels_per_point(ctx: &egui::Context, raw_input: &egui::RawInput) -> f32 {
    let native = raw_input
        .viewports
        .get(&raw_input.viewport_id)
        .and_then(|viewport| viewport.native_pixels_per_point)
        .or_else(|| ctx.input(|input| input.viewport().native_pixels_per_point));
    let zoom = ctx.zoom_factor();
    if let Some(native) = native
        && native.is_finite()
        && native > 0.0
        && zoom.is_finite()
        && zoom > 0.0
    {
        return native * zoom;
    }
    let ppp = ctx.pixels_per_point();
    if ppp.is_finite() && ppp > 0.0 {
        ppp
    } else {
        1.0
    }
}

fn is_unmodified_vertical(delta: egui::Vec2, modifiers: egui::Modifiers) -> bool {
    delta.x == 0.0 && delta.y != 0.0 && modifiers.is_none()
}

/// 改写/删除单个事件；返回 `false` 表示从输入中移除。
fn rewrite_wheel_event(
    event: &mut egui::Event,
    policy: WheelScrollLines,
    target: Option<&HoverTarget>,
    ppp: f32,
    fallback_line_height: f32,
    main_viewport_height: f32,
) -> bool {
    let egui::Event::MouseWheel {
        unit,
        delta,
        modifiers,
        ..
    } = event
    else {
        return true;
    };
    if !is_unmodified_vertical(*delta, *modifiers) {
        return true;
    }

    if let Some(target) = target {
        match target.kind {
            TargetKind::Page => {
                // 严格原版：固定 40 设备像素/格，不读系统设置，系统 0 仍滚动；
                // 只改写 Line 事件，Point 事件原样交给触控板/高精度设备。
                if matches!(unit, egui::MouseWheelUnit::Line) {
                    let ppp = if ppp.is_finite() && ppp > 0.0 {
                        ppp
                    } else {
                        1.0
                    };
                    *delta = egui::vec2(0.0, delta.y * (PAGE_SCROLL_DEVICE_PIXELS / ppp));
                    *unit = egui::MouseWheelUnit::Point;
                }
                return true;
            }
            TargetKind::Text | TargetKind::Rows => {
                return apply_system_policy(
                    unit,
                    delta,
                    policy,
                    target.line_height,
                    target.page_height,
                );
            }
        }
    }

    // 未登记（弹层/下拉/文本框等）：回退 Text，行高取正文行高、页高取主视口高。
    apply_system_policy(
        unit,
        delta,
        policy,
        fallback_line_height,
        main_viewport_height,
    )
}

/// 按系统策略改写 `Text`/`Rows`（或未登记回退）的纯垂直无修饰滚轮事件。
fn apply_system_policy(
    unit: &mut egui::MouseWheelUnit,
    delta: &mut egui::Vec2,
    policy: WheelScrollLines,
    line_height: f32,
    page_height: f32,
) -> bool {
    match policy {
        WheelScrollLines::Unknown => true,
        WheelScrollLines::Disabled => false,
        WheelScrollLines::Page => {
            if matches!(unit, egui::MouseWheelUnit::Line) {
                *delta = egui::vec2(0.0, delta.y * page_height);
                *unit = egui::MouseWheelUnit::Point;
            }
            true
        }
        WheelScrollLines::Lines(lines) => {
            if matches!(unit, egui::MouseWheelUnit::Line) {
                *delta = egui::vec2(0.0, delta.y * f32::from(lines) * line_height);
                *unit = egui::MouseWheelUnit::Point;
            }
            true
        }
    }
}

fn trunc_steps(notches: f32) -> i32 {
    if !notches.is_finite() {
        return 0;
    }
    let adjusted = if notches >= 0.0 {
        notches + NOTCH_EPSILON
    } else {
        notches - NOTCH_EPSILON
    };
    adjusted.trunc() as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{
        Event, Modifiers, MouseWheelSource, MouseWheelUnit, Pos2, RawInput, Rect, TouchPhase, Vec2,
        pos2, vec2,
    };

    fn screen() -> Rect {
        Rect::from_min_size(pos2(0.0, 0.0), vec2(800.0, 600.0))
    }

    fn raw_with(ppp: f32, events: Vec<Event>) -> RawInput {
        let mut raw = RawInput {
            screen_rect: Some(screen()),
            events,
            ..Default::default()
        };
        raw.viewports
            .get_mut(&egui::ViewportId::ROOT)
            .expect("root viewport")
            .native_pixels_per_point = Some(ppp);
        raw
    }

    fn new_ctx() -> egui::Context {
        let ctx = egui::Context::default();
        let mut raw = raw_with(1.0, vec![]);
        process_raw_input(&ctx, &mut raw, WheelScrollLines::Unknown);
        let mut out = ctx.run_ui(raw, |ui| {
            ui.label("warmup");
        });
        out.textures_delta.clear();
        ctx
    }

    fn wheel_event(unit: MouseWheelUnit, delta: Vec2, modifiers: Modifiers) -> Event {
        Event::MouseWheel {
            unit,
            delta,
            phase: TouchPhase::Move,
            source: MouseWheelSource::Wheel,
            modifiers,
        }
    }

    fn line(dy: f32) -> Event {
        wheel_event(MouseWheelUnit::Line, vec2(0.0, dy), Modifiers::NONE)
    }

    fn point(dx: f32, dy: f32) -> Event {
        wheel_event(MouseWheelUnit::Point, vec2(dx, dy), Modifiers::NONE)
    }

    fn wheel_events(raw: &RawInput) -> Vec<Event> {
        raw.events
            .iter()
            .filter(|event| matches!(event, Event::MouseWheel { .. }))
            .cloned()
            .collect()
    }

    fn assert_close(actual: f32, expected: f32, what: &str) {
        assert!(
            (actual - expected).abs() < 1e-4,
            "{what}: 实际 {actual}，期望 {expected}"
        );
    }

    fn assert_point_event(ev: &Event, dx: f32, dy: f32, what: &str) {
        match ev {
            Event::MouseWheel {
                unit,
                delta,
                phase,
                source,
                modifiers,
            } => {
                assert_eq!(*unit, MouseWheelUnit::Point, "{what}: unit");
                assert_close(delta.x, dx, &format!("{what}: dx"));
                assert_close(delta.y, dy, &format!("{what}: dy"));
                assert_eq!(*modifiers, Modifiers::NONE, "{what}: modifiers");
                assert_eq!(*phase, TouchPhase::Move, "{what}: phase");
                assert_eq!(*source, MouseWheelSource::Wheel, "{what}: source");
            }
            other => panic!("{what}: 期望 MouseWheel Point，实际 {other:?}"),
        }
    }

    fn assert_line_event(ev: &Event, delta: Vec2, modifiers: Modifiers, what: &str) {
        match ev {
            Event::MouseWheel {
                unit,
                delta: actual,
                phase,
                source,
                modifiers: actual_modifiers,
            } => {
                assert_eq!(*unit, MouseWheelUnit::Line, "{what}: unit");
                assert_close(actual.x, delta.x, &format!("{what}: dx"));
                assert_close(actual.y, delta.y, &format!("{what}: dy"));
                assert_eq!(*actual_modifiers, modifiers, "{what}: modifiers");
                assert_eq!(*phase, TouchPhase::Move, "{what}: phase");
                assert_eq!(*source, MouseWheelSource::Wheel, "{what}: source");
            }
            other => panic!("{what}: 期望 MouseWheel Line，实际 {other:?}"),
        }
    }

    fn register_target_frame(
        ctx: &egui::Context,
        ppp: f32,
        kind: TargetKind,
        line_height: f32,
        page_height: f32,
        rect: Rect,
    ) {
        let mut raw = raw_with(ppp, vec![]);
        process_raw_input(ctx, &mut raw, WheelScrollLines::Unknown);
        let mut out = ctx.run_ui(raw, |ui| {
            record_scroll_target_rect(ui, rect, kind, line_height, page_height);
        });
        out.textures_delta.clear();
    }

    fn process_frame(
        ctx: &egui::Context,
        policy: WheelScrollLines,
        ppp: f32,
        pos: Option<Pos2>,
        events: Vec<Event>,
    ) -> RawInput {
        let mut all = Vec::new();
        if let Some(pos) = pos {
            all.push(Event::PointerMoved(pos));
        }
        all.extend(events);
        let mut raw = raw_with(ppp, all);
        process_raw_input(ctx, &mut raw, policy);
        raw
    }

    /// 在已热身的 Context 上登记单个目标（全屏、root 层），再处理一帧滚轮事件。
    fn target_raw_frame(
        policy: WheelScrollLines,
        ppp: f32,
        kind: TargetKind,
        line_height: f32,
        page_height: f32,
        events: Vec<Event>,
    ) -> (egui::Context, RawInput) {
        let ctx = new_ctx();
        register_target_frame(&ctx, 1.0, kind, line_height, page_height, screen());
        let raw = process_frame(&ctx, policy, ppp, Some(pos2(400.0, 300.0)), events);
        (ctx, raw)
    }

    #[test]
    fn page_target_fixed_40_device_px_ignores_policy() {
        let ctx = new_ctx();
        let pos = pos2(400.0, 300.0);
        for policy in [
            WheelScrollLines::Unknown,
            WheelScrollLines::Disabled,
            WheelScrollLines::Page,
            WheelScrollLines::Lines(3),
        ] {
            for ppp in [1.0_f32, 1.5, 2.0] {
                register_target_frame(&ctx, ppp, TargetKind::Page, 33.0, 700.0, screen());
                let raw = process_frame(&ctx, policy, ppp, Some(pos), vec![line(1.0), line(-0.5)]);
                let wheels = wheel_events(&raw);
                assert_eq!(wheels.len(), 2, "policy={policy:?} ppp={ppp}");
                assert_point_event(&wheels[0], 0.0, 40.0 / ppp, "Page 向上");
                assert_point_event(&wheels[1], 0.0, -20.0 / ppp, "Page 向下");
                let target = hover_target(&ctx, pos).expect("应命中 Page 目标");
                assert_eq!(target.kind, TargetKind::Page);
                assert_close(
                    target.line_height,
                    42.0,
                    "Page 的 hover_line_height 必须是主题行高 42",
                );
            }
        }
    }

    #[test]
    fn page_target_system_disabled_0_still_scrolls() {
        let (_, raw) = target_raw_frame(
            WheelScrollLines::Disabled,
            1.0,
            TargetKind::Page,
            0.0,
            500.0,
            vec![
                line(1.0),
                point(0.0, 9.0),
                wheel_event(MouseWheelUnit::Line, vec2(0.0, 1.0), Modifiers::SHIFT),
            ],
        );
        let wheels = wheel_events(&raw);
        assert_eq!(wheels.len(), 3, "系统 0 时 Page 目标仍应保留滚轮事件");
        assert_point_event(&wheels[0], 0.0, 40.0, "Page Line→Point 40 设备像素");
        assert_point_event(&wheels[1], 0.0, 9.0, "Page Point 原样");
        assert_line_event(
            &wheels[2],
            vec2(0.0, 1.0),
            Modifiers::SHIFT,
            "Page 修饰键事件不改写",
        );
    }

    #[test]
    fn page_target_negative_page_uses_40_device_px_not_viewport() {
        for policy in [WheelScrollLines::Page, WheelScrollLines::Lines(3)] {
            let (_, raw) =
                target_raw_frame(policy, 1.0, TargetKind::Page, 42.0, 600.0, vec![line(1.0)]);
            let wheels = wheel_events(&raw);
            assert_eq!(wheels.len(), 1);
            assert_point_event(
                &wheels[0],
                0.0,
                40.0,
                "Page 目标在系统按页/行数下仍用 40 设备像素，而非视口高",
            );
        }
    }

    #[test]
    fn text_rows_unknown_passthrough() {
        let original = vec![
            line(2.5),
            line(-1.0),
            point(0.0, 12.0),
            point(5.0, 0.0),
            wheel_event(MouseWheelUnit::Line, vec2(0.0, 1.0), Modifiers::SHIFT),
            wheel_event(MouseWheelUnit::Point, vec2(0.0, 3.0), Modifiers::CTRL),
            wheel_event(MouseWheelUnit::Page, vec2(0.0, 1.0), Modifiers::NONE),
        ];
        for kind in [TargetKind::Text, TargetKind::Rows] {
            let (_, raw) = target_raw_frame(
                WheelScrollLines::Unknown,
                1.5,
                kind,
                18.0,
                500.0,
                original.clone(),
            );
            assert_eq!(
                wheel_events(&raw),
                original,
                "Unknown 下 {kind:?} 目标必须原样交还 egui"
            );
        }
    }

    #[test]
    fn text_rows_disabled_0_removed() {
        let pos = pos2(400.0, 300.0);
        let keep_shift = wheel_event(MouseWheelUnit::Line, vec2(0.0, 1.0), Modifiers::SHIFT);
        let keep_ctrl = wheel_event(MouseWheelUnit::Line, vec2(0.0, 1.0), Modifiers::CTRL);
        let keep_alt = wheel_event(MouseWheelUnit::Line, vec2(0.0, 1.0), Modifiers::ALT);
        let keep_h_line = wheel_event(MouseWheelUnit::Line, vec2(1.0, 1.0), Modifiers::NONE);
        let keep_h_point = point(5.0, 0.0);
        let keep_text = Event::Text("keep".to_owned());
        let events = vec![
            line(1.0),
            point(0.0, -20.0),
            wheel_event(MouseWheelUnit::Page, vec2(0.0, 1.0), Modifiers::NONE),
            keep_shift.clone(),
            keep_ctrl.clone(),
            keep_alt.clone(),
            keep_h_line.clone(),
            keep_h_point.clone(),
            keep_text.clone(),
        ];
        let mut expected = vec![Event::PointerMoved(pos)];
        expected.extend([
            keep_shift,
            keep_ctrl,
            keep_alt,
            keep_h_line,
            keep_h_point,
            keep_text,
        ]);
        for kind in [TargetKind::Text, TargetKind::Rows] {
            let (_, raw) = target_raw_frame(
                WheelScrollLines::Disabled,
                1.0,
                kind,
                18.0,
                500.0,
                events.clone(),
            );
            assert_eq!(
                raw.events, expected,
                "Disabled(0) 下 {kind:?} 目标应删除无修饰纯垂直滚轮，保留其余事件"
            );
        }
    }

    #[test]
    fn text_rows_lines_n_scaled_by_line_height() {
        for (kind, line_height) in [(TargetKind::Text, 18.0_f32), (TargetKind::Rows, 28.0_f32)] {
            let shift = wheel_event(MouseWheelUnit::Line, vec2(0.0, 1.0), Modifiers::SHIFT);
            let events = vec![
                line(1.0),
                line(-2.0),
                line(0.5),
                point(0.0, 17.0),
                wheel_event(MouseWheelUnit::Line, vec2(1.0, 1.0), Modifiers::NONE),
                shift.clone(),
            ];
            let (_, raw) = target_raw_frame(
                WheelScrollLines::Lines(3),
                1.5,
                kind,
                line_height,
                500.0,
                events,
            );
            let wheels = wheel_events(&raw);
            assert_eq!(wheels.len(), 6, "{kind:?}");
            assert_point_event(&wheels[0], 0.0, 3.0 * line_height, "N 行向上");
            assert_point_event(&wheels[1], 0.0, -6.0 * line_height, "N 行向下");
            assert_point_event(&wheels[2], 0.0, 1.5 * line_height, "小数 Line 保留");
            assert_point_event(&wheels[3], 0.0, 17.0, "Point 原样");
            assert_line_event(
                &wheels[4],
                vec2(1.0, 1.0),
                Modifiers::NONE,
                "带横向分量的事件不改写",
            );
            assert_line_event(&wheels[5], vec2(0.0, 1.0), Modifiers::SHIFT, "修饰键不改写");
        }
    }

    #[test]
    fn text_rows_system_page_scaled_by_viewport() {
        for (kind, line_height, page_height) in [
            (TargetKind::Text, 18.0_f32, 300.0_f32),
            (TargetKind::Rows, 28.0, 250.0),
        ] {
            let shift = wheel_event(MouseWheelUnit::Line, vec2(0.0, 1.0), Modifiers::CTRL);
            let events = vec![line(1.0), line(-0.5), point(0.0, 13.0), shift.clone()];
            let (_, raw) = target_raw_frame(
                WheelScrollLines::Page,
                2.0,
                kind,
                line_height,
                page_height,
                events,
            );
            let wheels = wheel_events(&raw);
            assert_eq!(wheels.len(), 4, "{kind:?}");
            assert_point_event(&wheels[0], 0.0, page_height, "负值按目标视口高翻页");
            assert_point_event(&wheels[1], 0.0, -0.5 * page_height, "向下翻半页");
            assert_point_event(&wheels[2], 0.0, 13.0, "Point 原样");
            assert_line_event(&wheels[3], vec2(0.0, 1.0), Modifiers::CTRL, "修饰键不改写");
        }
    }

    #[test]
    fn point_events_stay_unchanged() {
        for (kind, policy) in [
            (TargetKind::Text, WheelScrollLines::Page),
            (TargetKind::Rows, WheelScrollLines::Lines(3)),
            (TargetKind::Page, WheelScrollLines::Unknown),
            (TargetKind::Page, WheelScrollLines::Disabled),
            (TargetKind::Page, WheelScrollLines::Page),
            (TargetKind::Page, WheelScrollLines::Lines(3)),
        ] {
            let original = point(0.0, 7.5);
            let (_, raw) = target_raw_frame(policy, 2.0, kind, 18.0, 500.0, vec![original.clone()]);
            assert_eq!(
                wheel_events(&raw),
                vec![original],
                "Point 事件在 {kind:?}/{policy:?} 下应保持原样"
            );
        }
    }

    fn show_popup(
        ctx: &egui::Context,
        id: &'static str,
        pos: Pos2,
        size: Vec2,
        record: Option<(TargetKind, f32)>,
    ) -> Rect {
        let mut rect_out = Rect::NOTHING;
        egui::Area::new(egui::Id::unique(id))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .interactable(true)
            .constrain(false)
            .show(ctx, |ui| {
                let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                if let Some((kind, line_height)) = record {
                    record_scroll_target_rect(ui, rect, kind, line_height, rect.height());
                }
                rect_out = rect;
            });
        rect_out
    }

    #[test]
    fn unregistered_popup_falls_back_to_text() {
        for policy in [
            WheelScrollLines::Unknown,
            WheelScrollLines::Disabled,
            WheelScrollLines::Page,
            WheelScrollLines::Lines(3),
        ] {
            let ctx = new_ctx();
            let mut popup_rect = Rect::NOTHING;
            for _ in 0..2 {
                let mut raw = raw_with(1.0, vec![]);
                process_raw_input(&ctx, &mut raw, WheelScrollLines::Unknown);
                let mut out = ctx.run_ui(raw, |ui| {
                    record_scroll_target_rect(ui, screen(), TargetKind::Page, 0.0, 600.0);
                    let ctx2 = ui.ctx().clone();
                    egui::Area::new(egui::Id::unique("unregistered-popup"))
                        .fixed_pos(pos2(450.0, 100.0))
                        .order(egui::Order::Foreground)
                        .interactable(true)
                        .constrain(false)
                        .show(&ctx2, |ui| {
                            let (rect, _) =
                                ui.allocate_exact_size(vec2(200.0, 200.0), egui::Sense::hover());
                            popup_rect = rect;
                        });
                });
                out.textures_delta.clear();
            }
            let pos = popup_rect.center();
            let base = base_line_height(&ctx);
            let raw = process_frame(&ctx, policy, 1.0, Some(pos), vec![line(1.0)]);
            let wheels = wheel_events(&raw);
            match policy {
                WheelScrollLines::Unknown => {
                    assert_eq!(wheels, vec![line(1.0)], "Unknown：回退文本保持原样");
                }
                WheelScrollLines::Disabled => {
                    assert!(wheels.is_empty(), "Disabled：回退文本移除滚轮");
                }
                WheelScrollLines::Page => {
                    assert_eq!(wheels.len(), 1);
                    assert_point_event(
                        &wheels[0],
                        0.0,
                        600.0,
                        "Page：未登记回退用主视口高，而非下层 Page 目标",
                    );
                }
                WheelScrollLines::Lines(3) => {
                    assert_eq!(wheels.len(), 1);
                    assert_point_event(
                        &wheels[0],
                        0.0,
                        3.0 * base,
                        "Lines：未登记回退用正文行高，而非下层 Page 目标",
                    );
                    assert!(
                        (3.0 * base - 40.0).abs() > 0.5 && (3.0 * base - 3.0 * 42.0).abs() > 0.5,
                        "回退正文行高不应等于 Page 固定 40 或主题行高 42"
                    );
                }
                WheelScrollLines::Lines(_) => unreachable!(),
            }
            assert!(
                hover_target(&ctx, pos).is_none(),
                "未登记弹层所在层无目标，不得回退下层 Page 目标"
            );
        }
    }

    #[test]
    fn hover_target_layer_matching_and_fallback() {
        let ctx = new_ctx();
        let outer = Rect::from_min_size(pos2(0.0, 0.0), vec2(400.0, 400.0));
        let inner = Rect::from_min_size(pos2(100.0, 100.0), vec2(200.0, 200.0));
        let seq_rect = Rect::from_min_size(pos2(450.0, 420.0), vec2(200.0, 100.0));
        let mut popup_rect = Rect::NOTHING;
        let mut unreg_rect = Rect::NOTHING;
        for _ in 0..2 {
            let mut raw = raw_with(1.0, vec![]);
            process_raw_input(&ctx, &mut raw, WheelScrollLines::Unknown);
            let mut out = ctx.run_ui(raw, |ui| {
                // 真实嵌套 ScrollArea 的登记顺序：内层 show 先返回（先登记），外层后登记。
                record_scroll_target_rect(ui, inner, TargetKind::Rows, 24.0, 200.0);
                record_scroll_target_rect(ui, outer, TargetKind::Page, 33.0, 400.0);
                // 同层同矩形目标：后登记（seq 更大）优先。
                record_scroll_target_rect(ui, seq_rect, TargetKind::Rows, 21.0, 100.0);
                record_scroll_target_rect(ui, seq_rect, TargetKind::Text, 15.0, 100.0);
                let ctx2 = ui.ctx().clone();
                popup_rect = show_popup(
                    &ctx2,
                    "popup-target",
                    pos2(450.0, 50.0),
                    vec2(200.0, 150.0),
                    Some((TargetKind::Text, 16.0)),
                );
                unreg_rect = show_popup(
                    &ctx2,
                    "popup-unregistered",
                    pos2(450.0, 250.0),
                    vec2(200.0, 150.0),
                    None,
                );
            });
            out.textures_delta.clear();
        }

        let mut raw = raw_with(1.0, vec![]);
        process_raw_input(&ctx, &mut raw, WheelScrollLines::Unknown);

        let inner_hit = hover_target(&ctx, inner.center()).expect("同层嵌套应命中内层");
        assert_eq!(inner_hit.kind, TargetKind::Rows);
        assert_close(inner_hit.line_height, 24.0, "内层 Rows 行高");
        assert_close(inner_hit.page_height, 200.0, "内层 Rows 视口高");

        let outer_hit = hover_target(&ctx, pos2(50.0, 50.0)).expect("应命中外层 Page");
        assert_eq!(outer_hit.kind, TargetKind::Page);
        assert_close(outer_hit.line_height, 42.0, "Page 行高归一为主题 42");
        assert_close(outer_hit.page_height, 400.0, "Page 视口高");
        assert_close(
            hover_line_height(&ctx, pos2(50.0, 50.0)),
            42.0,
            "hover_line_height 命中 Page",
        );
        assert_close(
            hover_line_height(&ctx, Some(inner.center())),
            24.0,
            "hover_line_height 接受 Option<Pos2>",
        );

        let seq_hit = hover_target(&ctx, seq_rect.center()).expect("同层同矩形应命中 seq 最大");
        assert_eq!(seq_hit.kind, TargetKind::Text);
        assert_close(seq_hit.line_height, 15.0, "同层同矩形后登记优先");

        let popup_hit = hover_target(&ctx, popup_rect.center()).expect("应命中弹层目标");
        assert_eq!(popup_hit.kind, TargetKind::Text);
        assert_close(popup_hit.line_height, 16.0, "弹层 Text 行高");
        assert_close(popup_hit.page_height, 150.0, "弹层 Text 视口高");

        assert!(
            hover_target(&ctx, unreg_rect.center()).is_none(),
            "未登记弹层不得回退到下层目标"
        );
        assert!(
            hover_target(&ctx, pos2(750.0, 550.0)).is_none(),
            "层命中但无目标矩形覆盖时返回 None"
        );
        let base = base_line_height(&ctx);
        assert_close(
            hover_line_height(&ctx, unreg_rect.center()),
            base,
            "未登记回退正文行高",
        );
    }

    #[test]
    fn record_scroll_target_populates_rect_and_page_height() {
        let ctx = new_ctx();
        let mut raw = raw_with(1.0, vec![]);
        process_raw_input(&ctx, &mut raw, WheelScrollLines::Unknown);
        let mut inner_rect = Rect::NOTHING;
        let mut out = ctx.run_ui(raw, |ui| {
            let output = egui::ScrollArea::vertical()
                .max_height(300.0)
                .show(ui, |ui| {
                    ui.add_space(1200.0);
                });
            inner_rect = output.inner_rect;
            record_scroll_target(ui, &output, TargetKind::Text, 19.0);
        });
        out.textures_delta.clear();

        let mut raw = raw_with(1.0, vec![]);
        process_raw_input(&ctx, &mut raw, WheelScrollLines::Unknown);
        let target = hover_target(&ctx, inner_rect.center()).expect("应命中 ScrollArea 目标");
        assert_eq!(target.kind, TargetKind::Text);
        assert_eq!(target.rect, inner_rect);
        assert_close(target.line_height, 19.0, "传入文本行高");
        assert_close(
            target.page_height,
            inner_rect.height(),
            "page_height 取 inner_rect.height()",
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn notch_frame(
        ctx: &egui::Context,
        policy: WheelScrollLines,
        ppp: f32,
        pos: Pos2,
        events: Vec<Event>,
        target: TargetKind,
        line_height: f32,
        id: &'static str,
    ) -> (WheelNotches, Vec2, Vec2) {
        let mut all = vec![Event::PointerMoved(pos)];
        all.extend(events);
        let mut raw = raw_with(ppp, all);
        process_raw_input(ctx, &mut raw, policy);
        let mut result = None;
        let mut out = ctx.run_ui(raw, |ui| {
            record_scroll_target_rect(ui, screen(), target, line_height, 600.0);
            let before = ui.input(|i| i.smooth_scroll_delta);
            let notches = take_hover_notches(ui, id);
            let after = ui.input(|i| i.smooth_scroll_delta);
            result = Some((notches, before, after));
        });
        out.textures_delta.clear();
        result.expect("notch frame ran")
    }

    #[test]
    fn take_hover_notches_raw_line_and_point_accumulation() {
        let ctx = new_ctx();
        let pos = pos2(120.0, 120.0);
        register_target_frame(&ctx, 1.0, TargetKind::Page, 0.0, 600.0, screen());

        // Line 一格 = 一步；即使 Page 目标在帧内被改写为 Point，原始快照仍是一格。
        let (n, before, after) = notch_frame(
            &ctx,
            WheelScrollLines::Unknown,
            1.0,
            pos,
            vec![line(1.0)],
            TargetKind::Page,
            0.0,
            "quality",
        );
        assert_eq!(n.steps, 1, "Line +1 应产生 +1 步");
        assert_close(n.remainder, 0.0, "整步后余量为 0");
        assert!(before.y > 0.0, "抑制前 egui 应有平滑滚动量");
        assert_close(
            after.y,
            0.0,
            "take_hover_notches 后 smooth_scroll_delta.y 清零",
        );

        // 高精度小数跨帧累计：0.4 + 0.6 = 1。
        let (n, _, _) = notch_frame(
            &ctx,
            WheelScrollLines::Unknown,
            1.0,
            pos,
            vec![line(0.4)],
            TargetKind::Page,
            0.0,
            "quality",
        );
        assert_eq!(n.steps, 0, "0.4 格不足一步");
        assert_close(n.remainder, 0.4, "保留 0.4 余量");
        let (n, _, _) = notch_frame(
            &ctx,
            WheelScrollLines::Unknown,
            1.0,
            pos,
            vec![line(0.6)],
            TargetKind::Page,
            0.0,
            "quality",
        );
        assert_eq!(n.steps, 1, "0.4 + 0.6 应合成一步");
        assert!(n.remainder.abs() < 0.002, "合成整步后余量约为 0");

        // Page 目标的 Point 折算用主题行高 42（不是 40/ppp）。
        let (n, before, after) = notch_frame(
            &ctx,
            WheelScrollLines::Unknown,
            1.0,
            pos,
            vec![point(0.0, 42.0)],
            TargetKind::Page,
            0.0,
            "quality",
        );
        assert_eq!(
            n.steps, 1,
            "Point +42 在 Page 目标（行高 42）下应产生 +1 步"
        );
        assert_close(n.remainder, 0.0, "Point 整行后余量为 0");
        assert!(before.y > 0.0, "Point 事件应进入 egui 平滑");
        assert_close(after.y, 0.0, "Point 事件同样被消费");

        // 半行 Point 跨帧累计，且不会把 50 点当阈值。
        let (n, _, _) = notch_frame(
            &ctx,
            WheelScrollLines::Unknown,
            1.0,
            pos,
            vec![point(0.0, 21.0)],
            TargetKind::Page,
            0.0,
            "quality",
        );
        assert_eq!(n.steps, 0, "Point +21 不足一行");
        assert_close(n.remainder, 0.5, "保留半行余量");
        let (n, _, _) = notch_frame(
            &ctx,
            WheelScrollLines::Unknown,
            1.0,
            pos,
            vec![point(0.0, 21.0)],
            TargetKind::Page,
            0.0,
            "quality",
        );
        assert_eq!(n.steps, 1, "半行 + 半行 = 一步");
        assert!(n.remainder.abs() < 0.002, "整行后余量约为 0");

        // 向下为负。
        let (n, _, _) = notch_frame(
            &ctx,
            WheelScrollLines::Unknown,
            1.0,
            pos,
            vec![point(0.0, -42.0)],
            TargetKind::Page,
            0.0,
            "quality",
        );
        assert_eq!(n.steps, -1, "Point -42 应产生 -1 步");

        // Page 行高 42：Point +20 不足一步（若误用 50 点阈值或正文行高会不同）。
        let (n, _, _) = notch_frame(
            &ctx,
            WheelScrollLines::Unknown,
            1.0,
            pos,
            vec![point(0.0, 20.0)],
            TargetKind::Page,
            0.0,
            "quality",
        );
        assert_eq!(n.steps, 0);
        assert_close(n.remainder, 20.0 / 42.0, "Page 目标 Point 行高取 42");

        // Text 目标使用登记行高 20。
        let ctx_text = new_ctx();
        let pos_text = pos2(120.0, 120.0);
        register_target_frame(&ctx_text, 1.0, TargetKind::Text, 20.0, 600.0, screen());
        let (n, _, _) = notch_frame(
            &ctx_text,
            WheelScrollLines::Unknown,
            1.0,
            pos_text,
            vec![point(0.0, 20.0)],
            TargetKind::Text,
            20.0,
            "quality",
        );
        assert_eq!(n.steps, 1, "Text 目标 Point +20（行高 20）应产生一步");
        assert_close(n.remainder, 0.0, "Text 目标整行后余量为 0");
    }

    #[test]
    fn take_hover_notches_available_under_all_policies() {
        for policy in [
            WheelScrollLines::Unknown,
            WheelScrollLines::Disabled,
            WheelScrollLines::Page,
            WheelScrollLines::Lines(3),
        ] {
            let ctx = new_ctx();
            let pos = pos2(120.0, 120.0);
            register_target_frame(&ctx, 1.0, TargetKind::Page, 0.0, 600.0, screen());
            let (n, before, after) = notch_frame(
                &ctx,
                policy,
                1.0,
                pos,
                vec![line(1.0)],
                TargetKind::Page,
                0.0,
                "quality",
            );
            assert_eq!(n.steps, 1, "{policy:?} 下 Line 一格仍为一步");
            assert!(
                before.y > 0.0,
                "{policy:?} 下 Page 目标事件应保留并产生滚动"
            );
            assert_close(after.y, 0.0, "{policy:?} 下消费者应抑制滚动");
        }
    }

    #[test]
    fn clear_hover_notches_resets_remainder() {
        let ctx = new_ctx();
        let pos = pos2(120.0, 120.0);
        register_target_frame(&ctx, 1.0, TargetKind::Page, 0.0, 600.0, screen());
        let (n, _, _) = notch_frame(
            &ctx,
            WheelScrollLines::Unknown,
            1.0,
            pos,
            vec![line(0.5)],
            TargetKind::Page,
            0.0,
            "quality",
        );
        assert_eq!(n.steps, 0);
        assert_close(n.remainder, 0.5, "先累计 0.5");

        let mut raw = raw_with(1.0, vec![Event::PointerMoved(pos)]);
        process_raw_input(&ctx, &mut raw, WheelScrollLines::Unknown);
        let mut out = ctx.run_ui(raw, |ui| {
            record_scroll_target_rect(ui, screen(), TargetKind::Page, 0.0, 600.0);
            clear_hover_notches(ui, "quality");
        });
        out.textures_delta.clear();

        let (n, _, _) = notch_frame(
            &ctx,
            WheelScrollLines::Unknown,
            1.0,
            pos,
            vec![line(0.6)],
            TargetKind::Page,
            0.0,
            "quality",
        );
        assert_eq!(n.steps, 0, "清空后 0.6 不足一步");
        assert_close(n.remainder, 0.6, "清空后从 0.6 重新累计");
    }

    #[test]
    fn first_frame_raw_hook_uses_estimate_before_fonts_exist() {
        // 真实 app 的首帧 raw_input_hook 早于第一次 pass（字体尚未创建）。
        let ctx = egui::Context::default();
        let estimated = estimated_body_line_height(&ctx);
        let mut raw = raw_with(1.0, vec![Event::PointerMoved(pos2(10.0, 10.0)), line(1.0)]);
        process_raw_input(&ctx, &mut raw, WheelScrollLines::Lines(3));
        let wheels = wheel_events(&raw);
        assert_eq!(wheels.len(), 1);
        assert_point_event(&wheels[0], 0.0, 3.0 * estimated, "首帧未登记回退");
    }
}
