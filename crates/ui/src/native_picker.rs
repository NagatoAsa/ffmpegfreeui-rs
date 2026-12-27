//! 系统原生文件/文件夹选择器（rfd）。
//!
//! - Linux：使用 XDG Desktop Portal（KDE 下为 Dolphin 风格的 KDE 文件选择器，GNOME 下为
//!   GNOME Files 风格），无需应用自绘对话框；
//! - Windows / macOS：使用各自系统原生对话框（资源管理器 / Finder）；
//! - 对话框在后台线程中阻塞等待，UI 线程通过 `poll` 非阻塞取结果，避免卡死界面。
//!
//! 选择器策略：
//! - 桌面默认使用系统原生选择器（rfd）；
//! - 无头/容器（Docker/Podman 等）/显式内部模式强制使用应用内置文件选择器，
//!   不调用 rfd/XDG Portal；判定见 [`picker_backend`] / [`PickerPolicyEnv`]；
//! - 页面直调 rfd 的同步入口（[`pick_file`]/[`pick_files`]/[`pick_folder`]/[`save_file`]）
//!   在强制内部模式下直接返回 `None`，调用方改用 `file_picker::FilePicker`。
//!
//! 环境变量：
//! - `FFMPEGFREEUI_RS_PICKER=auto|native|internal`（默认 `auto`）：显式覆盖选择器策略；
//! - `FFMPEGFREEUI_RS_INTERNAL_PICKER=1`：兼容旧开关，等价 `internal`（强制使用应用内置选择器）；
//! - `FFMPEGFREEUI_RS_NATIVE_PICKER_DEMO=1`：启动后自动打开一次系统选择器（截图/验收用）。

#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::path::PathBuf;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc;
use std::sync::mpsc::{Receiver, TryRecvError};

use eframe::egui;

#[cfg(not(target_arch = "wasm32"))]
use crate::file_picker::{FilePicker, FilePickerAction, FilePickerMode};
#[cfg(not(target_arch = "wasm32"))]
use crate::theme;

/// 文件选择器后端策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerBackend {
    /// 桌面默认：系统原生选择器（rfd / XDG Portal / 系统对话框）。
    System,
    /// 强制自研选择器：不调用 rfd/Portal（无头、容器、显式 `internal`）。
    Internal,
}

/// 策略判定输入（纯数据，便于无环境变量并行测试）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PickerPolicyEnv {
    /// `FFMPEGFREEUI_RS_PICKER` 原始值（`auto`/`native`/`internal`；空/未知视为 auto）。
    pub picker_mode: Option<String>,
    /// 旧开关 `FFMPEGFREEUI_RS_INTERNAL_PICKER` 是否设置。
    pub legacy_internal_picker: bool,
    /// 是否使用 `DISPLAY`/`WAYLAND_DISPLAY` 的 Unix 平台（Linux/BSD 等；不含 macOS 的 Cocoa）。
    pub is_unix: bool,
    /// `DISPLAY` 是否非空。
    pub has_display: bool,
    /// `WAYLAND_DISPLAY` 是否非空。
    pub has_wayland_display: bool,
    /// 是否检测到容器环境（`/.dockerenv`、`/run/.containerenv`、`container` 等）。
    pub in_container: bool,
    /// 会话 DBus 是否可用（仅 Unix 原生平台读取）。
    pub has_dbus_session: bool,
    /// 浏览器构建（wasm32）：没有本机文件系统/进程环境/系统对话框，选择器恒不可用。
    pub browser: bool,
}

impl PickerPolicyEnv {
    /// 浏览器构建的策略输入：系统选择器恒不可用（不读环境/本机文件系统）。
    #[must_use]
    pub fn browser() -> Self {
        Self {
            browser: true,
            ..Self::default()
        }
    }

