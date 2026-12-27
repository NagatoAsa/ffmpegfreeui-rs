//! FFmpeg 版本管理/能力后端端口（`/ffmpeg`、`/ffmpeg/scan`、`/ffmpeg/versions`、
//! `/ffmpeg/capabilities`）。
//!
//! 原生未安装时版本页/`UiCommand::{RecheckFfmpeg,ScanFfmpegVersions}` 走原有本地流程；
//! wasm 由 `HttpFfmpegBackend` 实现（容器内路径输入、服务端扫描、8 功能分配）。
//! `GET /ffmpeg` 的 revision 由实现内部保存用于 `PUT /ffmpeg/versions` 的 `If-Match`
//! （`FfmpegStateData` 不包含 revision 字段）。

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;
use ffmpegfreeui_rs_platform::ffmpeg::FfmpegCapabilities;

use crate::events::FfmpegVersionScanResult;
use crate::remote::settings::SettingsEvent;

/// FFmpeg 页面状态数据（由 `GET /ffmpeg` 映射，或 8 功能分配本地派生）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegStateData {
    /// 8 个功能当前解析出的 ffmpeg/ffprobe 路径表。
    pub resolved: FeatureProgramsTable,
    /// 用户登记的自定义目录（顺序即 UI 顺序）。
    pub custom_dirs: Vec<String>,
    /// 功能 → 目录（键为 `FfmpegFeature::id()` 稳定 id）。
    pub feature_assignments: BTreeMap<String, String>,
}

/// FFmpeg 后端 → UI 事件（`take_events()` 按产生顺序 FIFO 返回并清空）。
#[derive(Debug, Clone, PartialEq)]
pub enum FfmpegEvent {
    /// 状态已加载/刷新（`GET /ffmpeg` 或保存后的解析结果）。
    State {
        /// 状态数据。
        data: FfmpegStateData,
    },
    /// 扫描完成（过期代次由 UI/实现丢弃）。
    ScanFinished {
        /// 扫描代次。
        generation: u64,
        /// 扫描结果。
        result: FfmpegVersionScanResult,
    },
    /// 能力探测完成。
    Capabilities {
        /// 能力请求代次。
        generation: u64,
        /// 能力结果或中文错误原因。
        result: Result<FfmpegCapabilities, String>,
    },
    /// 版本设置保存成功后的状态。
    VersionsSaved {
        /// 保存后的状态数据。
        data: FfmpegStateData,
    },
    /// 操作失败（`op` 为操作名：`state`/`scan`/`save_versions`/`capabilities` 等）。
    Failed {
        /// 失败的操作名。
        op: String,
        /// 中文错误消息。
        message: String,
    },
}

/// FFmpeg 版本/能力后端。
pub trait FfmpegBackend: Send + Sync {
    /// 请求当前状态（`GET /ffmpeg`）。
    fn request_state(&self);
    /// 扫描指定目录（`dirs` 为空 = 服务端默认候选集）；`generation` 用于丢弃过期结果。
    fn scan(&self, generation: u64, dirs: &[String]);
    /// 保存版本设置（`PUT /ffmpeg/versions`，带当前 revision 的 `If-Match`）。
    fn save_versions(&self, settings: &FfmpegVersionSettings);
    /// 请求指定功能的能力（`GET /ffmpeg/capabilities`）。
    fn request_capabilities(&self, feature: FfmpegFeature, generation: u64);
    /// 最近一次已知状态（尚未加载时 `None`）。
    fn state(&self) -> Option<FfmpegStateData>;
    /// 取走全部待处理事件（FIFO）。
    fn take_events(&self) -> Vec<FfmpegEvent>;
    /// 设置 revision 已更新（`SettingsEvent::{Loaded,Saved,SelfRecovery}`）：
    /// 同步 FFmpeg 保存使用的 `If-Match` 基线。
    ///
    /// 默认无操作（原生/旧实现不安装 FFmpeg 后端）；实现不得触发事件，也不得
    /// 覆盖页面未保存的本地编辑。
    fn sync_settings_revision(&self, _revision: &str) {}
    /// 设置快照已更新（`SettingsEvent::{Loaded,Saved}`）：同步 revision 与
    /// FFmpeg 设置基线（不触发事件、不覆盖本地未保存编辑）。
    fn sync_settings_baseline(&self, _revision: &str, _settings: &FfmpegVersionSettings) {}
}

static FFMPEG_BACKEND: OnceLock<Arc<dyn FfmpegBackend>> = OnceLock::new();

/// 安装 FFmpeg 后端（全局一次）；已安装时返回传入的 `Arc`。
pub fn install_ffmpeg_backend(
    backend: Arc<dyn FfmpegBackend>,
) -> Result<(), Arc<dyn FfmpegBackend>> {
    FFMPEG_BACKEND.set(backend)
}

/// 当前 FFmpeg 后端（未安装 = `None`）。
#[must_use]
pub fn ffmpeg_backend() -> Option<Arc<dyn FfmpegBackend>> {
    FFMPEG_BACKEND.get().cloned()
}

/// 设置后端 revision 更新后同步 FFmpeg 后端基线（Web 壳在应用设置事件时调用）。
///
/// - `Loaded`/`Saved`：同步 revision 与 `settings.ffmpeg_versions` 基线；
/// - `SelfRecovery`：只同步 revision（FFmpeg 设置未变）；
/// - 其它事件不处理。
///
/// 返回是否找到并同步了 FFmpeg 后端。同步本身不触发事件、不写本地文件，也不
/// 覆盖页面未保存的编辑。
#[must_use]
pub fn sync_ffmpeg_settings_event(event: &SettingsEvent) -> bool {
    let Some(backend) = ffmpeg_backend() else {
        return false;
    };
    match event {
        SettingsEvent::Loaded { settings, revision }
        | SettingsEvent::Saved { settings, revision } => {
            backend.sync_settings_baseline(revision, &settings.ffmpeg_versions);
            true
        }
        SettingsEvent::SelfRecovery { revision, .. } => {
            backend.sync_settings_revision(revision);
            true
        }
        SettingsEvent::Conflict { .. }
        | SettingsEvent::FieldError { .. }
        | SettingsEvent::Failed { .. } => false,
    }
}
