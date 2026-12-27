//! E2E 测试锚点（仅在 `e2e` feature 下编译；生产构建不包含本模块）。
//!
//! 页面在渲染控件后调用 [`record_control`] 记录控件矩形；`ui-web` 在 `e2e` 构建中
//! 每帧读取 [`controls`] 写入 `window.__ffmpegfreeuiE2E.controls()`，供 Playwright
//! 定位/点击。矩形坐标是 egui 逻辑点（`[min.x, min.y, max.x, max.y]`），由 `ui-web`
//! 按 `pixels_per_point` 换算为浏览器坐标。

use std::sync::{Mutex, OnceLock};

use egui::Rect;

/// 单条控件记录：`(名称, [min.x, min.y, max.x, max.y])`。
type ControlRect = (String, [f32; 4]);
/// 全局控件记录表。
type ControlStore = Mutex<Vec<ControlRect>>;

/// 已记录控件：`(名称, [min.x, min.y, max.x, max.y])`（插入顺序；同名保留最新矩形）。
static CONTROLS: OnceLock<ControlStore> = OnceLock::new();

fn store() -> &'static ControlStore {
    CONTROLS.get_or_init(|| Mutex::new(Vec::new()))
}

/// 记录/更新一个命名控件的矩形（egui 逻辑点）。
pub fn record_control(name: &str, rect: Rect) {
    let value = [rect.min.x, rect.min.y, rect.max.x, rect.max.y];
    let mut controls = store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((_, existing)) = controls.iter_mut().find(|(existing, _)| existing == name) {
        *existing = value;
    } else {
        controls.push((name.to_owned(), value));
    }
}

/// 当前全部控件矩形快照（插入顺序；同名只保留最新矩形）。
#[must_use]
pub fn controls() -> Vec<(String, [f32; 4])> {
    store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// 清空全部已记录控件（e2e 每页/每用例可重置）。
pub fn clear() {
    store()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}
