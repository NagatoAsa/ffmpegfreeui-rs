//! 性能监控页：每核 CPU 网格 + 历史曲线、内存堆叠曲线、GPU 表盘/状态。
//!
//! 数据来源：
//! - 后台监控线程（`crate::app`）每秒调用 `platform::monitor::Monitor::sample()`，
//!   通过 `UiEvent::SystemSample` 写入 [`crate::state::AppState::sample`]；
//! - 本页只做展示与历史环形缓冲，不重复采样（避免重复读 `/proc`）；
//! - GPU 不可用时显示降级说明（容器/无 DRM/权限不足 → `Unavailable`；Windows 走原生
//!   DXGI+PDH+NVML，Linux 走 NVML `.so` + amdgpu sysfs + i915/xe fdinfo/rc6）。
//!
//! 3FUI `Form_v6_性能监控` 三个来源下拉：
//! - `MCB_选择 CPU 组`：`全部核心` + `CpuMonitor.GetProcessorGroupName(i)`（Linux 单组=CPU 型号）；
//! - `MCB_选择显卡数据来源`：只列实际可用数据源（Linux 内置 GpuMonitor；LHM 为 Windows 专用，
//!   不编造）；
//! - `MCB_选择显卡`：`GpuMonitor.Sample()` 的实际 GPU 列表（同名多卡加 `#n`）。
//!
//! 页面状态保存在本模块静态区，不改 `AppState`/`app.rs`；路由 id：`monitor`。

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, MutexGuard, OnceLock};

use eframe::egui;

#[cfg(target_arch = "wasm32")]
use ffmpegfreeui_rs_platform::gpu::GpuVendor;
use ffmpegfreeui_rs_platform::gpu::{EngineKind, EngineUsage};
use ffmpegfreeui_rs_platform::monitor::{
    CoreUsage, CpuGroup, CpuTopology, GpuBackend, GpuDevice, GpuSnapshot, MemSnapshot,
    PhysicalCore, SystemSample,
};
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_platform::monitor::{detect_cpu_groups, detect_gpus};

use crate::events::UiCommand;
use crate::state::AppState;
use crate::theme;
use crate::time::{Duration, Instant};
use crate::widgets;

/// 历史采样点上限（CPU/每核/内存各一份）。
const MAX_HISTORY: usize = 120;

/// 三个来源下拉的水印文本。
const CPU_GROUP_WATER: &str = "选择 CPU 组";
const GPU_SELECT_WATER: &str = "选择显卡";
const GPU_SOURCE_WATER: &str = "选择显卡数据来源";
const CPU_GROUP_ALL: &str = "全部核心";
/// 本项目内置 GPU 数据源名称。
const GPU_SOURCE_BUILTIN: &str = "内置监控";
/// 尚无采样时的等待提示（原生来自后台监控线程；浏览器来自服务采样）。
#[cfg(not(target_arch = "wasm32"))]
const WAITING_SAMPLE_TEXT: &str = "等待后台系统采样…（后台监控线程每 1 秒采样一次）";
/// 浏览器端没有本地监控线程：使用中性等待提示（不出现 Web 专属说明）。
#[cfg(target_arch = "wasm32")]
const WAITING_SAMPLE_TEXT: &str = "等待系统采样…（每 1 秒采样一次）";
/// 长时间无数据时的说明（原生保留 `/proc` 提示）。
#[cfg(not(target_arch = "wasm32"))]
const EMPTY_MONITOR_HINT: &str =
    "性能监控页依赖后台监控线程的第一次采样；若长时间无数据，请检查 /proc 是否可读。";
/// 浏览器端无本地 `/proc`：使用中性说明。
#[cfg(target_arch = "wasm32")]
const EMPTY_MONITOR_HINT: &str =
    "性能监控页依赖系统采样；若长时间无数据，请检查监控数据源是否可用。";
/// 内置 GPU 数据源说明（Windows 原生 / Linux 旧路径）。
const GPU_SOURCE_BUILTIN_TOOLTIP: &str = "内置监控：Windows（DXGI+PDH，NVIDIA 温度/功耗走 NVML）；Linux（NVIDIA NVML .so / AMD sysfs / Intel i915+xe fdinfo+rc6，无子进程）";
/// 重新探测 CPU 组/GPU 列表的间隔（无 GPU 热插拔时不频繁起子进程）。
const SOURCE_RESCAN_INTERVAL: Duration = Duration::from_secs(10);

/// 核心格拖拽状态（仅手势状态；亲和性唯一来源仍是 `state.settings.queue.processor_affinity`）。
#[derive(Debug, Clone, Copy)]
struct CoreDragState {
    /// 本次拖动统一套用的目标状态（true = 选中整组，false = 取消整组）。
    target: bool,
    /// 本次拖动期间是否改写过亲和性（决定松手时是否保存）。
    changed: bool,
}

/// 页面状态：历史环形缓冲、来源下拉缓存与选择。
#[derive(Debug, Default)]
struct MonitorPageState {
    /// 上次摄入采样的时间戳（`CpuSnapshot.timestamp`，用于去重）。
    last_cpu_timestamp: Option<Instant>,
    /// 总 CPU 占用历史（0..=100）。
    cpu_total_history: VecDeque<f64>,
    /// 每核占用历史。
    core_history: Vec<VecDeque<f64>>,
    /// 内存历史（字节）。
    mem_history: VecDeque<MemPoint>,
    /// 累计摄入的采样数量（UI 调试/说明用）。
    sample_count: u64,
    /// 上次探测 CPU 组/GPU 列表的时间（`None` = 尚未探测）。
    last_source_scan: Option<Instant>,
    /// 可用 CPU 处理器组。
    cpu_groups: Vec<CpuGroup>,
    /// 可用 GPU 列表。
    gpu_devices: Vec<GpuDevice>,
    /// `MCB_选择 CPU 组` 选中项（0 = 全部核心，1.. = cpu_groups）。
    cpu_group_selected: usize,
    /// `MCB_选择显卡数据来源` 选中项（内置源为 0）。
    gpu_source_selected: usize,
    /// `MCB_选择显卡` 选中项。
    gpu_selected: usize,
    /// 非默认 GPU 的按需采样缓存（索引、时间、快照）。
    ///
    /// 仅旧平台/兼容后端使用；Windows/Linux 原生适配器走 Native 分支，直接从
    /// 后台 `SystemSample.gpus/gpu_engines` 读取，UI 线程不再采样。
    manual_gpu: Option<(usize, Instant, GpuSnapshot)>,
    /// 是否暂停刷新（浏览器页面按钮；原生恒为 false）。
    paused: bool,
    /// 暂停时冻结显示的样本（恢复后丢弃）。
    paused_sample: Option<SystemSample>,
    /// 核心格拖拽选择手势（松手/离开后清空）。
    drag_select: Option<CoreDragState>,
}

/// 内存历史点（字节）。
#[derive(Debug, Clone, Copy, Default)]
struct MemPoint {
    total: f64,
    used: f64,
    cached: f64,
    buffers: f64,
    free: f64,
    swap_used: f64,
}

impl MemPoint {
    fn from_snapshot(mem: &MemSnapshot) -> Self {
        let total = mem.total_bytes as f64;
        let free = mem.free_bytes as f64;
        let cached = (mem.cached_bytes + mem.sreclaimable_bytes) as f64;
        let buffers = mem.buffers_bytes as f64;
        let used = (total - free - cached - buffers).max(0.0);
        Self {
            total,
            used,
            cached,
            buffers,
            free: free.max(0.0),
            swap_used: mem.swap_used_bytes() as f64,
        }
    }
}

impl MonitorPageState {
    /// 摄入一次系统采样（同一时间戳只计一次）。
    fn ingest(&mut self, sample: &SystemSample) {
        if self.last_cpu_timestamp == Some(sample.cpu.timestamp) {
            return;
        }
        self.last_cpu_timestamp = Some(sample.cpu.timestamp);
        self.sample_count = self.sample_count.saturating_add(1);
        push_history(&mut self.cpu_total_history, sample.cpu.total);
        // 核心数可能变化（热插拔/容器 cgroup 变化）：对齐长度。
        self.core_history
            .resize_with(sample.cpu.per_core.len(), VecDeque::new);
        for (index, core) in sample.cpu.per_core.iter().enumerate() {
            if let Some(history) = self.core_history.get_mut(index) {
                push_history(history, core.usage_percent);
            }
        }
        self.mem_history
            .push_back(MemPoint::from_snapshot(&sample.mem));
        while self.mem_history.len() > MAX_HISTORY {
            self.mem_history.pop_front();
        }
    }

    /// 暂停/恢复刷新：暂停时冻结当前显示的样本并停止摄入/轮询，恢复后丢弃冻结样本。
    #[cfg(any(test, target_arch = "wasm32"))]
    fn toggle_pause(&mut self, current: Option<&SystemSample>) {
        self.paused = !self.paused;
        if self.paused {
            self.paused_sample = current.cloned();
        } else {
            self.paused_sample = None;
        }
    }

    /// 当前应显示的样本：暂停时使用冻结样本，否则使用实时样本。
    fn visible_sample(&self, live: Option<&SystemSample>) -> Option<SystemSample> {
        if self.paused {
            self.paused_sample.clone()
        } else {
            live.cloned()
        }
    }

    /// 浏览器端：由服务端样本重建显卡下拉设备列表（全部标记为 Native，直接读取
    /// 样本快照，不在 UI 线程调用本机采样）。
    #[cfg(target_arch = "wasm32")]
    fn sync_wasm_gpu_devices(&mut self, sample: &SystemSample) {
        let devices: Vec<GpuDevice> = sample
            .gpus
            .iter()
            .enumerate()
            .map(|(index, snapshot)| match snapshot {
                GpuSnapshot::Nvidia { name, .. } => {
                    GpuDevice::native(index, name.clone(), GpuVendor::Nvidia)
                }
                GpuSnapshot::Amd { name, .. } => {
                    GpuDevice::native(index, name.clone(), GpuVendor::Amd)
                }
                GpuSnapshot::Intel { name, .. } => {
                    GpuDevice::native(index, name.clone(), GpuVendor::Intel)
                }
                GpuSnapshot::Unavailable => {
                    GpuDevice::new(format!("GPU {index}"), GpuBackend::Unavailable)
                }
            })
            .collect();
        if self.gpu_devices != devices {
            self.gpu_devices = devices;
            self.gpu_selected = if self.gpu_devices.is_empty() {
                0
            } else {
                self.gpu_selected.min(self.gpu_devices.len() - 1)
            };
        }
    }

    /// 按节流间隔重新探测 CPU 组/GPU 列表；首次探测时按 3FUI 选中第一个 CPU 组。
    fn refresh_sources_if_due(&mut self) {
        let due = self
            .last_source_scan
            .is_none_or(|at| at.elapsed() >= SOURCE_RESCAN_INTERVAL);
        if !due {
            return;
        }
        let first_scan = self.last_source_scan.is_none();
        #[cfg(not(target_arch = "wasm32"))]
        {
            let cpu_groups = detect_cpu_groups();
            let gpu_devices = detect_gpus();
            if first_scan {
                // 3FUI `CpuMonitor1_SamplerReady`：Items = 全部核心 + 各组，SelectedIndex = 1。
                self.cpu_group_selected = usize::from(!cpu_groups.is_empty());
                self.gpu_source_selected = 0;
                self.gpu_selected = 0;
            } else {
                self.cpu_group_selected = self.cpu_group_selected.min(cpu_groups.len());
                self.gpu_selected = if gpu_devices.is_empty() {
                    0
                } else {
                    self.gpu_selected.min(gpu_devices.len() - 1)
                };
            }
            self.cpu_groups = cpu_groups;
            self.gpu_devices = gpu_devices;
        }
        #[cfg(target_arch = "wasm32")]
        {
            // 浏览器不能探测本机 CPU 组/GPU：CPU 组只保留「全部核心」；GPU 列表由
            // 服务端样本同步（`sync_wasm_gpu_devices`）。
            if first_scan {
                self.cpu_group_selected = 0;
                self.gpu_source_selected = 0;
                self.gpu_selected = 0;
            }
            self.cpu_groups.clear();
        }
        self.last_source_scan = Some(Instant::now());
    }

    /// 当前下拉选中的 GPU 快照：原生后端（Windows/Linux）直接按枚举序号从
    /// `sample.gpus` 取（UI 线程不采样）；仅旧平台兼容后端保留 1s 节流回退。
    fn effective_gpu(&mut self, sample: &SystemSample) -> GpuSnapshot {
        let selected = self.gpu_selected;
        let Some(device) = self.gpu_devices.get(selected).cloned() else {
            return sample.gpu.clone();
        };
        // Windows：后台线程已采样全部适配器，UI 只读快照。
        if matches!(device.backend, GpuBackend::Native { .. }) {
            return sample
                .gpus
                .get(selected)
                .cloned()
                .unwrap_or_else(|| sample.gpu.clone());
        }
        // 默认卡身份按 backend + NVIDIA 索引 / AMD sysfs card 判等，不能只比名称：
        // 两块同名 GPU 时选中第 2 块不能被误判成第 1 块。
        let is_background_gpu = background_gpu_device(&self.gpu_devices, &sample.gpu)
            .is_some_and(|default| device.same_device(default));
        // 后台无可用快照时没有可误用的数据，保留旧的首项降级（仅旧后端）。
        let is_degraded_default = !sample.gpu.is_available() && selected == 0;
        if is_background_gpu || is_degraded_default {
            return sample.gpu.clone();
        }
        let due = self.manual_gpu.as_ref().is_none_or(|(index, at, _)| {
            *index != selected || at.elapsed() >= Duration::from_secs(1)
        });
        if due {
            let snapshot = device.sample();
            self.manual_gpu = Some((selected, Instant::now(), snapshot.clone()));
            snapshot
        } else {
            self.manual_gpu
                .as_ref()
                .map_or_else(|| sample.gpu.clone(), |(_, _, snapshot)| snapshot.clone())
        }
    }