    /// 从当前进程环境与文件系统读取策略判定输入。
    ///
    /// 浏览器端没有进程环境/本机文件系统：返回 [`PickerPolicyEnv::browser`]（系统选择器
    /// 恒不可用，不探测 `/.dockerenv`、DISPLAY、DBus 等）。
    #[must_use]
    pub fn from_process() -> Self {
        #[cfg(target_arch = "wasm32")]
        {
            Self::browser()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self {
                picker_mode: std::env::var("FFMPEGFREEUI_RS_PICKER").ok(),
                legacy_internal_picker: std::env::var_os("FFMPEGFREEUI_RS_INTERNAL_PICKER")
                    .is_some(),
                is_unix: cfg!(all(unix, not(target_os = "macos"))),
                has_display: std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty()),
                has_wayland_display: std::env::var_os("WAYLAND_DISPLAY")
                    .is_some_and(|value| !value.is_empty()),
                in_container: detect_container_environment(),
                has_dbus_session: std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
                    .is_some_and(|value| !value.is_empty()),
                browser: false,
            }
        }
    }
}

/// 从显式模式字符串解析策略：`native/system/desktop/rfd` → System，
/// `internal/builtin/file_picker/self/custom` → Internal，其余返回 `None`（走自动判定）。
fn explicit_picker_backend(mode: Option<&str>) -> Option<PickerBackend> {
    let mode = mode?.trim().to_ascii_lowercase();
    match mode.as_str() {
        "native" | "system" | "desktop" | "rfd" => Some(PickerBackend::System),
        "internal" | "builtin" | "file_picker" | "self" | "custom" => Some(PickerBackend::Internal),
        _ => None,
    }
}

/// 由判定输入解析选择器后端（纯函数）：
/// 0. 浏览器构建（`env.browser`）→ Internal（恒不可用，不读环境/本机 FS）；
/// 1. 显式 `FFMPEGFREEUI_RS_PICKER=native|internal` 优先；
/// 2. 旧开关 `FFMPEGFREEUI_RS_INTERNAL_PICKER` → Internal；
/// 3. 容器环境 → Internal；
/// 4. Unix 且 `DISPLAY`/`WAYLAND_DISPLAY` 都为空（无头）→ Internal；
/// 5. 其余（桌面默认）→ System。
#[must_use]
pub fn resolve_picker_backend(env: &PickerPolicyEnv) -> PickerBackend {
    if env.browser {
        return PickerBackend::Internal;
    }
    if let Some(backend) = explicit_picker_backend(env.picker_mode.as_deref()) {
        return backend;
    }
    if env.legacy_internal_picker || env.in_container {
        return PickerBackend::Internal;
    }
    if env.is_unix && !env.has_display && !env.has_wayland_display {
        return PickerBackend::Internal;
    }
    PickerBackend::System
}

/// 当前进程应使用的选择器后端。
///
/// 浏览器端 `from_process()` 返回 `browser=true`，因此恒为 [`PickerBackend::Internal`]
/// （不可用）；原生行为不变。
#[must_use]
pub fn picker_backend() -> PickerBackend {
    resolve_picker_backend(&PickerPolicyEnv::from_process())
}

/// 当前是否强制使用自研文件选择器（不调用 rfd/Portal）。
#[must_use]
pub fn forced_internal_picker() -> bool {
    picker_backend() == PickerBackend::Internal
}

