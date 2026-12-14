//! 调试播放器进程：ffmpeg 内嵌视频解码 + ffplay 后台音频。
//!
//! 设计要点：
//! - **视频**：外部 ffmpeg 以固定 `1280×720` RGBA rawvideo 输出到 stdout（`scale` 保持比例、
//!   `pad` 居中、`format=rgba`）；读取线程每次从 stdout 读满一整帧放进「最新帧」槽，
//!   UI 只消费最新一帧并上传 egui 纹理，因此解码快于界面刷新时不会积压旧帧；
//! - **音频**：ffplay 以 `-nodisp -vn -autoexit` 在后台播放，**不创建任何窗口**；ffplay
//!   缺失时只给出提示、视频照常播放；
//! - **生命周期**：Unix 子进程独立进程组（`process_group(0)` + `kill(-pgid)`，覆盖
//!   ffmpeg/ffplay 的整棵进程树），Windows 用 [`crate::command::new`]（隐藏控制台）+
//!   `Child::kill`；`stop` 先置停止标志再终止进程，阻塞在管道上的读取线程随管道关闭退出，
//!   并且只做有界 join，不阻塞 UI 线程；
//! - **进度**：stderr 行交给 core 的 [`ProgressParser`]，复用其
//!   `parse_time_seconds` / `extract_duration_seconds` 规则解析 `Duration:` 与 `time=`。
//!
//! 不引入 async/运行时，也不新增 Cargo 依赖。

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_core::queue::progress::ProgressParser;

/// 内嵌视频帧宽（逻辑像素；固定输出，与源分辨率无关）。
pub const VIDEO_WIDTH: usize = 1280;
/// 内嵌视频帧高（逻辑像素；16:9）。
pub const VIDEO_HEIGHT: usize = 720;
/// 单帧 RGBA 字节数（`VIDEO_WIDTH * VIDEO_HEIGHT * 4`）。
pub const FRAME_BYTES: usize = VIDEO_WIDTH * VIDEO_HEIGHT * 4;

/// 终止子进程的宽限期：先 SIGTERM，超时再 SIGKILL。
const TERMINATE_GRACE: Duration = Duration::from_millis(300);
/// SIGKILL 后等待收尸的时长。
const KILL_GRACE: Duration = Duration::from_millis(1000);
/// 有界 join 读取线程的上限（线程通常随管道关闭立即退出）。
const READER_JOIN_TIMEOUT: Duration = Duration::from_millis(500);
/// 错误行保留的最大字符数（避免把整段日志塞进状态）。
const MAX_ERROR_CHARS: usize = 300;

/// 预览播放参数（由 UI 组装）。
#[derive(Debug, Clone, PartialEq)]
pub struct PlayerOptions {
    /// 媒体文件路径。
    pub media: PathBuf,
    /// 起始位置（秒；0 = 从头）。
    pub start_seconds: f64,
    /// 预览时长（秒；`None` = 播放到结尾）。
    pub preview_seconds: Option<f64>,
    /// 预览滤镜（空 = 只用固定缩放/补边链）。
    pub filter: Option<String>,
    /// 是否循环播放。
    pub loop_play: bool,
    /// 音量（0..=100，传给 ffplay `-volume`）。
    pub volume: u8,
}

impl PlayerOptions {
    /// 以媒体路径创建默认参数（起始 0、不循环、音量 100）。
    #[must_use]
    pub fn new(media: impl Into<PathBuf>) -> Self {
        Self {
            media: media.into(),
            start_seconds: 0.0,
            preview_seconds: None,
            filter: None,
            loop_play: false,
            volume: 100,
        }
    }
}

/// 后台音频状态（ffplay 缺失/启动失败时视频不受影响）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AudioState {
    /// 尚未启动（页面未播放或已停止）。
    #[default]
    Inactive,
    /// ffplay 后台音频正在播放。
    Playing,
    /// 未找到 ffplay（视频照常播放，页面提示「无音频（未找到 ffplay）」）。
    Missing,
    /// ffplay 启动失败（附 IO 错误文本）。
    Failed(String),
}

impl AudioState {
    /// 是否正在播放音频。
    #[must_use]
    pub fn is_playing(&self) -> bool {
        matches!(self, Self::Playing)
    }
}

/// 播放器状态快照（相对解码起点的位置与媒体总时长，单位秒）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlayerStatus {
    /// 当前解码位置（相对本次 `-ss` 起点；UI 显示时需加上播放起点）。
    pub position_seconds: f64,
    /// 媒体总时长（来自 ffmpeg stderr `Duration:`；未知为 0）。
    pub total_seconds: f64,
    /// 后台音频状态。
    pub audio: AudioState,
    /// 最近一条 ffmpeg 错误行（仅保留首条）。
    pub last_error: Option<String>,
}

