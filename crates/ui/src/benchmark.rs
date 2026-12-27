//! 视频编码器基准测试运行器。
//!
//! 行为对齐上游 6.6.8 `视频编码器基准测试_v6.执行测试Async` 与
//! `基准测试资源采样_v6.采样Async`：
//! - 解析 stdout 的 `-progress pipe:1` 输出：只认 `frame=` + 非负整数行；
//! - 首个 `frame=` 到达后开始 10 秒窗口，窗口内按行记录（相对首帧累计帧数）；
//! - 无首帧超时 15 秒（上游没有该超时，作为我方改进项，避免 ffmpeg 挂死）；
//! - 用户取消 / 窗口到期 / 超时 → `terminate_tree(2s)` 终止整棵进程树；
//! - 每 500ms 采样进程 CPU/RAM/GPU（CPU 换算为「全核合计 100%」口径并标注；
//!   GPU 为 Windows 逐进程 PDH（多引擎取最大），其它平台展示 N/A）；
//! - 汇总：总帧数取最后样本；平均 = 总帧数 / 实测时长；逐秒桶差分取最低/最高；
//! - stderr 尾部保留（错误对话框展示）；Drop 置取消并 join 工作线程，避免残留进程。
//!
//! 运行器在专用线程里跑，UI 通过 [`BenchmarkState::poll`] 非阻塞取事件。

use crate::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use crate::time::Instant;
use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::{self, Sender};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc::{Receiver, TryRecvError};
#[cfg(not(target_arch = "wasm32"))]
use std::thread::{self, JoinHandle};

#[cfg(target_arch = "wasm32")]
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_platform::gpu::GpuVendor;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_platform::monitor::{Monitor, detect_cpu_groups};
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_platform::process::{
    ChildHandle, LineEvent, ProcessRunner, SpawnSpec, SystemProcessRunner,
};

#[cfg(target_arch = "wasm32")]
use crate::remote::benchmark::{BenchmarkEvent, BenchmarkRunData, BenchmarkRunState};
use crate::theme::Theme;

/// 基准测试窗口（秒）：首帧后 10 秒截止。
pub const TEST_SECONDS: f64 = 10.0;
/// 无首帧超时（我方改进项：避免 ffmpeg 初始化失败时无限等待）。
pub const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);
/// CPU/RAM 采样周期。
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
/// 终止进程树的宽限期。
pub const TERMINATE_GRACE: Duration = Duration::from_secs(2);
/// stderr 尾部保留上限（字节，按字符边界截断）。
pub const STDERR_TAIL_LIMIT: usize = 8192;

/// 测试分辨率档位（顺序与上游一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BenchmarkResolution {
    /// 档位显示名（720P/900P/…）。
    pub label: &'static str,
    /// 宽。
    pub width: u32,
    /// 高。
    pub height: u32,
}

/// 分辨率档位表（顺序与上游一致）。
pub const RESOLUTIONS: [BenchmarkResolution; 6] = [
    BenchmarkResolution {
        label: "720P",
        width: 1280,
        height: 720,
    },
    BenchmarkResolution {
        label: "900P",
        width: 1600,
        height: 900,
    },
    BenchmarkResolution {
        label: "1080P",
        width: 1920,
        height: 1080,
    },
    BenchmarkResolution {
        label: "1440P",
        width: 2560,
        height: 1440,
    },
    BenchmarkResolution {
        label: "2160P",
        width: 3840,
        height: 2160,
    },
    BenchmarkResolution {
        label: "4320P",
        width: 7680,
        height: 4320,
    },
];

/// 默认分辨率档位：1080P（上游首次为空；我方按检查点设计默认 1080P，属合理差异）。
pub const DEFAULT_RESOLUTION_INDEX: usize = 2;

/// 帧率评价分档（八档；文案为中性意译，不照抄上游）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchmarkRating {
    /// ≤1 FPS。
    UpToOne,
    /// ≤2 FPS。
    UpToTwo,
    /// ≤3 FPS。
    UpToThree,
    /// ≤10 FPS。
    UpToTen,
    /// ≤20 FPS。
    UpToTwenty,
    /// ≤40 FPS。
    UpToForty,
    /// ≤60 FPS。
    UpToSixty,
    /// >60 FPS。
    AboveSixty,
}

impl BenchmarkRating {
    /// 由平均 FPS 取分档（`NaN` 按 0 处理）。
    #[must_use]
    pub fn from_average_fps(fps: f64) -> Self {
        let fps = if fps.is_finite() { fps.max(0.0) } else { 0.0 };
        if fps <= 1.0 {
            Self::UpToOne
        } else if fps <= 2.0 {
            Self::UpToTwo
        } else if fps <= 3.0 {
            Self::UpToThree
        } else if fps <= 10.0 {
            Self::UpToTen
        } else if fps <= 20.0 {
            Self::UpToTwenty
        } else if fps <= 40.0 {
            Self::UpToForty
        } else if fps <= 60.0 {
            Self::UpToSixty
        } else {
            Self::AboveSixty
        }
    }

    /// 评价文本（中性语义）。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::UpToOne => "极慢（≤1 FPS）",
            Self::UpToTwo => "非常慢（≤2 FPS）",
            Self::UpToThree => "很慢（≤3 FPS）",
            Self::UpToTen => "偏慢（≤10 FPS）",
            Self::UpToTwenty => "较慢（≤20 FPS）",
            Self::UpToForty => "中等（≤40 FPS）",
            Self::UpToSixty => "较快（≤60 FPS）",
            Self::AboveSixty => "很快（>60 FPS）",
        }
    }

    /// 评价颜色（红→橙→白→蓝→绿；用主题 token 表达，不照抄上游颜色名）。
    #[must_use]
    pub fn color(self, theme: &Theme) -> egui::Color32 {
        match self {
            Self::UpToOne | Self::UpToTwo | Self::UpToThree | Self::UpToTen => theme.error,
            Self::UpToTwenty => theme.warning,
            Self::UpToForty => theme.text,
            Self::UpToSixty => theme.accent,
            Self::AboveSixty => theme.success,
        }
    }
}

/// 一次运行内某指标的聚合（综合=算术平均；最低/最高为样本极值）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ResourceStats {
    /// 样本数（0 = 无数据 → 展示 N/A）。
    pub samples: usize,
    /// 算术平均。
    pub average: f64,
    /// 最低值。
    pub min: f64,
    /// 最高值。
    pub max: f64,
}

impl ResourceStats {
    /// 由样本构造聚合（忽略非有限/负值；无有效样本 → 全 0、`samples == 0`）。
    #[must_use]
    pub fn from_samples(values: &[f64]) -> Self {
        let mut stats = Self::default();
        let mut sum = 0.0;
        for value in values.iter().copied() {
            if !value.is_finite() || value < 0.0 {
                continue;
            }
            if stats.samples == 0 {
                stats.min = value;
                stats.max = value;
            } else {
                stats.min = stats.min.min(value);
                stats.max = stats.max.max(value);
            }
            stats.samples += 1;
            sum += value;
        }
        if stats.samples > 0 {
            stats.average = sum / stats.samples as f64;
        }
        stats
    }

