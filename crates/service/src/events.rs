//! 服务层事件总线：队列/通知/错误/批次结果（桌面与 Web 共用）。
//!
//! - [`ServiceEvent`] 是 service 对外的统一事件；增补队列视图/进度/日志/失败
//!   变体（`TaskUpdated`/`TaskProgress`/`TaskLog`/`TaskFailed`），供桌面适配层与 Web
//!   SSE 共用，现有变体保持稳定。
//! - [`ServiceEventBus`] 支持多订阅者与克隆发送（克隆共享同一总线）；
//!   在第一个订阅者出现前发布的事件会进入有界待取缓冲，并在首次
//!   [`ServiceEventBus::subscribe`] 时按顺序补发（避免启动恢复/加载失败事件在
//!   调用方订阅前丢失）；首个订阅者之后的迟到订阅者只接收新事件。
//! - [`ServiceEvent::Notice`] / [`ServiceEvent::Error`] 的等级与文案由 service 生成，
//!   桌面/Web 适配层只做 UI 映射。

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crossbeam_channel::{Receiver, Sender};

pub use crate::api::events::NoticeLevel;
pub use crate::queue::view::{BatchFailure, BatchOrigin, BatchOutcome, BatchOutcomeKind};

use ffmpegfreeui_rs_core::queue::QueueEvent;

use crate::api::queue::TaskFailedDto;
use crate::queue::view::{LogEntryView, TaskProgressView, TaskView};

/// 首次订阅前缓存事件的上限（只影响调用方尚未订阅的极短启动窗口，超出丢弃最旧）。
const PRESUBSCRIBE_BACKLOG_LIMIT: usize = 1024;

/// 服务事件（后端 → 桌面/Web 适配层）。
#[derive(Debug, Clone, PartialEq)]
pub enum ServiceEvent {
    /// 引擎队列事件（原样透传）。
    Queue(QueueEvent),
    /// 任务视图更新（单任务；`TaskView::dto` 即 Web `task` SSE 的 `TaskDto`）。
    ///
    /// 视图较大（含参数总览与 DTO 快照），用 `Box` 避免放大整个事件枚举的克隆/移动成本；
    /// 消费方按 `TaskView` 解引用使用。
    TaskUpdated(Box<TaskView>),
    /// 任务进度更新（Web `progress` SSE 数据源）。
    TaskProgress(TaskProgressView),
    /// 任务日志新增条目（Web `log` SSE 数据源；`entries` 已带会话单调 `seq`）。
    TaskLog {
        /// 任务 id。
        task_id: String,
        /// 日志条目（`seq` 会话内单调；已按 `log_keep` 裁剪）。
        ///
        /// `reset=true` 时为重建后的全量日志（应替换本地缓存，而非追加）；
        /// `reset=false` 时为本次新追加的条目（应追加）。
        entries: Vec<LogEntryView>,
        /// 下一条日志将使用的序号（续传游标）。
        next_seq: u64,
        /// 是否重建全量日志（`reset`/结构版本变化；`entries` 为全量替换内容）。
        reset: bool,
    },
    /// 任务失败（Web `task_failed` SSE 数据源）。
    TaskFailed(TaskFailedDto),
    /// 用户通知（Info/Warning/Error）。
    Notice {
        /// 通知等级。
        level: NoticeLevel,
        /// 通知文本（简体中文）。
        text: String,
        /// 「不再提示」持久化 key（无则 `None`）。
        key: Option<String>,
    },
    /// 阻塞式错误对话框（标题 + 正文）。
    Error {
        /// 标题。
        title: String,
        /// 正文（简体中文，可多行）。
        text: String,
    },
    /// 批量添加结果（桌面映射为 `QueueBatchAddFinished`；Web 映射为 `batch` SSE）。
    Batch(BatchOutcome),
    /// 队列持久化文件加载/清理失败（`message` 为可直接记录的完整中文日志文本）。
    QueueLoadFailed {
        /// 可直接写入日志的完整文本（含前缀、错误与路径）。
        message: String,
    },
}

/// 多订阅者事件总线（克隆共享；线程安全）。
#[derive(Clone, Default)]
pub struct ServiceEventBus {
    inner: Arc<Mutex<BusState>>,
}

#[derive(Default)]
struct BusState {
    subscribers: Vec<Sender<ServiceEvent>>,
    batch_subscribers: Vec<Sender<Vec<ServiceEvent>>>,
    backlog: VecDeque<ServiceEvent>,
    ever_subscribed: bool,
    closed: bool,
}

