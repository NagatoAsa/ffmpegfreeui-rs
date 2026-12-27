//! 浏览器能力端口（下载/复制/离开提示/文件输入）。
//!
//! 原生未安装时走本地剪贴板/文件选择器/退出确认原行为；wasm 由 `HttpBrowserOps`
//! 使用 `<a download>`、`navigator.clipboard`、`beforeunload`、`<input type=file>`。
//!
//! 本模块同时提供原生可测的共享决策：下载目标（同源 URL + 保存文件名）、复制失败
//! 通知、离开提示开关的变更去重；共享页面（队列日志导出、队列定位/复制路径、查看
//! 参数复制等）与浏览器适配层复用同一套实现，避免 Web 与原生行为/文案漂移。

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

/// 浏览器文件输入读取结果（导入预设在 `PresetBackend` 内部使用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInputData {
    /// 选中的文件名。
    pub name: String,
    /// 读取到的 UTF-8 文本内容。
    pub text: String,
}

/// 下载目标：同源 URL + 浏览器建议保存文件名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadTarget {
    /// 同源下载 URL（如 `/api/v1/tasks/{id}/log/export` 或 `/api/v1/media?path=...`）。
    pub url: String,
    /// 浏览器保存文件名（`<a download>` 的 `download` 属性）。
    pub filename: String,
}

/// 一次复制的请求结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyRequest {
    /// 已同步确认的结果（原生回退或同步 `execCommand` fallback）。
    Done(Result<(), String>),
    /// 浏览器异步剪贴板确认中；用 `ticket` 轮询完成结果。
    Pending(u64),
}

/// 复制请求的当前进度（`Pending` 时调用方不得显示成功或失败提示）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyProgress {
    /// 浏览器仍在确认（或尚无待确认请求）。
    Pending,
    /// 已确认成功或失败。
    Done(Result<(), String>),
}

/// 浏览器能力。
pub trait BrowserOps: Send + Sync {
    /// 触发浏览器下载（`<a download>`）；失败由实现写入通知。
    fn download(&self, url: &str, filename: &str);
    /// 复制文本到剪贴板；返回是否成功（失败由调用方提示）。
    ///
    /// 这是同步兼容入口；需要等待异步剪贴板确认的调用方应使用
    /// [`Self::begin_copy`] + [`Self::poll_copy_result`]。
    fn copy_text(&self, text: &str) -> bool;
    /// 发起复制：同步结果直接返回，异步剪贴板返回待确认 ticket。
    ///
    /// 默认实现沿用同步 [`Self::copy_text`]（原生回退/测试假实现兼容）。
    fn begin_copy(&self, text: &str) -> CopyRequest {
        if self.copy_text(text) {
            CopyRequest::Done(Ok(()))
        } else {
            CopyRequest::Done(Err(COPY_FAILED_PREFIX.to_owned()))
        }
    }
    /// 取走异步复制结果；`None` = 尚未完成或 ticket 未知（一次性消费）。
    fn poll_copy_result(&self, _ticket: u64) -> Option<Result<(), String>> {
        None
    }
    /// 设置离开页面提示（`beforeunload`，有未保存编辑时启用）。
    fn set_dirty_guard(&self, enabled: bool);
    /// 打开浏览器文件选择框（`accept` 如 `.json`）；完成后结果按 `callback_id`
    /// 可通过 [`Self::poll_file_input`] 取走。
    fn open_file_input(&self, accept: &str, callback_id: u64);
    /// 取走指定 `callback_id` 的文件输入结果；`None` = 尚未选择/仍在读取。
    fn poll_file_input(&self, callback_id: u64) -> Option<Result<FileInputData, String>>;
}

static BROWSER_OPS: OnceLock<Arc<dyn BrowserOps>> = OnceLock::new();

/// 安装浏览器能力（全局一次）；已安装时返回传入的 `Arc`。
pub fn install_browser_ops(ops: Arc<dyn BrowserOps>) -> Result<(), Arc<dyn BrowserOps>> {
    BROWSER_OPS.set(ops)
}

/// 当前浏览器能力（未安装 = `None`）。
#[must_use]
pub fn browser_ops() -> Option<Arc<dyn BrowserOps>> {
    BROWSER_OPS.get().cloned()
}

