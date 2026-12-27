//! 播放器后端端口（Web：`<video>`/`<audio>` DOM 覆盖层）。
//!
//! 原生未安装时调试播放器页走本机 ffmpeg/ffplay；wasm 由 `DomPlayer` 实现
//! （`src=/api/v1/media?path=`，Range/同源 Cookie，无 ffplay/后台音频）。

use std::path::Path;
use std::sync::{Arc, OnceLock};

use egui::Rect;

/// 播放器状态。
#[derive(Debug, Clone, PartialEq, Default)]
pub enum PlayerState {
    /// 未打开媒体（初始/已关闭）。
    #[default]
    Closed,
    /// 正在加载/打开媒体。
    Loading,
    /// 元数据已加载，等待播放。
    Ready,
    /// 正在播放。
    Playing,
    /// 已暂停。
    Paused,
    /// 播放结束。
    Ended,
    /// 错误（中文原因）。
    Error(String),
}

/// 播放器状态视图（UI 每帧读取；`duration`/`position` 未知时为 `None`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PlayerStatusView {
    /// 当前状态。
    pub state: PlayerState,
    /// 媒体总时长（秒）。
    pub duration: Option<f64>,
    /// 当前播放位置（秒）。
    pub position: Option<f64>,
}

/// 浏览器 HTML 播放器端口。
pub trait HtmlPlayer: Send + Sync {
    /// 打开媒体路径（`/api/v1/media?path=`）并开始加载；不自动播放。
    fn open(&self, path: &Path) -> Result<(), String>;
    /// 停止并移除 DOM 播放器（离开页面/登出/401/刷新时调用）。
    fn close(&self);
    /// 设置覆盖内容区的矩形（egui 逻辑点）与 `pixels_per_point`。
    fn set_rect(&self, rect: Rect, ppp: f32);
    /// 临时隐藏/恢复 DOM 覆盖层（例如打开共享 `FilePicker` 时避免播放器遮挡模态窗口）。
    /// 默认无操作（兼容既有实现/测试假端口）；不改变播放状态。
    fn set_overlay_hidden(&self, _hidden: bool) {}
    /// 当前状态。
    fn status(&self) -> PlayerStatusView;
    /// 跳转到指定秒。
    fn seek(&self, position_secs: f64);
    /// 播放。
    fn play(&self);
    /// 暂停。
    fn pause(&self);
}

static HTML_PLAYER: OnceLock<Arc<dyn HtmlPlayer>> = OnceLock::new();

/// 安装 HTML 播放器（全局一次）；已安装时返回传入的 `Arc`。
pub fn install_html_player(player: Arc<dyn HtmlPlayer>) -> Result<(), Arc<dyn HtmlPlayer>> {
    HTML_PLAYER.set(player)
}

/// 当前 HTML 播放器（未安装 = `None`）。
#[must_use]
pub fn html_player() -> Option<Arc<dyn HtmlPlayer>> {
    HTML_PLAYER.get().cloned()
}