    /// 当前选中 GPU 的逐引擎占用（与 [`Self::effective_gpu`] 共用 `gpu_selected`）。
    ///
    /// 原生后端在后台线程按枚举顺序采好全部引擎；首帧/无数据为空列表，
    /// 返回空切片让 UI 自动隐藏引擎区块。不重新采样。
    fn effective_engines<'a>(&self, sample: &'a SystemSample) -> &'a [EngineUsage] {
        sample
            .gpu_engines
            .get(self.gpu_selected)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
}

/// GPU 快照名称（状态条/选择比对用）。
fn gpu_name(snapshot: &GpuSnapshot) -> Option<&str> {
    match snapshot {
        GpuSnapshot::Nvidia { name, .. }
        | GpuSnapshot::Amd { name, .. }
        | GpuSnapshot::Intel { name, .. } => Some(name),
        GpuSnapshot::Unavailable => None,
    }
}

/// 后台采样对应的默认设备：按快照后端类型 + 名称在设备列表里找第一块。
///
/// `GpuSnapshot::detect` 只会选第一块可采样的 NVIDIA、第一块 AMD 或第一块 Intel，
/// 因此同后端同名设备取第一块即为默认卡；随后用 [`GpuDevice::same_device`]
/// 比较索引/sysfs card，避免同名校验把第 2 块卡当成默认卡。
fn background_gpu_device<'a>(
    devices: &'a [GpuDevice],
    snapshot: &GpuSnapshot,
) -> Option<&'a GpuDevice> {
    let name = gpu_name(snapshot)?;
    devices.iter().find(|device| {
        let kind_matches = matches!(
            (&device.backend, snapshot),
            (GpuBackend::Nvidia { .. }, GpuSnapshot::Nvidia { .. })
                | (GpuBackend::Amd { .. }, GpuSnapshot::Amd { .. })
                | (GpuBackend::Intel { .. }, GpuSnapshot::Intel { .. })
        );
        kind_matches && device.name == name
    })
}

/// `MCB_选择 CPU 组` 选项：`全部核心` + 各组名称（3FUI `CpuMonitor1_SamplerReady`）。
fn cpu_group_options(groups: &[CpuGroup]) -> Vec<String> {
    let mut options = vec![CPU_GROUP_ALL.to_owned()];
    options.extend(groups.iter().enumerate().map(|(index, group)| {
        let name = group.name.trim();
        if name.is_empty() {
            format!("处理器组 {index}")
        } else {
            group.name.clone()
        }
    }));
    options
}

/// 选中 CPU 组对应的全局核心范围；0=全部，越界回退全部。
fn selected_cpu_group_range(
    groups: &[CpuGroup],
    selected: usize,
    total_cores: usize,
) -> (usize, usize) {
    if selected == 0 || groups.is_empty() {
        return (0, total_cores);
    }
    let Some(group) = groups.get(selected - 1) else {
        return (0, total_cores);
    };
    let start = group.start_core.min(total_cores);
    let count = group.core_count.min(total_cores.saturating_sub(start));
    (start, count)
}

/// `MCB_选择显卡` 选项：3FUI `构建GPU显示项`，同名多卡追加 `#n`，空名用 `GPU <index>`。
fn gpu_display_names(devices: &[GpuDevice]) -> Vec<String> {
    let mut totals: HashMap<String, usize> = HashMap::new();
    for device in devices {
        *totals.entry(device.name.trim().to_lowercase()).or_default() += 1;
    }
    let mut seen: HashMap<String, usize> = HashMap::new();
    devices
        .iter()
        .enumerate()
        .map(|(index, device)| {
            let key = device.name.trim().to_lowercase();
            let ordinal = seen.entry(key.clone()).or_insert(0);
            *ordinal += 1;
            let base = if device.name.trim().is_empty() {
                format!("GPU {index}")
            } else {
                device.name.clone()
            };
            if totals.get(&key).copied().unwrap_or(0) > 1 {
                format!("{base} #{ordinal}")
            } else {
                base
            }
        })
        .collect()
}

/// `MCB_选择显卡数据来源` 选项：只列实际可用来源。
///
/// 3FUI Designer 的两项中，`LakeUI.GpuMonitor` 对应本复刻内置的 platform 监控
/// （Windows DXGI+PDH+NVML；Linux NVML .so / amdgpu sysfs / i915+xe fdinfo+rc6，
/// 无子进程），在任何平台都是已实现的来源；`LibreHardwareMonitor` 为 3FUI 的 Windows 专用模块，
/// 本复刻没有对应实现，因此不编造该项（Linux 下只显示单一可用来源）。
fn gpu_source_options() -> Vec<String> {
    vec![GPU_SOURCE_BUILTIN.to_owned()]
}

/// 3FUI ModernComboBox 风格下拉：无选项时显示 WaterText 并禁用。
fn combo_water(
    ui: &mut egui::Ui,
    id_salt: &'static str,
    options: &[String],
    selected: &mut usize,
    water_text: &str,
    width: f32,
    tooltip: Option<&str>,
) -> egui::Response {
    let theme = theme::current(ui.ctx());
    ui.push_id(id_salt, |ui| {
        let width = width.min(ui.available_width()).max(96.0);
        let has_options = !options.is_empty();
        let text = options
            .get(*selected)
            .cloned()
            .unwrap_or_else(|| water_text.to_owned());
        let mut rich = egui::RichText::new(text);
        if !has_options {
            rich = rich.color(theme.placeholder);
        }
        let response = ui
            .add_enabled_ui(has_options, |ui| {
                ui.spacing_mut().interact_size.y = theme.control_height;
                egui::ComboBox::from_id_salt("combo")
                    .width(width)
                    .selected_text(rich)
                    .show_ui(ui, |ui| {
                        ui.set_min_width(width);
                        widgets::apply_popup_item_visuals(ui, &theme);
                        for (index, option) in options.iter().enumerate() {
                            ui.selectable_value(selected, index, option);
                        }
                    })
                    .response
            })
            .inner;
        if let Some(tooltip) = tooltip {
            response.on_hover_text(tooltip)
        } else {
            response
        }
    })
    .inner
}

fn push_history(history: &mut VecDeque<f64>, value: f64) {
    history.push_back(if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    });
    while history.len() > MAX_HISTORY {
        history.pop_front();
    }
}

fn page_state() -> MutexGuard<'static, MonitorPageState> {
    static STATE: OnceLock<Mutex<MonitorPageState>> = OnceLock::new();
    let mutex = STATE.get_or_init(|| Mutex::new(MonitorPageState::default()));
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 重置监控页状态（会话结束/登出时清空历史、暂停与设备缓存）。
pub fn reset() {
    let mut page = page_state();
    *page = MonitorPageState::default();
}

/// 监控刷新是否被用户暂停（壳据此计算 `set_active` 轮询开关）。
#[must_use]
pub fn is_paused() -> bool {
    page_state().paused
}

use crate::components::settings::flat_group;

pub fn render(state: &mut AppState, ui: &mut egui::Ui, cmd_tx: &Sender<UiCommand>) {
    let mut page = page_state();
    render_with_page(state, &mut page, ui, cmd_tx);
}

/// 渲染实现（页面状态由调用方提供，便于测试隔离；生产路径使用全局 [`page_state`]）。
fn render_with_page(
    state: &mut AppState,
    page: &mut MonitorPageState,
    ui: &mut egui::Ui,
    cmd_tx: &Sender<UiCommand>,
) {
    page.refresh_sources_if_due();
    // 浏览器端经 `MonitorBackend` 1s 节流轮询服务端 /monitor；暂停时既不请求也不同步新样本。
    #[cfg(target_arch = "wasm32")]
    if !page.paused
        && let Some(backend) = crate::remote::monitor::monitor_backend()
    {
        backend.request_sample();
        if let Some(sample) = backend.latest_sample() {
            state.sample = Some(sample);
        }
    }
    if !page.paused
        && let Some(sample) = state.sample.as_ref()
    {
        page.ingest(sample);
    }
    let live_sample = state.sample.clone();
    let sample = page.visible_sample(live_sample.as_ref());
    #[cfg(target_arch = "wasm32")]
    if let Some(sample) = sample.as_ref() {
        page.sync_wasm_gpu_devices(sample);
    }
    let effective_gpu = sample.as_ref().map(|sample| page.effective_gpu(sample));
    ui.ctx().request_repaint_after(Duration::from_millis(500));
    let mem_history: Vec<MemPoint> = page.mem_history.iter().copied().collect();
    let theme = theme::current(ui.ctx());
    #[cfg(target_arch = "wasm32")]
    let monitor_error = state.monitor_error.clone();

    widgets::page_scroll(ui, "monitor-page", |ui| {
        // 3FUI 913×632 内容区：页内再留右侧 20px（避免右侧图表压到窗口右缘被裁），
        // 内容宽不足 900 时降级为纵向堆叠滚动（见两栏分支）。
        let content_width = (ui.available_width() - 20.0).max(200.0);
        ui.set_max_width(content_width);
        // 浏览器端：暂停/恢复刷新（中性标签，不显示 Web 专属说明）；原生不显示该控件。
        #[cfg(target_arch = "wasm32")]
        {
            let mut toggle = false;
            ui.horizontal_wrapped(|ui| {
                let label = if page.paused { "恢复" } else { "暂停" };
                let response = widgets::plain_button(ui, label);
                #[cfg(feature = "e2e")]
                crate::e2e::record_control(
                    if page.paused {
                        "monitor.resume"
                    } else {
                        "monitor.pause"
                    },
                    response.rect,
                );
                if response.clicked() {
                    toggle = true;
                }
            });
            if toggle {
                let current = sample.clone();
                page.toggle_pause(current.as_ref());
            }
            if let Some(error) = monitor_error.as_deref() {
                widgets::wrapped_label(
                    ui,
                    &format!("监控采样失败：{error}"),
                    theme.warning,
                    theme.font_small,
                );
            }
            ui.add_space(6.0);
        }
        // ---- 概览状态条 ----
        match sample.as_ref() {
            Some(sample) => {
                ui.horizontal_wrapped(|ui| {
                    widgets::chip(
                        ui,
                        &format!("CPU {:.1}%", sample.cpu.total),
                        usage_color(&theme, sample.cpu.total),
                    );
                    widgets::chip(
                        ui,
                        &format!("{} 逻辑核心", sample.cpu.per_core.len()),
                        theme.completed,
                    );
                    widgets::chip(
                        ui,
                        &format!(
                            "内存 {:.1}%（{} / {}）",
                            sample.mem.usage_percent(),
                            human_bytes(sample.mem.used_bytes()),
                            human_bytes(sample.mem.total_bytes)
                        ),
                        usage_color(&theme, sample.mem.usage_percent()),
                    );
                    let displayed_gpu = effective_gpu.as_ref().unwrap_or(&sample.gpu);
                    let gpu_color = if displayed_gpu.is_available() {
                        theme.success
                    } else {
                        theme.text_secondary
                    };
                    widgets::chip(ui, &gpu_summary(displayed_gpu), gpu_color);
                    widgets::chip(
                        ui,
                        &format!(
                            "已采样 {} 次 · 历史 {} 点",
                            page.sample_count,
                            page.cpu_total_history.len()
                        ),
                        theme.text_secondary,
                    );
                });
            }
            None => {
                widgets::wrapped_label(
                    ui,
                    WAITING_SAMPLE_TEXT,
                    theme.text_secondary,
                    theme.font_small,
                );
            }
        }
        ui.add_space(10.0);

        let Some(sample) = sample else {
            flat_group(ui, |ui| {
                widgets::section_title(ui, "暂无可显示数据");
                widgets::wrapped_label(
                    ui,
                    EMPTY_MONITOR_HINT,
                    theme.text_secondary,
                    theme.font_body,
                );
            });
            return;
        };

        // 选中 GPU 的逐引擎占用：Windows 原生后端才有数据，Linux/首帧为空（卡片内隐藏）。
        let engines = page.effective_engines(&sample);

        // ---- 3FUI 原版 40/60 两栏：左栏 CPU；右栏 GPU + 内存（窄窗口上下堆叠，避免越界）----
        // 内容宽 ≥ 900 启用两栏；低于断点整宽纵排，避免右栏过窄挤压 GPU 表盘。
        if monitor_two_columns(content_width) {
            // 3FUI `Form_v6_性能监控` 版式：左 40% CPU、右 60% GPU+内存。
            // 用显式列宽（而非 ui.columns）保证各列控件/图表严格落在列内，右栏不再二次分栏。
            let gap = 10.0;
            let left_width = (content_width - gap) * 0.4;
            let right_width = content_width - gap - left_width;
            ui.horizontal_top(|ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(left_width, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(left_width);
                        cpu_card(
                            ui,
                            page,
                            &sample,
                            &mut state.settings.queue.processor_affinity,
                            cmd_tx,
                        );
                    },
                );
                ui.add_space(gap);
                ui.allocate_ui_with_layout(
                    egui::vec2(right_width, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(right_width);
                        gpu_card(
                            ui,
                            page,
                            effective_gpu.as_ref().unwrap_or(&sample.gpu),
                            engines,
                        );
                        ui.add_space(gap);
                        memory_card(ui, &mem_history);
                    },
                );
            });
        } else {
            // 窄宽整宽纵排：不留两栏下的空白，滚动查看 GPU/内存。
            cpu_card(
                ui,
                page,
                &sample,
                &mut state.settings.queue.processor_affinity,
                cmd_tx,
            );
            ui.add_space(10.0);
            gpu_card(
                ui,
                page,
                effective_gpu.as_ref().unwrap_or(&sample.gpu),
                engines,
            );
            ui.add_space(10.0);
            memory_card(ui, &mem_history);
        }
    });
}

/// 监控页 40/60 两栏断点：内容宽 ≥ 900 时左 CPU / 右 GPU+内存，低于则整宽纵排。
pub const MONITOR_TWO_COLUMN_MIN_WIDTH: f32 = 900.0;