/// 容器环境探测（只读文件系统/环境）；浏览器端恒为 false（不探测本机）。
#[cfg(not(target_arch = "wasm32"))]
fn detect_container_environment() -> bool {
    if Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists() {
        return true;
    }
    ["container", "DOCKER_CONTAINER"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

/// 桌面系统选择单个文件；强制自研模式下直接返回 `None`（不调用 rfd）。
#[must_use]
pub fn pick_file(title: &str, filters: &[(&str, &[&str])]) -> Option<PathBuf> {
    pick_file_with_backend(picker_backend(), title, filters)
}

fn pick_file_with_backend(
    backend: PickerBackend,
    title: &str,
    filters: &[(&str, &[&str])],
) -> Option<PathBuf> {
    if backend == PickerBackend::Internal {
        return None;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut dialog = rfd::FileDialog::new().set_title(title);
        for (name, extensions) in filters {
            dialog = dialog.add_filter(*name, extensions);
        }
        dialog.pick_file()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (title, filters);
        None
    }
}

/// 桌面系统选择多个文件；强制自研模式下直接返回 `None`。
#[must_use]
pub fn pick_files(title: &str, filters: &[(&str, &[&str])]) -> Option<Vec<PathBuf>> {
    pick_files_with_backend(picker_backend(), title, filters)
}

fn pick_files_with_backend(
    backend: PickerBackend,
    title: &str,
    filters: &[(&str, &[&str])],
) -> Option<Vec<PathBuf>> {
    if backend == PickerBackend::Internal {
        return None;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut dialog = rfd::FileDialog::new().set_title(title);
        for (name, extensions) in filters {
            dialog = dialog.add_filter(*name, extensions);
        }
        dialog.pick_files()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (title, filters);
        None
    }
}

/// 桌面系统选择文件夹；强制自研模式下直接返回 `None`。
#[must_use]
pub fn pick_folder(title: &str) -> Option<PathBuf> {
    pick_folder_with_backend(picker_backend(), title)
}

fn pick_folder_with_backend(backend: PickerBackend, title: &str) -> Option<PathBuf> {
    if backend == PickerBackend::Internal {
        return None;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        rfd::FileDialog::new().set_title(title).pick_folder()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = title;
        None
    }
}

/// 桌面系统保存文件；强制自研模式下直接返回 `None`。
#[must_use]
pub fn save_file(title: &str, filters: &[(&str, &[&str])], default_name: &str) -> Option<PathBuf> {
    save_file_with_backend(picker_backend(), title, filters, default_name)
}

fn save_file_with_backend(
    backend: PickerBackend,
    title: &str,
    filters: &[(&str, &[&str])],
    default_name: &str,
) -> Option<PathBuf> {
    if backend == PickerBackend::Internal {
        return None;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut dialog = rfd::FileDialog::new()
            .set_title(title)
            .set_file_name(default_name);
        for (name, extensions) in filters {
            dialog = dialog.add_filter(*name, extensions);
        }
        dialog.save_file()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (title, filters, default_name);
        None
    }
}

/// 统一选择器请求类型（桌面走系统 rfd；无头/容器或系统对话框不可用时回退自研 picker）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FallbackPickKind {
    /// 选择单个文件。
    File,
    /// 选择多个文件。
    Files,
    /// 选择文件夹。
    Folder,
    /// 保存文件（自研回退支持文件名输入）。
    Save,
}

/// Linux/BSD 上系统对话框（rfd xdg-portal）是否具备基本可用环境：需要会话 DBus；
/// Windows/macOS 不依赖 DBUS/DISPLAY 环境变量。
fn system_dialog_environment_available(is_unix: bool, has_dbus_session: bool) -> bool {
    !is_unix || has_dbus_session
}

/// 浏览器/错误环境的显式不可用错误（`None` = 非浏览器环境，按原策略继续）。
///
/// 浏览器端没有系统原生选择器：不创建线程、不调用 rfd/Portal、不读环境。
#[must_use]
pub fn picker_unavailable_error(env: &PickerPolicyEnv) -> Option<String> {
    env.browser.then(|| "无法打开系统文件选择器".to_owned())
}

/// 指定策略输入下系统对话框是否可用（纯函数；`browser=true` 恒不可用）。
///
/// 策略为 System 且环境满足时可用；显式 `FFMPEGFREEUI_RS_PICKER=native` 强制尝试系统
/// 对话框，不受 DBus 环境检查限制。
#[must_use]
pub fn system_picker_available_for(env: &PickerPolicyEnv) -> bool {
    if env.browser {
        return false;
    }
    if resolve_picker_backend(env) != PickerBackend::System {
        return false;
    }
    if explicit_picker_backend(env.picker_mode.as_deref()) == Some(PickerBackend::System) {
        return true;
    }
    system_dialog_environment_available(env.is_unix, env.has_dbus_session)
}

/// 当前系统对话框是否可用；浏览器端（`from_process()` 为 browser 策略）恒为 `false`。
#[must_use]
pub fn system_picker_available() -> bool {
    system_picker_available_for(&PickerPolicyEnv::from_process())
}

/// egui 临时数据存储包装（`remove_temp` 需要 `Default`；`FilePicker` 本身不实现 Default）。
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Default)]
struct PendingFallbackPicker(Option<FilePicker>);

#[cfg(not(target_arch = "wasm32"))]
fn pending_picker_id(key: egui::Id) -> egui::Id {
    egui::Id::unique(("ffmpegfreeui-rs-pending-fallback-picker", key))
}