impl ServiceEventBus {
    /// 新建空总线。
    pub fn new() -> Self {
        Self::default()
    }

    /// 订阅事件：返回独立接收端；首次订阅会补发订阅前缓存的事件。
    pub fn subscribe(&self) -> Receiver<ServiceEvent> {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = self.lock();
        if state.closed {
            // `tx` 立即丢弃 → 接收端看到通道关闭，不阻塞。
            return rx;
        }
        if !state.ever_subscribed {
            state.ever_subscribed = true;
            for event in state.backlog.drain(..) {
                let _ = tx.send(event);
            }
        }
        state.subscribers.push(tx);
        rx
    }

    /// 按批次订阅事件：每个引擎事件批（含批内控制事件）作为一次 `Vec<ServiceEvent>` 交付。
    ///
    /// 适配层据此恢复旧事件转发线程「批内逐条处理、批末只发布一次快照」的语义，
    /// 避免高频日志/进度事件逐条放大快照重建。首次订阅同样补发订阅前缓存事件
    /// （合并为该次订阅的一条批次）。
    pub fn subscribe_batches(&self) -> Receiver<Vec<ServiceEvent>> {
        let (tx, rx) = crossbeam_channel::unbounded();
        let mut state = self.lock();
        if state.closed {
            return rx;
        }
        if !state.ever_subscribed {
            state.ever_subscribed = true;
            if !state.backlog.is_empty() {
                let backlog: Vec<ServiceEvent> = state.backlog.drain(..).collect();
                let _ = tx.send(backlog);
            }
        }
        state.batch_subscribers.push(tx);
        rx
    }

    /// 发布事件给全部当前订阅者；尚无订阅者时进入有界待取缓冲。
    pub fn publish(&self, event: ServiceEvent) {
        self.publish_batch(vec![event]);
    }

    /// 发布一个事件批：单事件订阅者按序收到批内全部事件；批次订阅者收到一次该批次。
    ///
    /// 尚无订阅者时批内事件进入有界待取缓冲（首次订阅补发）；空批为空操作。
    pub fn publish_batch(&self, events: Vec<ServiceEvent>) {
        if events.is_empty() {
            return;
        }
        let mut state = self.lock();
        if state.closed {
            return;
        }
        if state.subscribers.is_empty() && state.batch_subscribers.is_empty() {
            if !state.ever_subscribed {
                for event in events {
                    if state.backlog.len() >= PRESUBSCRIBE_BACKLOG_LIMIT {
                        state.backlog.pop_front();
                    }
                    state.backlog.push_back(event);
                }
            }
            return;
        }
        state.subscribers.retain(|sender| {
            events
                .iter()
                .all(|event| sender.send(event.clone()).is_ok())
        });
        state
            .batch_subscribers
            .retain(|sender| sender.send(events.clone()).is_ok());
    }