/// 视频进程自然结束的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackEnd {
    /// 退出码是否为成功。
    pub success: bool,
    /// 退出码（被信号终止时为 `None`）。
    pub code: Option<i32>,
    /// 从启动到结束的时长。
    pub elapsed: Duration,
}

/// 播放器启动错误。
#[derive(Debug, thiserror::Error)]
pub enum PlayerError {
    /// 媒体文件不存在/不可读。
    #[error("媒体文件不存在或不可读：{path}")]
    MediaUnavailable {
        /// 媒体文件路径。
        path: PathBuf,
    },
    /// ffmpeg 启动失败。
    #[error("无法启动 ffmpeg（{program}）：{source}")]
    VideoSpawn {
        /// ffmpeg 程序路径。
        program: String,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
}

/// 共享状态（stderr 读取线程写、UI 轮询读）。
#[derive(Debug, Clone, Default)]
struct SharedStatus {
    position_seconds: f64,
    total_seconds: f64,
    audio: AudioState,
    last_error: Option<String>,
}

/// 「最新帧」槽：读取线程覆盖写入，UI 取走后归还缓冲区复用，避免每帧分配。
#[derive(Debug, Clone, Default)]
struct FrameSlot {
    state: Arc<Mutex<FrameState>>,
}

#[derive(Debug, Default)]
struct FrameState {
    latest: Option<Vec<u8>>,
    spare: Option<Vec<u8>>,
}

impl FrameSlot {
    /// 取走最新帧（没有新帧时返回 `None`）。
    fn take_latest(&self) -> Option<Vec<u8>> {
        lock_mutex(&self.state).latest.take()
    }

    /// 归还用完的帧缓冲（长度不符时丢弃）。
    fn recycle(&self, buffer: Vec<u8>) {
        if buffer.len() != FRAME_BYTES {
            return;
        }
        let mut state = lock_mutex(&self.state);
        if state.spare.is_none() {
            state.spare = Some(buffer);
        }
    }

    /// 写入一帧，返回读取线程下一帧可复用的缓冲区。
    fn store(&self, buffer: Vec<u8>) -> Vec<u8> {
        let mut state = lock_mutex(&self.state);
        let previous = state.latest.replace(buffer);
        let next = state.spare.take().or(previous).unwrap_or_default();
        if next.len() == FRAME_BYTES {
            next
        } else {
            vec![0u8; FRAME_BYTES]
        }
    }

    /// 清空最新帧与备用缓冲（停止时释放内存）。
    fn clear(&self) {
        let mut state = lock_mutex(&self.state);
        state.latest = None;
        state.spare = None;
    }
}

/// 运行中的调试播放器：视频子进程 + 可选音频子进程 + 读取线程。
pub struct PlayerHandle {
    video: Child,
    video_pid: u32,
    audio: Option<Child>,
    frames: FrameSlot,
    status: Arc<Mutex<SharedStatus>>,
    stop_flag: Arc<AtomicBool>,
    readers: Vec<JoinHandle<()>>,
    started: Instant,
    finished: bool,
    stopped: bool,
}

impl std::fmt::Debug for PlayerHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PlayerHandle")
            .field("video_pid", &self.video_pid)
            .field("audio", &self.audio.is_some())
            .field("finished", &self.finished)
            .field("stopped", &self.stopped)
            .finish()
    }
}

