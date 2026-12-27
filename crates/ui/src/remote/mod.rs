//! 浏览器 WebUI 的适配端口（冻结）。
//!
//! 约定：
//! - 所有端口为 `Send + Sync`，以全局 `OnceLock<Arc<dyn Trait>>` 保存；
//! - `install_*` 只能安装一次；重复安装返回 `Err(Arc)`（传入的 `Arc`），且不替换
//!   已安装的原 `Arc`（与 `pages::queue::install_bridge`/`pages::tools::install_host`
//!   语义一致）；
//! - 访问器返回 `Option<Arc<dyn Trait>>`；未安装时原生走既有本地实现
//!   （`FilePicker`/`PresetStore`/`DataPaths`/`platform`），wasm 必须在启动时安装
//!   全部端口；缺失时页面显示「Web 适配器未安装」，不得静默退化到本地 FS/进程/ffmpeg；
//! - 端口采用「同步缓存读取 + 异步请求触发 + 事件轮询」模型：异步实现把结果放入
//!   内部队列，UI 在 `show`/`render` 中调用 `take_events()`/`poll_*()` 非阻塞消费；
//!   不使用阻塞 fetch/sync XHR。

pub mod benchmark;
pub mod browser;
pub mod ffmpeg;
pub mod files;
pub mod monitor;
pub mod player;
pub mod presets;
pub mod probe;
pub mod settings;