    /// 是否没有有效样本（UI 显示 N/A）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples == 0
    }
}

/// 帧数统计结果。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FrameSummary {
    /// 总编码帧数（最后样本）。
    pub total_frames: u64,
    /// 平均 FPS（总帧数 / 实测时长）。
    pub average_fps: f64,
    /// 逐秒桶最低 FPS。
    pub min_fps: f64,
    /// 逐秒桶最高 FPS。
    pub max_fps: f64,
}

/// 一次基准测试的结果（成功或用户取消但有样本）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct BenchmarkResult {
    /// 总编码帧数。
    pub total_frames: u64,
    /// 平均 FPS。
    pub average_fps: f64,
    /// 最低 FPS（逐秒桶）。
    pub min_fps: f64,
    /// 最高 FPS（逐秒桶）。
    pub max_fps: f64,
    /// 实测时长（秒）：首帧到测试结束，≤10。
    pub duration_secs: f64,
    /// CPU 占用（全核合计 100% 口径；首拍仅建立基线不计样本）。
    pub cpu: ResourceStats,
    /// 进程 RAM 工作集（字节）。
    pub ram: ResourceStats,
    /// GPU 占用（0..=100，同进程多引擎取最大值）。
    ///
    /// 仅 Windows 有逐进程 PDH 采样；其它平台或无计数器时恒无样本 → N/A。
    pub gpu: ResourceStats,
}

impl BenchmarkResult {
    /// 评价分档。
    #[must_use]
    pub fn rating(&self) -> BenchmarkRating {
        BenchmarkRating::from_average_fps(self.average_fps)
    }
}

/// 解析 `-progress pipe:1` 的 `frame=` 行（上游只认 `frame=` + 非负整数）。
#[must_use]
pub fn parse_progress_frame(line: &str) -> Option<u64> {
    let raw = line.strip_prefix("frame=")?;
    let value = raw.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// 汇总帧数（复刻上游 `汇总帧数`）：总帧数取最后样本，平均 = 总帧数 / 时长，
/// 逐秒桶取每秒末样本差分，最低/最高取桶值的 min/max；时长不足 1 秒时桶退化为平均值。
#[must_use]
pub fn summarize_frames(samples: &[(f64, u64)], duration_secs: f64) -> Option<FrameSummary> {
    if samples.is_empty() || !duration_secs.is_finite() || duration_secs <= 0.0 {
        return None;
    }
    let total_frames = samples.last()?.1;
    let mut per_second: Vec<f64> = Vec::new();
    let mut previous: u64 = 0;
    let mut current: u64 = 0;
    let mut index = 0usize;
    let whole_seconds = duration_secs.floor().max(0.0) as u64;
    for second in 1..=whole_seconds {
        while index < samples.len() && samples[index].0 <= second as f64 {
            current = samples[index].1;
            index += 1;
        }
        per_second.push(current.saturating_sub(previous) as f64);
        previous = current;
    }
    let average_fps = total_frames as f64 / duration_secs;
    if per_second.is_empty() {
        per_second.push(average_fps);
    }
    let mut min_fps = f64::INFINITY;
    let mut max_fps = f64::NEG_INFINITY;
    for value in per_second {
        min_fps = min_fps.min(value);
        max_fps = max_fps.max(value);
    }
    Some(FrameSummary {
        total_frames,
        average_fps,
        min_fps,
        max_fps,
    })
}

/// 字节格式化（与上游 / 规则一致：≥1GiB → `x.x GB`；≥1MiB → `x MB`
/// ≥1KiB → `x KB`；否则 `x B`）。
#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{} MB", bytes / MIB)
    } else if bytes >= KIB {
        format!("{} KB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 百分比资源行（CPU/GPU）；无样本 → 三项 N/A。
#[must_use]
pub fn format_percent_resource(label: &str, stats: &ResourceStats) -> String {
    if stats.is_empty() {
        return format!("{label} 综合占用 N/A | 最低值 N/A | 最高值 N/A");
    }
    format!(
        "{label} 综合占用 {:.1}% | 最低值 {:.1}% | 最高值 {:.1}%",
        stats.average, stats.min, stats.max
    )
}

/// 字节资源行（RAM）；无样本 → 三项 N/A。
#[must_use]
pub fn format_bytes_resource(label: &str, stats: &ResourceStats) -> String {
    if stats.is_empty() {
        return format!("{label} 综合占用 N/A | 最低值 N/A | 最高值 N/A");
    }
    format!(
        "{label} 综合占用 {} | 最低值 {} | 最高值 {}",
        format_bytes(stats.average.round() as u64),
        format_bytes(stats.min.round() as u64),
        format_bytes(stats.max.round() as u64),
    )
}

/// 帧率详情行（字段顺序与上游一致，补 FPS 单位）。
#[must_use]
pub fn format_frame_details(result: &BenchmarkResult) -> String {
    format!(
        "总编码帧数 {} | 最低帧数 {:.1} FPS | 最高帧数 {:.1} FPS | 平均帧数 {:.1} FPS",
        result.total_frames, result.min_fps, result.max_fps, result.average_fps
    )
}

/// 当前配置显示：CPU 名 → 总内存 → 各 GPU 名。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ConfigDisplay {
    /// CPU 型号。
    pub cpu: Option<String>,
    /// 总物理内存（字节；0 = 读不到）。
    pub memory_bytes: u64,
    /// GPU 适配器（名称 + 厂商，UI 按厂商着色）。
    pub gpus: Vec<ConfigGpu>,
}

/// 一个 GPU 适配器的展示信息。
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigGpu {
    /// 适配器名称。
    pub name: String,
    /// 厂商（着色/过滤用）。
    pub vendor: GpuVendor,
}

impl ConfigDisplay {
    /// 是否读取失败（全部为空）。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cpu.is_none() && self.memory_bytes == 0 && self.gpus.is_empty()
    }
}

/// 读取当前配置显示（CPU/内存/GPU 名；失败字段留空，不 panic）。
///
/// GPU 过滤对齐上游语义：跳过空名、含 `virtual`/`remote`（大小写不敏感）的适配器；
/// 厂商过滤由平台 GPU 枚举负责（已排除软件/远程适配器）。
#[must_use]
pub fn load_config_display() -> ConfigDisplay {
    #[cfg(target_arch = "wasm32")]
    {
        // 浏览器没有本机 CPU/内存/GPU 数据源（不伪造配置）；监控/基准后端按需填充。
        ConfigDisplay {
            cpu: None,
            memory_bytes: 0,
            gpus: Vec::new(),
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let cpu = detect_cpu_groups()
            .into_iter()
            .next()
            .map(|group| group.name)
            .filter(|name| !name.trim().is_empty());
        let memory_bytes = Monitor::new().sample().mem.total_bytes;
        let gpus = ffmpegfreeui_rs_platform::gpu::enumerate_adapters()
            .into_iter()
            .filter(|adapter| keep_adapter_name(&adapter.name))
            .map(|adapter| ConfigGpu {
                name: adapter.name,
                vendor: adapter.vendor,
            })
            .collect();
        ConfigDisplay {
            cpu,
            memory_bytes,
            gpus,
        }
    }
}

/// GPU 名称过滤（空名/虚拟/远程适配器不展示）。
#[cfg(not(target_arch = "wasm32"))]
fn keep_adapter_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_lowercase();
    !lower.contains("virtual") && !lower.contains("remote")
}