/// 内容宽是否足以启用 40/60 两栏。
#[must_use]
fn monitor_two_columns(content_width: f32) -> bool {
    content_width >= MONITOR_TWO_COLUMN_MIN_WIDTH
}

/// 核心格绘制参数。
struct CoreCellVisual<'a> {
    core_index: usize,
    usage_percent: f64,
    history: Option<&'a VecDeque<f64>>,
    selected: bool,
    physical_order: Option<usize>,
    logical_cores: &'a [usize],
    width: f32,
    height: f32,
}

/// 一个要渲染的逻辑核心格（按物理核心分组排序）。
#[derive(Debug, Clone, PartialEq)]
struct CoreCell {
    core_index: usize,
    usage_percent: f64,
    logical_cores: Vec<usize>,
    physical_order: Option<usize>,
}

fn core_cell_id(core_index: usize) -> egui::Id {
    // 固定全局 Id：核心格绘制在嵌套 `ui.horizontal` 中，而焦点请求/键盘导航在外层
    // `ui` 上执行；用 `Ui::make_persistent_id` 会因父子 Ui 不同而无法对应。
    egui::Id::unique(("monitor-cpu-core", core_index))
}

/// 解析亲和性文本为去重集合（分隔符与 core `processor_affinity_cores` 一致）。
fn parse_affinity_set(affinity: &str) -> BTreeSet<u32> {
    affinity
        .split([',', '，', ';', '；', ' ', '\t'])
        .filter_map(|part| part.trim().parse::<u32>().ok())
        .collect()
}

/// 格式化亲和性文本（升序、逗号分隔；空集合 = 空串 = 不限制）。
fn format_affinity_set(cores: &BTreeSet<u32>) -> String {
    cores
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// 物理核心组是否全部逻辑核都已选中。
fn group_is_fully_selected(affinity: &str, group: &[usize]) -> bool {
    if group.is_empty() {
        return false;
    }
    let selected = parse_affinity_set(affinity);
    group
        .iter()
        .all(|core| u32::try_from(*core).is_ok_and(|core| selected.contains(&core)))
}

/// 将物理核心组整体设为选中/取消（不改动其它条目；保留手动文本中的其它序号）。
fn set_group_selection(affinity: &str, group: &[usize], select: bool) -> String {
    let mut selected = parse_affinity_set(affinity);
    for core in group {
        if let Ok(core) = u32::try_from(*core) {
            if select {
                selected.insert(core);
            } else {
                selected.remove(&core);
            }
        }
    }
    format_affinity_set(&selected)
}

/// 切换物理核心组：未全选（含部分选中）→ 整组选中；已全选 → 整组取消。
fn toggle_group_selection(affinity: &str, group: &[usize]) -> String {
    set_group_selection(affinity, group, !group_is_fully_selected(affinity, group))
}

/// 当前亲和性摘要（逻辑核/物理核心；手动部分选中显式标注）。
fn affinity_summary(affinity: &str, topology: &CpuTopology, logical_count: usize) -> String {
    let selected = parse_affinity_set(affinity);
    if selected.is_empty() {
        return "亲和性：未限制（空 = 全部逻辑核）".to_owned();
    }
    let selected_valid: BTreeSet<u32> = selected
        .iter()
        .copied()
        .filter(|core| (*core as usize) < logical_count)
        .collect();
    if selected_valid.is_empty() {
        return format!("亲和性：已选 {} 核（当前采样未包含）", selected.len());
    }
    if !topology.detected || topology.physical_cores.is_empty() {
        return format!(
            "亲和性：已选 {} 逻辑核（无物理核心拓扑）",
            selected_valid.len()
        );
    }
    let mut full = 0usize;
    let mut partial = 0usize;
    let mut covered: BTreeSet<u32> = BTreeSet::new();
    let mut groups: Vec<&[usize]> = topology
        .physical_cores
        .iter()
        .map(|group| group.logical_cores.as_slice())
        .collect();
    groups.sort_by_key(|group| group.first().copied().unwrap_or(usize::MAX));
    for group in groups {
        let valid: Vec<u32> = group
            .iter()
            .copied()
            .filter(|core| *core < logical_count)
            .filter_map(|core| u32::try_from(core).ok())
            .collect();
        if valid.is_empty() {
            continue;
        }
        for core in &valid {
            covered.insert(*core);
        }
        let chosen = valid
            .iter()
            .filter(|core| selected_valid.contains(core))
            .count();
        if chosen == 0 {
            continue;
        }
        if chosen == valid.len() {
            full += 1;
        } else {
            partial += 1;
        }
    }
    for core in &selected_valid {
        if !covered.contains(core) {
            full += 1;
        }
    }
    let touched = full + partial;
    if partial == 0 {
        format!(
            "亲和性：已选 {} 逻辑核 / {} 物理核心",
            selected_valid.len(),
            touched
        )
    } else {
        format!(
            "亲和性：已选 {} 逻辑核 / {} 物理核心（{} 个部分选中）",
            selected_valid.len(),
            touched,
            partial
        )
    }
}

/// 由采样与物理拓扑构造核心格顺序：同一物理核心的线程相邻显示；
/// 拓扑缺失/未覆盖的逻辑核心降级为单核组并按原逻辑序号追加。
fn core_cells_for_grid(
    sample: &SystemSample,
    core_start: usize,
    core_count: usize,
) -> Vec<CoreCell> {
    let logical_count = sample.cpu.per_core.len();
    let visible: Vec<&CoreUsage> = sample
        .cpu
        .per_core
        .iter()
        .skip(core_start)
        .take(core_count)
        .collect();
    let visible_set: BTreeSet<usize> = visible.iter().map(|core| core.index).collect();
    let mut usage: HashMap<usize, f64> = sample
        .cpu
        .per_core
        .iter()
        .map(|core| (core.index, core.usage_percent))
        .collect();
    let mut covered: BTreeSet<usize> = BTreeSet::new();
    let mut cells = Vec::with_capacity(visible.len());

    let mut topology_groups: Vec<&PhysicalCore> =
        sample.cpu_topology.physical_cores.iter().collect();
    topology_groups.sort_by_key(|group| {
        (
            group.order,
            group.logical_cores.first().copied().unwrap_or(usize::MAX),
        )
    });
    for group in topology_groups {
        let mut siblings: Vec<usize> = group
            .logical_cores
            .iter()
            .copied()
            .filter(|core| *core < logical_count)
            .collect();
        siblings.sort_unstable();
        siblings.dedup();
        if siblings.is_empty() {
            continue;
        }
        let visible_siblings: Vec<usize> = siblings
            .iter()
            .copied()
            .filter(|core| visible_set.contains(core) && !covered.contains(core))
            .collect();
        if visible_siblings.is_empty() {
            continue;
        }
        for core in &visible_siblings {
            covered.insert(*core);
        }
        for core in visible_siblings {
            let usage_percent = usage.remove(&core).unwrap_or(0.0);
            cells.push(CoreCell {
                core_index: core,
                usage_percent,
                logical_cores: siblings.clone(),
                physical_order: Some(group.order),
            });
        }
    }
    for core in visible {
        if covered.contains(&core.index) {
            continue;
        }
        cells.push(CoreCell {
            core_index: core.index,
            usage_percent: core.usage_percent,
            logical_cores: vec![core.index],
            physical_order: None,
        });
    }
    cells
}

/// 键盘导航事件（仅在核心格聚焦时消费，避免抢走页面滚动）。
#[derive(Debug, Clone, Copy, Default)]
struct GridKeys {
    left: bool,
    right: bool,
    up: bool,
    down: bool,
    toggle: bool,
    clear: bool,
}

fn consume_grid_keys(ui: &mut egui::Ui) -> GridKeys {
    ui.input_mut(|input| {
        let none = egui::Modifiers::NONE;
        GridKeys {
            left: input.consume_key(none, egui::Key::ArrowLeft),
            right: input.consume_key(none, egui::Key::ArrowRight),
            up: input.consume_key(none, egui::Key::ArrowUp),
            down: input.consume_key(none, egui::Key::ArrowDown),
            toggle: input.consume_key(none, egui::Key::Space)
                || input.consume_key(none, egui::Key::Enter),
            clear: input.consume_key(none, egui::Key::Delete)
                || input.consume_key(none, egui::Key::Backspace),
        }
    })
}

/// CPU 卡片：来源下拉 + 概览 + 总占用曲线 + 每核网格（每格含迷你曲线）。
///
/// 每核格子可点击/拖拽选择物理核心（SMT 兄弟线程一起联动）；选择写回唯一设置
/// `queue.processor_affinity` 并通过 `UiCommand::SaveSettings` 触发保存。手动文本只
/// 选中部分兄弟线程时按原样显示，不静默改写；点击/切换时才规范化为整组。
fn cpu_card(
    ui: &mut egui::Ui,
    page: &mut MonitorPageState,
    sample: &SystemSample,
    affinity: &mut String,
    cmd_tx: &Sender<UiCommand>,
) {
    // 两栏仪表下防止子控件按整窗宽度测量（约束在列宽内，避免右侧越界）。
    ui.set_max_width(ui.available_width());
    let theme = theme::current(ui.ctx());
    let group_options = cpu_group_options(&page.cpu_groups);
    let selected_set = parse_affinity_set(affinity);
    let affinity_text = affinity_summary(affinity, &sample.cpu_topology, sample.cpu.per_core.len());
    flat_group(ui, |ui| {
        widgets::section_title(ui, "CPU（每逻辑核心）");
        // 3FUI `MCB_选择 CPU 组`：Dock Top，宽 305。
        combo_water(
            ui,
            "monitor-cpu-group",
            &group_options,
            &mut page.cpu_group_selected,
            CPU_GROUP_WATER,
            305.0,
            Some(CPU_GROUP_WATER),
        );
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            widgets::chip(
                ui,
                &format!("总占用 {:.1}%", sample.cpu.total),
                usage_color(&theme, sample.cpu.total),
            );
            widgets::chip(
                ui,
                &format!("{} 核", sample.cpu.per_core.len()),
                theme.completed,
            );
            widgets::chip(ui, "每秒 1 次采样", theme.text_secondary);
            widgets::chip(
                ui,
                &affinity_text,
                if selected_set.is_empty() {
                    theme.text_secondary
                } else {
                    theme.accent
                },
            );
        });
        ui.add_space(6.0);
        // 选择说明与无障碍替代路径（点击/拖拽/右键 + 键盘）；仅对新任务生效。
        widgets::wrapped_label(
            ui,
            "点击或拖动核心格按物理核心选择（同一物理核心的线程一起选中/取消）；右键清空；\
             核心格聚焦后可用方向键移动、空格切换、Delete 清空。仅对新任务生效；清空后新任务由系统调度。",
            theme.text_secondary,
            theme.font_small,
        );
        ui.add_space(6.0);
        draw_cpu_total_chart(ui, page);
        ui.add_space(8.0);

        let (core_start, core_count) = selected_cpu_group_range(
            &page.cpu_groups,
            page.cpu_group_selected,
            sample.cpu.per_core.len(),
        );
        let cells = core_cells_for_grid(sample, core_start, core_count);
        let inner_width = ui.available_width();
        let per_row = ((inner_width / 132.0).floor() as usize).clamp(2, 9);
        let cell_width = (inner_width - 6.0 * (per_row as f32 - 1.0)) / per_row as f32;
        let cell_height = 66.0;
        let mut responses: Vec<(usize, egui::Response)> = Vec::with_capacity(cells.len());
        for chunk in cells.chunks(per_row) {
            ui.horizontal(|ui| {
                for cell in chunk {
                    let history = page.core_history.get(cell.core_index);
                    let visual = CoreCellVisual {
                        core_index: cell.core_index,
                        usage_percent: cell.usage_percent,
                        history,
                        selected: selected_set.contains(&(cell.core_index as u32)),
                        physical_order: cell.physical_order,
                        logical_cores: &cell.logical_cores,
                        width: cell_width,
                        height: cell_height,
                    };
                    let response = draw_core_cell(ui, &visual, &theme);
                    responses.push((cell.core_index, response));
                }
            });
            ui.add_space(6.0);
        }
        if cells.is_empty() {
            widgets::wrapped_label(ui, "等待 CPU 采样…", theme.text_secondary, theme.font_small);
            return;
        }

        // ---- 交互处理：点击/拖拽/右键写回唯一设置 `queue.processor_affinity` ----
        let pointer_pos = ui.input(|input| input.pointer.interact_pos());
        let pointer_down = ui.input(|input| input.pointer.primary_down());
        let mut save_now = false;
        let mut focus_request: Option<usize> = None;

        for (core_index, response) in &responses {
            let Some(cell) = cells.iter().find(|cell| cell.core_index == *core_index) else {
                continue;
            };
            if response.clicked_by(egui::PointerButton::Secondary) {
                // 右键清空亲和性（不限制，新任务由系统调度）。
                if !affinity.is_empty() {
                    affinity.clear();
                    save_now = true;
                }
                continue;
            }
            if response.clicked_by(egui::PointerButton::Primary) {
                let next = toggle_group_selection(affinity, &cell.logical_cores);
                if next != *affinity {
                    *affinity = next;
                    save_now = true;
                }
                focus_request = Some(*core_index);
                continue;
            }
            if response.drag_started_by(egui::PointerButton::Primary) {
                // 拖动按起始状态连续套用：起始组全选 → 本次拖动清空；否则整组选中。
                let target = !group_is_fully_selected(affinity, &cell.logical_cores);
                let next = set_group_selection(affinity, &cell.logical_cores, target);
                let mut changed = false;
                if next != *affinity {
                    *affinity = next;
                    changed = true;
                }
                page.drag_select = Some(CoreDragState { target, changed });
                focus_request = Some(*core_index);
            }
        }

        // 键盘：方向键移动焦点、空格/Enter 切换物理核心组、Delete/Backspace 清空。
        if let Some((focused_core, _)) = responses.iter().find(|(_, response)| response.has_focus())
        {
            let keys = consume_grid_keys(ui);
            if keys.left || keys.right || keys.up || keys.down {
                // egui 内置的方向键焦点导航会与本网格的行列导航重复移动焦点；
                // 网格聚焦时由本页统一处理方向键，取消本次内置空间导航。
                ui.ctx()
                    .memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
            }
            if let Some(position) = cells
                .iter()
                .position(|cell| cell.core_index == *focused_core)
            {
                let mut target = None;
                if keys.left && position > 0 {
                    target = Some(position - 1);
                } else if keys.right && position + 1 < cells.len() {
                    target = Some(position + 1);
                } else if keys.up && position >= per_row {
                    target = Some(position - per_row);
                } else if keys.down && position + per_row < cells.len() {
                    target = Some(position + per_row);
                }
                if let Some(target) = target {
                    focus_request = Some(cells[target].core_index);
                }
            }
            if keys.toggle
                && let Some(cell) = cells.iter().find(|cell| cell.core_index == *focused_core)
            {
                let next = toggle_group_selection(affinity, &cell.logical_cores);
                if next != *affinity {
                    *affinity = next;
                    save_now = true;
                }
            }
            if keys.clear && !affinity.is_empty() {
                affinity.clear();
                save_now = true;
            }
        }

        // 拖拽持续：指针经过的物理核心组都套用起始目标状态；松手后统一保存一次。
        if let Some(drag) = page.drag_select.as_mut() {
            if pointer_down {
                if let Some(position) = pointer_pos
                    && let Some((core_index, _)) = responses
                        .iter()
                        .find(|(_, response)| response.rect.contains(position))
                    && let Some(cell) = cells.iter().find(|cell| cell.core_index == *core_index)
                {
                    let next = set_group_selection(affinity, &cell.logical_cores, drag.target);
                    if next != *affinity {
                        *affinity = next;
                        drag.changed = true;
                    }
                }
            } else {
                save_now |= drag.changed;
                page.drag_select = None;
            }
        }

        if save_now {
            let _ = cmd_tx.send(UiCommand::SaveSettings);
        }
        if let Some(core_index) = focus_request {
            let id = core_cell_id(core_index);
            ui.ctx().memory_mut(|memory| memory.request_focus(id));
        }
    });
}