impl PlayerHandle {
    /// 启动播放：优先后台 ffplay 音频，再启动 ffmpeg 视频解码。
    ///
    /// - `ffmpeg`：解码器可执行文件；
    /// - `ffplay`：后台音频可执行文件；`None` 表示不尝试音频（测试用），否则缺失会被
    ///   降级为 [`AudioState::Missing`]，不影响视频；
    /// - `options`：预览参数。
    pub fn start(
        ffmpeg: &Path,
        ffplay: Option<&Path>,
        options: PlayerOptions,
    ) -> Result<Self, PlayerError> {
        if !options.media.is_file() {
            return Err(PlayerError::MediaUnavailable {
                path: options.media.clone(),
            });
        }

        let mut initial_status = SharedStatus::default();
        let mut audio_child = match ffplay {
            Some(program) => match spawn_audio(program, &options) {
                Ok(child) => {
                    initial_status.audio = AudioState::Playing;
                    Some(child)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    initial_status.audio = AudioState::Missing;
                    None
                }
                Err(error) => {
                    initial_status.audio = AudioState::Failed(error.to_string());
                    None
                }
            },
            None => {
                initial_status.audio = AudioState::Missing;
                None
            }
        };
        let status = Arc::new(Mutex::new(initial_status));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let mut video = match spawn_video(ffmpeg, &options) {
            Ok(child) => child,
            Err(source) => {
                if let Some(child) = audio_child.as_mut() {
                    terminate_child(child);
                }
                return Err(PlayerError::VideoSpawn {
                    program: ffmpeg.to_string_lossy().into_owned(),
                    source,
                });
            }
        };
        let video_pid = video.id();

        let Some(stdout) = video.stdout.take() else {
            if let Some(child) = audio_child.as_mut() {
                terminate_child(child);
            }
            terminate_child(&mut video);
            return Err(PlayerError::VideoSpawn {
                program: ffmpeg.to_string_lossy().into_owned(),
                source: io::Error::other("ffmpeg stdout 管道不可用"),
            });
        };
        let Some(stderr) = video.stderr.take() else {
            if let Some(child) = audio_child.as_mut() {
                terminate_child(child);
            }
            terminate_child(&mut video);
            return Err(PlayerError::VideoSpawn {
                program: ffmpeg.to_string_lossy().into_owned(),
                source: io::Error::other("ffmpeg stderr 管道不可用"),
            });
        };

        let frames = FrameSlot::default();
        let readers = vec![
            spawn_frame_reader(stdout, frames.clone(), Arc::clone(&stop_flag)),
            spawn_status_reader(stderr, Arc::clone(&status), Arc::clone(&stop_flag)),
        ];

        Ok(Self {
            video,
            video_pid,
            audio: audio_child,
            frames,
            status,
            stop_flag,
            readers,
            started: Instant::now(),
            finished: false,
            stopped: false,
        })
    }

    /// 视频子进程 pid（展示与测试用）。
    #[must_use]
    pub fn video_pid(&self) -> u32 {
        self.video_pid
    }

    /// 当前状态快照。
    #[must_use]
    pub fn status(&self) -> PlayerStatus {
        let shared = lock_mutex(&self.status);
        PlayerStatus {
            position_seconds: sanitize_seconds(shared.position_seconds),
            total_seconds: sanitize_seconds(shared.total_seconds),
            audio: shared.audio.clone(),
            last_error: shared.last_error.clone(),
        }
    }

    /// 取走最新一帧（长度恒为 [`FRAME_BYTES`]）。
    pub fn take_frame(&self) -> Option<Vec<u8>> {
        self.frames.take_latest()
    }

    /// 归还用完的帧缓冲（下帧复用，避免重复分配）。
    pub fn recycle_frame(&self, buffer: Vec<u8>) {
        self.frames.recycle(buffer);
    }

    /// 非阻塞轮询视频进程：自然结束时回收音频并返回结束事件（只返回一次）。
    pub fn poll_exit(&mut self) -> Option<PlaybackEnd> {
        if self.finished {
            return None;
        }
        match self.video.try_wait() {
            Ok(Some(status)) => {
                self.finished = true;
                self.stop_flag.store(true, Ordering::SeqCst);
                if let Some(mut child) = self.audio.take() {
                    terminate_child(&mut child);
                }
                Some(PlaybackEnd {
                    success: status.success(),
                    code: status.code(),
                    elapsed: self.started.elapsed(),
                })
            }
            Ok(None) => None,
            Err(_) => {
                self.finished = true;
                self.stop_flag.store(true, Ordering::SeqCst);
                if let Some(mut child) = self.audio.take() {
                    terminate_child(&mut child);
                }
                Some(PlaybackEnd {
                    success: false,
                    code: None,
                    elapsed: self.started.elapsed(),
                })
            }
        }
    }

    /// 停止播放：终止视频/音频进程组，请求读取线程退出并有界 join（幂等）。
    pub fn stop(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        self.stop_flag.store(true, Ordering::SeqCst);
        terminate_child(&mut self.video);
        if let Some(mut child) = self.audio.take() {
            terminate_child(&mut child);
        }
        // 两个读取线程共享同一个 join 预算：stop 最坏只阻塞约 READER_JOIN_TIMEOUT。
        let deadline = Instant::now() + READER_JOIN_TIMEOUT;
        for reader in std::mem::take(&mut self.readers) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            join_thread_quietly(reader, remaining);
        }
        self.frames.clear();
        self.finished = true;
    }
}

