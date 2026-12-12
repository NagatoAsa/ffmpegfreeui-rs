//! 系统原生文件/文件夹选择器（rfd）。
//!
//! - Linux：使用 XDG Desktop Portal（KDE 下为 Dolphin 风格的 KDE 文件选择器，GNOME 下为
//!   GNOME Files 风格），无需应用自绘对话框；
//! - Windows / macOS：使用各自系统原生对话框（资源管理器 / Finder）；
//! - 对话框在后台线程中阻塞等待，UI 线程通过 `poll` 非阻塞取结果，避免卡死界面。
//!
//! 环境变量：
//! - `FFMPEGFREEUI_RS_INTERNAL_PICKER=1`：强制使用应用内置选择器（无 Portal 的桌面/自动化测试降级）；
//! - `FFMPEGFREEUI_RS_NATIVE_PICKER_DEMO=1`：启动后自动打开一次系统选择器（截图/验收用）。

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};

/// 选择模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativePickMode {
    /// 选择一个或多个文件。
    Files,
    /// 选择一个文件夹。
    Folder,
}

/// 系统选择器的一次结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativePickOutcome {
    /// 用户选择了路径（文件或文件夹；取消时不会返回此值）。
    Picked(Vec<PathBuf>),
    /// 用户取消。
    Cancelled,
    /// 对话框无法工作（例如桌面没有 XDG Portal 服务）。
    Failed(String),
}

/// 正在等待系统对话框的后台任务。
#[derive(Debug)]
pub struct NativePicker {
    mode: NativePickMode,
    receiver: Receiver<NativePickOutcome>,
}

impl NativePicker {
    /// 打开系统选择器（在后台线程创建对话框，立即返回）。
    pub fn open(mode: NativePickMode, start_dir: Option<PathBuf>) -> Result<Self, String> {
        let (sender, receiver) = mpsc::channel();
        std::thread::Builder::new()
            .name("ffmpegfreeui-rs-native-picker".to_owned())
            .spawn(move || {
                let outcome = run_dialog(mode, start_dir);
                // UI 已退出/取消等待时发送失败可忽略。
                let _ = sender.send(outcome);
            })
            .map_err(|error| format!("无法启动系统文件选择器线程：{error}"))?;
        Ok(Self { mode, receiver })
    }

    /// 选择模式。
    #[must_use]
    pub fn mode(&self) -> NativePickMode {
        self.mode
    }

    /// 非阻塞取结果：`None` 表示对话框仍在打开。
    pub fn poll(&self) -> Option<NativePickOutcome> {
        match self.receiver.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(NativePickOutcome::Failed(
                "系统文件选择器意外退出（rfd/桌面 Portal 不可用？）".to_owned(),
            )),
        }
    }
}

/// 在后台线程中创建并运行系统对话框（阻塞直到用户选择/取消）。
fn run_dialog(mode: NativePickMode, start_dir: Option<PathBuf>) -> NativePickOutcome {
    let mut dialog = rfd::FileDialog::new().set_title(match mode {
        NativePickMode::Files => "选择输入文件",
        NativePickMode::Folder => "选择输入文件夹",
    });
    if let Some(dir) = start_dir.filter(|dir| dir.is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    if mode == NativePickMode::Files {
        // 只对文件模式加媒体类型筛选；文件夹模式由系统对话框处理。
        dialog = dialog.add_filter(
            "常用媒体文件",
            &[
                "mp4", "mkv", "mov", "avi", "webm", "ts", "m2ts", "m4v", "flv", "wmv", "mpg",
                "mpeg", "mp3", "aac", "flac", "wav", "m4a", "opus", "ogg", "srt", "ass", "ssa",
                "vtt", "sup", "jpg", "jpeg", "png", "webp", "bmp",
            ],
        );
    }
    let picked = match mode {
        NativePickMode::Files => dialog.pick_files(),
        NativePickMode::Folder => dialog.pick_folder().map(|path| vec![path]),
    };
    match picked {
        Some(paths) if !paths.is_empty() => NativePickOutcome::Picked(paths),
        // rfd 在部分后端（如 Portal 不可用）会返回 None，与「取消」不可区分；
        // 记录为取消，UI 侧不弹错误（可通过 FFMPEGFREEUI_RS_INTERNAL_PICKER=1 降级）。
        _ => NativePickOutcome::Cancelled,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn picker_thread_reports_result_or_cancellation() {
        // 不依赖真实桌面对话框：用同一线程机制跑一个假的「对话框」，验证 poll 语义。
        let (sender, receiver) = mpsc::channel();
        let picker = NativePicker {
            mode: NativePickMode::Files,
            receiver,
        };
        assert_eq!(picker.mode(), NativePickMode::Files);
        assert_eq!(picker.poll(), None);
        sender
            .send(NativePickOutcome::Picked(vec![PathBuf::from(
                "/videos/a.mp4",
            )]))
            .expect("发送结果");
        let outcome = picker.poll().expect("应取到结果");
        assert_eq!(
            outcome,
            NativePickOutcome::Picked(vec![PathBuf::from("/videos/a.mp4")])
        );
        // 通道断开 → Failed（防止后台线程异常退出时 UI 永久等待）。
        drop(sender);
        std::thread::sleep(Duration::from_millis(10));
        assert!(matches!(picker.poll(), Some(NativePickOutcome::Failed(_))));
    }

    #[test]
    fn open_with_invalid_start_dir_does_not_panic() {
        // 只验证创建线程的接口不会 panic；真正的对话框无法在无桌面环境自动化测试。
        let result = NativePicker::open(NativePickMode::Files, Some(PathBuf::from("/不存在")));
        assert!(result.is_ok(), "创建选择器线程失败：{result:?}");
    }
}