/// 统一文件选择入口（桌面默认系统 rfd；无头/容器或系统对话框不可用时回退内置 picker）。
///
/// - 调用方**每帧**调用本函数并传入本帧是否触发（按钮/下拉被点击）；
/// - 系统可用时同步调用 rfd，返回本次选择结果；
/// - 回退时把 [`FilePicker`] 存入 egui 临时数据，后续帧在这里渲染并返回确认结果；
/// - 返回 `Some(路径列表)` 表示用户确认（或桌面对话框返回路径），`None` 表示取消/未完成。
///
/// 浏览器端恒不可用：不创建线程、不调用 rfd/Portal、不打开内置 picker、不读本机目录，直接
/// 返回 `None`；页面应改用 `FileSource`/服务端文件 API。
#[allow(clippy::too_many_arguments)]
pub fn pick_paths(
    ctx: &egui::Context,
    key: egui::Id,
    kind: FallbackPickKind,
    title: &str,
    filters: &[(&str, &[&str])],
    start_dir: Option<PathBuf>,
    default_name: Option<&str>,
    triggered: bool,
) -> Option<Vec<PathBuf>> {
    pick_paths_with_env(
        ctx,
        key,
        kind,
        title,
        filters,
        start_dir,
        default_name,
        triggered,
        &PickerPolicyEnv::from_process(),
    )
}