impl Drop for PlayerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// 参数构造（纯函数，便于单测）
// ---------------------------------------------------------------------------

/// 固定视频输出滤镜链：保持比例缩放到 1280×720 内、黑色补边居中、转 RGBA。
///
/// `preview_filter` 非空时先接在链首（用户选择的预览滤镜只影响画面，不改变编码参数）。
#[must_use]
pub fn video_filter_chain(preview_filter: Option<&str>) -> String {
    let mut chain = String::new();
    if let Some(filter) = preview_filter
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        chain.push_str(filter);
        chain.push(',');
    }
    chain.push_str(&format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease:force_divisible_by=2",
        width = VIDEO_WIDTH,
        height = VIDEO_HEIGHT
    ));
    chain.push_str(&format!(
        ",pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:color=black,format=rgba",
        width = VIDEO_WIDTH,
        height = VIDEO_HEIGHT
    ));
    chain
}

/// ffmpeg 视频解码参数（stdout 输出固定尺寸 rawvideo RGBA）。
#[must_use]
pub fn video_args(options: &PlayerOptions) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".to_owned(),
        "-nostdin".to_owned(),
        "-loglevel".to_owned(),
        "info".to_owned(),
        "-re".to_owned(),
    ];
    if options.loop_play {
        args.push("-stream_loop".to_owned());
        args.push("-1".to_owned());
    }
    push_position_args(&mut args, options);
    args.push("-i".to_owned());
    args.push(options.media.to_string_lossy().into_owned());
    args.push("-vf".to_owned());
    args.push(video_filter_chain(options.filter.as_deref()));
    args.extend(
        ["-an", "-sn", "-f", "rawvideo", "-pix_fmt", "rgba", "pipe:1"]
            .into_iter()
            .map(str::to_owned),
    );
    args
}

/// ffplay 后台音频参数（`-nodisp -vn -autoexit`，不创建任何窗口）。
#[must_use]
pub fn audio_args(options: &PlayerOptions) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-nodisp".to_owned(),
        "-vn".to_owned(),
        "-autoexit".to_owned(),
        "-volume".to_owned(),
        options.volume.min(100).to_string(),
    ];
    if options.loop_play {
        args.push("-loop".to_owned());
        args.push("0".to_owned());
    }
    args.push("-ss".to_owned());
    args.push(format_seconds(options.start_seconds));
    if let Some(seconds) = options.preview_seconds {
        args.push("-t".to_owned());
        args.push(format_seconds(seconds));
    }
    args.push(options.media.to_string_lossy().into_owned());
    args
}

/// 追加 `-ss`（起点）与 `-t`（预览时长）；起点为 0 时省略 `-ss`。
fn push_position_args(args: &mut Vec<String>, options: &PlayerOptions) {
    if options.start_seconds > 0.0 {
        args.push("-ss".to_owned());
        args.push(format_seconds(options.start_seconds));
    }
    if let Some(seconds) = options.preview_seconds.filter(|seconds| *seconds > 0.0) {
        args.push("-t".to_owned());
        args.push(format_seconds(seconds));
    }
}

/// 秒数 → ffmpeg 参数文本（最多 3 位小数，去掉多余的 0）。
fn format_seconds(seconds: f64) -> String {
    let clamped = if seconds.is_finite() {
        seconds.max(0.0)
    } else {
        0.0
    };
    let mut text = format!("{clamped:.3}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text.is_empty() {
        "0".to_owned()
    } else {
        text
    }
}

/// 有限非负秒数；非法值归零。
fn sanitize_seconds(seconds: f64) -> f64 {
    if seconds.is_finite() && seconds >= 0.0 {
        seconds
    } else {
        0.0
    }
}

// ---------------------------------------------------------------------------
// 子进程
// ---------------------------------------------------------------------------

fn spawn_video(program: &Path, options: &PlayerOptions) -> io::Result<Child> {
    let mut command = crate::command::new(program);
    command
        .args(video_args(options))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_process_group(&mut command);
    command.spawn()
}

fn spawn_audio(program: &Path, options: &PlayerOptions) -> io::Result<Child> {
    let mut command = crate::command::new(program);
    command
        .args(audio_args(options))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_process_group(&mut command);
    command.spawn()
}

/// Unix 让播放器成为独立进程组组长（pid == pgid），之后可整组终止；
/// Windows 的 `CREATE_NO_WINDOW` 已由 [`crate::command::new`] 设置，播放器没有子进程树。
fn configure_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = command;
    }
}

