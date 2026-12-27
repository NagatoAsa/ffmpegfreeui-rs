//! 应用级事件总线：命令（前端/命令行 → 后端）与事件（后端 → 前端）。
//!
//! 设计依据 「线程 + channel、单所有者事件循环」：
//! - [`AppCommand`]：CLI 启动参数、单实例转发、UI 操作产生的**命令**，
//!   由 app 启动适配的命令消费线程(`startup`)统一消费；
//! - [`AppEvent`]：后端 → UI 的**事件**（启动参数已收到、通知/错误、退出），
//!   由 `main` 的事件转发线程推送给 UI 事件 sink，UI 每帧消费后写入自身状态；
//! - [`AppBus`] 同时持有收发两端：`main` 创建后把命令接收端交给启动适配线程、
//!   事件接收端交给事件日志线程；队列视图/日志/批处理由 service `QueueService` 维护，
//!   桌面适配线程把 `ServiceEvent::Queue` 同时喂给 `QueueService` 并转发为本总线的
//!   [`AppEvent::Queue`]（通知/错误/批次结果走 `ServiceEvent` 映射）。

use crossbeam_channel::{Receiver, Sender};

use ffmpegfreeui_rs_core::queue::QueueEvent;

use crate::cli::StartupArgs;

/// 通知等级（与 UI 通知语义对齐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeLevel {
    /// 普通信息。
    Info,
    /// 警告（可恢复问题）。
    Warning,
    /// 错误。
    Error,
}

/// 应用命令：前端/命令行来源 → 后端（队列引擎/应用层）单所有者线程。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppCommand {
    /// 处理一次启动参数调用（CLI 首启 / 单实例转发）。
    ///
    /// 消费方应根据 [`StartupArgs::queue_request`] 加入队列、根据
    /// [`StartupArgs::panel_patch`] 写入参数面板，并处理 `-test`/`fullscreen`。
    HandleStartupArgs(StartupArgs),
    /// 设置已变化，需要重新加载（路径、队列参数等）。
    ///
    /// 设置页保存经 UI `QueueBridge::reload_settings` 直连引擎；本命令变体保留给
    /// 后台/测试触发方（`startup` 已有消费分支，当前无生产发送者）。
    #[allow(dead_code)]
    ReloadSettings,
    /// 请求退出应用。
    ///
    /// 生产退出路径统一走队列引擎 `Detach`（保留运行中任务）；本变体保留给后台/测试
    /// 触发方（app `startup` 适配将其映射为 `Detach`，不杀任务）。
    #[allow(dead_code)]
    Shutdown,
}

/// 应用事件：后端 → UI。
#[derive(Debug, Clone, PartialEq)]
pub enum AppEvent {
    /// 收到一次启动参数调用（UI 可用于提示/打开队列页；参数面板与队列操作见命令侧）。
    StartupArgsReceived(StartupArgs),
    /// 需要展示给用户的通知（单实例不可用、ffmpeg 路径解析失败、工具执行失败等）。
    Notice {
        /// 通知等级。
        level: NoticeLevel,
        /// 通知文本（简体中文）。
        message: String,
    },
    /// 展示阻塞式信息模态（如 `-test` 的「哔哔」；标题/正文由调用方逐字传入）。
    ShowInfoDialog {
        /// 标题（3FUI MsgBox 缺省标题为应用名）。
        title: String,
        /// 正文（如「哔哔」）。
        message: String,
    },
    /// 后端请求退出（UI 收到后关闭窗口）。
    ///
    /// 预留：后台/队列引擎主动请求退出时使用（当前无生产发送者，UI 侧已支持）。
    #[allow(dead_code)]
    ShutdownRequested,
    /// 队列引擎事件（快照/任务更新/日志/进度/结束；由 `ServiceEvent::Queue` 原样转发）。
    ///
    /// UI 消费方式：`AppBus::event_receiver` 收到后按 `QueueEvent` 分支处理；
    /// 队列全量快照也会缓存在 `QueueWiring::snapshot`/`QueueService::snapshot`，也可主动拉取。
    Queue(QueueEvent),
    /// 启动参数中的剪辑区间需要写入参数面板（入/出点 + 粗剪语义）。
    PanelPatch(crate::cli::PanelPatch),
}

/// 命令发送端（可克隆给多个后台线程）。
pub type CommandSender = Sender<AppCommand>;
/// 命令接收端（单所有者消费）。
pub type CommandReceiver = Receiver<AppCommand>;
/// 事件发送端。
pub type EventSender = Sender<AppEvent>;
/// 事件接收端。
pub type EventReceiver = Receiver<AppEvent>;

/// 创建命令通道（无界；命令量很小，不需要背压）。
pub fn command_channel() -> (CommandSender, CommandReceiver) {
    crossbeam_channel::unbounded()
}

/// 创建事件通道（无界；UI 每帧 `try_recv` 排空）。
pub fn event_channel() -> (EventSender, EventReceiver) {
    crossbeam_channel::unbounded()
}

/// 应用级总线：同时持有命令与事件的收发两端。
///
/// `main` 创建总线后：启动适配的命令消费线程持有 [`AppBus::command_receiver`]，
/// `main` 的事件转发线程持有 [`AppBus::event_receiver`] 并把事件推送给 UI 事件 sink。
#[derive(Debug, Clone)]
pub struct AppBus {
    command_tx: CommandSender,
    command_rx: CommandReceiver,
    event_tx: EventSender,
    event_rx: EventReceiver,
}