#[allow(clippy::too_many_arguments)]
fn pick_paths_with_env(
    ctx: &egui::Context,
    key: egui::Id,
    kind: FallbackPickKind,
    title: &str,
    filters: &[(&str, &[&str])],
    start_dir: Option<PathBuf>,
    default_name: Option<&str>,
    triggered: bool,
    env: &PickerPolicyEnv,
) -> Option<Vec<PathBuf>> {
    // 浏览器（或注入的 browser 策略）：不创建线程、不调用 rfd/Portal、不打开内置 picker、
    // 不读本机目录，直接返回 None；页面应改用 FileSource/服务端文件 API。
    if env.browser {
        return None;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        pick_paths_inner(
            ctx,
            key,
            kind,
            title,
            filters,
            start_dir,
            default_name,
            triggered,
            system_picker_available_for(env),
        )
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (
            ctx,
            key,
            kind,
            title,
            filters,
            start_dir,
            default_name,
            triggered,
            env,
        );
        None
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(clippy::too_many_arguments)]
fn pick_paths_inner(
    ctx: &egui::Context,
    key: egui::Id,
    kind: FallbackPickKind,
    title: &str,
    filters: &[(&str, &[&str])],
    start_dir: Option<PathBuf>,
    default_name: Option<&str>,
    triggered: bool,
    system_available: bool,
) -> Option<Vec<PathBuf>> {
    let id = pending_picker_id(key);
    let pending = ctx.data_mut(|data| {
        data.remove_temp::<PendingFallbackPicker>(id)
            .and_then(|mut wrapper| wrapper.0.take())
    });
    if let Some(mut picker) = pending {
        let theme = theme::current(ctx);
        match picker.show(ctx, &theme) {
            FilePickerAction::Open => {
                ctx.data_mut(|data| {
                    data.insert_temp(id, PendingFallbackPicker(Some(picker)));
                });
            }
            FilePickerAction::Cancelled => {}
            FilePickerAction::Confirmed(outcome) => return Some(outcome.paths),
        }
        return None;
    }
    if !triggered {
        return None;
    }
    if system_available {
        return system_pick(kind, title, filters, start_dir.as_deref(), default_name);
    }
    let start_dir = start_dir
        .filter(|path| path.is_dir())
        .unwrap_or_else(FilePicker::default_start_dir);
    let picker = match kind {
        FallbackPickKind::File | FallbackPickKind::Files => {
            FilePicker::new(FilePickerMode::OpenFiles, start_dir)
        }
        FallbackPickKind::Folder => FilePicker::new(FilePickerMode::OpenFolder, start_dir),
        FallbackPickKind::Save => FilePicker::new_save(start_dir, default_name.unwrap_or("")),
    };
    ctx.data_mut(|data| {
        data.insert_temp(id, PendingFallbackPicker(Some(picker)));
    });
    None
}

/// 某个 key 是否存在尚未确认/取消的内置回退选择器；浏览器端恒为 false。
#[must_use]
pub fn has_pending_picker(ctx: &egui::Context, key: egui::Id) -> bool {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (ctx, key);
        false
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        ctx.data(|data| {
            data.get_temp::<PendingFallbackPicker>(pending_picker_id(key))
                .is_some_and(|wrapper| wrapper.0.is_some())
        })
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn system_pick(
    kind: FallbackPickKind,
    title: &str,
    filters: &[(&str, &[&str])],
    start_dir: Option<&Path>,
    default_name: Option<&str>,
) -> Option<Vec<PathBuf>> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(dir) = start_dir {
        dialog = dialog.set_directory(dir);
    }
    if let Some(name) = default_name {
        dialog = dialog.set_file_name(name);
    }
    for (name, extensions) in filters {
        dialog = dialog.add_filter(*name, extensions);
    }
    match kind {
        FallbackPickKind::File => dialog.pick_file().map(|path| vec![path]),
        FallbackPickKind::Files => dialog.pick_files(),
        FallbackPickKind::Folder => dialog.pick_folder().map(|path| vec![path]),
        FallbackPickKind::Save => dialog.save_file().map(|path| vec![path]),
    }
}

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
    ///
    /// 强制自研模式（无头/容器/显式 internal）下**不会**创建线程或调用 rfd，直接返回中文错误；
    /// 调用方应改用内置 [`crate::file_picker::FilePicker`]。
    pub fn open(mode: NativePickMode, start_dir: Option<PathBuf>) -> Result<Self, String> {
        Self::open_with_env(mode, start_dir, &PickerPolicyEnv::from_process())
    }

    /// 按策略输入打开：浏览器策略直接返回明确中文错误（不创建线程/不调用 rfd）。
    fn open_with_env(
        mode: NativePickMode,
        start_dir: Option<PathBuf>,
        env: &PickerPolicyEnv,
    ) -> Result<Self, String> {
        if let Some(error) = picker_unavailable_error(env) {
            return Err(error);
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            Self::open_with_backend(mode, start_dir, resolve_picker_backend(env))
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (mode, start_dir, env);
            Err("无法打开系统文件选择器".to_owned())
        }
    }

    /// 按指定后端打开（测试注入用；生产走 [`Self::open`]）。
    #[cfg(not(target_arch = "wasm32"))]
    fn open_with_backend(
        mode: NativePickMode,
        start_dir: Option<PathBuf>,
        backend: PickerBackend,
    ) -> Result<Self, String> {
        if backend == PickerBackend::Internal {
            return Err(
                "当前为无头/容器或已强制内置文件选择器模式：系统文件选择器不可用，请改用内置选择器"
                    .to_owned(),
            );
        }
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
#[cfg(not(target_arch = "wasm32"))]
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
        // 指定 System 后端（不依赖当前进程 DISPLAY/容器环境）：只验证创建线程不 panic。
        let result = NativePicker::open_with_backend(
            NativePickMode::Files,
            Some(PathBuf::from("/不存在")),
            PickerBackend::System,
        );
        assert!(result.is_ok(), "创建选择器线程失败：{result:?}");
        // 强制内部模式：不创建线程、不调用 rfd，直接返回中文错误。
        let result =
            NativePicker::open_with_backend(NativePickMode::Files, None, PickerBackend::Internal);
        let error = result.expect_err("强制内部模式应拒绝系统选择器");
        assert!(error.contains("内置文件选择器"), "{error}");
    }

    #[test]
    fn native_picker_unavailable_on_wasm() {
        // 浏览器策略：系统选择器/内置回退/线程/rfd 全部不可用，且错误明确中文。
        let browser = PickerPolicyEnv::browser();
        assert!(browser.browser);
        assert_eq!(resolve_picker_backend(&browser), PickerBackend::Internal);
        assert!(!system_picker_available_for(&browser));
        let forced = PickerPolicyEnv {
            picker_mode: Some("native".to_owned()),
            is_unix: true,
            has_display: true,
            in_container: true,
            ..browser.clone()
        };
        assert_eq!(
            resolve_picker_backend(&forced),
            PickerBackend::Internal,
            "浏览器策略优先于 native 显式覆盖"
        );
        assert_eq!(
            picker_unavailable_error(&browser).as_deref(),
            Some("无法打开系统文件选择器")
        );
        let error = NativePicker::open_with_env(NativePickMode::Files, None, &browser)
            .expect_err("browser 策略必须拒绝系统文件选择器");
        assert_eq!(error, "无法打开系统文件选择器");
        let ctx = egui::Context::default();
        let key = egui::Id::unique("browser-picker-none");
        let picked = pick_paths_with_env(
            &ctx,
            key,
            FallbackPickKind::Files,
            "打开",
            &[],
            None,
            None,
            true,
            &browser,
        );
        assert!(
            picked.is_none(),
            "浏览器策略下 pick_paths 必须立即返回 None（不打开任何 picker）"
        );
        assert!(!has_pending_picker(&ctx, key));
    }

    #[test]
    fn system_picker_availability_uses_policy_env_and_dbuss() {
        let mut env = PickerPolicyEnv {
            is_unix: true,
            has_display: true,
            ..PickerPolicyEnv::default()
        };
        assert!(
            !system_picker_available_for(&env),
            "Unix 有 DISPLAY 无 DBus 不可用"
        );
        env.has_dbus_session = true;
        assert!(system_picker_available_for(&env));
        let explicit = PickerPolicyEnv {
            picker_mode: Some("native".to_owned()),
            is_unix: true,
            ..PickerPolicyEnv::default()
        };
        assert!(
            system_picker_available_for(&explicit),
            "显式 native 强制尝试系统对话框（不受 DBus 检查限制）"
        );
        let browser = PickerPolicyEnv::browser();
        assert!(!system_picker_available_for(&browser));
    }

    #[test]
    fn system_dialog_requires_dbus_on_unix_only() {
        assert!(system_dialog_environment_available(true, true));
        assert!(!system_dialog_environment_available(true, false));
        assert!(system_dialog_environment_available(false, false));
        assert!(system_dialog_environment_available(false, true));
    }

    #[test]
    fn picker_policy_desktop_default_is_system() {
        let env = PickerPolicyEnv {
            is_unix: true,
            has_display: true,
            ..PickerPolicyEnv::default()
        };
        assert_eq!(resolve_picker_backend(&env), PickerBackend::System);
        let env = PickerPolicyEnv {
            is_unix: true,
            has_wayland_display: true,
            ..PickerPolicyEnv::default()
        };
        assert_eq!(resolve_picker_backend(&env), PickerBackend::System);
        // Windows/macOS（is_unix=false：不使用 DISPLAY/WAYLAND_DISPLAY）不因没有 DISPLAY 被误判为无头。
        let env = PickerPolicyEnv::default();
        assert_eq!(resolve_picker_backend(&env), PickerBackend::System);
    }

    #[test]
    fn picker_policy_forces_internal_for_container_or_headless() {
        let container = PickerPolicyEnv {
            is_unix: true,
            has_display: true,
            in_container: true,
            ..PickerPolicyEnv::default()
        };
        assert_eq!(resolve_picker_backend(&container), PickerBackend::Internal);
        let headless = PickerPolicyEnv {
            is_unix: true,
            ..PickerPolicyEnv::default()
        };
        assert_eq!(resolve_picker_backend(&headless), PickerBackend::Internal);
        let legacy = PickerPolicyEnv {
            is_unix: true,
            has_display: true,
            legacy_internal_picker: true,
            ..PickerPolicyEnv::default()
        };
        assert_eq!(resolve_picker_backend(&legacy), PickerBackend::Internal);
    }

    #[test]
    fn picker_policy_explicit_mode_overrides_auto_detection() {
        let container = PickerPolicyEnv {
            is_unix: true,
            in_container: true,
            ..PickerPolicyEnv::default()
        };
        let native = PickerPolicyEnv {
            picker_mode: Some(" native ".to_owned()),
            ..container.clone()
        };
        assert_eq!(resolve_picker_backend(&native), PickerBackend::System);
        let headless = PickerPolicyEnv {
            picker_mode: Some("INTERNAL".to_owned()),
            is_unix: true,
            has_display: true,
            ..PickerPolicyEnv::default()
        };
        assert_eq!(resolve_picker_backend(&headless), PickerBackend::Internal);
        let auto = PickerPolicyEnv {
            picker_mode: Some("auto".to_owned()),
            is_unix: true,
            has_display: true,
            ..PickerPolicyEnv::default()
        };
        assert_eq!(resolve_picker_backend(&auto), PickerBackend::System);
        let unknown = PickerPolicyEnv {
            picker_mode: Some("bogus".to_owned()),
            ..container
        };
        assert_eq!(resolve_picker_backend(&unknown), PickerBackend::Internal);
    }

    #[test]
    fn shared_native_entries_return_none_when_internal_is_forced() {
        // 通过后端注入验证强制内部模式下共享入口绝不调用 rfd（不改进程环境，避免并行竞态）。
        let filters: &[(&str, &[&str])] = &[("媒体文件", &["mp4", "mkv"])];
        assert!(pick_file_with_backend(PickerBackend::Internal, "打开", filters).is_none());
        assert!(pick_files_with_backend(PickerBackend::Internal, "添加文件", filters).is_none());
        assert!(pick_folder_with_backend(PickerBackend::Internal, "选择文件夹").is_none());
        assert!(
            save_file_with_backend(PickerBackend::Internal, "保存", filters, "out.txt").is_none()
        );
    }
    #[test]
    fn unavailable_system_dialog_requests_builtin_picker_and_keeps_it_until_confirm_or_cancel() {
        let ctx = egui::Context::default();
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        // 先跑一帧初始化字体/上下文（FilePicker 会绘制文本）。
        let mut prime = ctx.run_ui(egui::RawInput::default(), |_| {});
        prime.textures_delta.clear();
        let key = egui::Id::unique("test-fallback-picker");
        let filters: &[(&str, &[&str])] = &[("媒体文件", &["mp4"])];
        // 系统对话框不可用（如容器/无 DBus/无头）：不调用 rfd，登记内置 picker 供后续帧渲染。
        let picked = pick_paths_inner(
            &ctx,
            key,
            FallbackPickKind::File,
            "打开",
            filters,
            None,
            None,
            true,
            false,
        );
        assert!(picked.is_none(), "内置选择器需后续帧确认，不得同步返回路径");
        assert!(has_pending_picker(&ctx, key));
        // 后续帧继续调用会渲染内置选择器并保持待确认状态（不 panic、不调用 rfd）。
        let picked = pick_paths_inner(
            &ctx,
            key,
            FallbackPickKind::File,
            "打开",
            filters,
            None,
            None,
            false,
            false,
        );
        assert!(picked.is_none());
        let mut output = ctx.run_ui(egui::RawInput::default(), |_| {});
        output.textures_delta.clear();
    }

    #[test]
    fn save_fallback_uses_builtin_save_mode() {
        let ctx = egui::Context::default();
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let key = egui::Id::unique("test-fallback-save");
        let picked = pick_paths_inner(
            &ctx,
            key,
            FallbackPickKind::Save,
            "保存",
            &[("文本文档", &["txt"])],
            None,
            Some("report.txt"),
            true,
            false,
        );
        assert!(picked.is_none());
        assert!(has_pending_picker(&ctx, key));
    }

    #[test]
    fn ui_rfd_file_dialogs_are_centralized_in_picker_module() {
        fn collect(dir: &Path, files: &mut Vec<PathBuf>) {
            let mut entries: Vec<_> = std::fs::read_dir(dir)
                .expect("读取源码目录")
                .filter_map(Result::ok)
                .map(|entry| entry.path())
                .collect();
            entries.sort();
            for entry in entries {
                if entry.is_dir() {
                    collect(&entry, files);
                } else if entry.extension().is_some_and(|ext| ext == "rs") {
                    files.push(entry);
                }
            }
        }
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect(&root, &mut files);
        assert!(!files.is_empty());
        for file in files {
            if file.ends_with("native_picker.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&file).expect("读取源码");
            assert!(
                !source.contains("rfd::FileDialog"),
                "{} 仍直接构造 rfd::FileDialog；必须走统一选择器入口",
                file.display()
            );
        }
    }
}