/// 复制失败通知前缀（中性文案；不含 Web 专属说明）。
pub const COPY_FAILED_PREFIX: &str = "复制失败";
/// 下载失败通知前缀。
pub const DOWNLOAD_FAILED_PREFIX: &str = "下载失败";
/// BrowserOps 未安装时的中性下载错误。
pub const DOWNLOAD_UNAVAILABLE: &str = "下载不可用";

/// 复制失败通知文本：`复制失败` 或 `复制失败：{detail}`（详情为空/空白时省略冒号）。
#[must_use]
pub fn copy_failure_notice(detail: &str) -> String {
    let detail = detail.trim();
    if detail.is_empty() {
        COPY_FAILED_PREFIX.to_owned()
    } else {
        format!("{COPY_FAILED_PREFIX}：{detail}")
    }
}

/// 下载失败通知文本：`下载失败` 或 `下载失败：{detail}`。
#[must_use]
pub fn download_failure_notice(detail: &str) -> String {
    let detail = detail.trim();
    if detail.is_empty() {
        DOWNLOAD_FAILED_PREFIX.to_owned()
    } else {
        format!("{DOWNLOAD_FAILED_PREFIX}：{detail}")
    }
}

/// 任务日志导出下载目标：与服务器 `Content-Disposition` 的 `task-<id>-log.txt` 一致。
#[must_use]
pub fn task_log_export_target(task_id: &str) -> DownloadTarget {
    DownloadTarget {
        url: format!("/api/v1/tasks/{task_id}/log/export"),
        filename: format!("task-{task_id}-log.txt"),
    }
}

/// 媒体文件下载目标（输出在媒体根内时经 `/api/v1/media?path=` 下载）。
///
/// URL 的 `path` 参数按 unreserved 规则百分号编码（与播放器/媒体接口一致）；
/// 保存文件名取路径最后一段（为空时回退中性「媒体文件」）。
#[must_use]
pub fn media_download_target(path: &str) -> DownloadTarget {
    let filename = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or("媒体文件")
        .to_owned();
    DownloadTarget {
        url: format!("/api/v1/media?path={}", percent_encode(path)),
        filename,
    }
}

/// RFC 3986 unreserved 百分号编码（UTF-8 字节；保留 `A-Za-z0-9-._~`）。
fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

/// 经给定浏览器能力触发一次下载（失败由适配层异步通知；返回成功仅表示已请求）。
pub fn download_with(ops: &dyn BrowserOps, target: &DownloadTarget) -> Result<(), String> {
    ops.download(&target.url, &target.filename);
    Ok(())
}

/// 经给定浏览器能力触发批量下载；返回请求的下载个数。
pub fn download_targets_with(ops: &dyn BrowserOps, targets: &[DownloadTarget]) -> usize {
    for target in targets {
        ops.download(&target.url, &target.filename);
    }
    targets.len()
}

/// 经已安装的浏览器能力触发下载；未安装时返回中性错误。
pub fn download(url: &str, filename: &str) -> Result<(), String> {
    let ops = browser_ops().ok_or_else(|| DOWNLOAD_UNAVAILABLE.to_owned())?;
    ops.download(url, filename);
    Ok(())
}

/// 经给定浏览器能力下载任务日志（Web 日志导出使用）。
pub fn download_task_log_with(ops: &dyn BrowserOps, task_id: &str) -> Result<(), String> {
    download_with(ops, &task_log_export_target(task_id))
}

/// 经已安装的浏览器能力下载任务日志；未安装时返回中性错误。
pub fn download_task_log(task_id: &str) -> Result<(), String> {
    let ops = browser_ops().ok_or_else(|| DOWNLOAD_UNAVAILABLE.to_owned())?;
    download_task_log_with(ops.as_ref(), task_id)
}

/// 经已安装的浏览器能力批量下载（媒体根内输出）；未安装时返回中性错误。
pub fn download_targets(targets: &[DownloadTarget]) -> Result<usize, String> {
    let ops = browser_ops().ok_or_else(|| DOWNLOAD_UNAVAILABLE.to_owned())?;
    Ok(download_targets_with(ops.as_ref(), targets))
}