/// 单核格子：序号 + 占用百分比 + 迷你历史曲线；可点击/拖拽/键盘聚焦。
fn draw_core_cell(
    ui: &mut egui::Ui,
    cell: &CoreCellVisual<'_>,
    theme: &theme::Theme,
) -> egui::Response {
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(cell.width, cell.height), egui::Sense::hover());
    let response = ui.interact(
        rect,
        core_cell_id(cell.core_index),
        egui::Sense::click_and_drag(),
    );
    let focused = response.has_focus();
    let hovered = response.hovered();
    let color = usage_color(theme, cell.usage_percent);
    let corner = egui::CornerRadius::same(6);
    let painter = ui.painter();
    painter.rect_filled(rect, corner, theme.faint_bg);
    if cell.selected {
        painter.rect_filled(
            rect,
            corner,
            egui::Color32::from_rgba_unmultiplied(
                theme.accent.r(),
                theme.accent.g(),
                theme.accent.b(),
                32,
            ),
        );
    }
    let border = if cell.selected {
        egui::Stroke::new(1.6, theme.accent)
    } else {
        egui::Stroke::new(1.0, theme.chart_grid)
    };
    painter.rect_stroke(rect, corner, border, egui::StrokeKind::Inside);
    if focused {
        painter.rect_stroke(
            rect.expand(1.5),
            egui::CornerRadius::same(7),
            egui::Stroke::new(1.5, theme.text_strong),
            egui::StrokeKind::Outside,
        );
    }
    // 顶部：核心序号 + 百分比；选中格用强调色圆点 + 左边条 + 强调边框区分。
    let label_x = if cell.selected {
        painter.circle_filled(
            egui::pos2(rect.min.x + 11.0, rect.min.y + 12.0),
            3.0,
            theme.accent,
        );
        rect.min.x + 18.0
    } else {
        rect.min.x + 8.0
    };
    painter.text(
        egui::pos2(label_x, rect.min.y + 6.0),
        egui::Align2::LEFT_TOP,
        format!("CPU {}", cell.core_index),
        egui::FontId::proportional(11.5),
        if cell.selected {
            theme.text_strong
        } else {
            theme.text_secondary
        },
    );
    painter.text(
        egui::pos2(rect.max.x - 8.0, rect.min.y + 6.0),
        egui::Align2::RIGHT_TOP,
        format!("{:.0}%", cell.usage_percent),
        egui::FontId::proportional(12.5),
        color,
    );
    // 迷你曲线区域。
    let chart = egui::Rect::from_min_max(
        egui::pos2(rect.min.x + 8.0, rect.min.y + 26.0),
        egui::pos2(rect.max.x - 8.0, rect.max.y - 8.0),
    );
    painter.rect_filled(chart, egui::CornerRadius::same(3), theme.chart_bg);
    if let Some(history) = cell.history
        && history.len() >= 2
    {
        let points: Vec<egui::Pos2> = history
            .iter()
            .enumerate()
            .map(|(point_index, value)| {
                let x = chart.min.x
                    + chart.width() * point_index as f32 / (history.len().max(2) - 1) as f32;
                let y = chart.max.y - chart.height() * (*value as f32 / 100.0).clamp(0.0, 1.0);
                egui::pos2(x, y)
            })
            .collect();
        painter.add(egui::Shape::line(
            points,
            egui::Stroke::new(1.2, color.gamma_multiply(0.9)),
        ));
    }
    if hovered {
        painter.text(
            egui::pos2(rect.min.x + 8.0, rect.max.y - 4.0),
            egui::Align2::LEFT_BOTTOM,
            format!(
                "{:.1}% · {} 点",
                cell.usage_percent,
                cell.history.map_or(0, VecDeque::len)
            ),
            egui::FontId::proportional(10.0),
            theme.text_weak,
        );
    }
    #[cfg(feature = "e2e")]
    crate::e2e::record_control(&format!("monitor.cpu.core.{}", cell.core_index), rect);

    let mut tooltip = match cell.physical_order {
        Some(order) => format!(
            "物理核心 P{order}：逻辑核心 {}",
            cell.logical_cores
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => format!("逻辑核心 {}（未检测到物理拓扑）", cell.core_index),
    };
    if cell.selected {
        tooltip.push_str("（当前已选）");
    }
    tooltip.push_str("\n左键切换整组；拖动连续选择；右键清空");
    response.on_hover_text(tooltip)
}

/// 总 CPU 占用曲线（带 25/50/75% 网格与百分比标注）。
fn draw_cpu_total_chart(ui: &mut egui::Ui, page: &MonitorPageState) {
    let theme = theme::current(ui.ctx());
    let width = ui.available_width();
    let height = 64.0;
    let (rect, _response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, egui::CornerRadius::same(4), theme.chart_bg);
    for (fraction, label) in [(0.25_f32, "25"), (0.5, "50"), (0.75, "75")] {
        let y = rect.max.y - rect.height() * fraction;
        painter.line_segment(
            [egui::pos2(rect.min.x, y), egui::pos2(rect.max.x, y)],
            egui::Stroke::new(1.0, theme.chart_grid),
        );
        painter.text(
            egui::pos2(rect.min.x + 4.0, y - 2.0),
            egui::Align2::LEFT_BOTTOM,
            label,
            egui::FontId::proportional(9.5),
            theme.text_weak,
        );
    }
    let total_history = &page.cpu_total_history;
    if total_history.len() >= 2 {
        let points: Vec<egui::Pos2> = total_history
            .iter()
            .enumerate()
            .map(|(index, value)| {
                let x = rect.min.x
                    + rect.width() * index as f32 / (total_history.len().max(2) - 1) as f32;
                let y = rect.max.y - rect.height() * (*value as f32 / 100.0).clamp(0.0, 1.0);
                egui::pos2(x, y)
            })
            .collect();
        let line_color = theme.chart_series_1;
        painter.add(egui::Shape::line(
            points.clone(),
            egui::Stroke::new(theme.chart_line_width, line_color),
        ));
        let mut polygon = points;
        polygon.push(egui::pos2(rect.max.x, rect.max.y));
        polygon.push(egui::pos2(rect.min.x, rect.max.y));
        painter.add(egui::Shape::convex_polygon(
            polygon,
            egui::Color32::from_rgba_unmultiplied(
                line_color.r(),
                line_color.g(),
                line_color.b(),
                26,
            ),
            egui::Stroke::NONE,
        ));
    } else {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "等待历史采样（每秒 1 点）",
            egui::FontId::proportional(11.0),
            theme.text_weak,
        );
    }
}

/// GPU 卡片：来源/显卡下拉 + 4 张环形表盘 + 3 列状态卡网格 + 不可用时降级说明。
fn gpu_card(
    ui: &mut egui::Ui,
    page: &mut MonitorPageState,
    gpu: &GpuSnapshot,
    engines: &[EngineUsage],
) {
    // 两栏仪表下防止子控件按整窗宽度测量（约束在列宽内，避免右侧越界）。
    ui.set_max_width(ui.available_width());
    let theme = theme::current(ui.ctx());
    let source_options = gpu_source_options();
    let gpu_options = gpu_display_names(&page.gpu_devices);
    flat_group(ui, |ui| {
        widgets::section_title(ui, "GPU");
        // 3FUI `Panel3`：左 `MCB_选择显卡数据来源`（200 宽）+ 10 间距 + 右 `MCB_选择显卡`。
        ui.horizontal(|ui| {
            combo_water(
                ui,
                "monitor-gpu-source",
                &source_options,
                &mut page.gpu_source_selected,
                GPU_SOURCE_WATER,
                200.0,
                Some(GPU_SOURCE_BUILTIN_TOOLTIP),
            );
            ui.add_space(10.0);
            combo_water(
                ui,
                "monitor-gpu",
                &gpu_options,
                &mut page.gpu_selected,
                GPU_SELECT_WATER,
                368.0,
                Some(GPU_SELECT_WATER),
            );
        });
        ui.add_space(6.0);
        let Some(vitals) = GpuVitals::from_snapshot(gpu) else {
            // 不可用：保留原有降级说明（Intel 再补充 i915/xe 降级文案）。
            let _unavailable = widgets::wrapped_label(
                ui,
                "不可用：未检测到可读取的 GPU 数据源（Windows：DXGI+PDH；\
                 Linux：NVIDIA NVML .so、amdgpu sysfs 或 i915/xe fdinfo/rc6，均无需子进程）。\
                 状态栏显示「不可用」属正常降级；安装对应驱动/工具后重新探测即可。",
                theme.text_secondary,
                theme.font_small,
            );
            #[cfg(feature = "e2e")]
            crate::e2e::record_control("monitor.gpu_unavailable", _unavailable.rect);
            if selected_intel_device(page).is_some() {
                ui.add_space(4.0);
                widgets::wrapped_label(
                    ui,
                    "已检测到 Intel 显卡，但原生遥测读取失败（i915/xe rc6 或 fdinfo 权限不足）。\
                     该 sysfs 通常不需要 root，但部分内核/权限策略会限制；共享显存来自 fdinfo，\
                     只统计当前用户可读的 DRM 客户端，无权限时显示 0。",
                    theme.text_secondary,
                    theme.font_small,
                );
            }
            return;
        };
        // 显卡名（保留现有自动换行标签）。
        widgets::wrapped_label(ui, vitals.name, theme.text_strong, 13.0);
        ui.add_space(6.0);
        // 3FUI 原版 GPU 区：4 张环形表盘（视频解码/视频编码/显存/功耗）。
        // Linux Intel 的 fdinfo 只有 VCS 汇总与 VEBOX，没有独立编码引擎；
        // 表盘标题/提示词按平台调整，避免把 VEBOX 误显示成「视频编码 0%」。
        let linux_intel = cfg!(target_os = "linux") && matches!(gpu, GpuSnapshot::Intel { .. });
        gpu_gauge_row(ui, &theme, &vitals, engines, linux_intel);
        ui.add_space(10.0);
        // 状态卡网格（3 列）：总占用、温度、逐引擎占用。
        gpu_status_grid(ui, &theme, &vitals, engines);
        // Intel 共享/专用显存与 rc6 说明：保留原有信息文案，放在状态卡网格下方。
        if let GpuSnapshot::Intel {
            memory_shared_bytes,
            memory_dedicated_bytes,
            ..
        } = gpu
        {
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                widgets::chip(
                    ui,
                    &format!("共享显存 {}", human_bytes(*memory_shared_bytes)),
                    theme.accent,
                );
                if *memory_dedicated_bytes > 0 {
                    widgets::chip(
                        ui,
                        &format!("专用显存 {}", human_bytes(*memory_dedicated_bytes)),
                        theme.completed,
                    );
                } else {
                    widgets::chip(ui, "专用显存 0（iGPU）", theme.text_secondary);
                }
            });
            ui.add_space(6.0);
            widgets::wrapped_label(
                ui,
                "Intel 内置监控（rc6 估算）：由原生 Linux GPU provider 读取 i915/xe rc6 与 /proc/*/fdinfo\
                 （无子进程）；利用率按两次采样间 rc6 空闲驻留时间差分估算（首次 0%）；\
                 共享显存按 drm-client-id 去重且只统计当前用户可读的 DRM 客户端；温度/功耗无数据时显示 —。",
                theme.text_weak,
                theme.font_small,
            );
            if cfg!(target_os = "linux") {
                ui.add_space(4.0);
                widgets::wrapped_label(
                    ui,
                    "引擎口径：i915/xe fdinfo 只提供 VCS 汇总占用（解码与编码共用）与 VEBOX\
                     （视频增强/后处理），没有独立的编码引擎计数；因此「视频编解码」是两者合计，\
                     并不表示 0% 编码失败。",
                    theme.text_weak,
                    theme.font_small,
                );
            }
        }
    });
}