/// 基准测试状态机（UI 每帧 `poll`；工作线程不阻塞 UI 线程）。
#[derive(Debug)]
pub struct BenchmarkState {
    /// 后台事件接收端（运行中才有）。
    #[cfg(not(target_arch = "wasm32"))]
    events: Option<Receiver<BenchmarkEvent>>,
    /// 工作线程句柄（运行中才有；Drop 时 join）。浏览器端没有本地基准线程。
    #[cfg(not(target_arch = "wasm32"))]
    worker: Option<JoinHandle<()>>,
    /// 取消标志（工作线程轮询）。
    #[cfg(not(target_arch = "wasm32"))]
    cancel: Arc<AtomicBool>,
    /// 是否正在测试。
    running: bool,
    /// 首帧后累计秒数（UI 计时显示）。
    progress_seconds: f64,
    /// 是否已收到首帧进度。
    first_frame_seen: bool,
    /// 上一次完成的测试结果（成功后常显，直到下一次开始）。
    result: Option<BenchmarkResult>,
    /// 上一次失败原因。
    error: Option<String>,
    /// stderr 尾部（错误对话框补充）。
    stderr_tail: String,
    /// 上次测试是否被用户取消（无样本时 UI 显示“已取消/无样本”）。
    last_cancelled: bool,
    /// 当前选择的分辨率下标。
    resolution_index: usize,
    /// 是否等待“确认开始”对话框。
    pending_confirm: bool,
    /// 待弹出的错误对话框正文（页面消费一次）。
    pending_dialog: Option<String>,
    /// 当前配置显示（异步加载；None = 尚未加载成功）。
    config: Option<ConfigDisplay>,
    /// 配置加载结果接收端。
    #[cfg(not(target_arch = "wasm32"))]
    config_rx: Option<Receiver<ConfigDisplay>>,
    /// 是否已发起配置加载（一次性）。
    config_requested: bool,
    /// 服务端基准运行 id（浏览器经 `BenchmarkBackend` 跟踪）。
    #[cfg(target_arch = "wasm32")]
    run_id: Option<String>,
    /// 启动请求尚未返回 run_id 时用户已点击停止：run_id 到达后立即取消。
    #[cfg(target_arch = "wasm32")]
    cancel_on_start: bool,
}

impl Default for BenchmarkState {
    fn default() -> Self {
        Self::new()
    }
}

