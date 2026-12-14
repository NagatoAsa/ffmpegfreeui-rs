//! 表格列宽求解与表头列宽拖动状态机（各页面共用）。
//!
//! 设计约束：
//! - 列宽求解默认夹紧到 `[min, max]`，余量只分给 `grow` 列；若没有可增长列或
//!   增长列达到上限后仍有剩余，则给最后一列（tail-fill），因此
//!   `列宽之和 + 列间距总和 == 可用内容宽`；
//! - 可用宽不足时先按可压缩量比例收缩到各列下限，仍不足时按各列下限等比压缩；
//! - 用户拖动只改变相邻两列（左增右减/左减右增），按总位移与最小/最大宽夹紧，
//!   不改变总宽；
//! - 列宽拖动只在表头可见区域内的内部 N-1 条分隔线上注册手柄，起拖后可离开表头
//!   继续拖动，主键释放时结束并回传一次 `committed`；不绘制任何辅助线或填充。

use eframe::egui;

/// 列分隔线手柄的横向命中半宽（逻辑像素）：边界左右各 4px。
pub const COLUMN_RESIZE_HIT_HALF_WIDTH: f32 = 4.0;
/// 固定/初始列允许被拖窄或窄窗压缩到的默认最小宽度。
pub const DEFAULT_COLUMN_MIN_WIDTH: f32 = 24.0;
/// `grow = true` 的尾部/弹性列默认可收缩到的最小宽度。
pub const DEFAULT_FILL_MIN_WIDTH: f32 = 48.0;

/// 单列布局约束。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ColumnSpec {
    /// 默认/偏好宽度。
    pub preferred: f32,
    /// 最小宽度（极窄窗仍不足以容纳全部下限时由求解器统一等比缩放）。
    pub min: f32,
    /// 最大宽度（`f32::INFINITY` 表示不限）。
    pub max: f32,
    /// 是否参与分配多余空间。
    pub grow: bool,
}

impl ColumnSpec {
    /// 固定初始宽度的列（窄窗可压到 [`DEFAULT_COLUMN_MIN_WIDTH`]，拖动可改变）。
    #[must_use]
    pub fn fixed(width: f32) -> Self {
        Self {
            preferred: finite_nonnegative(width),
            min: finite_nonnegative(width).min(DEFAULT_COLUMN_MIN_WIDTH),
            max: f32::INFINITY,
            grow: false,
        }
    }

    /// 初始宽度列（与固定列共用最小宽松口径；是否 grow 由调用方决定）。
    #[must_use]
    pub fn initial(width: f32) -> Self {
        Self {
            preferred: finite_nonnegative(width),
            min: finite_nonnegative(width).min(DEFAULT_COLUMN_MIN_WIDTH),
            max: f32::INFINITY,
            grow: false,
        }
    }

    /// 占满剩余空间的弹性列。
    #[must_use]
    pub fn remainder() -> Self {
        Self {
            preferred: DEFAULT_FILL_MIN_WIDTH,
            min: DEFAULT_FILL_MIN_WIDTH,
            max: f32::INFINITY,
            grow: true,
        }
    }

    /// 带默认内容宽度、吃剩余空间的弹性列。
    #[must_use]
    pub fn growable(preferred: f32, min: f32) -> Self {
        let min = finite_nonnegative(min);
        Self {
            preferred: finite_nonnegative(preferred).max(min),
            min,
            max: f32::INFINITY,
            grow: true,
        }
    }
}