    /// 关闭总线：唤醒并断开全部订阅者，丢弃待取缓冲；之后发布为空操作。
    pub fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        state.subscribers.clear();
        state.batch_subscribers.clear();
        state.backlog.clear();
    }

    /// 当前活跃订阅者数量（诊断/测试用）。
    pub fn subscriber_count(&self) -> usize {
        let state = self.lock();
        state.subscribers.len() + state.batch_subscribers.len()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BusState> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 队列加载/自恢复清理失败 → 错误对话框 + 日志事件。
///
/// 3FUI 6.6.11 `FormMain_v6.vb:89-91`：标题逐字「编码队列自恢复」；启用时正文
/// 「恢复编码队列失败：{err}」，关闭清理缓存失败时正文「删除编码队列缓存失败：{err}」。
/// 错误对话框正文只含引擎异常消息（与 `ExOverlayMsgBox` 一致）；日志事件额外携带路径。
pub(crate) fn queue_load_failed_events(
    error: &str,
    path: &Path,
    self_recovery_enabled: bool,
) -> (ServiceEvent, ServiceEvent) {
    let prefix = if self_recovery_enabled {
        "恢复编码队列失败："
    } else {
        "删除编码队列缓存失败："
    };
    (
        ServiceEvent::Error {
            title: "编码队列自恢复".to_owned(),
            text: format!("{prefix}{error}"),
        },
        ServiceEvent::QueueLoadFailed {
            message: format!("{prefix}{error}（{}）", path.display()),
        },
    )
}

/// 运行期自恢复开关结果提示/警告模态（3FUI 设置页 `应用自恢复设置` +
/// `Form_v6_设置_编码队列自恢复.vb` 的清理失败提示）。
pub(crate) fn self_recovery_applied_events(
    enabled: bool,
    error: Option<&str>,
) -> Vec<ServiceEvent> {
    match (enabled, error) {
        (false, Some(error)) => vec![ServiceEvent::Error {
            title: "编码队列自恢复".to_owned(),
            text: format!("自恢复已关闭，但部分缓存文件未能删除。\n{error}"),
        }],
        (true, Some(error)) => vec![ServiceEvent::Error {
            title: "编码队列自恢复".to_owned(),
            text: format!("开启编码队列自恢复失败：{error}"),
        }],
        (false, None) => vec![ServiceEvent::Notice {
            level: NoticeLevel::Info,
            text: "已关闭编码队列自恢复并删除队列缓存；当前内存队列仍保留。".to_owned(),
            key: None,
        }],
        (true, None) => vec![ServiceEvent::Notice {
            level: NoticeLevel::Info,
            text: "已开启编码队列自恢复，将从当前队列重建恢复缓存。".to_owned(),
            key: None,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 启动失败 Critical 模态的标题/前缀随自恢复开关
    /// （3FUI 6.6.11 `FormMain_v6.vb:89-91`：标题“编码队列自恢复”，启用“恢复编码队列失败：”，
    /// 关闭“删除编码队列缓存失败：”）。
    #[test]
    fn startup_error_title_and_prefix_follow_switch() {
        let path = Path::new("/data/QueueTasks.json");
        let (error_event, log_event) =
            queue_load_failed_events("队列持久化文件格式或版本不受支持", path, true);
        match error_event {
            ServiceEvent::Error { title, text } => {
                assert_eq!(title, "编码队列自恢复", "标题必须逐字");
                assert_eq!(
                    text, "恢复编码队列失败：队列持久化文件格式或版本不受支持",
                    "启用时正文为恢复前缀 + 引擎错误文本"
                );
            }
            other => panic!("恢复失败必须是 Error 事件：{other:?}"),
        }
        match log_event {
            ServiceEvent::QueueLoadFailed { message } => {
                assert!(
                    message.starts_with("恢复编码队列失败：队列持久化文件格式或版本不受支持"),
                    "日志文本应带恢复前缀：{message}"
                );
                assert!(
                    message.contains("/data/QueueTasks.json"),
                    "日志文本应含持久化路径：{message}"
                );
            }
            other => panic!("恢复失败必须伴随 QueueLoadFailed 日志事件：{other:?}"),
        }

        let (error_event, log_event) =
            queue_load_failed_events("无法删除 QueueTasks.json：权限不足", path, false);
        match error_event {
            ServiceEvent::Error { title, text } => {
                assert_eq!(title, "编码队列自恢复", "关闭清理失败标题同样逐字");
                assert_eq!(
                    text, "删除编码队列缓存失败：无法删除 QueueTasks.json：权限不足",
                    "关闭时正文为删除缓存前缀 + 引擎错误文本"
                );
            }
            other => panic!("清理失败必须是 Error 事件：{other:?}"),
        }
        match log_event {
            ServiceEvent::QueueLoadFailed { message } => assert!(
                message.starts_with("删除编码队列缓存失败：无法删除 QueueTasks.json：权限不足"),
                "日志文本应带删除缓存前缀：{message}"
            ),
            other => panic!("清理失败必须伴随 QueueLoadFailed 日志事件：{other:?}"),
        }
    }

    /// 运行期开关结果提示/警告（成功提示或删除缓存失败警告模态）。
    #[test]
    fn self_recovery_applied_result_mapping() {
        match &self_recovery_applied_events(false, None)[..] {
            [
                ServiceEvent::Notice {
                    level: NoticeLevel::Info,
                    text,
                    key: None,
                },
            ] => {
                assert!(
                    text.contains("已关闭") && text.contains("内存队列"),
                    "关闭成功提示应说明缓存已删/内存队列保留：{text}"
                );
            }
            other => panic!("关闭成功应为 Info 通知：{other:?}"),
        }
        match &self_recovery_applied_events(true, None)[..] {
            [
                ServiceEvent::Notice {
                    level: NoticeLevel::Info,
                    text,
                    key: None,
                },
            ] => {
                assert!(
                    text.contains("已开启") && text.contains("重建"),
                    "开启成功提示应说明从当前队列重建：{text}"
                );
            }
            other => panic!("开启成功应为 Info 通知：{other:?}"),
        }
        match &self_recovery_applied_events(false, Some("权限不足"))[..] {
            [ServiceEvent::Error { title, text }] => {
                assert_eq!(title, "编码队列自恢复");
                assert_eq!(
                    text, "自恢复已关闭，但部分缓存文件未能删除。\n权限不足",
                    "关闭清理失败文案必须保留“自恢复已关闭，但部分缓存文件未能删除。”语义"
                );
            }
            other => panic!("关闭清理失败应为 Error 事件：{other:?}"),
        }
        match &self_recovery_applied_events(true, Some("写入失败"))[..] {
            [ServiceEvent::Error { title, text }] => {
                assert_eq!(title, "编码队列自恢复");
                assert!(
                    text.contains("开启编码队列自恢复失败") && text.contains("写入失败"),
                    "开启失败应可展示：{text}"
                );
            }
            other => panic!("开启失败应为 Error 事件：{other:?}"),
        }
    }

    #[test]
    fn service_event_bus_replays_presubscribe_backlog_only_to_first_subscriber() {
        let bus = ServiceEventBus::default();
        bus.publish(ServiceEvent::Notice {
            level: NoticeLevel::Info,
            text: "启动前通知".to_owned(),
            key: None,
        });
        let first = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 1);
        assert!(matches!(first.try_recv(), Ok(ServiceEvent::Notice { .. })));
        let second = bus.subscribe();
        assert!(second.try_recv().is_err(), "迟到订阅者不补发启动前事件");
        bus.publish(ServiceEvent::Notice {
            level: NoticeLevel::Warning,
            text: "实时通知".to_owned(),
            key: None,
        });
        assert!(matches!(first.try_recv(), Ok(ServiceEvent::Notice { .. })));
        assert!(matches!(second.try_recv(), Ok(ServiceEvent::Notice { .. })));
        bus.close();
        assert_eq!(bus.subscriber_count(), 0);
        assert!(first.recv().is_err(), "close 后订阅端应结束");
        assert!(second.recv().is_err());
    }

    #[test]
    fn service_event_bus_delivers_batch_once_and_n_events_in_order() {
        let bus = ServiceEventBus::default();
        let individual = bus.subscribe();
        let batched = bus.subscribe_batches();
        assert_eq!(bus.subscriber_count(), 2);

        let events: Vec<ServiceEvent> = (0..5)
            .map(|index| ServiceEvent::Notice {
                level: NoticeLevel::Info,
                text: format!("批量事件 {index}"),
                key: None,
            })
            .collect();
        bus.clone().publish_batch(events.clone());

        let batch = batched
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("批次订阅者应收到一个批次");
        assert_eq!(batch.len(), 5, "N 条事件必须合并为一个批次");
        assert_eq!(batch, events, "批内顺序必须保持");
        for expected in &events {
            assert_eq!(
                individual
                    .recv_timeout(std::time::Duration::from_secs(1))
                    .expect("单事件订阅者应按序收到全部事件"),
                *expected
            );
        }
        assert!(
            batched.try_recv().is_err(),
            "一个批次只能交付一次，不得逐条放大"
        );

        // 首次订阅前发生的批次在订阅时合并补发为一条批次。
        let pending_bus = ServiceEventBus::default();
        pending_bus.publish_batch(vec![
            ServiceEvent::Notice {
                level: NoticeLevel::Warning,
                text: "启动前 A".to_owned(),
                key: None,
            },
            ServiceEvent::Queue(ffmpegfreeui_rs_core::queue::QueueEvent::QueueChanged),
        ]);
        let pending = pending_bus.subscribe_batches();
        let replayed = pending
            .recv_timeout(std::time::Duration::from_secs(1))
            .expect("首次批次订阅应补发启动前事件");
        assert_eq!(replayed.len(), 2);
        assert!(matches!(replayed[0], ServiceEvent::Notice { .. }));
        assert!(matches!(
            replayed[1],
            ServiceEvent::Queue(ffmpegfreeui_rs_core::queue::QueueEvent::QueueChanged)
        ));
    }
}