impl BenchmarkState {
    /// 新建状态（默认 1080P）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            events: None,
            #[cfg(not(target_arch = "wasm32"))]
            worker: None,
            #[cfg(not(target_arch = "wasm32"))]
            cancel: Arc::new(AtomicBool::new(false)),
            running: false,
            progress_seconds: 0.0,
            first_frame_seen: false,
            result: None,
            error: None,
            stderr_tail: String::new(),
            last_cancelled: false,
            resolution_index: DEFAULT_RESOLUTION_INDEX,
            pending_confirm: false,
            pending_dialog: None,
            config: None,
            #[cfg(not(target_arch = "wasm32"))]
            config_rx: None,
            config_requested: false,
            #[cfg(target_arch = "wasm32")]
            run_id: None,
            #[cfg(target_arch = "wasm32")]
            cancel_on_start: false,
        }
    }

    /// 当前选择的分辨率。
    #[must_use]
    pub fn resolution(&self) -> BenchmarkResolution {
        RESOLUTIONS
            .get(self.resolution_index)
            .copied()
            .unwrap_or(RESOLUTIONS[DEFAULT_RESOLUTION_INDEX])
    }

    /// 设置分辨率下标（越界忽略）。
    pub fn set_resolution_index(&mut self, index: usize) {
        if index < RESOLUTIONS.len() {
            self.resolution_index = index;
        }
    }

    /// 当前分辨率下标（浏览器 `BenchmarkBackend::start` 使用）。
    #[must_use]
    pub fn resolution_index(&self) -> usize {
        self.resolution_index
    }

    /// 当前服务端基准运行 id（浏览器端；启动请求尚未返回时为 None）。
    #[cfg(target_arch = "wasm32")]
    #[must_use]
    pub fn active_run_id(&self) -> Option<&str> {
        self.run_id.as_deref()
    }

    /// 是否正在测试。
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running
    }

    /// 首帧后累计秒数（运行中显示）。
    #[must_use]
    pub fn progress_seconds(&self) -> f64 {
        self.progress_seconds
    }

    /// 是否已收到首帧进度。
    #[must_use]
    pub fn first_frame_seen(&self) -> bool {
        self.first_frame_seen
    }

    /// 最近一次结果。
    #[must_use]
    pub fn result(&self) -> Option<&BenchmarkResult> {
        self.result.as_ref()
    }

    /// 最近一次错误。
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// stderr 尾部。
    #[must_use]
    pub fn stderr_tail(&self) -> &str {
        &self.stderr_tail
    }

    /// 上次测试是否被用户取消。
    #[must_use]
    pub fn last_cancelled(&self) -> bool {
        self.last_cancelled
    }

    /// 当前配置显示（None = 尚未加载完成）。
    #[must_use]
    pub fn config(&self) -> Option<&ConfigDisplay> {
        self.config.as_ref()
    }

    /// 是否等待确认对话框。
    #[must_use]
    pub fn pending_confirm(&self) -> bool {
        self.pending_confirm
    }

    /// 请求开始测试（只打开确认对话框；真正启动在 [`Self::start`]）。
    pub fn request_start(&mut self) {
        if !self.running {
            self.pending_confirm = true;
        }
    }

    /// 取消“确认开始”对话框。
    pub fn cancel_confirm(&mut self) {
        self.pending_confirm = false;
    }

    /// 发起当前配置异步加载（幂等；失败静默保持“无”）。
    pub fn ensure_config_loaded(&mut self) {
        if self.config_requested {
            return;
        }
        self.config_requested = true;
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (sender, receiver) = mpsc::channel();
            self.config_rx = Some(receiver);
            let spawned = thread::Builder::new()
                .name("ffmpegfreeui-rs-benchmark-config".to_owned())
                .spawn(move || {
                    let _ = sender.send(load_config_display());
                });
            if spawned.is_err() {
                self.config_rx = None;
            }
        }
        #[cfg(target_arch = "wasm32")]
        {
            // 浏览器端同步取空配置（无本机 CPU/内存/GPU 数据，不启动线程）。
            self.config = Some(load_config_display());
        }
    }

    /// 开始测试：启动 `program argv`（已由 core 生成、已确认），工作线程监控进度。
    ///
    /// 启动失败返回中文错误（调用方展示；状态保持未运行）。
    pub fn start(&mut self, program: PathBuf, argv: Vec<String>) -> Result<(), String> {
        if self.running {
            return Err("基准测试已在进行中。".to_owned());
        }
        if argv.is_empty() {
            return Err("基准测试命令为空，无法启动。".to_owned());
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (program, argv);
            self.pending_confirm = false;
            return Err("基准测试不可用".to_owned());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.pending_confirm = false;
            let runner = SystemProcessRunner::new();
            let spec = SpawnSpec::new(program)
                .args(argv)
                .extra_redirect_progress(true);
            let child = runner
                .spawn(spec)
                .map_err(|error| format!("基准测试启动失败：{error}"))?;
            let cancel = Arc::new(AtomicBool::new(false));
            let (sender, receiver) = mpsc::channel();
            let worker_cancel = Arc::clone(&cancel);
            let spawned = thread::Builder::new()
                .name("ffmpegfreeui-rs-benchmark".to_owned())
                .spawn(move || {
                    let outcome =
                        run_benchmark(child, &worker_cancel, &sender, BenchmarkLimits::default());
                    let _ = sender.send(BenchmarkEvent::Finished(outcome));
                });
            let worker = match spawned {
                Ok(worker) => worker,
                Err(error) => {
                    // `child` 已被移入闭包但线程未创建：闭包参数随 spawn 失败被丢弃，
                    // ChildHandle::drop 会终止进程树（在 `std::thread::spawn` 失败路径上）。
                    return Err(format!("无法创建基准测试线程：{error}"));
                }
            };
            self.events = Some(receiver);
            self.worker = Some(worker);
            self.cancel = cancel;
            self.running = true;
            self.progress_seconds = 0.0;
            self.first_frame_seen = false;
            self.result = None;
            self.error = None;
            self.stderr_tail.clear();
            self.last_cancelled = false;
            self.pending_dialog = None;
            Ok(())
        }
    }

    /// 浏览器端启动基准测试：经 `BenchmarkBackend` 发起（服务端执行，无本地进程/线程）。
    ///
    /// 服务端 run_id 经 `BenchmarkEvent::Started` 异步交付；本地错误（非法分辨率、
    /// 未登录、后端未安装）立即以中文返回。启动成功后进入运行态，由 [`Self::poll`]
    /// 消费后端事件并轮询状态。
    #[cfg(target_arch = "wasm32")]
    pub fn start_remote(
        &mut self,
        preset: PresetV6,
        resolution_index: usize,
    ) -> Result<(), String> {
        if self.running {
            return Err("基准测试已在进行中。".to_owned());
        }
        let Some(backend) = crate::remote::benchmark::benchmark_backend() else {
            return Err("基准测试不可用".to_owned());
        };
        // 浏览器无法阻塞等待 202：返回值是本地启动请求令牌，服务端 run_id 由
        // `BenchmarkEvent::Started` 交付（端口签名保持不变）。
        let _start_token = backend.start(preset, resolution_index)?;
        self.pending_confirm = false;
        self.running = true;
        self.progress_seconds = 0.0;
        self.first_frame_seen = false;
        self.result = None;
        self.error = None;
        self.stderr_tail.clear();
        self.last_cancelled = false;
        self.pending_dialog = None;
        self.run_id = None;
        self.cancel_on_start = false;
        Ok(())
    }

    /// 请求停止（工作线程察觉后终止进程树；不阻塞 UI）。
    pub fn stop(&mut self) {
        #[cfg(target_arch = "wasm32")]
        {
            if !self.running {
                return;
            }
            if let Some(run_id) = self.run_id.clone() {
                if let Some(backend) = crate::remote::benchmark::benchmark_backend() {
                    backend.cancel(&run_id);
                }
            } else {
                // 启动请求仍在途：run_id 到达后立即取消。
                self.cancel_on_start = true;
            }
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// 记录一次“未能启动”的失败（命令生成/进程启动错误），并排队错误对话框。
    ///
    /// 与后台运行失败的展示路径一致：评价行显示“基准测试失败”，对话框正文为错误原因。
    pub fn report_failure(&mut self, message: impl Into<String>) {
        self.running = false;
        self.pending_confirm = false;
        let message = message.into();
        self.result = None;
        self.error = Some(message.clone());
        self.stderr_tail.clear();
        self.last_cancelled = false;
        self.pending_dialog = Some(message);
    }

    /// 消费一次待弹出的错误对话框正文。
    pub fn take_pending_dialog(&mut self) -> Option<String> {
        self.pending_dialog.take()
    }

    /// 每帧轮询后台事件（非阻塞）；运行中返回后调用方可请求重绘。
    pub fn poll(&mut self) {
        #[cfg(target_arch = "wasm32")]
        {
            self.poll_remote();
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            // 配置异步加载。
            if let Some(receiver) = self.config_rx.take() {
                match receiver.try_recv() {
                    Ok(config) => self.config = Some(config),
                    Err(TryRecvError::Empty) => self.config_rx = Some(receiver),
                    Err(TryRecvError::Disconnected) => {}
                }
            }

            let Some(receiver) = self.events.take() else {
                return;
            };
            let mut finished: Option<BenchmarkOutcome> = None;
            loop {
                match receiver.try_recv() {
                    Ok(BenchmarkEvent::Progress { elapsed_secs }) => {
                        self.progress_seconds = elapsed_secs;
                        self.first_frame_seen = true;
                    }
                    Ok(BenchmarkEvent::Finished(outcome)) => {
                        finished = Some(outcome);
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        finished = Some(BenchmarkOutcome::worker_gone());
                        break;
                    }
                }
            }
            match finished {
                Some(outcome) => {
                    self.events = None;
                    if let Some(worker) = self.worker.take() {
                        let _ = worker.join();
                    }
                    self.apply_outcome(outcome);
                }
                None => self.events = Some(receiver),
            }
        }
    }

    /// 浏览器端每帧轮询：消费 `BenchmarkBackend` 事件（Started/Failed/State）并请求状态。
    #[cfg(target_arch = "wasm32")]
    fn poll_remote(&mut self) {
        let Some(backend) = crate::remote::benchmark::benchmark_backend() else {
            if self.running {
                self.finish_remote_failure("基准测试不可用".to_owned());
            }
            return;
        };
        for event in backend.take_events() {
            match event {
                BenchmarkEvent::Started { run_id } => {
                    self.run_id = Some(run_id.clone());
                    if self.cancel_on_start {
                        self.cancel_on_start = false;
                        backend.cancel(&run_id);
                    }
                }
                BenchmarkEvent::State { data } => self.apply_remote_run(data),
                BenchmarkEvent::Failed { op: _, message } => {
                    self.finish_remote_failure(message);
                }
            }
        }
        if !self.running {
            return;
        }
        let Some(run_id) = self.run_id.clone() else {
            return;
        };
        if let Some(result) = backend.poll(&run_id) {
            match result {
                Ok(data) => self.apply_remote_run(data),
                Err(message) => self.finish_remote_failure(message),
            }
        }
    }

    /// 应用一次服务端运行数据（运行中/完成/失败/取消），映射到既有 UI 字段。
    #[cfg(target_arch = "wasm32")]
    fn apply_remote_run(&mut self, data: BenchmarkRunData) {
        match data.state {
            BenchmarkRunState::Running => {
                self.running = true;
                self.progress_seconds = data
                    .progress
                    .as_ref()
                    .map_or(0.0, |progress| progress.seconds);
                self.first_frame_seen = data
                    .progress
                    .as_ref()
                    .is_some_and(|progress| progress.first_frame_seen);
                self.result = None;
                self.error = None;
                self.stderr_tail.clear();
                self.last_cancelled = false;
                self.pending_dialog = None;
            }
            BenchmarkRunState::Completed => {
                self.running = false;
                self.progress_seconds = 0.0;
                self.first_frame_seen = false;
                self.last_cancelled = false;
                self.stderr_tail.clear();
                match data.result {
                    Some(result) => {
                        self.result = Some(result);
                        self.error = None;
                        self.pending_dialog = None;
                    }
                    None => {
                        let message = "基准测试未返回结果。".to_owned();
                        self.result = None;
                        self.error = Some(message.clone());
                        self.pending_dialog = Some(build_failure_message(&message, ""));
                    }
                }
            }
            BenchmarkRunState::Failed => {
                let message = data.error.unwrap_or_else(|| "基准测试失败。".to_owned());
                self.finish_remote_failure(message);
            }
            BenchmarkRunState::Cancelled => {
                self.running = false;
                self.progress_seconds = 0.0;
                self.first_frame_seen = false;
                self.result = None;
                self.error = None;
                self.stderr_tail.clear();
                self.last_cancelled = true;
                self.pending_dialog = None;
            }
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn finish_remote_failure(&mut self, message: String) {
        self.running = false;
        self.progress_seconds = 0.0;
        self.first_frame_seen = false;
        self.result = None;
        self.error = Some(message.clone());
        self.stderr_tail.clear();
        self.last_cancelled = false;
        self.pending_dialog = Some(build_failure_message(&message, ""));
        self.run_id = None;
        self.cancel_on_start = false;
    }

    /// 应用一次运行结果（UI 状态切换）。
    #[cfg(not(target_arch = "wasm32"))]
    fn apply_outcome(&mut self, outcome: BenchmarkOutcome) {
        self.running = false;
        self.first_frame_seen = false;
        self.progress_seconds = 0.0;
        self.last_cancelled = outcome.cancelled;
        self.result = outcome.result;
        self.error = outcome.error;
        self.stderr_tail = outcome.stderr_tail;
        if let Some(error) = self.error.clone() {
            self.pending_dialog = Some(build_failure_message(&error, &self.stderr_tail));
        }
    }

    /// 运行中的 UI 计时文本（上游语义：等待进度 → 持续 x.x 秒）。
    #[must_use]
    pub fn status_text(&self) -> String {
        if !self.running {
            return String::new();
        }
        if self.first_frame_seen {
            format!("正在测试… | 持续 {:.1} 秒", self.progress_seconds)
        } else {
            "正在测试… | 等待进度…".to_owned()
        }
    }
}

impl Drop for BenchmarkState {
    fn drop(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.cancel.store(true, Ordering::SeqCst);
            if let Some(worker) = self.worker.take() {
                // 工作线程会在 50ms 内察觉取消并终止进程树，避免应用退出后残留 ffmpeg。
                let _ = worker.join();
            }
        }
    }
}

/// 基准测试失败对话框正文（错误 + stderr 尾部）。
#[must_use]
pub fn build_failure_message(error: &str, stderr_tail: &str) -> String {
    let mut message = error.trim().to_owned();
    let tail = stderr_tail.trim();
    if !tail.is_empty() {
        message.push_str("\n\nFFmpeg 错误输出（末尾）：\n");
        message.push_str(tail);
    }
    message
}

// ---------------------------------------------------------------------------
// 工作线程
// ---------------------------------------------------------------------------

/// 基准测试超时/窗口参数（默认值对齐上游；测试可注入短超时）。
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy)]
struct BenchmarkLimits {
    test_seconds: f64,
    first_frame_timeout: Duration,
    sample_interval: Duration,
    terminate_grace: Duration,
}