/// 统一后的 GPU 指标：三种快照变体 → 一套表盘/状态卡渲染。
struct GpuVitals<'a> {
    /// 显卡名。
    name: &'a str,
    /// 整卡利用率（0..=100）。
    overall_percent: f64,
    /// 已用显存（字节；未知为 None，Intel 为共享+专用合计）。
    vram_used_bytes: Option<u64>,
    /// 显存总量（字节；Amd sysfs 缺失 / Intel 无总量时为 None）。
    vram_total_bytes: Option<u64>,
    /// 温度（摄氏度）。
    temperature_c: Option<f64>,
    /// 功耗（瓦）。
    power_watts: Option<f64>,
}

impl<'a> GpuVitals<'a> {
    /// 从快照提取统一指标；`Unavailable` 返回 None（由调用方渲染降级说明）。
    fn from_snapshot(snapshot: &'a GpuSnapshot) -> Option<Self> {
        match snapshot {
            GpuSnapshot::Unavailable => None,
            GpuSnapshot::Nvidia {
                name,
                utilization_percent,
                memory_used_bytes,
                memory_total_bytes,
                temperature_c,
                power_watts,
            } => Some(Self {
                name: name.as_str(),
                overall_percent: *utilization_percent,
                vram_used_bytes: Some(*memory_used_bytes),
                vram_total_bytes: Some(*memory_total_bytes),
                temperature_c: *temperature_c,
                power_watts: *power_watts,
            }),
            GpuSnapshot::Amd {
                name,
                busy_percent,
                vram_used_bytes,
                vram_total_bytes,
                temperature_c,
            } => Some(Self {
                name: name.as_str(),
                overall_percent: *busy_percent,
                vram_used_bytes: *vram_used_bytes,
                vram_total_bytes: *vram_total_bytes,
                temperature_c: *temperature_c,
                // AMD sysfs 不提供功耗。
                power_watts: None,
            }),
            GpuSnapshot::Intel {
                name,
                utilization_percent,
                memory_shared_bytes,
                memory_dedicated_bytes,
                temperature_c,
                power_watts,
            } => Some(Self {
                name: name.as_str(),
                overall_percent: *utilization_percent,
                // Intel 无显存总量：显存表盘中心显示 —，标题用共享+专用合计。
                vram_used_bytes: Some(
                    (*memory_shared_bytes).saturating_add(*memory_dedicated_bytes),
                ),
                vram_total_bytes: None,
                temperature_c: *temperature_c,
                power_watts: *power_watts,
            }),
        }
    }

    /// 显存占用百分比：总量 0/None 时无意义（表盘中心显示 —）。
    fn vram_percent(&self) -> Option<f64> {
        match (self.vram_used_bytes, self.vram_total_bytes) {
            (Some(used), Some(total)) if total > 0 => Some(used as f64 / total as f64 * 100.0),
            _ => None,
        }
    }

    /// 功耗百分比：3FUI 无功耗墙回退 `power / 1000.0 * 100`。
    fn power_percent(&self) -> Option<f64> {
        self.power_watts.map(|power| power / 1000.0 * 100.0)
    }
}

/// 4 张环形表盘卡片：横排 4 等分（间距 10），卡高 140。
///
/// `linux_intel` 为真时按 Intel Linux 的实际 fdinfo 口径显示：
/// VCS 汇总（解码+编码共用）与 VEBOX（视频增强），不伪造独立编码百分比。
fn gpu_gauge_row(
    ui: &mut egui::Ui,
    theme: &theme::Theme,
    vitals: &GpuVitals<'_>,
    engines: &[EngineUsage],
    linux_intel: bool,
) {
    let (decode_title, decode_value, decode_tip) = if linux_intel {
        (
            "视频编解码",
            engine_percent(engines, EngineKind::VideoDecode),
            Some("Intel i915/xe 的 fdinfo 只提供 VCS 汇总占用：解码与编码共用该引擎，无法分列。"),
        )
    } else {
        (
            "视频解码",
            engine_percent(engines, EngineKind::VideoDecode),
            None,
        )
    };
    let (encode_title, encode_value, encode_tip) = if linux_intel {
        (
            "视频增强",
            engine_percent(engines, EngineKind::VideoEnhance),
            Some(
                "显示 VEBOX（视频增强/后处理）占用，不是编码引擎；\
                 Intel Linux 没有独立编码计数，编码占用计入左侧「视频编解码」。",
            ),
        )
    } else {
        (
            "视频编码",
            engine_percent(engines, EngineKind::VideoEncode),
            None,
        )
    };
    let card_width = ((ui.available_width() - 30.0) / 4.0).max(1.0);
    let vram_title = vitals.vram_used_bytes.map_or_else(
        || "显存 —".to_owned(),
        |used| format!("显存 {}", human_bytes(used)),
    );
    let power_title = vitals
        .power_watts
        .map_or_else(|| "功耗".to_owned(), |power| format!("功耗 {power:.0}W"));
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        draw_gauge_card(
            ui,
            theme,
            card_width,
            decode_title,
            decode_value,
            decode_tip,
        );
        draw_gauge_card(
            ui,
            theme,
            card_width,
            encode_title,
            encode_value,
            encode_tip,
        );
        draw_gauge_card(
            ui,
            theme,
            card_width,
            &vram_title,
            vitals.vram_percent(),
            None,
        );
        draw_gauge_card(
            ui,
            theme,
            card_width,
            &power_title,
            vitals.power_percent(),
            None,
        );
    });
}

/// 单张环形表盘卡：顶部标题居中、整圆轨道 12 点起顺时针、中心 15pt 百分比。
fn draw_gauge_card(
    ui: &mut egui::Ui,
    theme: &theme::Theme,
    width: f32,
    title: &str,
    percent: Option<f64>,
    tooltip: Option<&str>,
) {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 140.0), egui::Sense::hover());
    if let Some(tooltip) = tooltip {
        response.on_hover_text(tooltip);
    }
    // 卡宽不足时按卡裁剪，避免长标题/数值溢出到相邻卡片。
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, theme.corner_lg(), theme.card);
    painter.text(
        egui::pos2(rect.center().x, rect.min.y + 10.0),
        egui::Align2::CENTER_TOP,
        title,
        egui::FontId::proportional(10.0),
        theme.text_secondary,
    );
    let center = egui::pos2(rect.center().x, rect.center().y + 4.0);
    // 轨道粗 8；半径随卡宽收缩（窄卡也不越界）。
    let radius = (width / 2.0 - 10.0).clamp(14.0, 44.0);
    painter.circle_stroke(center, radius, egui::Stroke::new(8.0, theme.gauge_track));
    if let Some(percent) = percent {
        let fraction = (percent / 100.0).clamp(0.0, 1.0) as f32;
        if fraction > 0.0 {
            let start = -std::f32::consts::FRAC_PI_2;
            let end = start + std::f32::consts::TAU * fraction;
            let segments = 48;
            let points: Vec<egui::Pos2> = (0..=segments)
                .map(|index| {
                    let angle = start + (end - start) * index as f32 / segments as f32;
                    egui::pos2(
                        center.x + radius * angle.cos(),
                        center.y + radius * angle.sin(),
                    )
                })
                .collect();
            painter.add(egui::Shape::line(
                points,
                egui::Stroke::new(8.0, usage_color(theme, percent)),
            ));
        }
    }
    let (value, color) = match percent {
        Some(percent) => (format!("{percent:.0}"), theme.text_strong),
        None => ("—".to_owned(), theme.text_weak),
    };
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        value,
        egui::FontId::proportional(15.0),
        color,
    );
}

/// 3 列状态卡网格：卡高 55、间距 10，每卡两行（值 / 标签）。
fn gpu_status_grid(
    ui: &mut egui::Ui,
    theme: &theme::Theme,
    vitals: &GpuVitals<'_>,
    engines: &[EngineUsage],
) {
    let cards = gpu_status_cards(vitals.overall_percent, vitals.temperature_c, engines);
    let card_width = ((ui.available_width() - 20.0) / 3.0).max(1.0);
    for (index, row) in cards.chunks(3).enumerate() {
        if index > 0 {
            ui.add_space(10.0);
        }
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            for (value, label) in row {
                draw_status_card(ui, theme, card_width, value, label);
            }
        });
    }
}

/// 单张状态卡：左上值 10pt、下方标签 9pt，内边距 10。
fn draw_status_card(ui: &mut egui::Ui, theme: &theme::Theme, width: f32, value: &str, label: &str) {
    let (rect, _response) = ui.allocate_exact_size(egui::vec2(width, 55.0), egui::Sense::hover());
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, theme.corner_lg(), theme.card);
    painter.text(
        egui::pos2(rect.min.x + 10.0, rect.min.y + 10.0),
        egui::Align2::LEFT_TOP,
        value,
        egui::FontId::proportional(10.0),
        theme.text_strong,
    );
    painter.text(
        egui::pos2(rect.min.x + 10.0, rect.min.y + 30.0),
        egui::Align2::LEFT_TOP,
        label,
        egui::FontId::proportional(9.0),
        theme.text_secondary,
    );
}

/// 状态卡内容（值、标签）：总占用 → 温度 → 逐引擎；渲染与单测共用。
fn gpu_status_cards(
    overall: f64,
    temperature: Option<f64>,
    engines: &[EngineUsage],
) -> Vec<(String, String)> {
    let mut cards = vec![(format!("{overall:.1}%"), "总占用".to_owned())];
    if let Some(temperature) = temperature {
        cards.push((format!("{temperature:.0} °C"), "温度".to_owned()));
    }
    for engine in engines {
        // 空「其它」不占卡片（保留原 chips 的过滤规则）。
        if engine.kind == EngineKind::Other && engine.utilization_percent < 0.5 {
            continue;
        }
        cards.push((
            format!("{:.1}%", engine.utilization_percent),
            format!("引擎 {}", engine_engtype(engine.kind)),
        ));
    }
    cards
}

/// 逐引擎占用（0..=100）；没有该引擎数据时为 None（表盘中心显示 —）。
fn engine_percent(engines: &[EngineUsage], kind: EngineKind) -> Option<f64> {
    engines
        .iter()
        .find(|engine| engine.kind == kind)
        .map(|engine| engine.utilization_percent.clamp(0.0, 100.0))
}

/// 引擎类型 → 3FUI 原版 engtype 文本（不用中文展示名）。
fn engine_engtype(kind: EngineKind) -> &'static str {
    match kind {
        EngineKind::ThreeD => "3D",
        EngineKind::Copy => "Copy",
        EngineKind::VideoDecode => "VideoDecode",
        EngineKind::VideoEncode => "VideoEncode",
        EngineKind::VideoEnhance => "VideoEnhance",
        EngineKind::Compute => "Compute",
        EngineKind::Other => "Other",
    }
}

/// 当前下拉选中的设备是否为 Intel（不可用/降级文案用）。
fn selected_intel_device(page: &MonitorPageState) -> Option<&GpuDevice> {
    let device = page.gpu_devices.get(page.gpu_selected)?;
    matches!(device.backend, GpuBackend::Intel { .. }).then_some(device)
}

/// 内存卡片：堆叠面积曲线 + 数字明细。
fn memory_card(ui: &mut egui::Ui, history: &[MemPoint]) {
    // 两栏仪表下防止子控件按整窗宽度测量（约束在列宽内，避免右侧越界）。
    ui.set_max_width(ui.available_width());
    let theme = theme::current(ui.ctx());
    flat_group(ui, |ui| {
        widgets::section_title(ui, "内存（已用 / 缓存 / 空闲）");
        let latest = history.last().copied().unwrap_or_default();
        ui.horizontal_wrapped(|ui| {
            widgets::chip(
                ui,
                &format!("已用 {}", human_bytes(latest.used as u64)),
                theme.accent,
            );
            widgets::chip(
                ui,
                &format!(
                    "缓存 {}",
                    human_bytes((latest.cached + latest.buffers) as u64)
                ),
                theme.success,
            );
            widgets::chip(
                ui,
                &format!("总量 {}", human_bytes(latest.total as u64)),
                theme.text_secondary,
            );
            if latest.swap_used > 0.0 {
                widgets::chip(
                    ui,
                    &format!("Swap {}", human_bytes(latest.swap_used as u64)),
                    theme.warning,
                );
            }
        });
        ui.add_space(6.0);
        draw_memory_chart(ui, history, &theme);
    });
}

/// 内存堆叠曲线：自底向上 已用（强调蓝）→ 缓存（完成蓝）→ 空闲（弱灰）。
fn draw_memory_chart(ui: &mut egui::Ui, history: &[MemPoint], theme: &theme::Theme) {
    let width = ui.available_width();
    let height = 96.0;
    let (rect, _response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, egui::CornerRadius::same(4), theme.chart_bg);
    let max_total = history
        .iter()
        .map(|point| point.total)
        .fold(0.0_f64, f64::max)
        .max(1.0);
    let color_used = theme.accent;
    let color_cached = theme.completed;
    let color_free = theme.gauge_track;
    if history.len() >= 2 {
        // 每个采样占一个等宽柱；柱数 = 采样数，最后一柱右缘恰好落在 rect.max.x（避免越界绘制）。
        let step = rect.width() / history.len() as f32;
        for (index, point) in history.iter().enumerate() {
            let x = rect.min.x + step * index as f32;
            let column_width = (step.max(1.0)).min(rect.max.x - x).max(1.0);
            let used_h = rect.height() * (point.used / max_total) as f32;
            let cached_h = rect.height() * ((point.cached + point.buffers) / max_total) as f32;
            let free_h = rect.height() * (point.free / max_total) as f32;
            let used_rect = egui::Rect::from_min_max(
                egui::pos2(x, rect.max.y - used_h),
                egui::pos2(x + column_width, rect.max.y),
            );
            painter.rect_filled(used_rect, egui::CornerRadius::ZERO, color_used);
            let cached_rect = egui::Rect::from_min_max(
                egui::pos2(x, rect.max.y - used_h - cached_h),
                egui::pos2(x + column_width, rect.max.y - used_h),
            );
            painter.rect_filled(cached_rect, egui::CornerRadius::ZERO, color_cached);
            let free_rect = egui::Rect::from_min_max(
                egui::pos2(x, rect.max.y - used_h - cached_h - free_h),
                egui::pos2(x + column_width, rect.max.y - used_h - cached_h),
            );
            painter.rect_filled(free_rect, egui::CornerRadius::ZERO, color_free);
        }
    } else {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "等待历史采样（每秒 1 点）",
            egui::FontId::proportional(11.0),
            theme.text_weak,
        );
    }
    // 图例。
    let legend_y = rect.max.y + 4.0;
    let mut x = rect.min.x;
    for (label, color) in [
        ("已用", color_used),
        ("缓存", color_cached),
        ("空闲", color_free),
    ] {
        painter.rect_filled(
            egui::Rect::from_min_size(egui::pos2(x, legend_y), egui::vec2(10.0, 10.0)),
            egui::CornerRadius::same(2),
            color,
        );
        painter.text(
            egui::pos2(x + 14.0, legend_y),
            egui::Align2::LEFT_TOP,
            label,
            egui::FontId::proportional(10.5),
            theme.text_secondary,
        );
        x += 56.0;
    }
    ui.add_space(18.0);
}

