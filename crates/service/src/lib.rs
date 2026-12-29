//! 桌面与 Web 共用的服务层（纯同步、无 UI/网络/异步依赖）。
//!
//! - `api`：已冻结的 HTTP/SSE 契约（DTO、错误码、路由常量、预设 schema）；
//! - `preset_schema`：桌面参数面板元数据（13 分组 × 191 字段 + 13 滤镜弹窗）；
//! - `events`：服务事件与多订阅者事件总线（`ServiceEvent`/`ServiceEventBus`；队列视图/进度/
//!   日志/失败/批次派生事件供桌面适配与 Web SSE 共用）；
//! - `queue`：队列引擎接线（`QueueWiring`）、命令行展示（`CommandSettings`）、队列桥/视图/
//!   日志/批处理（`QueueService`/`QueueView`/`BatchOutcome`）；
//! - `runtime`：`ServiceRuntime`（引擎/恢复/设置重载/保存/Detach/事件订阅）。
//! - `settings`：设置 revision（`Settings.json` 字节 SHA-256）、PATCH 白名单校验与原子写
//!   （`SettingsService`）；
//! - `ffmpeg`：FFmpeg 版本扫描、8 功能路径解析与能力/VMAF 探测缓存（`FfmpegService`）。
//! - `tools`：集成工具宿主核心（`ToolService`：六工具规划/入队/后台运行/取消/VMAF 模型
//!   检查/媒体流探测；能力与 VMAF 委托共享 `FfmpegService`）。
//! - `media`：媒体根校验/数据目录保护/路径解析与目录列举（`MediaRoots`；`FsEntryDto` 在此
//!   re-export，供 `web` 直接 `use service::media::FsEntryDto`）。
//! - `quality_page`：质量评测页持久化存储（`QualityPageStore`：`<data>/QualityPage.json` v4
//!   唯一写入者、页面 sink、最近/活动 run id；Web 质量页 API/运行持久化共用）。
//! - `presets`：预设服务（`PresetService`：列表/读写/导入导出/复制改名删除/排序）、参数预览
//!   （`preview_from_preset`：总览/命令行高亮/警告，只调用 core）与裁剪预览
//!   （`ClipPreviewer`/`parse_preview_timestamp`）；
//! - `monitor`：监控服务（`MonitorService`/`MonitorSource` + 生产 `PlatformMonitorSource`：
//!   系统 CPU/内存/GPU/磁盘快照与进程资源采样；无设备/采样失败降级不 panic）；
//! - `benchmark`：基准测试服务（`BenchmarkService`：后台运行/状态/取消/关闭、10 秒合成
//!   片源、`<data>/tmp/benchmark-*` 临时目录并清理；与桌面基准等价的纯函数）；
//! - `about`：关于信息（`about()`：`PRODUCT_NAME` + `PRODUCT_SUBTITLE_WEB` + 版本 +
//!   可选 FFmpeg 主版本/legacy）。

#![deny(unsafe_code)]

pub mod about;
pub mod api;
pub mod benchmark;
pub mod events;
pub mod ffmpeg;
pub mod media;
pub mod monitor;
pub mod preset_schema;
pub mod presets;
pub mod quality_page;
pub mod queue;
pub mod runtime;
pub mod settings;
pub mod tools;