#[cfg(not(target_arch = "wasm32"))]
impl Default for BenchmarkLimits {
    fn default() -> Self {
        Self {
            test_seconds: TEST_SECONDS,
            first_frame_timeout: FIRST_FRAME_TIMEOUT,
            sample_interval: SAMPLE_INTERVAL,
            terminate_grace: TERMINATE_GRACE,
        }
    }
}

/// 工作线程 → UI 事件。
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
enum BenchmarkEvent {
    /// 首帧后的进度（秒数，供 UI 计时）。
    Progress { elapsed_secs: f64 },
    /// 运行结束。
    Finished(BenchmarkOutcome),
}

/// 一次运行的结果/错误。
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
struct BenchmarkOutcome {
    /// 成功（或取消但有样本）时的统计；无样本/失败为 None。
    pub result: Option<BenchmarkResult>,
    /// 失败原因（None = 成功或用户取消）。
    pub error: Option<String>,
    /// stderr 尾部。
    pub stderr_tail: String,
    /// 是否由用户取消。
    pub cancelled: bool,
}

#[cfg(not(target_arch = "wasm32"))]
impl BenchmarkOutcome {
    /// 工作线程意外退出（事件通道断开但没收到 Finished）。
    fn worker_gone() -> Self {
        Self {
            result: None,
            error: Some("基准测试线程意外退出（未返回结果）。".to_owned()),
            stderr_tail: String::new(),
            cancelled: false,
        }
    }
}

/// 资源采样结果。
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone, Copy, Default)]
struct SampledResources {
    cpu: ResourceStats,
    ram: ResourceStats,
    gpu: ResourceStats,
}

