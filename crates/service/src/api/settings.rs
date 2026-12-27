//! 设置、revision 与自恢复 API DTO（接口契约）。
//!
//! - 白名单固定为 [`SETTINGS_PATCH_WHITELIST`] 的 14 个 `section.field`；
//! - `PATCH /settings` 请求体用 [`SettingsWrite`]（只允许 `queue`/`behavior` 两节的
//!   白名单字段，未知字段与 `queue.self_recovery_enabled` 由 `deny_unknown_fields` 拒绝）；
//! - 行为枚举在 PATCH 请求中用 **3FUI 数值**（`failed_output_delete` 0/1/2、
//!   `system_state_while_running` 0/1/2、`reset_panel_on_return` 0/1、
//!   `task_name_obfuscation` 0/1/2）；合法性与取值范围由
//!   `SettingsService::apply_patch` 校验（本文件只冻结 JSON 形状）；
//! - `GET/PATCH /settings` 响应为 [`SettingsResponse`]（`settings` 保持 core `Settings`
//!   既有 JSON：行为枚举在响应中按 core serde 为 snake_case 字符串）；
//! - `/queue/recovery` 的响应/请求为 [`QueueRecoveryDto`] / [`QueueRecoveryUpdate`]。
//!
//! 注意：`SettingsService::apply_patch` 的返回类型也写作 `SettingsWrite`
//! （`{settings, revision}`）。本模块把 `SettingsWrite` 用于 PATCH 请求体；
//! 写结果请使用 [`SettingsResponse`]（`service::settings` 可再导出或别名）。

use serde::{Deserialize, Serialize};

use ffmpegfreeui_rs_core::settings::Settings;

/// `PATCH /settings` 白名单（14 个 `section.field`，顺序固定）。
pub const SETTINGS_PATCH_WHITELIST: [&str; 14] = [
    "queue.concurrency",
    "queue.auto_start",
    "queue.refresh_interval_ms",
    "queue.log_keep",
    "queue.progress_log_keep",
    "queue.show_latest_log",
    "queue.log_performance",
    "queue.processor_affinity",
    "behavior.failed_output_delete",
    "behavior.play_finished_sound",
    "behavior.system_state_while_running",
    "behavior.reset_panel_on_return",
    "behavior.task_name_obfuscation",
    "behavior.open_standalone_panel_in_preset_manager",
];

/// `PATCH /settings` 的可写队列字段（全部可选，缺省不改）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QueueSettingsWrite {
    /// 并发任务数（仅接受 1..=10 整数，不静默夹取）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u32>,
    /// 队列自动开始。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_start: Option<bool>,
    /// 刷新间隔毫秒（仅接受 200/500/1000/2000/3000）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_interval_ms: Option<u64>,
    /// 日志保留条数（仅接受 100/500/1000/0）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_keep: Option<usize>,
    /// 进度日志保留条数（仅接受 0/100/200/300）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress_log_keep: Option<usize>,
    /// 任务名称下方显示最新日志。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_latest_log: Option<bool>,
    /// 任务日志显示性能计数器。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_performance: Option<bool>,
    /// 指定处理器核心（只接受现解析规则可解析的串）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub processor_affinity: Option<String>,
}

/// `PATCH /settings` 的可写行为字段（全部可选，缺省不改；枚举为 3FUI 数值）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BehaviorSettingsWrite {
    /// 失败输出处理：0=回收站、1=永久删除、2=不处理。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_output_delete: Option<i32>,
    /// 完成提示音。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_finished_sound: Option<bool>,
    /// 有任务时系统保持：0=阻止休眠、1=阻止显示器休眠、2=默认。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_state_while_running: Option<i32>,
    /// 返回参数面板时重置：0=保持当前页、1=切到参数总览。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_panel_on_return: Option<i32>,
    /// 任务名称混淆：0=不混淆、1=喵化、2=华强买瓜宇宙。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_name_obfuscation: Option<i32>,
    /// 独立参数面板打开时自动切到预设管理。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub open_standalone_panel_in_preset_manager: Option<bool>,
}

/// `PATCH /settings` 请求体（只允许 `queue`/`behavior` 两节的白名单字段）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SettingsWrite {
    /// 队列设置局部写。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueueSettingsWrite>,
    /// 行为设置局部写。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub behavior: Option<BehaviorSettingsWrite>,
}

/// `GET /settings`、`PATCH /settings` 响应（`revision` 为 Settings.json 字节 SHA-256）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsResponse {
    /// 完整设置（core `Settings` 既有 JSON 形状）。
    pub settings: Settings,
    /// 当前 revision（不带引号的 SHA-256 小写十六进制）。
    pub revision: String,
}

/// `GET /queue/recovery` 与 `PUT /queue/recovery` 响应。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueRecoveryDto {
    /// 是否启用编码队列自恢复。
    pub enabled: bool,
    /// 当前设置 revision。
    pub revision: String,
}

/// `PUT /queue/recovery` 请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueRecoveryUpdate {
    /// 目标开关值。
    pub enabled: bool,
}
