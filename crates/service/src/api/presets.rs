//! 预设、参数总览/命令行预览与 `preset-schema` 契约（已冻结）。
//!
//! `PresetV6` 本身保持 3FUI 中文键 JSON；本模块的 DTO 字段一律 snake_case。
//! `preset_schema()` 在 [`crate::preset_schema`] 实现并在此重导出。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ffmpegfreeui_rs_core::preset::PresetV6;

pub use crate::preset_schema::preset_schema;

/// 预设列表条目（`GET /presets` 的 `builtin`/`user`/`community` 元素）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetSummaryDto {
    /// 预设名称（用户预设为文件主名）。
    pub name: String,
    /// 备注（`预设备注`）。
    #[serde(default)]
    pub note: String,
}

/// 预设列表（`GET /presets`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetListDto {
    /// 内置预设（只读；`core::preset::builtin::builtin_presets` 12 个）。
    pub builtin: Vec<PresetSummaryDto>,
    /// 用户预设。
    pub user: Vec<PresetSummaryDto>,
    /// 社区预设（只读）。
    pub community: Vec<PresetSummaryDto>,
    /// 用户预设排序（`.preset-order.txt` 名称顺序）。
    pub order: Vec<String>,
}

/// 预设详情（`GET /presets/{source}/{name}`、`GET /presets/user/{name}` 等）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetDetailDto {
    /// 预设名称。
    pub name: String,
    /// 预设全文（3FUI 中文键 JSON）。
    pub preset: PresetV6,
}

/// 参数总览行（`overview[].category` ∈ `video`/`audio`/`other`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverviewLineDto {
    /// 单行显示文本（不含 CR/LF）。
    pub text: String,
    /// 类别：`video` / `audio` / `other`（core `OverviewCategory` 的 snake_case）。
    pub category: String,
}

/// 命令行高亮片段（`command.spans[]`；拼接后与 `command.text` 逐字相等）。
///
/// `kind` 为 core `queue::log::TokenKind` 的 snake_case：`error` / `warning` / `system` /
/// `input` / `output` / `stream_number` / `stream_type` / `key` / `value` / `format` /
/// `path` / `option` / `progress`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HighlightSpan {
    /// 片段文本。
    pub text: String,
    /// 语义颜色类别（字符串值见类型文档）。
    pub kind: String,
}

/// 预览命令行（`command`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetCommandPreviewDto {
    /// 完整命令行文本。
    pub text: String,
    /// 高亮片段（按顺序拼接等于 `text`）。
    #[serde(default)]
    pub spans: Vec<HighlightSpan>,
}

/// 预设预览（`POST /presets/preview` → `{overview, command, warnings}`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetPreviewDto {
    /// 参数总览行。
    #[serde(default)]
    pub overview: Vec<OverviewLineDto>,
    /// 命令行模板（`<输入文件>`/`<输出文件>`/`<媒体总时长>` 占位）。
    pub command: PresetCommandPreviewDto,
    /// 校验/生成警告（非致命；简体中文）。
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// 字段控件种类（`FieldMeta.kind`；与 11 种取值一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldKind {
    /// 复选框。
    Bool,
    /// 整数输入。
    Int,
    /// 浮点输入（按 `min`/`max`/`step`/`unit` 校验；预设中可能以字符串存储，`default` 体现存储形式）。
    Float,
    /// 单行文本（带 `options` 时为可编辑下拉/建议）。
    Text,
    /// 多行文本。
    Textarea,
    /// 下拉选择（`options` 必填；值类型与 `default`/预设 JSON 一致）。
    Enum,
    /// 字符串列表（如流选择、字幕后缀优先级）。
    StringList,
    /// 结构列表（如滤镜排序、元数据/附件项、超分策略组）。
    StructList,
    /// 颜色（字幕样式的 `{is_set,a,r,g,b}` 结构）。
    Color,
    /// 时间/时长文本（如剪辑入点/出点；校验规则与桌面 `ffmpeg_time` 一致）。
    Duration,
    /// 专门组件（路径选择、裁剪、帧服务器、完全自己写等；前端按 `path` 映射组件）。
    Custom,
}

impl FieldKind {
    /// 全部字段种类（契约测试遍历用）。
    pub const ALL: [FieldKind; 11] = [
        FieldKind::Bool,
        FieldKind::Int,
        FieldKind::Float,
        FieldKind::Text,
        FieldKind::Textarea,
        FieldKind::Enum,
        FieldKind::StringList,
        FieldKind::StructList,
        FieldKind::Color,
        FieldKind::Duration,
        FieldKind::Custom,
    ];

    /// 稳定字符串（与 serde snake_case 一致）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            FieldKind::Bool => "bool",
            FieldKind::Int => "int",
            FieldKind::Float => "float",
            FieldKind::Text => "text",
            FieldKind::Textarea => "textarea",
            FieldKind::Enum => "enum",
            FieldKind::StringList => "string_list",
            FieldKind::StructList => "struct_list",
            FieldKind::Color => "color",
            FieldKind::Duration => "duration",
            FieldKind::Custom => "custom",
        }
    }
}