/// 运行一次基准测试（阻塞直到进程结束/超时/取消）。
#[cfg(not(target_arch = "wasm32"))]
fn run_benchmark(
    mut child: ChildHandle,
    cancel: &AtomicBool,
    events: &Sender<BenchmarkEvent>,
    limits: BenchmarkLimits,
) -> BenchmarkOutcome {
    let pid = child.pid();
    let stdout = child.take_stdout_events();
    let stderr = child.take_stderr_events();

    // 资源采样与主循环并行；进程退出或测试结束时置停止标志。
    let sample_stop = Arc::new(AtomicBool::new(false));
    let sampler = stdout.is_some().then(|| {
        let stop = Arc::clone(&sample_stop);
        thread::Builder::new()
            .name("ffmpegfreeui-rs-benchmark-sample".to_owned())
            .spawn(move || sample_resources(pid, stop, limits.sample_interval))
            .ok()
    });

    let mut stderr_tail = String::new();
    let mut samples: Vec<(f64, u64)> = Vec::new();
    let mut first_frame_at: Option<Instant> = None;
    let mut first_frames: u64 = 0;
    let mut cancelled = false;
    let mut first_frame_timeout = false;
    let mut output_closed = false;
    let started = Instant::now();

    if let Some(stdout) = stdout {
        loop {
            if cancel.load(Ordering::SeqCst) {
                cancelled = true;
                break;
            }
            if let Some(first) = first_frame_at {
                if first.elapsed().as_secs_f64() >= limits.test_seconds {
                    break;
                }
            } else if started.elapsed() >= limits.first_frame_timeout {
                first_frame_timeout = true;
                break;
            }

            let mut stdout_closed = false;
            match stdout.recv_timeout(Duration::from_millis(50)) {
                Ok(LineEvent::Line(line)) => {
                    if let Some(frames) = parse_progress_frame(&line) {
                        let now = Instant::now();
                        if first_frame_at.is_none() {
                            first_frame_at = Some(now);
                            first_frames = frames;
                        }
                        let elapsed = first_frame_at
                            .map(|first| first.elapsed().as_secs_f64())
                            .unwrap_or(0.0);
                        if elapsed >= limits.test_seconds {
                            break;
                        }
                        let cumulative = frames.saturating_sub(first_frames);
                        samples.push((elapsed, cumulative));
                        let _ = events.send(BenchmarkEvent::Progress {
                            elapsed_secs: elapsed,
                        });
                    }
                }
                Ok(LineEvent::Truncated { .. }) => {}
                Ok(LineEvent::Error(message)) => append_tail(&mut stderr_tail, &message),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => stdout_closed = true,
            }
            if let Some(stderr) = &stderr {
                drain_stderr(stderr, &mut stderr_tail);
            }
            if stdout_closed {
                output_closed = true;
                break;
            }
        }
    }

    // 实测时长：首帧到循环结束，最多 10 秒（与上游 Math.Min 一致）。
    let measured_secs = first_frame_at.map_or(0.0, |first| {
        first.elapsed().as_secs_f64().min(limits.test_seconds)
    });
    // 测试窗口结束即停止资源采样（与上游在测试结束时取消采样一致）。
    sample_stop.store(true, Ordering::SeqCst);

    // 提前退出的退出码（被我们终止时通常为 None）。
    //
    // 管道 EOF 与进程真正退出之间可能有几十毫秒竞态（例如 `sh` 先关闭输出再退出）；
    // 输出已断开时先有界等待进程自然退出，避免把正常结束误判成“被异常终止”。
    let early_exit_code = if output_closed {
        child
            .wait_timeout(Duration::from_secs(1))
            .ok()
            .flatten()
            .and_then(|status| status.code())
    } else {
        child
            .try_wait()
            .ok()
            .flatten()
            .and_then(|status| status.code())
    };

    // 终止整棵进程树（已退出时为 no-op）。
    let _ = child.terminate_tree(limits.terminate_grace);
    let _ = child.wait();

    // 最后再收集一次 stderr（读取线程可能刚把尾部行送进通道）。
    if let Some(stderr) = &stderr {
        drain_stderr_blocking(stderr, &mut stderr_tail, Duration::from_millis(300));
    }
    if let Some(stderr) = &stderr {
        drain_stderr(stderr, &mut stderr_tail);
    }

    let resources = sampler
        .flatten()
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();

    let mut error: Option<String> = None;
    if first_frame_timeout {
        error = Some(format!(
            "基准测试超时：{:.0} 秒内未收到任何编码进度（首帧）。已终止测试，\
             请检查当前编码器/视频参数能否在本机 ffmpeg 上正常初始化。",
            limits.first_frame_timeout.as_secs_f64()
        ));
    } else if !cancelled && measured_secs < limits.test_seconds {
        if early_exit_code != Some(0) || samples.is_empty() {
            let detail = stderr_tail.trim();
            error = Some(if detail.is_empty() {
                match early_exit_code {
                    Some(code) => format!("FFmpeg 未返回可用的编码进度（退出码 {code}）。"),
                    None => "FFmpeg 未返回可用的编码进度（进程被异常终止）。".to_owned(),
                }
            } else {
                detail.to_owned()
            });
        }
    } else if !cancelled && samples.is_empty() {
        error = Some("基准测试未收到任何编码进度样本，已终止测试。".to_owned());
    }

    let result = if error.is_none() {
        summarize_frames(&samples, measured_secs).map(|summary| BenchmarkResult {
            total_frames: summary.total_frames,
            average_fps: summary.average_fps,
            min_fps: summary.min_fps,
            max_fps: summary.max_fps,
            duration_secs: measured_secs,
            cpu: resources.cpu,
            ram: resources.ram,
            gpu: resources.gpu,
        })
    } else {
        None
    };

    BenchmarkOutcome {
        result,
        error,
        stderr_tail,
        cancelled,
    }
}

/// 逐行收集 stderr 尾部（非阻塞）。
#[cfg(not(target_arch = "wasm32"))]
fn drain_stderr(receiver: &Receiver<LineEvent>, tail: &mut String) {
    while let Ok(event) = receiver.try_recv() {
        match event {
            LineEvent::Line(line) | LineEvent::Error(line) => append_tail(tail, &line),
            LineEvent::Truncated { text, .. } => append_tail(tail, &text),
        }
    }
}