// ---------------------------------------------------------------------------
// 通用工具
// ---------------------------------------------------------------------------

/// 使用率 → 语义色（<50 绿、<80 黄、其余红）。
fn usage_color(theme: &theme::Theme, percent: f64) -> egui::Color32 {
    if percent < 50.0 {
        theme.success
    } else if percent < 80.0 {
        theme.warning
    } else {
        theme.error
    }
}

/// 字节数 → 可读文本（KiB/MiB/GiB，保留 1 位小数）。
fn human_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// GPU 摘要文本（状态条用）。
fn gpu_summary(gpu: &GpuSnapshot) -> String {
    match gpu {
        GpuSnapshot::Unavailable => "GPU 不可用".to_string(),
        GpuSnapshot::Nvidia {
            name,
            utilization_percent,
            temperature_c,
            ..
        } => format!(
            "GPU {}（{:.0}%{}）",
            truncate(name, 18),
            utilization_percent,
            temperature_c.map_or(String::new(), |temp| format!(" · {temp:.0}°C"))
        ),
        GpuSnapshot::Amd {
            name,
            busy_percent,
            temperature_c,
            ..
        } => format!(
            "GPU {}（{:.0}%{}）",
            truncate(name, 18),
            busy_percent,
            temperature_c.map_or(String::new(), |temp| format!(" · {temp:.0}°C"))
        ),
        GpuSnapshot::Intel {
            name,
            utilization_percent,
            temperature_c,
            ..
        } => format!(
            "GPU {}（{:.0}%{}）",
            truncate(name, 18),
            utilization_percent,
            temperature_c.map_or(String::new(), |temp| format!(" · {temp:.0}°C"))
        ),
    }
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut result: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        result.push('…');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_platform::monitor::{
        CoreUsage, CpuSnapshot, CpuTopology, GpuBackend, MemSnapshot,
    };

    fn sample(cores: usize, cpu_total: f64) -> SystemSample {
        SystemSample {
            cpu: CpuSnapshot {
                per_core: (0..cores)
                    .map(|index| CoreUsage {
                        index,
                        usage_percent: 10.0 + index as f64,
                    })
                    .collect(),
                total: cpu_total,
                timestamp: std::time::Instant::now(),
            },
            mem: MemSnapshot {
                total_bytes: 16 * 1024 * 1024 * 1024,
                free_bytes: 4 * 1024 * 1024 * 1024,
                available_bytes: 8 * 1024 * 1024 * 1024,
                cached_bytes: 6 * 1024 * 1024 * 1024,
                ..MemSnapshot::default()
            },
            gpu: GpuSnapshot::Unavailable,
            gpus: vec![GpuSnapshot::Unavailable],
            gpu_engines: vec![Vec::new()],
            cpu_topology: CpuTopology::default(),
        }
    }

    #[test]
    fn source_dropdown_texts_and_order_use_builtin_monitor() {
        assert_eq!(CPU_GROUP_WATER, "选择 CPU 组");
        assert_eq!(GPU_SELECT_WATER, "选择显卡");
        assert_eq!(GPU_SOURCE_WATER, "选择显卡数据来源");
        assert_eq!(CPU_GROUP_ALL, "全部核心");
        assert_eq!(GPU_SOURCE_BUILTIN, "内置监控");
        assert_eq!(
            GPU_SOURCE_BUILTIN_TOOLTIP,
            "内置监控：Windows（DXGI+PDH，NVIDIA 温度/功耗走 NVML）；Linux（NVIDIA NVML .so / AMD sysfs / Intel i915+xe fdinfo+rc6，无子进程）"
        );

        let groups = vec![
            CpuGroup {
                name: "CPU A".to_owned(),
                start_core: 0,
                core_count: 8,
            },
            CpuGroup {
                name: "CPU B".to_owned(),
                start_core: 8,
                core_count: 8,
            },
        ];
        assert_eq!(
            cpu_group_options(&groups),
            vec!["全部核心", "CPU A", "CPU B"]
        );
        assert_eq!(selected_cpu_group_range(&groups, 0, 16), (0, 16));
        assert_eq!(selected_cpu_group_range(&groups, 2, 16), (8, 8));
        assert_eq!(selected_cpu_group_range(&groups, 9, 16), (0, 16));

        // 同名多卡追加 #n；空名用 GPU <index>。
        let devices = vec![
            GpuDevice::new("NVIDIA GeForce RTX 3060", GpuBackend::Unavailable),
            GpuDevice::new("nvidia geforce rtx 3060", GpuBackend::Unavailable),
            GpuDevice::new("AMD Radeon RX 7900 XTX", GpuBackend::Unavailable),
            GpuDevice::new("", GpuBackend::Unavailable),
        ];
        assert_eq!(
            gpu_display_names(&devices),
            vec![
                "NVIDIA GeForce RTX 3060 #1",
                "nvidia geforce rtx 3060 #2",
                "AMD Radeon RX 7900 XTX",
                "GPU 3",
            ]
        );
        // 内置监控是当前平台唯一数据源。
        assert_eq!(gpu_source_options(), vec!["内置监控"]);
    }

    #[test]
    fn monitor_page_renders_headless_with_and_without_sources() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-monitor-u6b-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        state.sample = Some(sample(4, 12.5));
        let (tx, _rx) = crate::events::ui_command_channel();

        // 无 GPU：CPU 组仍可用，数据来源显示唯一内置源，显卡下拉显示水印（禁用）。
        {
            let mut page = page_state();
            *page = MonitorPageState::default();
            page.last_source_scan = Some(Instant::now());
        }
        let texts = render_headless(&mut state, &tx);
        assert!(
            texts.iter().any(|text| text == "CPU（每逻辑核心）"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == GPU_SELECT_WATER),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == GPU_SOURCE_BUILTIN),
            "{texts:?}"
        );
        assert!(texts.iter().any(|text| text == CPU_GROUP_ALL), "{texts:?}");
        assert!(
            texts
                .iter()
                .any(|text| text.contains("不可用：未检测到可读取的 GPU 数据源")),
            "{texts:?}"
        );

        // 有数据源：合成 CPU 组 + GPU 列表，覆盖下拉选项渲染分支。
        {
            let mut page = page_state();
            *page = MonitorPageState::default();
            page.last_source_scan = Some(Instant::now());
            page.cpu_groups = vec![CpuGroup {
                name: "Intel(R) Core(TM) Ultra 5 125H".to_owned(),
                start_core: 0,
                core_count: 4,
            }];
            page.cpu_group_selected = 1;
            page.gpu_devices = vec![
                GpuDevice::new("NVIDIA GeForce RTX 3060", GpuBackend::Unavailable),
                GpuDevice::new("NVIDIA GeForce RTX 4090", GpuBackend::Unavailable),
            ];
            page.gpu_selected = 1;
        }
        let texts = render_headless(&mut state, &tx);
        // 选项文本：CPU 组取所选组名，显卡取所选第 2 块，数据来源为内置源。
        assert!(
            texts
                .iter()
                .any(|text| text == "Intel(R) Core(TM) Ultra 5 125H"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "NVIDIA GeForce RTX 4090"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == GPU_SOURCE_BUILTIN),
            "{texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text == GPU_SELECT_WATER),
            "选择显卡后不应再显示 WaterText：{texts:?}"
        );

        let mut page = page_state();
        *page = MonitorPageState::default();
    }

    #[test]
    fn combo_water_disables_without_options_and_shows_water_text() {
        fn run(ctx: &egui::Context, options: &[String]) -> (bool, Vec<String>) {
            let mut selected = 0;
            let mut enabled = false;
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let response = combo_water(
                    ui,
                    "monitor-test-water",
                    options,
                    &mut selected,
                    GPU_SELECT_WATER,
                    200.0,
                    None,
                );
                enabled = response.enabled();
            });
            let texts = collect_texts(&output);
            output.textures_delta.clear();
            (enabled, texts)
        }

        let ctx = egui::Context::default();
        let (enabled, texts) = run(&ctx, &[]);
        assert!(!enabled, "无选项时下拉应禁用");
        assert!(
            texts.iter().any(|text| text == GPU_SELECT_WATER),
            "无选项时应显示 WaterText：{texts:?}"
        );

        let (enabled, texts) = run(&ctx, &[GPU_SOURCE_BUILTIN.to_owned()]);
        assert!(enabled, "有选项时下拉应启用");
        assert!(
            texts.iter().any(|text| text == GPU_SOURCE_BUILTIN),
            "{texts:?}"
        );
    }

    #[test]
    fn same_name_second_gpu_does_not_reuse_background_sample() {
        let devices = vec![
            GpuDevice::nvidia("NVIDIA GeForce RTX 3060", "/nonexistent/nvidia-smi", 0),
            GpuDevice::nvidia("NVIDIA GeForce RTX 3060", "/nonexistent/nvidia-smi", 1),
        ];
        let snapshot = GpuSnapshot::Nvidia {
            name: "NVIDIA GeForce RTX 3060".to_owned(),
            utilization_percent: 35.0,
            memory_used_bytes: 1024,
            memory_total_bytes: 2048,
            temperature_c: Some(55.0),
            power_watts: None,
        };
        let default = background_gpu_device(&devices, &snapshot).expect("应识别默认卡");
        assert!(default.same_device(&devices[0]), "默认卡应为第 1 块同名卡");
        assert!(!default.same_device(&devices[1]), "第 2 块同名卡不是默认卡");

        let mut page = MonitorPageState {
            gpu_devices: devices,
            ..MonitorPageState::default()
        };
        let mut sample = sample(4, 10.0);
        sample.gpu = snapshot.clone();
        page.gpu_selected = 0;
        assert_eq!(page.effective_gpu(&sample), snapshot);
        // 第 2 块同名卡必须单独采样（fake nvidia-smi 失败 → Unavailable），不能复用第 1 块数据。
        page.gpu_selected = 1;
        assert_eq!(page.effective_gpu(&sample), GpuSnapshot::Unavailable);
    }

    #[test]
    fn native_gpu_uses_background_snapshot_without_sampling() {
        use ffmpegfreeui_rs_platform::gpu::GpuVendor;

        let first = GpuSnapshot::Nvidia {
            name: "GPU A".to_owned(),
            utilization_percent: 10.0,
            memory_used_bytes: 100,
            memory_total_bytes: 200,
            temperature_c: Some(40.0),
            power_watts: None,
        };
        let second = GpuSnapshot::Amd {
            name: "GPU B".to_owned(),
            busy_percent: 20.0,
            vram_used_bytes: Some(300),
            vram_total_bytes: Some(400),
            temperature_c: None,
        };
        let mut page = MonitorPageState {
            gpu_devices: vec![
                GpuDevice::native(0, "GPU A", GpuVendor::Nvidia),
                GpuDevice::native(1, "GPU B", GpuVendor::Amd),
            ],
            gpu_selected: 1,
            ..MonitorPageState::default()
        };
        let mut sample = sample(4, 10.0);
        sample.gpu = first.clone();
        sample.gpus = vec![first.clone(), second.clone()];

        // 选中第 2 块时直接取后台快照，不调用 device.sample()。
        assert_eq!(page.effective_gpu(&sample), second);
        // 选中第 1 块取默认快照。
        page.gpu_selected = 0;
        assert_eq!(page.effective_gpu(&sample), first);
        // 热插拔导致索引越界时回退默认卡。
        page.gpu_selected = 9;
        assert_eq!(page.effective_gpu(&sample), first);
    }

    #[test]
    fn native_gpu_engines_follow_selected_gpu() {
        use ffmpegfreeui_rs_platform::gpu::GpuVendor;

        let first = vec![EngineUsage {
            kind: EngineKind::ThreeD,
            utilization_percent: 12.0,
        }];
        let second = vec![
            EngineUsage {
                kind: EngineKind::ThreeD,
                utilization_percent: 30.0,
            },
            EngineUsage {
                kind: EngineKind::VideoDecode,
                utilization_percent: 55.0,
            },
        ];
        let mut page = MonitorPageState {
            gpu_devices: vec![
                GpuDevice::native(0, "GPU A", GpuVendor::Nvidia),
                GpuDevice::native(1, "GPU B", GpuVendor::Amd),
            ],
            gpu_selected: 1,
            ..MonitorPageState::default()
        };
        let mut sample = sample(4, 10.0);
        sample.gpu_engines = vec![first.clone(), second.clone()];

        assert_eq!(
            page.effective_engines(&sample),
            second.as_slice(),
            "选中第 2 块应取第 2 组引擎"
        );
        page.gpu_selected = 0;
        assert_eq!(page.effective_engines(&sample), first.as_slice());
        // 热插拔导致索引越界时没有对应引擎数据（卡片内隐藏该区块）。
        page.gpu_selected = 9;
        assert!(page.effective_engines(&sample).is_empty());
        // Linux 采样恒为空列表，不显示引擎区块。
        sample.gpu_engines = vec![Vec::new()];
        page.gpu_selected = 0;
        assert!(page.effective_engines(&sample).is_empty());
    }

    #[test]
    fn gpu_status_cards_list_overall_temperature_and_engines() {
        let engines = vec![
            EngineUsage {
                kind: EngineKind::ThreeD,
                utilization_percent: 5.0,
            },
            EngineUsage {
                kind: EngineKind::Copy,
                utilization_percent: 2.4,
            },
            EngineUsage {
                kind: EngineKind::VideoDecode,
                utilization_percent: 4.0,
            },
            EngineUsage {
                kind: EngineKind::VideoEncode,
                utilization_percent: 0.0,
            },
            EngineUsage {
                kind: EngineKind::Other,
                utilization_percent: 0.0,
            },
        ];
        let cards = gpu_status_cards(5.0, Some(51.0), &engines);
        for expected in [
            ("5.0%", "总占用"),
            ("51 °C", "温度"),
            ("5.0%", "引擎 3D"),
            ("2.4%", "引擎 Copy"),
            ("4.0%", "引擎 VideoDecode"),
            ("0.0%", "引擎 VideoEncode"),
        ] {
            assert!(
                cards.contains(&(expected.0.to_owned(), expected.1.to_owned())),
                "缺少状态卡 {expected:?}：{cards:?}"
            );
        }
        assert!(
            !cards.iter().any(|(_, label)| label.contains("Other")),
            "空「其它」不应出现：{cards:?}"
        );
    }

    #[test]
    fn gpu_status_cards_without_engines_keep_overall_and_temperature_only() {
        assert_eq!(
            gpu_status_cards(12.3, None, &[]),
            vec![("12.3%".to_owned(), "总占用".to_owned())]
        );
        assert_eq!(
            gpu_status_cards(0.0, Some(45.6), &[]),
            vec![
                ("0.0%".to_owned(), "总占用".to_owned()),
                ("46 °C".to_owned(), "温度".to_owned()),
            ]
        );
        // 已知引擎的 0 值仍要显示；Other 仅 <0.5% 才跳过。
        let engines = vec![
            EngineUsage {
                kind: EngineKind::VideoDecode,
                utilization_percent: 0.0,
            },
            EngineUsage {
                kind: EngineKind::Other,
                utilization_percent: 0.6,
            },
        ];
        let cards = gpu_status_cards(1.0, None, &engines);
        assert!(cards.contains(&("0.0%".to_owned(), "引擎 VideoDecode".to_owned())));
        assert!(cards.contains(&("0.6%".to_owned(), "引擎 Other".to_owned())));
    }

    #[test]
    fn gpu_card_renders_gauge_row_and_status_grid_without_chips() {
        use ffmpegfreeui_rs_platform::gpu::GpuVendor;

        let mut page = MonitorPageState {
            gpu_devices: vec![GpuDevice::native(0, "GPU A", GpuVendor::Nvidia)],
            ..MonitorPageState::default()
        };
        let gpu = GpuSnapshot::Nvidia {
            name: "GPU A".to_owned(),
            utilization_percent: 30.0,
            memory_used_bytes: 100,
            memory_total_bytes: 200,
            temperature_c: Some(51.0),
            power_watts: None,
        };
        let engines = vec![
            EngineUsage {
                kind: EngineKind::ThreeD,
                utilization_percent: 5.0,
            },
            EngineUsage {
                kind: EngineKind::VideoDecode,
                utilization_percent: 4.0,
            },
            EngineUsage {
                kind: EngineKind::VideoEncode,
                utilization_percent: 0.0,
            },
        ];
        let ctx = egui::Context::default();
        let raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(800.0, 600.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(raw(), |ui| gpu_card(ui, &mut page, &gpu, &engines));
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        // 4 张表盘标题（有显存总量时标题带已用量）。
        for title in ["视频解码", "视频编码", "显存 100 B", "功耗"] {
            assert!(
                texts.iter().any(|text| text == title),
                "缺少表盘「{title}」：{texts:?}"
            );
        }
        // 状态卡：总占用/温度/逐引擎（英文 engtype）；旧的「引擎占用」chips 行已删除。
        for expected in [
            "30.0%",
            "总占用",
            "51 °C",
            "温度",
            "引擎 3D",
            "引擎 VideoDecode",
            "引擎 VideoEncode",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "缺少状态卡文本「{expected}」：{texts:?}"
            );
        }
        assert!(!texts.iter().any(|text| text == "引擎占用"), "{texts:?}");

        // 无逐引擎数据（Linux/首帧）时只保留总占用/温度卡，不显示引擎卡。
        let mut empty_page = MonitorPageState::default();
        let mut output = ctx.run_ui(raw(), |ui| gpu_card(ui, &mut empty_page, &gpu, &[]));
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        assert!(texts.iter().any(|text| text == "总占用"), "{texts:?}");
        assert!(texts.iter().any(|text| text == "温度"), "{texts:?}");
        assert!(
            !texts.iter().any(|text| text.starts_with("引擎 ")),
            "无引擎数据时不应出现引擎状态卡：{texts:?}"
        );
    }

    #[test]
    fn intel_default_gpu_matches_background_sample_by_card_path() {
        let first = GpuDevice::intel("Intel Arc Graphics", "/sys/class/drm/card1", "i915");
        let second = GpuDevice::intel("Intel Arc Graphics", "/sys/class/drm/card2", "i915");
        assert!(
            !first.same_device(&second),
            "同名不同 card 不能视为同一块卡"
        );
        let snapshot = GpuSnapshot::Intel {
            name: "Intel Arc Graphics".to_owned(),
            utilization_percent: 35.0,
            memory_shared_bytes: 0,
            memory_dedicated_bytes: 0,
            temperature_c: None,
            power_watts: None,
        };
        let devices = [first.clone(), second.clone()];
        let default = background_gpu_device(&devices, &snapshot).expect("默认卡");
        assert!(default.same_device(&first), "默认卡应为第 1 块 Intel");
        assert!(!default.same_device(&second));
    }

    #[test]
    fn intel_snapshot_renders_shared_memory_and_rc6_note() {
        let mut page = MonitorPageState {
            gpu_devices: vec![GpuDevice::intel(
                "Meteor Lake-P [Intel Arc Graphics]",
                "/sys/class/drm/card1",
                "i915",
            )],
            gpu_selected: 0,
            ..MonitorPageState::default()
        };
        let gpu = GpuSnapshot::Intel {
            name: "Meteor Lake-P [Intel Arc Graphics]".to_owned(),
            utilization_percent: 42.0,
            memory_shared_bytes: 1536 * 1024 * 1024,
            memory_dedicated_bytes: 0,
            temperature_c: None,
            power_watts: None,
        };
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(800.0, 600.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(raw, |ui| gpu_card(ui, &mut page, &gpu, &[]));
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        assert!(
            texts
                .iter()
                .any(|text| text == "Meteor Lake-P [Intel Arc Graphics]"),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "42.0%") && texts.iter().any(|text| text == "总占用"),
            "Intel 总占用状态卡缺失：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("共享显存 1.5 GiB")),
            "{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("专用显存 0（iGPU）")),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Intel 内置监控（rc6 估算）")),
            "{texts:?}"
        );
    }

    /// Linux Intel 没有独立编码引擎：表盘应显示 VCS 汇总与 VEBOX，避免误导成「编码 0%」。
    #[cfg(target_os = "linux")]
    #[test]
    fn intel_linux_engines_show_combined_video_and_vebox() {
        let mut page = MonitorPageState {
            gpu_devices: vec![GpuDevice::intel(
                "Meteor Lake-P [Intel Arc Graphics]",
                "/sys/class/drm/card1",
                "i915",
            )],
            gpu_selected: 0,
            ..MonitorPageState::default()
        };
        let gpu = GpuSnapshot::Intel {
            name: "Meteor Lake-P [Intel Arc Graphics]".to_owned(),
            utilization_percent: 50.0,
            memory_shared_bytes: 0,
            memory_dedicated_bytes: 0,
            temperature_c: None,
            power_watts: None,
        };
        let engines = [
            EngineUsage {
                kind: EngineKind::VideoDecode,
                utilization_percent: 50.0,
            },
            EngineUsage {
                kind: EngineKind::VideoEnhance,
                utilization_percent: 0.0,
            },
        ];
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(800.0, 600.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(raw, |ui| gpu_card(ui, &mut page, &gpu, &engines));
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        assert!(
            texts.iter().any(|text| text == "视频编解码"),
            "缺少「视频编解码」表盘：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "视频增强"),
            "缺少「视频增强」表盘：{texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|text| text == "视频解码" || text == "视频编码"),
            "Linux Intel 不应把 VCS/VEBOX 标成独立解码/编码表盘：{texts:?}"
        );
        for expected in ["引擎 VideoDecode", "引擎 VideoEnhance"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "缺少状态卡「{expected}」：{texts:?}"
            );
        }
        assert!(
            texts
                .iter()
                .any(|text| text.contains("没有独立的编码引擎计数")),
            "缺少 Intel 引擎口径说明：{texts:?}"
        );
    }

    fn render_headless(state: &mut AppState, tx: &Sender<UiCommand>) -> Vec<String> {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1600.0, 1000.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(raw, |ui| render(state, ui, tx));
        let texts = collect_texts(&output);
        output.textures_delta.clear();
        texts
    }

    /// 收集本帧所有文本（断言下拉选项/WaterText/降级说明）。
    fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn history_is_bounded_and_ingests_each_sample_once() {
        let mut state = MonitorPageState::default();
        let first = sample(4, 12.5);
        state.ingest(&first);
        state.ingest(&first); // 同一时间戳只算一次
        assert_eq!(state.sample_count, 1);
        assert_eq!(state.cpu_total_history.len(), 1);
        assert_eq!(state.core_history.len(), 4);
        assert_eq!(state.mem_history.len(), 1);

        for index in 0..(MAX_HISTORY + 20) {
            let mut next = sample(4, index as f64);
            next.cpu.timestamp =
                std::time::Instant::now() + std::time::Duration::from_millis(index as u64 + 1);
            state.ingest(&next);
        }
        assert_eq!(state.cpu_total_history.len(), MAX_HISTORY);
        assert_eq!(state.core_history[0].len(), MAX_HISTORY);
        assert_eq!(state.mem_history.len(), MAX_HISTORY);
    }

    #[test]
    fn history_clamps_values_and_resizes_cores() {
        let mut state = MonitorPageState::default();
        state.ingest(&sample(2, 150.0));
        assert_eq!(state.cpu_total_history[0], 100.0);
        state.ingest(&sample(8, 10.0));
        assert_eq!(state.core_history.len(), 8);
        assert_eq!(state.core_history[2].len(), 1);
    }

    #[test]
    fn pause_freezes_displayed_sample_and_resume_follows_live_sample() {
        let first = sample(4, 10.0);
        let second = sample(4, 20.0);
        let mut page = MonitorPageState::default();
        assert_eq!(page.visible_sample(Some(&first)), Some(first.clone()));

        page.toggle_pause(Some(&first));
        assert!(page.paused);
        assert_eq!(
            page.visible_sample(Some(&second)),
            Some(first.clone()),
            "暂停后显示冻结样本，不跟随实时采样"
        );

        page.toggle_pause(Some(&second));
        assert!(!page.paused);
        assert!(page.paused_sample.is_none());
        assert_eq!(
            page.visible_sample(Some(&second)),
            Some(second),
            "恢复后跟随最新实时采样"
        );
        // 暂停期间不摄入历史（render 在暂停时跳过 ingest）。
        assert_eq!(page.sample_count, 0);
    }

    fn sibling_topology() -> CpuTopology {
        CpuTopology {
            physical_cores: vec![
                PhysicalCore {
                    order: 0,
                    logical_cores: vec![0, 2],
                },
                PhysicalCore {
                    order: 1,
                    logical_cores: vec![1, 3],
                },
            ],
            detected: true,
        }
    }

    fn sample_with_topology(cores: usize, topology: CpuTopology) -> SystemSample {
        let mut sample = sample(cores, 12.5);
        sample.cpu_topology = topology;
        sample
    }

    fn primary_button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn secondary_button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn render_page_frame(
        ctx: &egui::Context,
        state: &mut AppState,
        page: &mut MonitorPageState,
        tx: &Sender<UiCommand>,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1600.0, 1000.0),
            )),
            events,
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(raw, |ui| render_with_page(state, page, ui, tx));
        output.textures_delta.clear();
        output
    }

    /// 收集所有文本及其绘制位置（用于定位测试中的核心格）。
    fn collect_text_positions(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(text) => {
                    out.push((text.galley.text().to_owned(), text.pos));
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    fn monitor_state_for_test(topology: CpuTopology) -> AppState {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-monitor-core-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        state.sample = Some(sample_with_topology(4, topology));
        state
    }

    fn test_page_state() -> MonitorPageState {
        MonitorPageState {
            last_source_scan: Some(Instant::now()),
            ..MonitorPageState::default()
        }
    }

    #[test]
    fn affinity_toggle_normalizes_whole_physical_group_and_preserves_manual_text() {
        // 手动只选部分兄弟线程：解析/摘要不改写原字符串，显示“部分选中”。
        let manual = "0".to_owned();
        let topology = sibling_topology();
        assert_eq!(
            affinity_summary(&manual, &topology, 4),
            "亲和性：已选 1 逻辑核 / 1 物理核心（1 个部分选中）"
        );
        // 点击物理核心（组 0,2）：未全选（部分）→ 整组选中；再次点击 → 整组取消。
        assert_eq!(toggle_group_selection(&manual, &[0, 2]), "0,2");
        assert_eq!(toggle_group_selection("0,2", &[0, 2]), "");
        assert_eq!(
            toggle_group_selection("0,2", &[0, 2]),
            "",
            "全选组再次点击应取消整组而非保留"
        );
        // 其它已选条目（含手动文本中的越界序号）不被静默丢弃。
        assert_eq!(
            toggle_group_selection("0, 2, 99", &[0, 2]),
            "99",
            "点击整组取消只移除组内核心（0/2），其它手动条目（99）保留"
        );
        assert_eq!(set_group_selection("0, 2, 99", &[1, 3], true), "0,1,2,3,99");
        // 空 = 不限制；整组全选用“物理核心”口径统计。
        assert_eq!(
            affinity_summary("", &topology, 4),
            "亲和性：未限制（空 = 全部逻辑核）"
        );
        assert_eq!(
            affinity_summary("0,2", &topology, 4),
            "亲和性：已选 2 逻辑核 / 1 物理核心"
        );
        assert_eq!(
            affinity_summary("0,2,1,3", &topology, 4),
            "亲和性：已选 4 逻辑核 / 2 物理核心"
        );
        assert_eq!(
            affinity_summary("99", &topology, 4),
            "亲和性：已选 1 核（当前采样未包含）"
        );
        assert_eq!(
            affinity_summary("0,2", &CpuTopology::default(), 4),
            "亲和性：已选 2 逻辑核（无物理核心拓扑）"
        );
    }

    #[test]
    fn core_grid_orders_smt_siblings_adjacent_and_degrades_without_topology() {
        let topology = sibling_topology();
        let sample = sample_with_topology(4, topology);
        let cells = core_cells_for_grid(&sample, 0, 4);
        assert_eq!(
            cells.iter().map(|cell| cell.core_index).collect::<Vec<_>>(),
            vec![0, 2, 1, 3],
            "同一物理核心的线程应相邻显示（按物理核心顺序）"
        );
        assert_eq!(cells[0].logical_cores, vec![0, 2]);
        assert_eq!(cells[1].logical_cores, vec![0, 2]);
        assert_eq!(cells[2].logical_cores, vec![1, 3]);
        assert_eq!(cells[0].physical_order, Some(0));
        assert_eq!(cells[3].physical_order, Some(1));

        // 仅显示部分核心（CPU 组筛选）：保留完整兄弟组供整组联动。
        let subset = core_cells_for_grid(&sample, 1, 2);
        assert_eq!(
            subset
                .iter()
                .map(|cell| cell.core_index)
                .collect::<Vec<_>>(),
            vec![2, 1]
        );
        assert_eq!(subset[0].logical_cores, vec![0, 2]);

        // 无拓扑：降级为逻辑核心独立组、保持原顺序。
        let fallback_sample = sample_with_topology(4, CpuTopology::default());
        let fallback = core_cells_for_grid(&fallback_sample, 0, 4);
        assert_eq!(
            fallback
                .iter()
                .map(|cell| cell.core_index)
                .collect::<Vec<_>>(),
            vec![0, 1, 2, 3]
        );
        assert!(fallback.iter().all(
            |cell| cell.logical_cores == vec![cell.core_index] && cell.physical_order.is_none()
        ));

        // 拓扑未覆盖的核心按逻辑序号追加为单核组。
        let partial_sample = sample_with_topology(
            4,
            CpuTopology {
                physical_cores: vec![PhysicalCore {
                    order: 0,
                    logical_cores: vec![0, 2],
                }],
                detected: true,
            },
        );
        let partial = core_cells_for_grid(&partial_sample, 0, 4);
        assert_eq!(
            partial
                .iter()
                .map(|cell| cell.core_index)
                .collect::<Vec<_>>(),
            vec![0, 2, 1, 3]
        );
        assert_eq!(partial[2].logical_cores, vec![1]);
        assert_eq!(partial[2].physical_order, None);
    }

    #[test]
    fn core_click_writes_whole_physical_group_to_unique_affinity_and_saves() {
        let mut state = monitor_state_for_test(sibling_topology());
        let mut page = test_page_state();
        let (tx, rx) = crate::events::ui_command_channel();
        let ctx = egui::Context::default();
        let first = render_page_frame(&ctx, &mut state, &mut page, &tx, Vec::new());
        let text_positions = collect_text_positions(&first);
        let cpu0 = text_positions
            .iter()
            .find(|(text, _)| text == "CPU 0")
            .map(|(_, pos)| *pos)
            .expect("应绘制 CPU 0 核心格");
        let click = cpu0 + egui::vec2(30.0, 30.0);
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![egui::Event::PointerMoved(click)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![primary_button(click, true)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![primary_button(click, false)],
        );
        let _ = render_page_frame(&ctx, &mut state, &mut page, &tx, Vec::new());

        assert_eq!(
            state.settings.queue.processor_affinity, "0,2",
            "点击任一 SMT 线程应写回整个物理核心组"
        );
        let mut saved = 0;
        while let Ok(command) = rx.try_recv() {
            if matches!(command, UiCommand::SaveSettings) {
                saved += 1;
            }
        }
        assert_eq!(saved, 1, "一次点击应触发一次保存");

        // 右键清空：写回空串（不限制）并保存。
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![secondary_button(click, true)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![secondary_button(click, false)],
        );
        let _ = render_page_frame(&ctx, &mut state, &mut page, &tx, Vec::new());
        assert_eq!(state.settings.queue.processor_affinity, "");
        let mut cleared_saves = 0;
        while let Ok(command) = rx.try_recv() {
            if matches!(command, UiCommand::SaveSettings) {
                cleared_saves += 1;
            }
        }
        assert_eq!(cleared_saves, 1, "右键清空后应保存一次");
    }

    #[test]
    fn core_drag_applies_start_state_and_saves_once_on_release() {
        let mut state = monitor_state_for_test(sibling_topology());
        let mut page = test_page_state();
        let (tx, rx) = crate::events::ui_command_channel();
        let ctx = egui::Context::default();
        let first = render_page_frame(&ctx, &mut state, &mut page, &tx, Vec::new());
        let text_positions = collect_text_positions(&first);
        let text_pos = |label: &str| {
            text_positions
                .iter()
                .find(|(text, _)| text == label)
                .map(|(_, pos)| *pos)
                .unwrap_or_else(|| panic!("应绘制核心格 {label}"))
        };
        let start = text_pos("CPU 0") + egui::vec2(30.0, 30.0);
        let end = text_pos("CPU 1") + egui::vec2(30.0, 30.0);
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![egui::Event::PointerMoved(start)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![primary_button(start, true)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![egui::Event::PointerMoved(end)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![primary_button(end, false)],
        );
        let _ = render_page_frame(&ctx, &mut state, &mut page, &tx, Vec::new());

        assert_eq!(
            state.settings.queue.processor_affinity, "0,1,2,3",
            "从空选择开始拖动应按起始状态选中经过的物理核心组"
        );
        let mut drag_saves = 0;
        while let Ok(command) = rx.try_recv() {
            if matches!(command, UiCommand::SaveSettings) {
                drag_saves += 1;
            }
        }
        assert_eq!(drag_saves, 1, "拖动过程只在松手后保存一次");

        // 从全选状态开始拖动：起始组已全选 → 拖动应连续取消经过的物理核心组。
        let fresh_texts = collect_text_positions(&render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            Vec::new(),
        ));
        let start = fresh_texts
            .iter()
            .find(|(text, _)| text == "CPU 0")
            .map(|(_, pos)| *pos + egui::vec2(30.0, 30.0))
            .expect("应绘制 CPU 0 核心格");
        let end = fresh_texts
            .iter()
            .find(|(text, _)| text == "CPU 1")
            .map(|(_, pos)| *pos + egui::vec2(30.0, 30.0))
            .expect("应绘制 CPU 1 核心格");
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![egui::Event::PointerMoved(start)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![primary_button(start, true)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![egui::Event::PointerMoved(end)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![primary_button(end, false)],
        );
        let _ = render_page_frame(&ctx, &mut state, &mut page, &tx, Vec::new());
        assert_eq!(
            state.settings.queue.processor_affinity, "",
            "从全选组起始拖动应连续取消整组"
        );
    }

    #[test]
    fn core_keyboard_navigates_and_toggles_physical_groups() {
        let mut state = monitor_state_for_test(sibling_topology());
        state.settings.queue.processor_affinity = "0,2".to_owned();
        let mut page = test_page_state();
        let (tx, _rx) = crate::events::ui_command_channel();
        let ctx = egui::Context::default();
        let first = render_page_frame(&ctx, &mut state, &mut page, &tx, Vec::new());
        let cpu0 = collect_text_positions(&first)
            .iter()
            .find(|(text, _)| text == "CPU 0")
            .map(|(_, pos)| *pos + egui::vec2(30.0, 30.0))
            .expect("应绘制 CPU 0 核心格");
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![egui::Event::PointerMoved(cpu0)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![primary_button(cpu0, true)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![primary_button(cpu0, false)],
        );
        let _ = render_page_frame(&ctx, &mut state, &mut page, &tx, Vec::new());
        // 点击已全选的物理核心组 → 取消整组；同时核心格获得键盘焦点。
        assert_eq!(state.settings.queue.processor_affinity, "");

        let key = |code: egui::Key| egui::Event::Key {
            key: code,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        // 空格：切换聚焦核心所属物理核心组（选中 {0,2}）。
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![key(egui::Key::Space)],
        );
        assert_eq!(state.settings.queue.processor_affinity, "0,2");
        // 方向键右移两次：CPU 0 → CPU 2（同组）→ CPU 1（另一物理核心组）。
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![key(egui::Key::ArrowRight)],
        );
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![key(egui::Key::ArrowRight)],
        );
        // 空格：切换聚焦的 CPU 1 所属物理核心组 {1,3}。
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![key(egui::Key::Space)],
        );
        assert_eq!(
            state.settings.queue.processor_affinity, "0,1,2,3",
            "方向键应移动焦点，空格切换对应物理核心组"
        );
        // Delete：清空全部（不限制）。
        let _ = render_page_frame(
            &ctx,
            &mut state,
            &mut page,
            &tx,
            vec![key(egui::Key::Delete)],
        );
        assert_eq!(state.settings.queue.processor_affinity, "");
    }

    #[test]
    fn monitor_cpu_card_renders_selection_hint_and_partial_affinity_summary() {
        let mut state = monitor_state_for_test(sibling_topology());
        state.settings.queue.processor_affinity = "0".to_owned();
        let mut page = test_page_state();
        let (tx, rx) = crate::events::ui_command_channel();
        let ctx = egui::Context::default();
        let output = render_page_frame(&ctx, &mut state, &mut page, &tx, Vec::new());
        let texts = collect_texts(&output);
        assert!(
            texts
                .iter()
                .any(|text| text.contains("亲和性：已选 1 逻辑核 / 1 物理核心（1 个部分选中）")),
            "应显示部分选中摘要：{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("点击或拖动核心格按物理核心选择")),
            "应显示核心选择说明：{texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("仅对新任务生效")),
            "应保留仅对新任务生效说明：{texts:?}"
        );
        assert_eq!(
            state.settings.queue.processor_affinity, "0",
            "仅渲染读取手动部分选中文本，不得静默改写成整组"
        );
        assert!(rx.try_recv().is_err(), "渲染不得触发保存");
    }

    #[test]
    fn bytes_and_colors_are_human_readable() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(16 * 1024 * 1024 * 1024), "16.0 GiB");
        let theme = theme::Theme::dark();
        assert_eq!(usage_color(&theme, 10.0), theme.success);
        assert_eq!(usage_color(&theme, 60.0), theme.warning);
        assert_eq!(usage_color(&theme, 95.0), theme.error);
    }

    #[test]
    fn memory_point_splits_used_cached_free() {
        let mem = MemSnapshot {
            total_bytes: 1000,
            free_bytes: 100,
            cached_bytes: 300,
            sreclaimable_bytes: 100,
            buffers_bytes: 50,
            ..MemSnapshot::default()
        };
        let point = MemPoint::from_snapshot(&mem);
        assert_eq!(point.total, 1000.0);
        assert_eq!(point.free, 100.0);
        assert_eq!(point.cached, 400.0);
        assert_eq!(point.buffers, 50.0);
        assert!((point.used - 450.0).abs() < 1e-9);
    }

    #[test]
    fn gpu_summary_degrades() {
        assert_eq!(gpu_summary(&GpuSnapshot::Unavailable), "GPU 不可用");
        let summary = gpu_summary(&GpuSnapshot::Nvidia {
            name: "NVIDIA GeForce RTX 3060".to_string(),
            utilization_percent: 35.0,
            memory_used_bytes: 1024,
            memory_total_bytes: 2048,
            temperature_c: Some(55.0),
            power_watts: None,
        });
        assert!(summary.contains("35%"));
        assert!(summary.contains("55°C"));

        let intel = gpu_summary(&GpuSnapshot::Intel {
            name: "Meteor Lake-P [Intel Arc Graphics]".to_string(),
            utilization_percent: 42.0,
            memory_shared_bytes: 1024,
            memory_dedicated_bytes: 0,
            temperature_c: None,
            power_watts: None,
        });
        assert!(intel.contains("Meteor Lake-P"), "{intel}");
        assert!(intel.contains("42%"));
        assert!(!intel.contains("°C"));
    }

    #[test]
    fn monitor_breakpoint_switches_to_two_columns_at_900() {
        // 125% 档：1600 点 / 1.25 = 1280 点宽，扣一级侧栏 200 与页面 padding 20 后约 1050 → 仍两栏。
        assert!(!monitor_two_columns(899.0));
        assert!(!monitor_two_columns(800.0));
        assert!(monitor_two_columns(900.0));
        assert!(monitor_two_columns(1050.0));
        assert!(monitor_two_columns(1400.0));
        assert_eq!(MONITOR_TWO_COLUMN_MIN_WIDTH, 900.0);
    }

    #[test]
    fn light_gauge_track_differs_from_progress_track_and_page() {
        let light = theme::Theme::light();
        assert_ne!(light.gauge_track, light.progress_track);
        assert_ne!(light.gauge_track, light.chart_bg);
        // 白底上可见（实测 progress_track #ECF3FA 仅 1.12:1）。
        assert!(light.gauge_track.r() < 230);
        assert!(light.gauge_track.g() < 235);
        assert!(light.gauge_track.b() < 245);
        let dark = theme::Theme::dark();
        assert_eq!(dark.gauge_track, dark.chart_grid);
    }
}