impl Default for AppBus {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(dead_code)] // 生产路径已接线；`try_recv_*` 等查询辅助方法保留给测试/诊断
impl AppBus {
    /// 新建总线（两对无界通道）。
    pub fn new() -> Self {
        let (command_tx, command_rx) = command_channel();
        let (event_tx, event_rx) = event_channel();
        Self {
            command_tx,
            command_rx,
            event_tx,
            event_rx,
        }
    }

    /// 命令发送端（克隆给单实例/UI 线程）。
    pub fn command_sender(&self) -> CommandSender {
        self.command_tx.clone()
    }

    /// 事件发送端（克隆给后台线程）。
    pub fn event_sender(&self) -> EventSender {
        self.event_tx.clone()
    }

    /// 命令接收端（交给启动适配的命令消费线程）。
    pub fn command_receiver(&self) -> CommandReceiver {
        self.command_rx.clone()
    }

    /// 事件接收端（`main` 事件转发线程消费并推送给 UI）。
    pub fn event_receiver(&self) -> EventReceiver {
        self.event_rx.clone()
    }

    /// 非阻塞取一条命令（测试/诊断辅助；生产消费走 [`AppBus::command_receiver`]）。
    pub fn try_recv_command(&self) -> Option<AppCommand> {
        self.command_rx.try_recv().ok()
    }

    /// 非阻塞取一条事件（测试/诊断辅助；生产消费走 [`AppBus::event_receiver`]）。
    pub fn try_recv_event(&self) -> Option<AppEvent> {
        self.event_rx.try_recv().ok()
    }

    /// 投递一条命令（失败仅说明总线已关闭）。
    pub fn send_command(&self, command: AppCommand) {
        if let Err(error) = self.command_tx.send(command) {
            eprintln!("[ffmpegfreeui-rs][调试] 应用命令总线已关闭：{error}");
        }
    }

    /// 投递一条事件。
    pub fn send_event(&self, event: AppEvent) {
        if let Err(error) = self.event_tx.send(event) {
            eprintln!("[ffmpegfreeui-rs][调试] 应用事件总线已关闭：{error}");
        }
    }

    /// 投递通知事件。
    pub fn notice(&self, level: NoticeLevel, message: impl Into<String>) {
        self.send_event(AppEvent::Notice {
            level,
            message: message.into(),
        });
    }

    /// 提交一次启动参数调用：同时投递命令（后端处理）与事件（UI 感知）。
    ///
    /// 空参数(`StartupArgs::is_empty`)直接忽略并返回 `false`。
    pub fn submit_startup_args(&self, args: StartupArgs) -> bool {
        if args.is_empty() {
            return false;
        }
        self.send_command(AppCommand::HandleStartupArgs(args.clone()));
        self.send_event(AppEvent::StartupArgsReceived(args));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::parse_startup_args;

    fn sample_startup() -> StartupArgs {
        parse_startup_args(&[
            "-i".to_string(),
            "in.mkv".to_string(),
            "--preset-file".to_string(),
            "预设A".to_string(),
        ])
    }

    #[test]
    fn submit_startup_args_sends_command_and_event() {
        let bus = AppBus::new();
        let startup = sample_startup();
        assert!(bus.submit_startup_args(startup.clone()));

        assert_eq!(
            bus.try_recv_command(),
            Some(AppCommand::HandleStartupArgs(startup.clone()))
        );
        assert_eq!(
            bus.try_recv_event(),
            Some(AppEvent::StartupArgsReceived(startup))
        );
        assert!(bus.try_recv_command().is_none());
        assert!(bus.try_recv_event().is_none());
    }

    #[test]
    fn empty_startup_args_are_ignored() {
        let bus = AppBus::new();
        assert!(!bus.submit_startup_args(StartupArgs::default()));
        assert!(bus.try_recv_command().is_none());
        assert!(bus.try_recv_event().is_none());
    }

    #[test]
    fn notice_and_shutdown_events_are_routed() {
        let bus = AppBus::new();
        bus.notice(NoticeLevel::Warning, "队列监听失败");
        bus.send_event(AppEvent::ShutdownRequested);
        assert_eq!(
            bus.try_recv_event(),
            Some(AppEvent::Notice {
                level: NoticeLevel::Warning,
                message: "队列监听失败".to_string(),
            })
        );
        assert_eq!(bus.try_recv_event(), Some(AppEvent::ShutdownRequested));
    }

    #[test]
    fn cloned_senders_reach_same_receivers() {
        let bus = AppBus::new();
        let command_tx = bus.command_sender();
        let event_tx = bus.event_sender();
        command_tx.send(AppCommand::ReloadSettings).unwrap();
        event_tx
            .send(AppEvent::Notice {
                level: NoticeLevel::Info,
                message: "哔哔".to_string(),
            })
            .unwrap();
        assert_eq!(bus.try_recv_command(), Some(AppCommand::ReloadSettings));
        assert!(matches!(
            bus.try_recv_event(),
            Some(AppEvent::Notice {
                level: NoticeLevel::Info,
                ..
            })
        ));
    }
}
