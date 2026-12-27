//! FFmpeg 版本管理/能力 API DTO（接口契约）。
//!
//! 路径字符串为规范化目录/可执行文件文本；功能键为 `core::ffmpeg::FfmpegFeature::id()`
//! 的 8 个稳定 id（`primary_encode`/`media_info`/`debug_player`/`concat`/`mux`/`extract`/
//! `quality`/`bitrate`）。`revision` 为设置文件字节 SHA-256（不带引号）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 一个功能解析出的程序路径（`GET /ffmpeg` 的 `resolved[]`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegResolvedDto {
    /// 功能稳定 id。
    pub feature: String,
    /// 解析出的 ffmpeg 路径（缺失时为空串）。
    pub ffmpeg: String,
    /// 解析出的 ffprobe 路径（缺失时为空串）。
    pub ffprobe: String,
}

/// `GET /ffmpeg`、`PUT /ffmpeg/versions` 响应。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegStateDto {
    /// 用户登记的自定义目录（顺序即 UI 顺序）。
    #[serde(default)]
    pub custom_dirs: Vec<String>,
    /// 功能 → 目录（键为功能稳定 id，值为规范化目录字符串）。
    #[serde(default)]
    pub feature_assignments: BTreeMap<String, String>,
    /// 8 个功能当前解析结果。
    #[serde(default)]
    pub resolved: Vec<FfmpegResolvedDto>,
    /// 当前设置 revision。
    pub revision: String,
}

/// 扫描结果来源分组（对应 `platform::ffmpeg_versions::VersionGroup`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FfmpegVersionGroup {
    /// 当前目录（cwd / 程序目录 / 便携目录）。
    #[default]
    CurrentDir,
    /// 环境变量 PATH。
    Environment,
    /// 用户自定义目录。
    Custom,
}

/// FFmpeg 组件（`ffmpeg` / `ffprobe` / `ffplay`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FfmpegComponentDto {
    /// ffmpeg。
    Ffmpeg,
    /// ffprobe。
    Ffprobe,
    /// ffplay。
    Ffplay,
}

/// 一个候选目录的扫描结果（对应平台 `FfmpegVersionEntry`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegVersionEntryDto {
    /// 规范化后的目录字符串。
    pub folder: String,
    /// 来源分组。
    pub group: FfmpegVersionGroup,
    /// 版本 token（`None` = 未读到版本，序列化时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 目录中存在的组件（ffmpeg、ffprobe、ffplay 顺序）。
    #[serde(default)]
    pub components: Vec<FfmpegComponentDto>,
    /// 是否共享构建（`--enable-shared`）。
    pub shared: bool,
    /// 是否可用（等价于 `version.is_some()`）。
    pub available: bool,
}

/// `POST /ffmpeg/scan` 请求：`{directories?}`（不写设置）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegScanRequest {
    /// 要扫描的目录（缺省/空 = 平台默认候选集）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directories: Option<Vec<String>>,
}

/// `POST /ffmpeg/scan` 响应：`{entries}`（不写设置）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegScanResponse {
    /// 扫描结果条目。
    #[serde(default)]
    pub entries: Vec<FfmpegVersionEntryDto>,
}

/// `PUT /ffmpeg/versions` 请求：`{custom_dirs, feature_assignments}`。
///
/// `feature_assignments` 的值为 `Some(dir)` 表示分配，`None`（JSON `null`）表示删除该功能的
/// 显式分配；未知功能/非法值返回 422。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FfmpegVersionsUpdate {
    /// 自定义目录列表（规范化/去重后处理）。
    pub custom_dirs: Vec<String>,
    /// 功能 → 目录（`null` 删除分配）。
    pub feature_assignments: BTreeMap<String, Option<String>>,
}

/// `GET /ffmpeg/capabilities` 响应（能力探测缓存结果）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitiesDto {
    /// 功能稳定 id（默认 `primary_encode`）。
    pub feature: String,
    /// 探测使用的 ffmpeg 路径。
    pub ffmpeg: String,
    /// ffmpeg 版本文本。
    pub version: String,
    /// 可用编码器名（排序固定）。
    #[serde(default)]
    pub encoders: Vec<String>,
    /// 可用滤镜名。
    #[serde(default)]
    pub filters: Vec<String>,
    /// 硬件加速方式。
    #[serde(default)]
    pub hwaccels: Vec<String>,
    /// 容器/格式名。
    #[serde(default)]
    pub formats: Vec<String>,
    /// 扫描到的 libvmaf 模型名。
    #[serde(default)]
    pub vmaf_models: Vec<String>,
    /// libvmaf 是否支持 HDR 模型（zimg）。
    pub vmaf_hdr: bool,
    /// 是否支持 `libvmaf_cuda`。
    pub vmaf_cuda: bool,
}