/// 发起复制（异步感知）：已安装 BrowserOps 时交给浏览器实现（同步或待确认 ticket）；
/// 未安装（原生/测试）时回退到 egui 复制（立即成功，原生行为不变）。
pub fn begin_copy(ctx: &egui::Context, text: &str) -> CopyRequest {
    begin_copy_with(ctx, browser_ops().as_deref(), text)
}

/// 可注入浏览器能力的复制入口（测试/复用）。
pub fn begin_copy_with(
    ctx: &egui::Context,
    ops: Option<&dyn BrowserOps>,
    text: &str,
) -> CopyRequest {
    match ops {
        Some(ops) => ops.begin_copy(text),
        None => {
            ctx.copy_text(text.to_owned());
            CopyRequest::Done(Ok(()))
        }
    }
}

/// 轮询已安装 BrowserOps 的异步复制结果（一次性消费）。
pub fn poll_copy_result(ticket: u64) -> Option<Result<(), String>> {
    browser_ops().and_then(|ops| ops.poll_copy_result(ticket))
}

/// 复制请求状态机（单个待确认请求）：只有确认完成才给出 `Done`。
///
/// 共享页面把 `CopyProgress::Pending` 视为「尚无可见反馈」，避免异步剪贴板拒绝时
/// 先提示「已复制」再报「复制失败」；同步回退（原生/同步 fallback）立即 `Done`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyFeedback {
    /// 待确认 ticket。
    pending: Option<u64>,
}

impl CopyFeedback {
    /// 发起复制（使用已安装 BrowserOps；没有则回退 egui 复制）。
    pub fn begin(&mut self, ctx: &egui::Context, text: &str) -> CopyProgress {
        self.begin_with(ctx, browser_ops().as_deref(), text)
    }

    /// 可注入浏览器能力的发起复制（测试/复用）。
    pub fn begin_with(
        &mut self,
        ctx: &egui::Context,
        ops: Option<&dyn BrowserOps>,
        text: &str,
    ) -> CopyProgress {
        match begin_copy_with(ctx, ops, text) {
            CopyRequest::Done(result) => {
                self.pending = None;
                CopyProgress::Done(result)
            }
            CopyRequest::Pending(ticket) => {
                self.pending = Some(ticket);
                CopyProgress::Pending
            }
        }
    }

    /// 轮询待确认结果（使用已安装 BrowserOps）。
    pub fn poll(&mut self) -> CopyProgress {
        self.poll_with(browser_ops().as_deref())
    }

    /// 可注入浏览器能力的轮询（测试/复用）。
    pub fn poll_with(&mut self, ops: Option<&dyn BrowserOps>) -> CopyProgress {
        let Some(ticket) = self.pending else {
            return CopyProgress::Pending;
        };
        let Some(result) = ops.and_then(|ops| ops.poll_copy_result(ticket)) else {
            return CopyProgress::Pending;
        };
        self.pending = None;
        CopyProgress::Done(result)
    }

    /// 是否有待确认复制。
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
}

/// 离开提示（`beforeunload`）目标状态（全局只在变化时下发）。
static DIRTY_GUARD_STATE: OnceLock<Mutex<Option<bool>>> = OnceLock::new();

/// 条件同步离开提示开关：仅在目标状态变化时调用 [`BrowserOps::set_dirty_guard`]。
///
/// 每帧以「是否存在未保存编辑」调用；未安装 BrowserOps（原生）时为空操作。
pub fn sync_dirty_guard(desired: bool) {
    let Some(ops) = browser_ops() else {
        return;
    };
    let state = DIRTY_GUARD_STATE.get_or_init(|| Mutex::new(None));
    let mut last = state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _ = set_dirty_guard_with(ops.as_ref(), &mut last, desired);
}

/// 可注入的离开提示去重：`last` 为上次下发状态；返回本帧是否真正下发。
pub fn set_dirty_guard_with(ops: &dyn BrowserOps, last: &mut Option<bool>, desired: bool) -> bool {
    if *last == Some(desired) {
        return false;
    }
    *last = Some(desired);
    ops.set_dirty_guard(desired);
    true
}
