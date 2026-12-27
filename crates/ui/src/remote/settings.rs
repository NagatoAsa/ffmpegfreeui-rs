//! 设置后端端口（`GET/PATCH /settings`、`PUT /queue/recovery`、本地 UI 偏好）。
//!
//! 原生未安装时 `app.rs` 继续走既有 `DataPaths`/`SaveSettings` 流程；wasm 由
//! `HttpSettingsBackend` 实现（ETag/409/422、白名单 PATCH、localStorage UI 偏好）。

use std::sync::{Arc, OnceLock};

use ffmpegfreeui_rs_core::settings::{Settings, ThemeMode};

/// Web 端本地 UI 偏好（存 localStorage 键 `ffmpegfreeui.web.ui.v1`，不写入
/// `Settings.json`；不含窗口/后端/数据路径/密码/令牌等桌面专属或敏感字段）。
///
/// 与 `core::settings::UiSettings` 不同：仅保留 Web 可生效的 UI 偏好。
#[derive(Debug, Clone, PartialEq)]
pub struct UiSettings {
    /// 主题模式。
    pub theme: ThemeMode,
    /// 全局 UI 缩放（1.0 = 100%）。
    pub scale: f32,
    /// 界面字体族名（空串 = 内置字体）。
    pub font: String,
    /// 是否启用界面动画。
    pub animations: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            scale: 1.0,
            font: String::new(),
            animations: true,
        }
    }
}

impl UiSettings {
    /// 从 localStorage 文本解析（容错：缺省字段用默认值、未知字段忽略；
    /// 非 JSON 对象或非法文本返回 `None`）。
    #[must_use]
    pub fn from_json(text: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        let object = value.as_object()?;
        let defaults = Self::default();
        let theme = object
            .get("theme")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or(defaults.theme);
        let scale = object
            .get("scale")
            .and_then(serde_json::Value::as_f64)
            .map(|value| value as f32)
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(defaults.scale);
        let font = object
            .get("font")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or(defaults.font);
        let animations = object
            .get("animations")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(defaults.animations);
        Some(Self {
            theme,
            scale,
            font,
            animations,
        })
    }

    /// 序列化为 localStorage JSON（只包含 Web UI 偏好：`theme`/`scale`/`font`/
    /// `animations`）。
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::json!({
            "theme": self.theme,
            "scale": self.scale,
            "font": self.font,
            "animations": self.animations,
        })
        .to_string()
    }
}

/// 设置后端 → UI 事件（`take_events()` 按产生顺序 FIFO 返回并清空）。
#[derive(Debug, Clone, PartialEq)]
pub enum SettingsEvent {
    /// 初始加载完成。
    Loaded {
        /// 服务器设置。
        settings: Settings,
        /// 当前 revision（SHA-256 小写十六进制）。
        revision: String,
    },
    /// 保存成功。
    Saved {
        /// 保存后的服务器设置。
        settings: Settings,
        /// 新 revision。
        revision: String,
    },
    /// ETag/revision 冲突（HTTP 409）；`current_revision` 来自
    /// `details.current_revision`。
    Conflict {
        /// 服务器当前 revision。
        current_revision: String,
    },
    /// 字段级校验错误（HTTP 422）。
    FieldError {
        /// 字段路径（如 `queue.concurrency`）。
        field: String,
        /// 中文错误消息。
        message: String,
    },
    /// 自恢复开关已更新。
    SelfRecovery {
        /// 目标开关值。
        enabled: bool,
        /// 新 revision。
        revision: String,
    },
    /// 操作失败（`op` 为操作名：`load`/`save`/`self_recovery` 等）。
    Failed {
        /// 失败的操作名。
        op: String,
        /// 中文错误消息。
        message: String,
    },
}

/// 设置/自恢复/本地 UI 偏好后端。
pub trait SettingsBackend: Send + Sync {
    /// 请求初始设置（`GET /settings`）。
    fn request_initial(&self);
    /// 保存队列/行为变更（仅 PATCH 白名单字段）。
    fn save_queue_and_behavior(&self, settings: &Settings);
    /// 设置编码队列自恢复开关（`PUT /queue/recovery`）。
    fn set_self_recovery(&self, enabled: bool);
    /// 取走全部待处理事件（FIFO）。
    fn take_events(&self) -> Vec<SettingsEvent>;
    /// 当前服务器设置 revision（尚未加载时 `None`）。
    fn revision(&self) -> Option<String>;
    /// 读取本地 UI 偏好（`None` = 尚未保存/损坏）。
    fn load_local_ui(&self) -> Option<UiSettings>;
    /// 保存本地 UI 偏好。
    fn save_local_ui(&self, settings: &UiSettings);
}

static SETTINGS_BACKEND: OnceLock<Arc<dyn SettingsBackend>> = OnceLock::new();

/// 安装设置后端（全局一次）；已安装时返回传入的 `Arc`。
pub fn install_settings_backend(
    backend: Arc<dyn SettingsBackend>,
) -> Result<(), Arc<dyn SettingsBackend>> {
    SETTINGS_BACKEND.set(backend)
}

/// 当前设置后端（未安装 = `None`）。
#[must_use]
pub fn settings_backend() -> Option<Arc<dyn SettingsBackend>> {
    SETTINGS_BACKEND.get().cloned()
}