/// 下拉/建议选项：`value` 写入预设 JSON（字符串枚举为 3FUI 规范名，整数枚举为数字），
/// `label` 为简体中文显示文本。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldOption {
    /// 写入预设 JSON 的值（类型与预设字段一致）。
    pub value: Value,
    /// 简体中文显示文本。
    pub label: String,
}

/// 参数面板字段元数据（`FieldMeta`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FieldMeta {
    /// 预设根字段键（∈ `core::preset::PRESET_FIELD_KEYS`，191 个，恰好各一次）。
    /// 滤镜弹窗字段复用对应根字段键；本实现无弹窗私有键。
    pub key: String,
    /// 前端稳定 snake id（对应 `PresetV6` 的英文 Rust 字段名；分组内唯一）。
    pub path: String,
    /// 简体中文标签（语义对齐桌面参数面板，不复制上游文案）。
    pub label: String,
    /// 控件种类。
    pub kind: FieldKind,
    /// 选项（`Enum` 必填；`Text` 的可编辑下拉/建议、`StringList` 的候选值、整数枚举等）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<FieldOption>>,
    /// 默认值（桌面参数面板的初始/回退默认；JSON 类型与预设存储一致）。
    pub default: Option<Value>,
    /// 最小值（数值类控件）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min: Option<f64>,
    /// 最大值（数值类控件）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<f64>,
    /// 步进（数值类控件）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<f64>,
    /// 单位（如 `分钟`/`LUFS`/`LU`/`dBTP`/`秒`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// 高级/非桌面表单主字段（如旧版兼容字段、运行时字段）；缺省为普通字段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advanced: Option<bool>,
}

/// 参数面板分组（13 个可编辑 `ParamPage`，顺序与桌面二级导航一致）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetGroup {
    /// 分组 id（`output` / `decode` / `video-encoder` / …；与桌面 `ParamPage::id` 一致）。
    pub id: String,
    /// 分组标题（与桌面 `ParamPage::title` 一致）。
    pub title: String,
    /// 该分组字段（191 个键跨 13 组恰好各一次）。
    pub fields: Vec<FieldMeta>,
}

/// 滤镜弹窗元数据（13 个；字段复用 `frame` 分组的字段元数据）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FilterDialogMeta {
    /// 弹窗 id（`burn_subtitles` / `crop` / `deband` / …，对应桌面 `FilterDialogKind::env_key`）。
    pub id: String,
    /// 弹窗标题（对应桌面 `FilterDialogKind::title`）。
    pub title: String,
    /// 弹窗字段（按桌面弹窗控件顺序；`key` 为预设根字段键）。
    pub fields: Vec<FieldMeta>,
}

/// 预设 schema（`GET /presets/schema` → `PresetSchemaDto`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetSchemaDto {
    /// schema 版本（固定 1）。
    pub version: u32,
    /// 13 个参数分组。
    pub groups: Vec<PresetGroup>,
    /// 13 个滤镜弹窗。
    pub filters: Vec<FilterDialogMeta>,
}

/// `POST /presets/user` 请求：`{name?, preset}`（`save_new`，不覆盖已有名称）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetSaveNewRequest {
    /// 新预设名称（缺省由 service 生成）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 预设全文。
    pub preset: PresetV6,
    /// 额外保存输出位置（约定；缺省 false）。
    ///
    /// core `PresetV6::extra_save_output_location` 是 `#[serde(skip)]`（不随 preset JSON
    /// 持久化），因此由 Web 保存请求包装显式携带；Web 映射为 `PresetV6` 字段后再交给
    /// `PresetService::save_new`。不得从 preset JSON 推断该标志。
    #[serde(default)]
    pub extra_save_output_location: bool,
}

/// `PUT /presets/user/{name}` 请求：`{preset}`（`save` 覆盖）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetSaveRequest {
    /// 预设全文。
    pub preset: PresetV6,
    /// 额外保存输出位置（约定；缺省 false）。
    ///
    /// 与 [`PresetSaveNewRequest::extra_save_output_location`] 同义：显式携带、默认 false、
    /// 映射到 `PresetV6::extra_save_output_location` 后交给 `PresetService::save_user`；
    /// `false` 时与桌面 `save_with_output_location(..., false)` 等价地清空输出位置。
    #[serde(default)]
    pub extra_save_output_location: bool,
}

/// `POST /presets/user/{name}/copy` 请求：`{name?}`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PresetCopyRequest {
    /// 新预设名称（缺省由 service 生成）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// `POST /presets/user/{name}/rename` 请求：`{new_name}`。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PresetRenameRequest {
    /// 新名称。
    pub new_name: String,
}

/// `PUT /presets/order` 请求：`{names:[string]}`。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PresetOrderUpdate {
    /// 用户预设名称顺序。
    pub names: Vec<String>,
}

/// 预设名称响应（新建/导入/复制/改名返回 `{name}`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PresetNameDto {
    /// 预设名称。
    pub name: String,
}