/// 有界等待 stderr 读取线程把收尾行送进通道。
#[cfg(not(target_arch = "wasm32"))]
fn drain_stderr_blocking(receiver: &Receiver<LineEvent>, tail: &mut String, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        match receiver.recv_timeout(remaining) {
            Ok(LineEvent::Line(line) | LineEvent::Error(line)) => append_tail(tail, &line),
            Ok(LineEvent::Truncated { text, .. }) => append_tail(tail, &text),
            Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// 追加一行到尾部缓冲，并按 [`STDERR_TAIL_LIMIT`] 截断（保留最后 N 字节、字符边界安全）。
#[cfg(not(target_arch = "wasm32"))]
fn append_tail(tail: &mut String, line: &str) {
    let line = line.trim_end();
    if line.is_empty() {
        return;
    }
    if !tail.is_empty() {
        tail.push('\n');
    }
    tail.push_str(line);
    if tail.len() > STDERR_TAIL_LIMIT {
        let mut start = tail.len() - STDERR_TAIL_LIMIT;
        while start < tail.len() && !tail.is_char_boundary(start) {
            start += 1;
        }
        tail.drain(..start);
    }
}

/// 每 500ms 采样进程 CPU/RAM/GPU（CPU 首拍只建立差分基线；进程消失即结束）。
#[cfg(not(target_arch = "wasm32"))]
fn sample_resources(pid: u32, stop: Arc<AtomicBool>, interval: Duration) -> SampledResources {
    let mut monitor = Monitor::new();
    let core_count = detect_cpu_groups()
        .iter()
        .map(|group| group.core_count)
        .sum::<usize>()
        .max(1) as f64;
    let mut cpu_values: Vec<f64> = Vec::new();
    let mut ram_values: Vec<f64> = Vec::new();
    let mut gpu_values: Vec<f64> = Vec::new();
    let mut first_tick = true;
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Some(snapshot) = monitor.sample_process(pid) else {
            break;
        };
        // 首拍只建立 CPU/GPU 差分基线（上游同样不产生样本）；RAM 首拍即记录。
        if !first_tick {
            // `Monitor::sample_process` 是「单核满载 ≈ 100%」口径；换算为上游的全核合计。
            let all_cores = (snapshot.cpu_percent / core_count).clamp(0.0, 100.0);
            cpu_values.push(all_cores);
        }
        if snapshot.rss_bytes > 0 {
            ram_values.push(snapshot.rss_bytes as f64);
        }
        // GPU 逐进程采样仅 Windows 提供；首拍基线/其它平台为 None（不计样本、不记 0）。
        if let Some(gpu_percent) = snapshot.gpu_percent {
            gpu_values.push(f64::from(gpu_percent));
        }
        first_tick = false;

        // 分小步等待，保证取消/结束能及时退出。
        let deadline = Instant::now() + interval;
        while Instant::now() < deadline {
            if stop.load(Ordering::SeqCst) {
                return SampledResources {
                    cpu: ResourceStats::from_samples(&cpu_values),
                    ram: ResourceStats::from_samples(&ram_values),
                    gpu: ResourceStats::from_samples(&gpu_values),
                };
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    }
    SampledResources {
        cpu: ResourceStats::from_samples(&cpu_values),
        ram: ResourceStats::from_samples(&ram_values),
        gpu: ResourceStats::from_samples(&gpu_values),
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_frame_parser_matches_upstream_rule() {
        assert_eq!(parse_progress_frame("frame=0"), Some(0));
        assert_eq!(parse_progress_frame("frame=123"), Some(123));
        assert_eq!(parse_progress_frame("frame= 12"), Some(12));
        assert_eq!(parse_progress_frame("fps=30.0"), None);
        assert_eq!(parse_progress_frame("frame=-1"), None);
        assert_eq!(parse_progress_frame("frame=abc"), None);
        assert_eq!(parse_progress_frame("frame=1.5"), None);
        assert_eq!(parse_progress_frame(" frame=1"), None);
        assert_eq!(parse_progress_frame(""), None);
    }

    #[test]
    fn summary_uses_per_second_buckets_and_last_sample() {
        let samples = [(0.5, 15), (1.0, 30), (1.5, 45), (2.0, 60)];
        let summary = summarize_frames(&samples, 2.0).expect("应有结果");
        assert_eq!(summary.total_frames, 60);
        assert!((summary.average_fps - 30.0).abs() < 1e-9);
        // 第 1 秒 30 帧、第 2 秒再 30 帧 → 最低=最高=30。
        assert!((summary.min_fps - 30.0).abs() < 1e-9);
        assert!((summary.max_fps - 30.0).abs() < 1e-9);
    }

    #[test]
    fn summary_handles_partial_seconds_and_empty_samples() {
        // 时长 2.5 秒：桶只到第 2 秒；平均按 2.5 秒算。
        let samples = [(0.5, 15), (1.0, 30), (2.0, 60)];
        let summary = summarize_frames(&samples, 2.5).expect("应有结果");
        assert_eq!(summary.total_frames, 60);
        assert!((summary.average_fps - 24.0).abs() < 1e-9);
        assert!((summary.min_fps - 30.0).abs() < 1e-9);
        assert!((summary.max_fps - 30.0).abs() < 1e-9);

        // 不足 1 秒：逐秒桶为空 → 最低/最高退化为平均值。
        let summary = summarize_frames(&[(0.2, 20)], 0.5).expect("应有结果");
        assert_eq!(summary.total_frames, 20);
        assert!((summary.average_fps - 40.0).abs() < 1e-9);
        assert!((summary.min_fps - 40.0).abs() < 1e-9);
        assert!((summary.max_fps - 40.0).abs() < 1e-9);

        assert!(summarize_frames(&[], 10.0).is_none());
        assert!(summarize_frames(&[(0.1, 1)], 0.0).is_none());
    }

    #[test]
    fn rating_covers_all_eight_bands() {
        let cases = [
            (0.0, BenchmarkRating::UpToOne),
            (1.0, BenchmarkRating::UpToOne),
            (1.1, BenchmarkRating::UpToTwo),
            (2.0, BenchmarkRating::UpToTwo),
            (2.5, BenchmarkRating::UpToThree),
            (3.0, BenchmarkRating::UpToThree),
            (5.0, BenchmarkRating::UpToTen),
            (10.0, BenchmarkRating::UpToTen),
            (15.0, BenchmarkRating::UpToTwenty),
            (20.0, BenchmarkRating::UpToTwenty),
            (30.0, BenchmarkRating::UpToForty),
            (40.0, BenchmarkRating::UpToForty),
            (50.0, BenchmarkRating::UpToSixty),
            (60.0, BenchmarkRating::UpToSixty),
            (60.1, BenchmarkRating::AboveSixty),
            (f64::NAN, BenchmarkRating::UpToOne),
        ];
        for (fps, expected) in cases {
            assert_eq!(BenchmarkRating::from_average_fps(fps), expected, "{fps}");
        }
        // 八档文案互不相同。
        let labels: Vec<&str> = [
            BenchmarkRating::UpToOne,
            BenchmarkRating::UpToTwo,
            BenchmarkRating::UpToThree,
            BenchmarkRating::UpToTen,
            BenchmarkRating::UpToTwenty,
            BenchmarkRating::UpToForty,
            BenchmarkRating::UpToSixty,
            BenchmarkRating::AboveSixty,
        ]
        .iter()
        .map(|rating| rating.label())
        .collect();
        for (index, label) in labels.iter().enumerate() {
            for (other, other_label) in labels.iter().enumerate() {
                if index != other {
                    assert_ne!(label, other_label);
                }
            }
        }
    }

    #[test]
    fn byte_and_resource_formatting() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1 KB");
        assert_eq!(format_bytes(1536), "1 KB");
        assert_eq!(format_bytes(2 * 1024 * 1024), "2 MB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024 / 2), "1.5 GB");

        let percent = ResourceStats::from_samples(&[10.0, 20.0, f64::NAN, -1.0]);
        assert_eq!(percent.samples, 2);
        assert!((percent.average - 15.0).abs() < 1e-9);
        assert!((percent.min - 10.0).abs() < 1e-9);
        assert!((percent.max - 20.0).abs() < 1e-9);
        assert_eq!(
            format_percent_resource("CPU（全核合计）", &percent),
            "CPU（全核合计） 综合占用 15.0% | 最低值 10.0% | 最高值 20.0%"
        );
        let empty = ResourceStats::default();
        assert!(empty.is_empty());
        assert_eq!(
            format_bytes_resource("RAM", &empty),
            "RAM 综合占用 N/A | 最低值 N/A | 最高值 N/A"
        );

        let bytes = ResourceStats::from_samples(&[1024.0 * 1024.0, 3.0 * 1024.0 * 1024.0]);
        assert_eq!(
            format_bytes_resource("RAM", &bytes),
            "RAM 综合占用 2 MB | 最低值 1 MB | 最高值 3 MB"
        );
    }

    #[test]
    fn frame_details_keep_field_order_and_units() {
        let result = BenchmarkResult {
            total_frames: 300,
            average_fps: 30.06,
            min_fps: 29.5,
            max_fps: 30.5,
            ..BenchmarkResult::default()
        };
        assert_eq!(
            format_frame_details(&result),
            "总编码帧数 300 | 最低帧数 29.5 FPS | 最高帧数 30.5 FPS | 平均帧数 30.1 FPS"
        );
        assert_eq!(result.rating(), BenchmarkRating::UpToForty);
    }

    #[test]
    fn adapter_name_filter_skips_virtual_and_empty() {
        assert!(keep_adapter_name("NVIDIA GeForce RTX 4090"));
        assert!(!keep_adapter_name(""));
        assert!(!keep_adapter_name("   "));
        assert!(!keep_adapter_name(
            "Microsoft Basic Render Driver (Virtual)"
        ));
        assert!(!keep_adapter_name("REMOTE Display Adapter"));
    }

    #[test]
    fn config_display_empty_detection() {
        assert!(ConfigDisplay::default().is_empty());
        let config = ConfigDisplay {
            cpu: Some("测试 CPU".to_owned()),
            memory_bytes: 16 * 1024 * 1024 * 1024,
            gpus: vec![ConfigGpu {
                name: "测试 GPU".to_owned(),
                vendor: GpuVendor::Nvidia,
            }],
        };
        assert!(!config.is_empty());
    }

    #[test]
    fn failure_message_includes_stderr_tail() {
        let message = build_failure_message("编码失败", "  [h264_qsv] 设备初始化失败\n");
        assert!(message.starts_with("编码失败"));
        assert!(message.contains("FFmpeg 错误输出（末尾）"));
        assert!(message.contains("[h264_qsv] 设备初始化失败"));
        assert_eq!(build_failure_message("编码失败", "   "), "编码失败");
    }

    #[test]
    fn state_defaults_to_1080p_and_not_running() {
        let mut state = BenchmarkState::new();
        assert_eq!(state.resolution().label, "1080P");
        assert_eq!(state.resolution_index, DEFAULT_RESOLUTION_INDEX);
        state.set_resolution_index(0);
        assert_eq!(state.resolution().label, "720P");
        state.set_resolution_index(usize::MAX);
        assert_eq!(state.resolution().label, "720P", "越界下标应忽略");
        assert!(!state.is_running());
        state.request_start();
        assert!(state.pending_confirm());
        state.cancel_confirm();
        assert!(!state.pending_confirm());
        state.stop();
    }

    #[test]
    fn resolution_index_getter_matches_selection_and_ignores_out_of_range() {
        let mut state = BenchmarkState::new();
        assert_eq!(state.resolution_index(), DEFAULT_RESOLUTION_INDEX);
        state.set_resolution_index(4);
        assert_eq!(state.resolution_index(), 4);
        assert_eq!(state.resolution().label, "2160P");
        state.set_resolution_index(RESOLUTIONS.len());
        assert_eq!(
            state.resolution_index(),
            4,
            "越界下标不得改变浏览器基准请求的分辨率"
        );
    }

    // ---- 进程级测试（fake ffmpeg：用 sh 模拟 -progress pipe:1 输出） ----

    #[cfg(unix)]
    fn spawn_script(script: &str) -> ChildHandle {
        SystemProcessRunner::new()
            .spawn(
                SpawnSpec::new("sh")
                    .arg("-c")
                    .arg(script)
                    .extra_redirect_progress(true),
            )
            .expect("应能启动 sh")
    }

    #[cfg(unix)]
    fn test_limits(test_seconds: f64, first_frame_timeout_ms: u64) -> BenchmarkLimits {
        BenchmarkLimits {
            test_seconds,
            first_frame_timeout: Duration::from_millis(first_frame_timeout_ms),
            sample_interval: Duration::from_millis(100),
            terminate_grace: Duration::from_secs(1),
        }
    }

    #[cfg(unix)]
    #[test]
    fn fake_ffmpeg_success_is_summarized() {
        // 约 0.45 秒的假 ffmpeg：足够资源采样线程采到 CPU/RAM 样本。
        let child = spawn_script(
            "printf 'frame=5\\n'; sleep 0.15; printf 'frame=15\\n'; sleep 0.15; printf 'frame=30\\n'; sleep 0.15",
        );
        let cancel = AtomicBool::new(false);
        let (sender, _receiver) = mpsc::channel();
        let outcome = run_benchmark(child, &cancel, &sender, test_limits(2.0, 5000));
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(!outcome.cancelled);
        let result = outcome.result.expect("应有结果");
        assert_eq!(result.total_frames, 25, "总帧数应取最后样本（30-5）");
        assert!(result.duration_secs > 0.0 && result.duration_secs < 2.0);
        assert!((result.average_fps - result.min_fps).abs() < 1e-9);
        assert!((result.average_fps - result.max_fps).abs() < 1e-9);
        // CPU 首拍只建立基线，之后应有样本；RAM 首拍即记录。
        assert!(result.ram.samples >= 1, "应采到 RAM 样本：{:?}", result.ram);
        assert!(result.cpu.samples >= 1, "应采到 CPU 样本：{:?}", result.cpu);
        assert!(result.cpu.average <= 100.0, "全核合计口径不应超过 100%");
        // Linux 没有逐进程 GPU 采样 → GPU 行保持 N/A（不伪造 0）。
        assert_eq!(result.gpu.samples, 0, "Linux 不应有 GPU 样本");
    }

    #[cfg(unix)]
    #[test]
    fn fake_ffmpeg_early_exit_reports_stderr() {
        let child = spawn_script(
            "printf 'frame=5\\n'; printf '编码器初始化失败：device not found\\n' 1>&2; exit 3",
        );
        let cancel = AtomicBool::new(false);
        let (sender, _receiver) = mpsc::channel();
        let outcome = run_benchmark(child, &cancel, &sender, test_limits(2.0, 5000));
        let error = outcome.error.expect("应报错");
        assert!(error.contains("编码器初始化失败"), "{error}");
        assert!(outcome.result.is_none());
        assert!(outcome.stderr_tail.contains("编码器初始化失败"));
    }

    #[cfg(unix)]
    #[test]
    fn fake_ffmpeg_first_frame_timeout_terminates_process() {
        let child = spawn_script("sleep 5");
        let cancel = AtomicBool::new(false);
        let (sender, _receiver) = mpsc::channel();
        let started = Instant::now();
        let outcome = run_benchmark(child, &cancel, &sender, test_limits(1.0, 300));
        assert!(started.elapsed() < Duration::from_secs(5), "应快速超时终止");
        let error = outcome.error.expect("应报超时错误");
        assert!(error.contains("超时"), "{error}");
        assert!(error.contains("首帧"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn fake_ffmpeg_cancel_keeps_partial_samples() {
        let child = spawn_script(
            "i=0; while [ $i -lt 200 ]; do i=$((i+1)); printf 'frame=%s\\n' $i; sleep 0.02; done",
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let (sender, receiver) = mpsc::channel();
        let worker_cancel = Arc::clone(&cancel);
        let worker = thread::spawn(move || {
            run_benchmark(child, &worker_cancel, &sender, test_limits(5.0, 5000))
        });
        // 等到至少一个进度事件后取消。
        let first = receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("应收到进度");
        assert!(matches!(first, BenchmarkEvent::Progress { .. }));
        cancel.store(true, Ordering::SeqCst);
        let outcome = worker.join().expect("工作线程不应 panic");
        assert!(outcome.cancelled);
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let result = outcome.result.expect("取消前已有样本 → 应保留部分结果");
        assert!(result.duration_secs < 5.0);
    }
}
