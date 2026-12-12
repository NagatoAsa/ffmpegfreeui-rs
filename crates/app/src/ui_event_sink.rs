//! AppEvent → UI 事件桥（Task 31/32）。
//!
//! `ui` crate 定义 [`ffmpegfreeui_rs_ui::events::UiEventSink`]（UI 每帧 `try_recv` 轮询），
//! app 侧实现该 trait 并在启动 UI 前通过
//! [`ffmpegfreeui_rs_ui::events::install_ui_event_sink`] 注册。本模块同时保留 app 全局句柄，
//! 供事件转发线程把 `AppEvent` 子集推入（Notice / PanelPatch / StartupArgsReceived /
//! ShutdownRequested；`Queue` 事件由队列页桥自行消费，不重复进 UI 事件队列）。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};

use ffmpegfreeui_rs_ui::events::{
    AppUiEvent, PanelPatch as UiPanelPatch, UiEventSink, UiNoticeLevel,
};

use crate::bus::{AppEvent, NoticeLevel};
use crate::cli::PanelPatch;

/// app 侧事件 sink：后台线程 push、UI 线程 `try_recv` 轮询（有界 256，超出丢弃最旧）。
#[derive(Debug, Default)]
pub struct AppUiEventSink {
    queue: Mutex<VecDeque<AppUiEvent>>,
}

impl AppUiEventSink {
    /// 新建空 sink。
    pub fn new() -> Self {
        Self::default()
    }

    /// 推入一条 UI 事件（由事件转发线程调用）。
    pub fn push(&self, event: AppUiEvent) {
        if let Ok(mut queue) = self.queue.lock() {
            queue.push_back(event);
            while queue.len() > 256 {
                queue.pop_front();
            }
        }
    }

    /// 从 `AppEvent` 转换并推入（仅处理 UI 关心的子集）。
    pub fn push_app_event(&self, event: &AppEvent) {
        match event {
            AppEvent::Notice { level, message } => self.push(AppUiEvent::Notice {
                level: notice_level(*level),
                text: message.clone(),
            }),
            AppEvent::PanelPatch(patch) => self.push(AppUiEvent::PanelPatch(panel_patch_ui(patch))),
            AppEvent::StartupArgsReceived(startup) => self.push(AppUiEvent::StartupArgsReceived {
                summary: startup.summary(),
            }),
            AppEvent::ShowInfoDialog { title, message } => self.push(AppUiEvent::ShowInfoDialog {
                title: title.clone(),
                message: message.clone(),
            }),
            AppEvent::ShutdownRequested => self.push(AppUiEvent::ShutdownRequested {
                reason: String::new(),
            }),
            AppEvent::Queue(_) => {}
        }
    }

    /// 当前积压数量（诊断/测试用）。
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.queue.lock().map(|queue| queue.len()).unwrap_or(0)
    }

    /// 是否没有积压事件。
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl UiEventSink for AppUiEventSink {
    fn try_recv(&self) -> Option<AppUiEvent> {
        self.queue.lock().ok()?.pop_front()
    }
}

fn notice_level(level: NoticeLevel) -> UiNoticeLevel {
    match level {
        NoticeLevel::Info => UiNoticeLevel::Info,
        NoticeLevel::Warning => UiNoticeLevel::Warning,
        NoticeLevel::Error => UiNoticeLevel::Error,
    }
}

fn panel_patch_ui(patch: &PanelPatch) -> UiPanelPatch {
    UiPanelPatch {
        in_point: patch.in_point.clone(),
        out_point: patch.out_point.clone(),
        clip_edit_method: patch.clip_edit_method,
    }
}

/// app 全局 sink 句柄（事件转发线程用；安装时同步注册到 ui crate）。
static GLOBAL_SINK: OnceLock<Arc<AppUiEventSink>> = OnceLock::new();

/// 启动 UI 前安装全局 sink；同时注册到 `ffmpegfreeui_rs_ui::events`（只能安装一次）。
///
/// 返回错误时包含传入的 `Arc`（与 ui crate 的安装语义一致）。
pub fn install_ui_event_sink(sink: Arc<AppUiEventSink>) -> Result<(), Arc<AppUiEventSink>> {
    if GLOBAL_SINK.set(Arc::clone(&sink)).is_err() {
        return Err(sink);
    }
    let dynamic: Arc<dyn UiEventSink> = sink;
    match ffmpegfreeui_rs_ui::events::install_ui_event_sink(dynamic) {
        // ui 侧已安装（例如测试环境）：app 全局仍保留，视为成功/降级。
        Ok(()) | Err(_) => Ok(()),
    }
}

/// 当前 app 全局 sink（供事件转发线程 push）。
pub fn ui_event_sink() -> Option<&'static Arc<AppUiEventSink>> {
    GLOBAL_SINK.get()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::parse_startup_args;

    #[test]
    fn sink_converts_ui_relevant_app_events() {
        let sink = AppUiEventSink::new();
        sink.push_app_event(&AppEvent::Notice {
            level: NoticeLevel::Warning,
            message: "队列监听失败".to_owned(),
        });
        let startup = parse_startup_args(&["-i".to_owned(), "a.mkv".to_owned()]);
        sink.push_app_event(&AppEvent::StartupArgsReceived(startup));
        sink.push_app_event(&AppEvent::ShowInfoDialog {
            title: "ffmpegfreeui-rs".to_owned(),
            message: "哔哔".to_owned(),
        });
        sink.push_app_event(&AppEvent::ShutdownRequested);
        // Queue 事件不属于 UI sink 子集（由队列页桥/AppBus 消费）。
        sink.push_app_event(&AppEvent::Queue(
            ffmpegfreeui_rs_core::queue::QueueEvent::QueueChanged,
        ));
        assert!(matches!(
            sink.try_recv(),
            Some(AppUiEvent::Notice {
                level: UiNoticeLevel::Warning,
                ..
            })
        ));
        assert!(matches!(
            sink.try_recv(),
            Some(AppUiEvent::StartupArgsReceived { .. })
        ));
        match sink.try_recv() {
            Some(AppUiEvent::ShowInfoDialog { title, message }) => {
                assert_eq!(title, "ffmpegfreeui-rs");
                assert_eq!(message, "哔哔");
            }
            other => panic!("应转发信息模态事件：{other:?}"),
        }
        assert!(matches!(
            sink.try_recv(),
            Some(AppUiEvent::ShutdownRequested { .. })
        ));
        assert!(sink.try_recv().is_none());
    }

    #[test]
    fn sink_is_bounded_and_thread_safe() {
        let sink = Arc::new(AppUiEventSink::new());
        let handles: Vec<_> = (0..4)
            .map(|index| {
                let sink = Arc::clone(&sink);
                std::thread::spawn(move || {
                    for item in 0..100 {
                        sink.push(AppUiEvent::StartupArgsReceived {
                            summary: format!("{index}-{item}"),
                        });
                    }
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("线程");
        }
        assert_eq!(sink.len(), 256, "sink 应有界（保留最近 256 条）");
        assert!(UiEventSink::try_recv(&*sink).is_some());
    }
}