/// 终止播放器子进程：Unix 先 SIGTERM 整组、超时 SIGKILL 整组；Windows 用 `Child::kill`。
fn terminate_child(child: &mut Child) {
    if matches!(child.try_wait(), Ok(Some(_))) {
        return;
    }
    #[cfg(unix)]
    {
        let pgid = child.id() as i32;
        if pgid > 0 {
            // SAFETY: kill(2) 是异步信号安全系统调用；pid 取负表示向整个进程组发送信号，
            // 参数均为普通整数；失败（进程已退出/无权限）由后续 try_wait 兜底。
            unsafe {
                libc::kill(-pgid, libc::SIGTERM);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
    if wait_bounded(child, TERMINATE_GRACE) {
        return;
    }
    #[cfg(unix)]
    {
        let pgid = child.id() as i32;
        if pgid > 0 {
            // SAFETY: 同 SIGTERM 分支；SIGKILL 无法被忽略，随后 wait 收尸。
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
    if !wait_bounded(child, KILL_GRACE) {
        // 极端情况下（不可中断睡眠）只做最后兜底，避免留下僵尸或 DLL。
        let _ = child.wait();
    }
}

/// 轮询等待子进程退出；返回是否在超时前退出。
fn wait_bounded(child: &mut Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(_) => return true,
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// 有界 join：超时后放弃（读取线程随管道 EOF/停止标志自行退出）。
fn join_thread_quietly(thread: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !thread.is_finished() {
        if Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let _ = thread.join();
}

// ---------------------------------------------------------------------------
// 读取线程
// ---------------------------------------------------------------------------

/// 从流中读取恰好一帧到 `buffer`；流结束/不足一帧返回 `false`。
fn read_frame<R: Read>(reader: &mut R, buffer: &mut [u8]) -> bool {
    buffer.fill(0);
    reader.read_exact(buffer).is_ok()
}

fn spawn_frame_reader(
    mut stdout: ChildStdout,
    frames: FrameSlot,
    stop_flag: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut buffer = vec![0u8; FRAME_BYTES];
        loop {
            if stop_flag.load(Ordering::SeqCst) {
                return;
            }
            if !read_frame(&mut stdout, &mut buffer) {
                return;
            }
            buffer = frames.store(buffer);
        }
    })
}

fn spawn_status_reader(
    stderr: ChildStderr,
    status: Arc<Mutex<SharedStatus>>,
    stop_flag: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut parser = ProgressParser::new();
        let mut reader = crate::process::LineReader::new(io::BufReader::new(stderr));
        loop {
            if stop_flag.load(Ordering::SeqCst) {
                return;
            }
            match reader.next_line() {
                Ok(Some(event)) => apply_status_line(&mut parser, &status, event.text()),
                Ok(None) | Err(_) => return,
            }
        }
    })
}

/// 解析一行 ffmpeg stderr：进度/总时长交给 core `ProgressParser`，错误行留作提示。
fn apply_status_line(parser: &mut ProgressParser, status: &Arc<Mutex<SharedStatus>>, line: &str) {
    if parser.parse_line(line) {
        let progress = parser.progress();
        let mut shared = lock_mutex(status);
        if progress.total_seconds > 0.0 {
            shared.total_seconds = progress.total_seconds;
        }
        if progress.current_seconds > 0.0 {
            shared.position_seconds = progress.current_seconds;
        }
        return;
    }
    if let Some(message) = error_line(line) {
        let mut shared = lock_mutex(status);
        if shared.last_error.is_none() {
            shared.last_error = Some(message);
        }
    }
}

/// 识别 ffmpeg 错误行（只保留首条，长度有界）。
fn error_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    const NEEDLES: &[&str] = &[
        "error",
        "invalid",
        "failed",
        "no such file",
        "permission denied",
        "not found",
        "unknown encoder",
        "could not",
    ];
    if !NEEDLES.iter().any(|needle| lower.contains(needle)) {
        return None;
    }
    Some(truncate_text(trimmed, MAX_ERROR_CHARS))
}

/// 按字符截断文本（附省略号）。
fn truncate_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

/// 取锁；中毒时取回内部值继续（播放器状态不应因一次 panic 卡死）。
fn lock_mutex<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn options() -> PlayerOptions {
        PlayerOptions {
            media: PathBuf::from("/videos/输入 文件.mkv"),
            start_seconds: 12.5,
            preview_seconds: Some(10.0),
            filter: Some("fps=24".to_owned()),
            loop_play: true,
            volume: 80,
        }
    }

    #[test]
    fn video_args_use_fixed_rgba_rawvideo_pipeline() {
        let args = video_args(&options());
        assert_eq!(args[0], "-hide_banner");
        assert!(args.iter().any(|arg| arg == "-re"));
        assert!(args.windows(2).any(|pair| pair == ["-ss", "12.5"]));
        assert!(args.windows(2).any(|pair| pair == ["-t", "10"]));
        assert!(args.windows(2).any(|pair| pair == ["-stream_loop", "-1"]));
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-i", "/videos/输入 文件.mkv"])
        );
        let filter = args
            .windows(2)
            .find_map(|pair| (pair[0] == "-vf").then(|| pair[1].as_str()))
            .expect("缺少 -vf");
        assert!(filter.starts_with("fps=24,"), "{filter}");
        assert!(
            filter.contains("scale=1280:720:force_original_aspect_ratio=decrease"),
            "{filter}"
        );
        assert!(
            filter.contains("pad=1280:720:(ow-iw)/2:(oh-ih)/2"),
            "{filter}"
        );
        assert!(filter.ends_with("format=rgba"), "{filter}");
        assert!(args.windows(2).any(|pair| pair == ["-f", "rawvideo"]));
        assert!(args.windows(2).any(|pair| pair == ["-pix_fmt", "rgba"]));
        assert!(args.iter().any(|arg| arg == "-an"));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
        assert_eq!(FRAME_BYTES, VIDEO_WIDTH * VIDEO_HEIGHT * 4);
    }

    #[test]
    fn video_args_omit_zero_position_and_keep_plain_filter_chain() {
        let options = PlayerOptions::new("/a.mkv");
        let args = video_args(&options);
        assert!(!args.iter().any(|arg| arg == "-ss"));
        assert!(!args.iter().any(|arg| arg == "-t"));
        assert!(!args.iter().any(|arg| arg == "-stream_loop"));
        let filter = args
            .windows(2)
            .find_map(|pair| (pair[0] == "-vf").then(|| pair[1].as_str()))
            .expect("缺少 -vf");
        assert!(filter.starts_with("scale="), "{filter}");
    }

    #[test]
    fn audio_args_are_headless_and_carry_volume_and_position() {
        let args = audio_args(&options());
        assert!(args.iter().any(|arg| arg == "-nodisp"));
        assert!(args.iter().any(|arg| arg == "-vn"));
        assert!(args.iter().any(|arg| arg == "-autoexit"));
        assert!(args.windows(2).any(|pair| pair == ["-volume", "80"]));
        assert!(args.windows(2).any(|pair| pair == ["-ss", "12.5"]));
        assert!(args.windows(2).any(|pair| pair == ["-t", "10"]));
        assert!(args.windows(2).any(|pair| pair == ["-loop", "0"]));
        assert_eq!(
            args.last().map(String::as_str),
            Some("/videos/输入 文件.mkv")
        );
        // 音频参数不得包含任何窗口尺寸/外部窗口选项。
        assert!(!args.iter().any(|arg| arg == "-x" || arg == "-y"));
    }

    #[test]
    fn volume_is_clamped_to_0_100() {
        let mut options = options();
        options.volume = 150;
        let args = audio_args(&options);
        assert!(
            args.windows(2).any(|pair| pair == ["-volume", "100"]),
            "{args:?}"
        );
    }

    #[test]
    fn seconds_are_formatted_without_trailing_zeros() {
        assert_eq!(format_seconds(0.0), "0");
        assert_eq!(format_seconds(5.0), "5");
        assert_eq!(format_seconds(12.5), "12.5");
        assert_eq!(format_seconds(0.25), "0.25");
        assert_eq!(format_seconds(-3.0), "0");
        assert_eq!(format_seconds(f64::NAN), "0");
    }

    #[test]
    fn read_frame_splits_exact_frames_and_rejects_partial_tail() {
        let mut reader = Cursor::new((0u8..10).collect::<Vec<u8>>());
        let mut frame = [0u8; 4];
        assert!(read_frame(&mut reader, &mut frame));
        assert_eq!(frame, [0, 1, 2, 3]);
        assert!(read_frame(&mut reader, &mut frame));
        assert_eq!(frame, [4, 5, 6, 7]);
        assert!(!read_frame(&mut reader, &mut frame), "不足一帧应返回 false");
    }

    #[test]
    fn frame_slot_keeps_only_the_latest_frame_and_recycles_buffers() {
        let slot = FrameSlot::default();
        let buffer = slot.store(vec![1u8; FRAME_BYTES]);
        assert_eq!(buffer.len(), FRAME_BYTES, "store 应返回可复用缓冲");
        let buffer = slot.store(vec![2u8; FRAME_BYTES]);
        assert_eq!(buffer.len(), FRAME_BYTES, "store 应返回可复用缓冲");

        let latest = slot.take_latest().expect("应有最新帧");
        assert_eq!(latest[0], 2, "只保留最新一帧");
        assert!(slot.take_latest().is_none(), "取走后不应重复返回同一帧");

        // 归还后再次写入复用缓冲，不改变帧内容语义。
        slot.recycle(latest);
        let reused = slot.store(vec![3u8; FRAME_BYTES]);
        assert_eq!(reused.len(), FRAME_BYTES);
        let latest = slot.take_latest().expect("应有最新帧");
        assert_eq!(latest[0], 3);
        slot.clear();
        assert!(slot.take_latest().is_none());
    }

    #[test]
    fn duration_and_progress_are_parsed_from_stderr_lines() {
        let status = Arc::new(Mutex::new(SharedStatus::default()));
        let mut parser = ProgressParser::new();

        apply_status_line(
            &mut parser,
            &status,
            "  Duration: 00:01:23.45, start: 0.000000, bitrate: 1234 kb/s",
        );
        let snapshot = lock_mutex(&status).clone();
        assert!((snapshot.total_seconds - 83.45).abs() < 1e-6);

        apply_status_line(
            &mut parser,
            &status,
            "frame=  120 fps=30 q=-1.0 Lsize=0kB time=00:00:05.00 bitrate=0.0kbits/s speed=1x",
        );
        let snapshot = lock_mutex(&status).clone();
        assert!((snapshot.position_seconds - 5.0).abs() < 1e-6);
        assert!((snapshot.total_seconds - 83.45).abs() < 1e-6);

        // `time=N/A`（开头/结尾常见）不得把已知位置重置为 0。
        apply_status_line(
            &mut parser,
            &status,
            "frame=  0 fps=0 q=0.0 size=N/A time=N/A",
        );
        let snapshot = lock_mutex(&status).clone();
        assert!((snapshot.position_seconds - 5.0).abs() < 1e-6);
    }

    #[test]
    fn ffmpeg_error_lines_are_captured_once_and_truncated() {
        let status = Arc::new(Mutex::new(SharedStatus::default()));
        let mut parser = ProgressParser::new();
        apply_status_line(
            &mut parser,
            &status,
            "[in#0] Error opening input: No such file or directory",
        );
        apply_status_line(&mut parser, &status, "第二个 error 行不应覆盖");
        let first = lock_mutex(&status).last_error.clone().expect("应捕获错误");
        assert!(first.contains("No such file"), "{first}");

        let long = format!("Error {}", "x".repeat(MAX_ERROR_CHARS + 20));
        let truncated = truncate_text(&long, MAX_ERROR_CHARS);
        assert!(truncated.ends_with('…'));
        assert_eq!(truncated.chars().count(), MAX_ERROR_CHARS + 1);
    }

    #[test]
    fn missing_ffplay_reports_not_found_without_video_impact() {
        let error = spawn_audio(
            Path::new("ffmpegfreeui-rs-player-definitely-missing-ffplay"),
            &PlayerOptions::new("/a.mkv"),
        )
        .expect_err("不存在的程序应启动失败");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    /// Unix 进程生命周期：用 fake ffmpeg 脚本验证整帧读取、进度解析、整组终止。
    #[cfg(unix)]
    #[test]
    fn fake_decoder_streams_frames_progress_and_stops_process_group() {
        use std::os::unix::fs::PermissionsExt;

        struct TempDir(PathBuf);
        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-player-test-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录失败");
        let guard = TempDir(dir.clone());

        let script = dir.join("fake-ffmpeg.sh");
        let content = format!(
            "#!/bin/sh\n\
             printf 'Duration: 00:00:07.50, start: 0.000000, bitrate: 1 kb/s\\n' >&2\n\
             dd if=/dev/zero bs={FRAME_BYTES} count=2 2>/dev/null\n\
             printf 'frame=   2 fps=30 q=-1.0 size=0kB time=00:00:03.00 bitrate=0.0kbits/s speed=1x\\r' >&2\n\
             sleep 5\n"
        );
        std::fs::write(&script, content).expect("写入 fake 脚本失败");
        let mut permissions = std::fs::metadata(&script)
            .expect("脚本元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script, permissions).expect("设置脚本可执行位失败");

        let media = dir.join("fake.mp4");
        std::fs::write(&media, b"fake-media").expect("写入 fake 媒体失败");

        let mut player = PlayerHandle::start(&script, None, PlayerOptions::new(&media))
            .expect("fake ffmpeg 应能启动");
        assert_eq!(player.status().audio, AudioState::Missing);

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut frame: Option<Vec<u8>> = None;
        let mut status = player.status();
        while Instant::now() < deadline {
            if frame.is_none() {
                frame = player.take_frame();
            }
            status = player.status();
            if frame.is_some() && status.total_seconds > 0.0 && status.position_seconds > 0.0 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }

        let frame = frame.expect("5 秒内应读到一整帧");
        assert_eq!(frame.len(), FRAME_BYTES);
        player.recycle_frame(frame);
        assert!((status.total_seconds - 7.5).abs() < 1e-6, "{status:?}");
        assert!((status.position_seconds - 3.0).abs() < 1e-6, "{status:?}");

        let pid = player.video_pid();
        player.stop();
        assert!(process_gone(pid), "stop 后视频进程组应被终止");
        assert!(player.take_frame().is_none(), "stop 后帧槽应清空");

        drop(guard);
    }

    #[cfg(unix)]
    fn process_gone(pid: u32) -> bool {
        for _ in 0..100 {
            // SAFETY: kill(pid, 0) 只探测进程是否存在，不发送信号；参数为普通整数。
            let alive = unsafe { libc::kill(pid as i32, 0) } == 0;
            if !alive {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    /// 真实 ffmpeg 验证（默认忽略）：
    /// `FFMPEGFREEUI_RS_REAL_MEDIA=<媒体文件> [FFMPEGFREEUI_RS_FFMPEG=<ffmpeg 路径>]`
    /// `[FFMPEGFREEUI_RS_REAL_FFPLAY=<ffplay 路径>]`
    /// `cargo test -p ffmpegfreeui-rs-platform --lib real_ffmpeg -- --ignored --nocapture`
    #[cfg(unix)]
    #[test]
    #[ignore = "需要 FFMPEGFREEUI_RS_REAL_MEDIA 指向真实媒体文件与可用的 ffmpeg; Unix process_gone"]
    fn real_ffmpeg_decodes_1280x720_rgba_first_frame_and_progress() {
        let Some(media) = std::env::var_os("FFMPEGFREEUI_RS_REAL_MEDIA") else {
            panic!("请设置 FFMPEGFREEUI_RS_REAL_MEDIA 指向真实媒体文件");
        };
        let ffmpeg = std::env::var_os("FFMPEGFREEUI_RS_FFMPEG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("ffmpeg"));
        let ffplay = std::env::var_os("FFMPEGFREEUI_RS_REAL_FFPLAY").map(PathBuf::from);
        let options = PlayerOptions {
            media: PathBuf::from(media),
            start_seconds: 1.0,
            preview_seconds: Some(3.0),
            filter: None,
            loop_play: false,
            volume: 50,
        };
        let mut player = PlayerHandle::start(&ffmpeg, ffplay.as_deref(), options)
            .expect("真实 ffmpeg 应能启动解码");
        if ffplay.is_some() {
            assert_eq!(
                player.status().audio,
                AudioState::Playing,
                "真实 ffplay 应成功启动后台音频"
            );
        }
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut frame: Option<Vec<u8>> = None;
        let mut status = player.status();
        while Instant::now() < deadline {
            if frame.is_none() {
                frame = player.take_frame();
            }
            status = player.status();
            if frame.is_some() && status.total_seconds > 0.0 && status.position_seconds > 0.0 {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let frame = frame.expect("15 秒内应读到真实视频首帧");
        assert_eq!(frame.len(), FRAME_BYTES);
        assert!(
            frame.iter().any(|byte| *byte != 0),
            "首帧不应是全零（黑帧）"
        );
        let center = (VIDEO_HEIGHT / 2 * VIDEO_WIDTH + VIDEO_WIDTH / 2) * 4;
        println!(
            "首帧 bytes={} size={}x{} center_rgba={:?} total={:.2}s position={:.2}s audio={:?}",
            frame.len(),
            VIDEO_WIDTH,
            VIDEO_HEIGHT,
            &frame[center..center + 4],
            status.total_seconds,
            status.position_seconds,
            status.audio
        );
        assert!(
            status.total_seconds > 0.0,
            "应从 Duration: 解析出总时长：{status:?}"
        );
        player.recycle_frame(frame);
        let pid = player.video_pid();
        player.stop();
        assert!(process_gone(pid), "真实 ffmpeg 停止后不应遗留进程");
    }
}