fn finite_nonnegative(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

fn clean_max(value: f32) -> f32 {
    if value.is_nan() || value == f32::INFINITY {
        f32::INFINITY
    } else {
        finite_nonnegative(value)
    }
}

fn clean_spec(spec: &ColumnSpec, preferred_override: Option<f32>) -> ColumnSpec {
    let min = finite_nonnegative(spec.min);
    let max = clean_max(spec.max).max(min);
    let preferred =
        finite_nonnegative(preferred_override.unwrap_or(spec.preferred)).clamp(min, max);
    ColumnSpec {
        preferred,
        min,
        max,
        grow: spec.grow,
    }
}

/// 表格实际可用于列布局的内容宽：外层可用宽扣除纵向滚动条预留宽。
///
/// `egui_extras::TableBuilder::available_width` 在 `vscroll(true)` 时固定扣除
/// `ui.spacing().scroll.allocated_width()`；列宽求解、表头带与拖动手柄必须使用同一宽度，
/// 否则实际列矩形会越过内容右缘进入滚动条槽。返回非负有限值。
#[must_use]
pub fn content_width(available_width: f32, scroll_reserved_width: f32) -> f32 {
    (finite_nonnegative(available_width) - finite_nonnegative(scroll_reserved_width)).max(0.0)
}

/// 按可用内容宽求解全部列宽。
///
/// 返回长度恒等于 `specs.len()`；当可用宽足够时各列宽之和加列间距恒等于可用宽
/// （尾列吸收全部剩余空间）；极窄窗下等比压缩到可用宽、不向右溢出。
#[must_use]
pub fn solve_widths(
    preferred_widths: &[f32],
    specs: &[ColumnSpec],
    available_width: f32,
    spacing: f32,
) -> Vec<f32> {
    let count = specs.len();
    if count == 0 {
        return Vec::new();
    }
    let available = finite_nonnegative(available_width);
    let spacing = finite_nonnegative(spacing);
    let usable = (available - spacing * (count.saturating_sub(1)) as f32).max(0.0);
    let cleaned: Vec<ColumnSpec> = specs
        .iter()
        .enumerate()
        .map(|(index, spec)| clean_spec(spec, preferred_widths.get(index).copied()))
        .collect();
    let mut widths: Vec<f32> = cleaned.iter().map(|spec| spec.preferred).collect();
    let sum_preferred: f32 = widths.iter().sum();

    if usable + 0.0001 >= sum_preferred {
        let mut remaining = (usable - sum_preferred).max(0.0);
        let mut grow_indices: Vec<usize> = cleaned
            .iter()
            .enumerate()
            .filter_map(|(index, spec)| (spec.grow && spec.max > widths[index]).then_some(index))
            .collect();
        while remaining > 0.0001 && !grow_indices.is_empty() {
            let share = remaining / grow_indices.len() as f32;
            let mut next_indices = Vec::new();
            let mut progressed = false;
            for index in grow_indices {
                let headroom = (cleaned[index].max - widths[index]).max(0.0);
                if headroom <= 0.0001 {
                    continue;
                }
                let add = share.min(headroom);
                widths[index] += add;
                remaining = (remaining - add).max(0.0);
                progressed = true;
                if cleaned[index].max - widths[index] > 0.0001 {
                    next_indices.push(index);
                }
            }
            if !progressed {
                break;
            }
            grow_indices = next_indices;
        }
        // 没有可增长列或增长列都已到上限时仍保持总宽等于内容宽：尾列吸收剩余。
        if remaining > 0.0001 {
            widths[count - 1] += remaining;
        }
        return widths;
    }

    let total_capacity: f32 = cleaned
        .iter()
        .zip(widths.iter())
        .map(|(spec, width)| (width - spec.min).max(0.0))
        .sum();
    let deficit = sum_preferred - usable;
    if total_capacity > 0.0001 && deficit <= total_capacity + 0.0001 {
        let ratio = (deficit / total_capacity).clamp(0.0, 1.0);
        for (width, spec) in widths.iter_mut().zip(cleaned.iter()) {
            let capacity = (*width - spec.min).max(0.0);
            *width = (*width - capacity * ratio).clamp(spec.min, spec.max);
        }
        let actual: f32 = widths.iter().sum();
        let residual = usable - actual;
        if residual.abs() > 0.0001 {
            // 浮点误差或单列 clamp 后的极小残差：由尾列/首个有余量的列补齐。
            for index in (0..count).rev() {
                let next = widths[index] + residual;
                let bounded = next.clamp(cleaned[index].min, cleaned[index].max);
                if (bounded - (widths[index] + residual)).abs() <= 0.0001 {
                    widths[index] = bounded;
                    break;
                }
            }
        }
        return widths;
    }

    let sum_min: f32 = cleaned.iter().map(|spec| spec.min).sum();
    if sum_min > 0.0001 {
        let scale = usable / sum_min;
        cleaned.iter().map(|spec| spec.min * scale).collect()
    } else {
        let mut scaled = vec![0.0; count];
        scaled[count - 1] = usable;
        scaled
    }
}

/// 用当前实际列宽作为新的偏好宽，按给定约束归一化到新的可用宽。
#[must_use]
pub fn normalize_widths(
    widths: &[f32],
    specs: &[ColumnSpec],
    available_width: f32,
    spacing: f32,
) -> Vec<f32> {
    solve_widths(widths, specs, available_width, spacing)
}

/// 内部列边界的 x 坐标（`len == widths.len().saturating_sub(1)`）。
///
/// 边界位于第 i 列与第 i+1 列的间隙正中；最左/最右边界不在返回值中。
#[must_use]
pub fn boundary_positions(start_x: f32, widths: &[f32], spacing: f32) -> Vec<f32> {
    let spacing = finite_nonnegative(spacing);
    let mut x = start_x;
    let mut boundaries = Vec::with_capacity(widths.len().saturating_sub(1));
    for (index, width) in widths.iter().enumerate() {
        let right = x + finite_nonnegative(*width);
        if index + 1 < widths.len() {
            boundaries.push(right + spacing * 0.5);
        }
        x = right + spacing;
    }
    boundaries
}

/// 拖动第 `boundary` 条内部边界（第 boundary 列与第 boundary+1 列的边界）：
/// 左列 +delta、右列 -delta，按总位移与两列 min/max 夹紧；其余列不变，总宽不变。
#[must_use]
pub fn resize_adjacent(
    start_widths: &[f32],
    boundary: usize,
    delta: f32,
    specs: &[ColumnSpec],
) -> Vec<f32> {
    let mut widths: Vec<f32> = start_widths
        .iter()
        .map(|w| finite_nonnegative(*w))
        .collect();
    if boundary + 1 >= widths.len() || !delta.is_finite() {
        return widths;
    }
    let left_spec = specs
        .get(boundary)
        .copied()
        .unwrap_or_else(|| ColumnSpec::fixed(widths[boundary]));
    let right_spec = specs
        .get(boundary + 1)
        .copied()
        .unwrap_or_else(|| ColumnSpec::fixed(widths[boundary + 1]));
    let left = widths[boundary];
    let right = widths[boundary + 1];
    let left_min = finite_nonnegative(left_spec.min).min(left);
    let right_min = finite_nonnegative(right_spec.min).min(right);
    let left_max = clean_max(left_spec.max).max(left);
    let right_max = clean_max(right_spec.max).max(right);
    let lower = (left_min - left).max(right - right_max);
    let upper = (left_max - left).min(right - right_min);
    let clamped = if lower <= upper {
        delta.clamp(lower, upper)
    } else {
        0.0
    };
    widths[boundary] = left + clamped;
    widths[boundary + 1] = right - clamped;
    widths
}

#[derive(Debug, Clone)]
struct ActiveDrag {
    boundary: usize,
    start_pointer_x: f32,
    start_widths: Vec<f32>,
}

/// 表格列布局的跨帧状态（存放在 egui 临时数据中，不直接写盘）。
#[derive(Debug, Clone, Default)]
pub struct ColumnLayoutState {
    widths: Vec<f32>,
    applied_preferred: Vec<f32>,
    available: f32,
    spacing: f32,
    specs: Vec<ColumnSpec>,
    drag: Option<ActiveDrag>,
}

fn vectors_close(left: &[f32], right: &[f32]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .all(|(a, b)| (a - b).abs() <= 0.01)
}

impl ColumnLayoutState {
    /// 当前列宽（只读）。
    #[must_use]
    pub fn widths(&self) -> &[f32] {
        &self.widths
    }

    /// 是否有进行中的列宽拖动。
    #[must_use]
    pub fn is_dragging(&self) -> bool {
        self.drag.is_some()
    }

    /// 本帧应使用的列宽。
    ///
    /// - 外部偏好宽（默认/已保存列宽）变化：重新按偏好宽求解；
    /// - 偏好宽不变但窗口/间距/约束变化：用当前实际列宽归一化重排，保留用户拖动比例；
    /// - 否则沿用当前列宽（含进行中的拖动结果）。
    pub fn widths_for(
        &mut self,
        specs: &[ColumnSpec],
        preferred_widths: &[f32],
        available_width: f32,
        spacing: f32,
    ) -> Vec<f32> {
        let count = specs.len();
        let preferred: Vec<f32> = (0..count)
            .map(|index| {
                preferred_widths
                    .get(index)
                    .copied()
                    .unwrap_or(specs[index].preferred)
            })
            .collect();
        let preferred_changed = self.widths.len() != count
            || self.applied_preferred.len() != count
            || !vectors_close(&self.applied_preferred, &preferred);
        if preferred_changed {
            self.widths = solve_widths(&preferred, specs, available_width, spacing);
            self.applied_preferred = preferred;
            self.available = available_width;
            self.spacing = spacing;
            self.specs = specs.to_vec();
            self.drag = None;
        } else if (self.available - available_width).abs() > 0.01
            || (self.spacing - spacing).abs() > 0.01
            || self.specs != specs
        {
            self.widths = normalize_widths(&self.widths, specs, available_width, spacing);
            self.available = available_width;
            self.spacing = spacing;
            self.specs = specs.to_vec();
            self.drag = None;
        }
        self.widths.clone()
    }

    /// 与 [`Self::widths_for`] 相同地保留进行中的拖动结果，但窗口/间距/约束变化时
    /// 重新按外部偏好宽求解（已保存列宽/默认列宽），而不是沿用旧窗口的弹性列宽。
    pub fn widths_for_preferred(
        &mut self,
        specs: &[ColumnSpec],
        preferred_widths: &[f32],
        available_width: f32,
        spacing: f32,
    ) -> Vec<f32> {
        let count = specs.len();
        let preferred: Vec<f32> = (0..count)
            .map(|index| {
                preferred_widths
                    .get(index)
                    .copied()
                    .unwrap_or(specs[index].preferred)
            })
            .collect();
        let layout_changed = self.widths.len() != count
            || self.applied_preferred.len() != count
            || !vectors_close(&self.applied_preferred, &preferred)
            || (self.available - available_width).abs() > 0.01
            || (self.spacing - spacing).abs() > 0.01
            || self.specs != specs;
        if layout_changed {
            self.widths = solve_widths(&preferred, specs, available_width, spacing);
            self.applied_preferred = preferred;
            self.available = available_width;
            self.spacing = spacing;
            self.specs = specs.to_vec();
            self.drag = None;
        }
        self.widths.clone()
    }
}

/// 表头拖拽处理结果。
#[derive(Debug, Clone, Default)]
pub struct HeaderResizeOutcome {
    /// 本次拖动在主键释放时提交的最终列宽（每次拖动仅返回一次）。
    pub committed: Option<Vec<f32>>,
    /// 是否仍有进行中的拖动（指针离开表头仍为 true）。
    pub active: bool,
    /// 当前悬停的内部边界序号（0..N-1）。
    pub hovered: Option<usize>,
}

/// 注册表头内部 N-1 条分隔线的拖动交互并推进状态机。
///
/// 仅在 `header_rect` 的表头带内、内部边界左右各 [`COLUMN_RESIZE_HIT_HALF_WIDTH`] 内起拖；
/// 已开始拖动后不再依赖指针是否仍在表头。仅悬停命中手柄或正在拖动时设置
/// `CursorIcon::ResizeColumn`；本函数不绘制任何线、填充或文字。
pub fn handle_header_resize(
    ui: &egui::Ui,
    id: egui::Id,
    state: &mut ColumnLayoutState,
    specs: &[ColumnSpec],
    header_rect: egui::Rect,
    spacing: f32,
) -> HeaderResizeOutcome {
    let mut outcome = HeaderResizeOutcome::default();
    if state.widths.is_empty() || state.widths.len() != specs.len() || !header_rect.is_positive() {
        return outcome;
    }
    let ctx = ui.ctx();
    let pointer_pos = ctx.input(|input| input.pointer.latest_pos());
    let released = ctx.input(|input| input.pointer.any_released());

    if let Some(drag) = state.drag.clone() {
        if let Some(pos) = pointer_pos {
            state.widths = resize_adjacent(
                &drag.start_widths,
                drag.boundary,
                pos.x - drag.start_pointer_x,
                specs,
            );
        }
        if released {
            let widths = state.widths.clone();
            state.drag = None;
            outcome.committed = Some(widths);
        }
    } else if !released {
        let boundaries = boundary_positions(header_rect.left(), &state.widths, spacing);
        let mut hovered = None;
        for (boundary, boundary_x) in boundaries.iter().enumerate() {
            let hit_rect = egui::Rect::from_min_max(
                egui::pos2(boundary_x - COLUMN_RESIZE_HIT_HALF_WIDTH, header_rect.top()),
                egui::pos2(
                    boundary_x + COLUMN_RESIZE_HIT_HALF_WIDTH,
                    header_rect.bottom(),
                ),
            );
            let response = ui.interact(
                hit_rect,
                id.with(("column-resize-boundary", boundary)),
                egui::Sense::CLICK | egui::Sense::DRAG,
            );
            if response.hovered() {
                hovered = Some(boundary);
            }
            if response.drag_started() {
                let start_pointer_x = ctx
                    .input(|input| input.pointer.press_origin())
                    .map_or(*boundary_x, |origin| origin.x);
                let drag = ActiveDrag {
                    boundary,
                    start_pointer_x,
                    start_widths: state.widths.clone(),
                };
                if let Some(pos) = pointer_pos {
                    state.widths = resize_adjacent(
                        &drag.start_widths,
                        drag.boundary,
                        pos.x - drag.start_pointer_x,
                        specs,
                    );
                }
                state.drag = Some(drag);
                hovered = Some(boundary);
                break;
            }
        }
        outcome.hovered = hovered;
    }
    outcome.active = state.drag.is_some();
    if outcome.active || outcome.hovered.is_some() {
        ctx.set_cursor_icon(egui::CursorIcon::ResizeColumn);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn solve_grows_last_column_and_keeps_total_width() {
        let specs = [
            ColumnSpec {
                preferred: 200.0,
                min: 100.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec {
                preferred: 100.0,
                min: 50.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec::growable(120.0, 80.0),
        ];
        let widths = solve_widths(&[200.0, 100.0, 120.0], &specs, 1000.0, 8.0);
        assert_eq!(widths[0], 200.0);
        assert_eq!(widths[1], 100.0);
        assert!((widths[2] - 684.0).abs() <= 0.01, "{widths:?}");
        let total: f32 = widths.iter().sum::<f32>() + 8.0 * 2.0;
        assert!((total - 1000.0).abs() <= 0.01, "total={total}");
    }

    #[test]
    fn content_width_deducts_scrollbar_reserve_without_overflowing() {
        assert!((content_width(500.0, 10.0) - 490.0).abs() <= 0.001);
        assert_eq!(content_width(0.0, 10.0), 0.0);
        assert_eq!(content_width(8.0, 10.0), 0.0);
        assert_eq!(content_width(500.0, 0.0), 500.0);
        assert!((content_width(500.0, -4.0) - 500.0).abs() <= 0.001);
        assert!((content_width(f32::NAN, 10.0) - 0.0).abs() <= 0.001);
        assert!((content_width(500.0, f32::NAN) - 500.0).abs() <= 0.001);
    }

    #[test]
    fn solve_shares_extra_between_grow_columns_and_respects_max() {
        let specs = [
            ColumnSpec {
                preferred: 50.0,
                min: 20.0,
                max: 100.0,
                grow: true,
            },
            ColumnSpec {
                preferred: 50.0,
                min: 20.0,
                max: f32::INFINITY,
                grow: true,
            },
            ColumnSpec::fixed(50.0),
        ];
        let widths = solve_widths(&[50.0, 50.0, 50.0], &specs, 400.0, 0.0);
        assert!((widths[0] - 100.0).abs() <= 0.01, "{widths:?}");
        assert!((widths[1] - 250.0).abs() <= 0.01, "{widths:?}");
        assert!((widths[2] - 50.0).abs() <= 0.01, "{widths:?}");
        assert!((widths.iter().sum::<f32>() - 400.0).abs() <= 0.01);
    }

    #[test]
    fn solve_shrinks_proportionally_then_scales_below_minimums() {
        let specs = [
            ColumnSpec {
                preferred: 200.0,
                min: 100.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec {
                preferred: 100.0,
                min: 50.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec::growable(100.0, 50.0),
        ];
        let shrink = solve_widths(&[200.0, 100.0, 100.0], &specs, 300.0, 0.0);
        assert!((shrink[0] - 150.0).abs() <= 0.01, "{shrink:?}");
        assert!((shrink[1] - 75.0).abs() <= 0.01, "{shrink:?}");
        assert!((shrink[2] - 75.0).abs() <= 0.01, "{shrink:?}");
        assert!((shrink.iter().sum::<f32>() - 300.0).abs() <= 0.01);

        let below = solve_widths(&[200.0, 100.0, 100.0], &specs, 180.0, 0.0);
        assert!((below[0] - 90.0).abs() <= 0.01, "{below:?}");
        assert!((below[1] - 45.0).abs() <= 0.01, "{below:?}");
        assert!((below[2] - 45.0).abs() <= 0.01, "{below:?}");
        assert!((below.iter().sum::<f32>() - 180.0).abs() <= 0.01);

        let zero = solve_widths(&[200.0, 100.0, 100.0], &specs, 0.0, 0.0);
        assert!(zero.iter().all(|width| *width == 0.0));
    }

    #[test]
    fn solve_clamps_saved_widths_to_constraints_and_fills_tail() {
        let specs = [
            ColumnSpec {
                preferred: 200.0,
                min: 100.0,
                max: 300.0,
                grow: false,
            },
            ColumnSpec {
                preferred: 100.0,
                min: 50.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec::growable(100.0, 50.0),
        ];
        let widths = solve_widths(&[10_000.0, 0.0, 100.0], &specs, 500.0, 0.0);
        assert!((widths[0] - 300.0).abs() <= 0.01, "{widths:?}");
        assert!((widths[1] - 50.0).abs() <= 0.01, "{widths:?}");
        assert!((widths[2] - 150.0).abs() <= 0.01, "{widths:?}");
        assert!((widths.iter().sum::<f32>() - 500.0).abs() <= 0.01);
    }

    #[test]
    fn resize_adjacent_transfers_width_and_clamps_min_max() {
        let specs = [
            ColumnSpec {
                preferred: 200.0,
                min: 140.0,
                max: 220.0,
                grow: false,
            },
            ColumnSpec {
                preferred: 160.0,
                min: 60.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec::growable(120.0, 100.0),
        ];
        let start = [200.0, 160.0, 120.0];
        let moved = resize_adjacent(&start, 0, 10.0, &specs);
        assert!((moved[0] - 210.0).abs() <= 0.01);
        assert!((moved[1] - 150.0).abs() <= 0.01);
        assert!((moved[2] - 120.0).abs() <= 0.01);

        let max_clamped = resize_adjacent(&start, 0, 1000.0, &specs);
        assert!((max_clamped[0] - 220.0).abs() <= 0.01, "{max_clamped:?}");
        assert!((max_clamped[1] - 140.0).abs() <= 0.01, "{max_clamped:?}");
        assert!((max_clamped.iter().sum::<f32>() - start.iter().sum::<f32>()).abs() <= 0.01);

        let min_clamped = resize_adjacent(&start, 0, -1000.0, &specs);
        assert!((min_clamped[0] - 140.0).abs() <= 0.01, "{min_clamped:?}");
        assert!((min_clamped[1] - 220.0).abs() <= 0.01, "{min_clamped:?}");
        assert!((min_clamped.iter().sum::<f32>() - start.iter().sum::<f32>()).abs() <= 0.01);

        let invalid = resize_adjacent(&start, 2, 50.0, &specs);
        assert_eq!(invalid, start);
        let nan = resize_adjacent(&start, 0, f32::NAN, &specs);
        assert_eq!(nan, start);
    }

    #[test]
    fn boundary_positions_are_only_internal() {
        let boundaries = boundary_positions(10.0, &[100.0, 50.0, 70.0], 8.0);
        assert_eq!(boundaries.len(), 2, "3 列只有 2 条内部边界");
        assert!((boundaries[0] - 114.0).abs() <= 0.01, "{boundaries:?}");
        assert!((boundaries[1] - 172.0).abs() <= 0.01, "{boundaries:?}");
        assert!(boundary_positions(10.0, &[100.0], 8.0).is_empty());
        assert!(boundary_positions(10.0, &[], 8.0).is_empty());
    }

    #[test]
    fn state_keeps_dragged_widths_and_reflows_on_available_width_change() {
        let specs = [
            ColumnSpec {
                preferred: 200.0,
                min: 100.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec {
                preferred: 100.0,
                min: 50.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec::growable(100.0, 50.0),
        ];
        let preferred = [200.0, 100.0, 100.0];
        let mut state = ColumnLayoutState::default();
        let initial = state.widths_for(&specs, &preferred, 500.0, 0.0);
        assert!((initial[2] - 200.0).abs() <= 0.01, "{initial:?}");

        // 模拟拖动后保留当前宽度（偏好宽未变化）。
        state.widths = vec![240.0, 60.0, 200.0];
        let kept = state.widths_for(&specs, &preferred, 500.0, 0.0);
        assert_eq!(kept, vec![240.0, 60.0, 200.0]);

        // 窗口变窄：按当前宽度归一化到新内容宽，总宽严格相等。
        let reflowed = state.widths_for(&specs, &preferred, 300.0, 0.0);
        assert!(
            (reflowed.iter().sum::<f32>() - 300.0).abs() <= 0.01,
            "{reflowed:?}"
        );
        assert!(reflowed.iter().all(|width| *width > 0.0), "{reflowed:?}");

        // 外部偏好宽变化（例如加载保存列宽）覆盖当前宽度。
        let restored = state.widths_for(&specs, &[210.0, 90.0, 100.0], 500.0, 0.0);
        assert!((restored[0] - 210.0).abs() <= 0.01, "{restored:?}");
        assert!((restored[2] - 200.0).abs() <= 0.01, "{restored:?}");
    }

    #[test]
    fn preferred_reflow_resets_to_saved_widths_on_window_resize() {
        let specs = [
            ColumnSpec {
                preferred: 200.0,
                min: 100.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec {
                preferred: 100.0,
                min: 50.0,
                max: f32::INFINITY,
                grow: false,
            },
            ColumnSpec::growable(100.0, 50.0),
        ];
        let preferred = [200.0, 100.0, 100.0];
        let mut state = ColumnLayoutState::default();
        let wide = state.widths_for_preferred(&specs, &preferred, 800.0, 0.0);
        assert!((wide[2] - 500.0).abs() <= 0.01, "{wide:?}");
        let narrow = state.widths_for_preferred(&specs, &preferred, 400.0, 0.0);
        assert_eq!(narrow, vec![200.0, 100.0, 100.0]);

        // 已有拖动宽度在可用宽不变时保留；已保存偏好宽变化时按新保存值重排。
        state.widths = vec![230.0, 70.0, 100.0];
        let kept = state.widths_for_preferred(&specs, &preferred, 400.0, 0.0);
        assert_eq!(kept, vec![230.0, 70.0, 100.0]);
        let restored = state.widths_for_preferred(&specs, &[220.0, 80.0, 100.0], 500.0, 0.0);
        assert_eq!(restored, vec![220.0, 80.0, 200.0]);
    }
}
