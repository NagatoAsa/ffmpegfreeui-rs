//! 设置子页「FFmpeg 版本管理」。
//!
//! 页面职责：
//! - 展示后台扫描到的 FFmpeg 目录（当前目录 / 环境变量 / 自定义三组），四列：
//!   版本来源、包含组件、形式、所用功能；
//! - 右键菜单按可见功能分配/取消分配（原生 8 个；Web 隐藏「调试播放器」后 7 个，不因点击
//!   功能项关闭，可连续切换）；
//! - 添加（目录选择器或拖入）、移除（仅自定义）、重置功能、自定义组拖动排序与 F3/F4；
//! - 扫描状态机（进入/离开/代次/取消/错误）与页面状态由 [`FfmpegVersionsPageState`] 持有。
//!
//! 共享组件：按钮/徽标/菜单/滚动目标登记复用 `widgets`、`components::{badge,menu}` 与 `wheel`；
//! 表格使用与共享表格相同的 `Theme`、`TableColumn`/`ColumnWidth` 与列表壳，支持分组行与双行行高。

#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;

use eframe::egui;
use egui_extras::Column;
use ffmpegfreeui_rs_core::ffmpeg::{ALL_FFMPEG_FEATURES, FfmpegFeature};
use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_platform::ffmpeg_versions::identify_custom_dirs;
use ffmpegfreeui_rs_platform::ffmpeg_versions::{
    FfmpegVersionEntry, VersionGroup, normalize_folder_path,
};

use crate::components::badge::{StatusTone, status_badge};
use crate::components::menu::{menu_item, menu_item_checked, menu_separator};
use crate::events::{FfmpegVersionScanResult, NotificationLevel, UiCommand};
use crate::state::{AppState, FFMPEG_CHMOD_HINT, with_ffmpeg_permission_hint};
use crate::theme::Theme;
use crate::widgets::{self, ColumnWidth, TableColumn};

/// 版本表行高亮卡左右留边：复用共享表格 `row_item_rect` 的内缩口径，避免高亮贴住
/// 列表壳左右边缘与滚动槽。
pub(crate) const VERSION_ROW_HIGHLIGHT_SIDE_INSET: f32 = 4.0;
/// 版本表行高亮卡上下留边：保证圆角完整落在行内，不贴表头/下一行/列表壳边缘。
pub(crate) const VERSION_ROW_HIGHLIGHT_VERTICAL_INSET: f32 = 3.0;

/// 版本表行高亮卡矩形：左右调用共享 [`widgets::row_item_rect`]（整行内缩到高亮卡），
/// 再上下内缩，保证 `table_row_radius` 圆角完整、不越出列表壳/表体视口。
fn version_row_highlight_rect(row_rect: egui::Rect) -> egui::Rect {
    if !row_rect.is_positive() {
        return row_rect;
    }
    let card = widgets::row_item_rect(row_rect, VERSION_ROW_HIGHLIGHT_SIDE_INSET, row_rect.right());
    let top = row_rect.top() + VERSION_ROW_HIGHLIGHT_VERTICAL_INSET;
    let bottom = row_rect.bottom() - VERSION_ROW_HIGHLIGHT_VERTICAL_INSET;
    egui::Rect::from_min_max(
        egui::pos2(card.left(), top),
        egui::pos2(card.right(), bottom),
    )
}

/// 版本管理页渲染结果：交给设置页保存链。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FfmpegVersionsOutcome {
    /// 设置（`settings.ffmpeg_versions`）是否发生变化（用于脏标记/自动保存）。
    pub changed: bool,
    /// 操作要求立即保存（添加/移除/分配/重置/排序后保存设置链）。
    pub save_requested: bool,
}

/// 版本管理页状态（挂在 [`AppState::ffmpeg_versions`]）。
#[derive(Debug, Default)]
pub struct FfmpegVersionsPageState {
    /// 最近一次扫描结果（扫描中保留旧列表直到新结果到达）。
    pub entries: Vec<FfmpegVersionEntry>,
    /// Web 端容器内 FFmpeg 目录路径输入（如 `/opt/ffmpeg`；原生不使用）。
    pub path_input: String,
    /// 当前选中行（规范化目录字符串）。
    pub selected: Option<String>,
    /// 是否正在后台扫描。
    pub scanning: bool,
    /// 本页当前可见周期是否已启动扫描。
    pub scan_started: bool,
    /// 扫描代次：进入页面/重启扫描递增；过期结果丢弃。
    pub generation: u64,
    /// 当前扫描的取消标志（离开页面/重启扫描时置位）。
    pub cancel: Option<Arc<AtomicBool>>,
    /// 扫描错误文本（`扫描 FFmpeg 版本失败：…`）。
    pub error: Option<String>,
    /// 行拖动源目录（仅自定义组）。
    pub drag_source: Option<String>,
    /// 键盘焦点所在条目目录（上一帧）。
    pub kb_focused_entry: Option<String>,
    /// 键盘焦点控件 id（上一帧）。
    pub kb_focused_id: Option<egui::Id>,
    /// 等待键盘菜单打开的条目目录。
    pub kb_menu_entry: Option<String>,
    /// 键盘菜单是否打开（`Popup::menu(...).open_bool`）。
    pub kb_menu_open: bool,
    /// 等待聚焦的条目目录。
    pub kb_pending_focus: Option<String>,
    /// 等待滚入可见区的条目目录。
    pub kb_pending_scroll: Option<String>,
}

impl FfmpegVersionsPageState {
    /// 开始一次新扫描：取消旧扫描、代次 +1、清空错误并创建取消标志。
    pub fn start_scan(&mut self) -> u64 {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.generation = self.generation.wrapping_add(1);
        self.scanning = true;
        self.scan_started = true;
        self.error = None;
        self.cancel = Some(Arc::new(AtomicBool::new(false)));
        self.generation
    }

    /// 页面可见且本周期尚未扫描时开始扫描；已启动返回 `None`。
    pub fn begin_scan_if_needed(&mut self) -> Option<u64> {
        if self.scan_started {
            None
        } else {
            Some(self.start_scan())
        }
    }

    /// 页面不可见：取消扫描并允许下次进入重新扫描；保留旧列表与选中项。
    pub fn leave(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.scanning = false;
        self.scan_started = false;
        self.kb_menu_entry = None;
        self.kb_menu_open = false;
    }

    /// 应用一次扫描结果；仅当前代次且页面仍可见时生效。
    ///
    /// 返回需要通知用户的错误文本（失败时）；过期/取消/成功返回 `None`。
    pub fn handle_result(
        &mut self,
        generation: u64,
        result: FfmpegVersionScanResult,
    ) -> Option<String> {
        if generation != self.generation || !self.scan_started {
            return None;
        }
        match result {
            FfmpegVersionScanResult::Entries(entries) => {
                self.scanning = false;
                self.cancel = None;
                if let Some(selected) = &self.selected
                    && !entries
                        .iter()
                        .any(|entry| dirs_equal(&entry.folder, selected))
                {
                    self.selected = None;
                }
                self.entries = entries;
                self.error = None;
                None
            }
            FfmpegVersionScanResult::Cancelled => {
                self.scanning = false;
                self.cancel = None;
                None
            }
            FfmpegVersionScanResult::Failed(reason) => {
                self.scanning = false;
                self.cancel = None;
                let message = format!("扫描 FFmpeg 版本失败：{reason}");
                self.error = Some(message.clone());
                Some(message)
            }
        }
    }

    /// 当前选中的条目（按目录规范化相等匹配）。
    pub fn selected_entry(&self) -> Option<&FfmpegVersionEntry> {
        let selected = self.selected.as_deref()?;
        self.entries
            .iter()
            .find(|entry| dirs_equal(&entry.folder, selected))
    }
}

/// 校验 Web 端输入的容器内 FFmpeg 目录。
///
/// 浏览器只接受容器内的绝对 POSIX 路径（如 `/opt/ffmpeg`）：空白/空串与相对路径
/// 返回中文错误，不调用本机文件选择器、不探测本机文件系统；末尾多余 `/` 归一化
/// （根目录保留为 `/`）。
///
/// # Errors
/// 输入为空、非绝对路径或包含控制字符时返回中文提示。
pub fn validate_container_path_input(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请输入容器内的 FFmpeg 目录路径（如 /opt/ffmpeg）".to_owned());
    }
    if !trimmed.starts_with('/') {
        return Err("请输入容器内的绝对路径（如 /opt/ffmpeg）".to_owned());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("目录路径不能包含控制字符".to_owned());
    }
    let stripped = trimmed.trim_end_matches('/');
    Ok(if stripped.is_empty() {
        "/".to_owned()
    } else {
        stripped.to_owned()
    })
}

/// e2e 控件锚点（仅 `e2e` feature 构建记录；生产构建为空操作）。
#[cfg(feature = "e2e")]
fn record_anchor(name: &str, response: &egui::Response) {
    crate::e2e::record_control(name, response.rect);
}

/// e2e 控件锚点（生产构建）。
#[cfg(not(feature = "e2e"))]
fn record_anchor(_name: &str, _response: &egui::Response) {}

/// e2e 矩形锚点（用于表格行等以矩形而非单个控件记录的命中区域）。
#[cfg(feature = "e2e")]
fn record_rect(name: &str, rect: egui::Rect) {
    crate::e2e::record_control(name, rect);
}

/// e2e 矩形锚点（生产构建）。
#[cfg(not(feature = "e2e"))]
fn record_rect(_name: &str, _rect: egui::Rect) {}

// ---------------------------------------------------------------------------
// 路径比较与设置操作辅助
// ---------------------------------------------------------------------------

/// UI 路径相等：先规范化，再按平台规则比较（Windows 忽略 ASCII 大小写）。
fn dirs_equal(left: &str, right: &str) -> bool {
    let left = normalize_folder_path(left);
    let right = normalize_folder_path(right);
    if cfg!(windows) {
        left.eq_ignore_ascii_case(&right)
    } else {
        left == right
    }
}

fn is_registered_custom(settings: &FfmpegVersionSettings, folder: &str) -> bool {
    settings
        .custom_dirs
        .iter()
        .any(|dir| dirs_equal(dir, folder))
}

/// Web 端页面可见功能（7 项）：隐藏「调试播放器」（浏览器不提供内嵌调试播放器）。
fn web_visible_features() -> Vec<FfmpegFeature> {
    ALL_FFMPEG_FEATURES
        .iter()
        .copied()
        .filter(|feature| *feature != FfmpegFeature::DebugPlayer)
        .collect()
}

/// 按平台可见功能：原生 8 项（服务端/枚举语义不变）；Web 7 项（隐藏调试播放器）。
fn visible_features_for(web: bool) -> Vec<FfmpegFeature> {
    if web {
        web_visible_features()
    } else {
        ALL_FFMPEG_FEATURES.to_vec()
    }
}

/// 显式分配到该目录的可见功能（枚举顺序，不含回退功能；Web 隐藏调试播放器）。
pub(crate) fn explicit_features(
    settings: &FfmpegVersionSettings,
    folder: &str,
) -> Vec<FfmpegFeature> {
    explicit_features_for(settings, folder, cfg!(target_arch = "wasm32"))
}

fn explicit_features_for(
    settings: &FfmpegVersionSettings,
    folder: &str,
    web: bool,
) -> Vec<FfmpegFeature> {
    visible_features_for(web)
        .into_iter()
        .filter(|feature| {
            settings
                .assigned_dir(*feature)
                .is_some_and(|dir| dirs_equal(dir, folder))
        })
        .collect()
}

/// 「所用功能」列文本：显式分配的功能中文名（、连接）；空为「未分配」。
fn used_features_text(settings: &FfmpegVersionSettings, folder: &str) -> (String, bool) {
    used_features_text_for(settings, folder, cfg!(target_arch = "wasm32"))
}

fn used_features_text_for(
    settings: &FfmpegVersionSettings,
    folder: &str,
    web: bool,
) -> (String, bool) {
    let features = explicit_features_for(settings, folder, web);
    if features.is_empty() {
        ("未分配".to_owned(), true)
    } else {
        (
            features
                .iter()
                .map(|feature| feature.title())
                .collect::<Vec<_>>()
                .join("、"),
            false,
        )
    }
}

/// 右键菜单单个功能项（供渲染与纯逻辑测试共用）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FeatureMenuItem {
    /// 功能。
    pub feature: FfmpegFeature,
    /// 是否已显式分配到当前行目录。
    pub checked: bool,
    /// 是否可点击（已勾选但不可用仍可点击以取消分配）。
    pub enabled: bool,
    /// 菜单标签：已勾选前缀由共享 `menu_item_checked` 添加；未勾选不可用时追加原因。
    pub label: String,
    /// 禁用原因（tooltip，同时作为未勾选不可用标签的后缀）。
    pub disabled_reason: Option<String>,
}

/// 功能菜单项模型（原生 8 项；Web 隐藏调试播放器后 7 项）：顺序固定、
/// 勾选=显式目录等于当前行目录、可用性=条目可用且必需组件齐全。
pub(crate) fn feature_menu_items(
    settings: &FfmpegVersionSettings,
    entry: &FfmpegVersionEntry,
) -> Vec<FeatureMenuItem> {
    feature_menu_items_for(settings, entry, cfg!(target_arch = "wasm32"))
}

fn feature_menu_items_for(
    settings: &FfmpegVersionSettings,
    entry: &FfmpegVersionEntry,
    web: bool,
) -> Vec<FeatureMenuItem> {
    visible_features_for(web)
        .into_iter()
        .map(|feature| {
            let checked = settings
                .assigned_dir(feature)
                .is_some_and(|dir| dirs_equal(dir, &entry.folder));
            let missing: Vec<&'static str> = feature
                .required_components()
                .iter()
                .filter(|component| !entry.components.contains(component))
                .map(|component| component.base_name())
                .collect();
            let available = entry.available && missing.is_empty();
            if checked {
                FeatureMenuItem {
                    feature,
                    checked: true,
                    enabled: true,
                    label: feature.title().to_owned(),
                    disabled_reason: None,
                }
            } else if available {
                FeatureMenuItem {
                    feature,
                    checked: false,
                    enabled: true,
                    label: feature.title().to_owned(),
                    disabled_reason: None,
                }
            } else {
                let suffix = if missing.is_empty() {
                    "（不可用）".to_owned()
                } else {
                    format!("（缺少 {}）", missing.join("、"))
                };
                FeatureMenuItem {
                    feature,
                    checked: false,
                    enabled: false,
                    label: format!("{}{}", feature.title(), suffix),
                    disabled_reason: Some(suffix),
                }
            }
        })
        .collect()
}

/// 切换某功能在当前行目录上的显式分配；返回是否发生变化。
#[cfg(test)]
pub(crate) fn toggle_feature_assignment(
    settings: &mut FfmpegVersionSettings,
    entry: &FfmpegVersionEntry,
    feature: FfmpegFeature,
) -> bool {
    let checked = settings
        .assigned_dir(feature)
        .is_some_and(|dir| dirs_equal(dir, &entry.folder));
    if checked {
        settings.set_feature_dir(feature, None);
        return true;
    }
    let item = feature_menu_items(settings, entry)
        .into_iter()
        .find(|item| item.feature == feature);
    if !item.is_some_and(|item| item.enabled) {
        return false;
    }
    settings.set_feature_dir(feature, Some(&entry.folder));
    true
}

// ---------------------------------------------------------------------------
// 页面渲染
// ---------------------------------------------------------------------------

/// 页面主要文案（供页面与测试共享）。
pub const PAGE_TITLE: &str = "FFmpeg 版本管理";
/// 页面说明文案。
pub const PAGE_DESCRIPTION: &str =
    "可对不同的功能使用不同的 FFmpeg。选中一行后在右键菜单中选择功能。";
/// 菜单首项禁用说明。
pub const MENU_FALLBACK_NOTE: &str =
    "未指定功能的版本时，先回退到「主要编码任务」，再回退到系统自动查找。";

/// 渲染 FFmpeg 版本管理页。
pub fn render(
    state: &mut AppState,
    ui: &mut egui::Ui,
    cmd_tx: &Sender<UiCommand>,
) -> FfmpegVersionsOutcome {
    let mut outcome = FfmpegVersionsOutcome::default();
    let theme = state.theme;

    // 1) 处理拖入路径（「添加新 FFmpeg」目录选择器在工具条后按统一入口逐帧渲染）。
    #[cfg(not(target_arch = "wasm32"))]
    handle_dropped_paths(state, ui, &mut outcome, cmd_tx);

    widgets::page_header(ui, PAGE_TITLE, PAGE_DESCRIPTION);

    // 2) F3/F4：无修饰键上移/下移选中的自定义行（非自定义/越界忽略）。
    let move_up = ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::F3));
    let move_down = ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::F4));
    if move_up || move_down {
        move_selected_custom(state, move_up, cmd_tx, &mut outcome);
    }

    // 3) 工具条：添加新 FFmpeg / 移除 / 重置功能 + 扫描状态。
    let selected_entry = state.ffmpeg_versions.selected_entry().cloned();
    let selected_custom = selected_entry
        .as_ref()
        .is_some_and(|entry| entry.group == VersionGroup::Custom);
    let selected_has_features = selected_entry.as_ref().is_some_and(|entry| {
        !explicit_features(&state.settings.ffmpeg_versions, &entry.folder).is_empty()
    });
    #[cfg(not(target_arch = "wasm32"))]
    let mut add_clicked = false;
    #[cfg(target_arch = "wasm32")]
    let mut add_clicked = false;
    #[cfg(target_arch = "wasm32")]
    let mut scan_clicked = false;
    let mut remove_clicked = false;
    let mut reset_clicked = false;
    ui.horizontal(|ui| {
        #[cfg(target_arch = "wasm32")]
        {
            ui.label(
                egui::RichText::new("容器内路径")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            let input = ui.add(
                egui::TextEdit::singleline(&mut state.ffmpeg_versions.path_input)
                    .hint_text("容器内 FFmpeg 目录（如 /opt/ffmpeg）")
                    .desired_width(260.0)
                    .frame(widgets::plain_text_edit_frame(
                        &theme,
                        egui::Margin::symmetric(10, 5),
                    )),
            );
            record_anchor("ffmpeg.add_dir", &input);
            if input.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                add_clicked = true;
            }
            let add_scan = widgets::primary_button(ui, "添加并扫描");
            record_anchor("ffmpeg.scan", &add_scan);
            if add_scan.clicked() {
                add_clicked = true;
            }
            let rescan = widgets::secondary_button(ui, "重新扫描");
            if rescan.clicked() {
                scan_clicked = true;
            }
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if widgets::primary_button(ui, "添加新 FFmpeg").clicked() {
                add_clicked = true;
            }
        }
        let remove = ui.add_enabled_ui(selected_custom, |ui| widgets::secondary_button(ui, "移除"));
        let remove_response = if selected_custom {
            remove.inner
        } else {
            remove
                .inner
                .on_disabled_hover_text("只有自定义目录可以移除")
        };
        record_anchor("ffmpeg.remove", &remove_response);
        if remove_response.clicked() {
            remove_clicked = true;
        }
        let reset = ui.add_enabled_ui(selected_has_features, |ui| {
            widgets::secondary_button(ui, "重置功能")
        });
        let reset_response = if selected_has_features {
            reset.inner
        } else {
            reset
                .inner
                .on_disabled_hover_text("选中的目录没有已分配的功能")
        };
        record_anchor("ffmpeg.reset", &reset_response);
        if reset_response.clicked() {
            reset_clicked = true;
        }
        if state.ffmpeg_versions.scanning {
            widgets::spinner(ui);
            ui.label(
                egui::RichText::new("正在扫描…")
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
        }
    });

    // 统一选择器入口：桌面默认系统目录对话框；无头/容器或系统对话框不可用时回退内置 picker。
    // Web 端不调用本机选择器/拖放：改为容器内路径文本输入 + 服务端扫描。
    #[cfg(not(target_arch = "wasm32"))]
    {
        let add_start_dir = state
            .ffmpeg_versions
            .selected
            .as_ref()
            .map(PathBuf::from)
            .filter(|path| path.is_dir())
            .or_else(|| std::env::current_dir().ok())
            .or_else(|| Some(state.data.root.clone()));
        if let Some(paths) = crate::native_picker::pick_paths(
            ui.ctx(),
            egui::Id::unique("ffmpeg-versions-add-picker"),
            crate::native_picker::FallbackPickKind::Folder,
            "选择包含 ffmpeg、ffprobe 或 ffplay 的文件夹",
            &[],
            add_start_dir,
            None,
            add_clicked,
        ) {
            add_ffmpeg_folders(state, &paths, &mut outcome, cmd_tx);
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        if scan_clicked && !add_clicked {
            let generation = state.ffmpeg_versions.start_scan();
            let _ = cmd_tx.send(UiCommand::ScanFfmpegVersions { generation });
        }
        if add_clicked {
            add_container_dir(state, &mut outcome, cmd_tx);
        }
    }
    if remove_clicked && let Some(entry) = selected_entry.as_ref() {
        remove_custom_folder(state, &entry.folder, cmd_tx, &mut outcome);
    }
    if reset_clicked && let Some(entry) = selected_entry.as_ref() {
        reset_folder_features(state, &entry.folder, cmd_tx, &mut outcome);
    }

    if let Some(error) = state.ffmpeg_versions.error.clone() {
        ui.add_space(4.0);
        widgets::wrapped_label(
            ui,
            with_ffmpeg_permission_hint(error),
            theme.error,
            theme.font_small,
        );
    }

    // Web：无挂载/未配置提示（列表/解析表在其后，保持列表在页面上部可操作）。
    #[cfg(target_arch = "wasm32")]
    render_web_unavailable_hint(state, ui);

    // 4) 分组列表。
    render_list(state, ui, cmd_tx, &mut outcome);

    // Web：可见功能（7 项）已解析路径表（每功能目录/ffmpeg/ffprobe/不可用）与保存/分配控件。
    #[cfg(target_arch = "wasm32")]
    render_web_resolution(state, ui, cmd_tx, &mut outcome);
    outcome
}

#[cfg(not(target_arch = "wasm32"))]
fn handle_dropped_paths(
    state: &mut AppState,
    ui: &egui::Ui,
    outcome: &mut FfmpegVersionsOutcome,
    cmd_tx: &Sender<UiCommand>,
) {
    #[cfg_attr(not(target_os = "windows"), allow(unused_mut))]
    let mut paths: Vec<PathBuf> = ui.ctx().input(|input| {
        input
            .raw
            .dropped_files
            .iter()
            .map(|file| file.path().to_path_buf())
            .collect()
    });
    #[cfg(target_os = "windows")]
    paths.extend(ffmpegfreeui_rs_platform::window_drag::take_dropped_paths());
    if paths.is_empty() {
        return;
    }
    let pointer_inside = ui
        .ctx()
        .pointer_hover_pos()
        .is_none_or(|pos| ui.max_rect().contains(pos));
    if !pointer_inside {
        return;
    }
    // 版本页消费本帧拖入的路径，避免其它页面逻辑把同一路径再次加入准备文件。
    ui.ctx().input_mut(|input| input.raw.dropped_files.clear());
    add_ffmpeg_folders(state, &paths, outcome, cmd_tx);
}

/// 未识别到组件时保留原提示并追加与权限错误一致的 `chmod +x` 提示
/// （`identify_custom_dirs` 只识别可执行组件；文件存在但无执行权限也会落到该提示）。
#[cfg(any(not(target_arch = "wasm32"), test))]
fn with_no_component_hint(message: impl Into<String>) -> String {
    let message = message.into();
    if message.contains("chmod +x") {
        message
    } else {
        format!("{message}\n{FFMPEG_CHMOD_HINT}")
    }
}

/// 从目录/文件路径识别并登记自定义 FFmpeg 目录（文件取父目录；目录检查自身与 `bin`）。
#[cfg(not(target_arch = "wasm32"))]
fn add_ffmpeg_folders(
    state: &mut AppState,
    paths: &[PathBuf],
    outcome: &mut FfmpegVersionsOutcome,
    cmd_tx: &Sender<UiCommand>,
) {
    let inputs: Vec<String> = paths
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    let identified = identify_custom_dirs(&inputs);
    if identified.is_empty() {
        state.notify(
            NotificationLevel::Warning,
            with_no_component_hint("这个文件夹中没有 ffmpeg、ffprobe 或 ffplay"),
        );
        return;
    }
    let before = state.settings.ffmpeg_versions.custom_dirs.len();
    for dir in &identified {
        state.settings.ffmpeg_versions.add_custom_dir(dir);
    }
    let added = state.settings.ffmpeg_versions.custom_dirs.len() - before;
    let count = identified.len();
    if added == 0 {
        state.notify(
            NotificationLevel::Info,
            format!("已识别 {count} 个 FFmpeg 目录（均已在自定义列表中）"),
        );
        return;
    }
    state.notify(
        NotificationLevel::Success,
        format!("已识别 {count} 个 FFmpeg 目录"),
    );
    outcome.changed = true;
    outcome.save_requested = true;
    apply_settings_change(state, cmd_tx, true);
}

/// Web 端：校验容器内路径、登记到自定义目录并触发保存 + 服务端扫描。
///
/// 浏览器不调用本机目录选择器/拖放；目录是否真实存在/包含 ffmpeg 由服务端
/// `POST /ffmpeg/scan` 与 `PUT /ffmpeg/versions` 校验（无挂载时明确显示不可用）。
#[cfg(target_arch = "wasm32")]
fn add_container_dir(
    state: &mut AppState,
    outcome: &mut FfmpegVersionsOutcome,
    cmd_tx: &Sender<UiCommand>,
) {
    match validate_container_path_input(&state.ffmpeg_versions.path_input) {
        Ok(dir) => {
            let already_registered = state
                .settings
                .ffmpeg_versions
                .custom_dirs
                .iter()
                .any(|existing| dirs_equal(existing, &dir));
            state.settings.ffmpeg_versions.add_custom_dir(&dir);
            state.ffmpeg_versions.selected = Some(dir.clone());
            state.ffmpeg_versions.path_input.clear();
            if already_registered {
                state.notify(
                    NotificationLevel::Info,
                    format!("目录已在自定义列表中：{dir}，正在重新扫描"),
                );
            } else {
                state.notify(
                    NotificationLevel::Success,
                    format!("已添加 FFmpeg 目录：{dir}"),
                );
            }
            outcome.changed = true;
            outcome.save_requested = true;
            apply_settings_change(state, cmd_tx, true);
        }
        Err(message) => {
            state.notify(NotificationLevel::Warning, message);
        }
    }
}

/// 应用 `settings.ffmpeg_versions` 到运行时功能表（Primary 变化时重探能力），并按需重新扫描。
fn apply_settings_change(state: &mut AppState, cmd_tx: &Sender<UiCommand>, rescan: bool) {
    // 原生：本地重新解析路径表；Primary 变化时重新探测能力。
    // Web：服务端在保存成功后经 `FfmpegEvent::VersionsSaved` 重解析并请求能力，
    // 浏览器端不做本地路径解析/本机探测。
    #[cfg(not(target_arch = "wasm32"))]
    {
        let primary_changed = state.apply_ffmpeg_version_settings();
        if primary_changed {
            let _ = cmd_tx.send(UiCommand::RecheckFfmpeg);
        }
    }
    #[cfg(target_arch = "wasm32")]
    let _ = &state;
    if rescan {
        let generation = state.ffmpeg_versions.start_scan();
        let _ = cmd_tx.send(UiCommand::ScanFfmpegVersions { generation });
    }
}

fn remove_custom_folder(
    state: &mut AppState,
    folder: &str,
    cmd_tx: &Sender<UiCommand>,
    outcome: &mut FfmpegVersionsOutcome,
) {
    state.settings.ffmpeg_versions.remove_custom_dir(folder);
    if state
        .ffmpeg_versions
        .selected
        .as_deref()
        .is_some_and(|selected| dirs_equal(selected, folder))
    {
        state.ffmpeg_versions.selected = None;
    }
    state.notify(
        NotificationLevel::Info,
        format!("已移除 FFmpeg 目录：{folder}"),
    );
    outcome.changed = true;
    outcome.save_requested = true;
    apply_settings_change(state, cmd_tx, true);
}

fn reset_folder_features(
    state: &mut AppState,
    folder: &str,
    cmd_tx: &Sender<UiCommand>,
    outcome: &mut FfmpegVersionsOutcome,
) {
    if !state.settings.ffmpeg_versions.reset_dir_features(folder) {
        return;
    }
    outcome.changed = true;
    outcome.save_requested = true;
    apply_settings_change(state, cmd_tx, false);
}

fn reorder_entries_custom(entries: &mut [FfmpegVersionEntry], settings: &FfmpegVersionSettings) {
    let mut custom: Vec<FfmpegVersionEntry> = entries
        .iter()
        .filter(|entry| entry.group == VersionGroup::Custom)
        .cloned()
        .collect();
    custom.sort_by_key(|entry| {
        settings
            .custom_dirs
            .iter()
            .position(|dir| dirs_equal(dir, &entry.folder))
            .unwrap_or(usize::MAX)
    });
    let mut custom = custom.into_iter();
    for entry in entries
        .iter_mut()
        .filter(|entry| entry.group == VersionGroup::Custom)
    {
        if let Some(next) = custom.next() {
            *entry = next;
        }
    }
}

fn finish_custom_reorder(
    state: &mut AppState,
    selected_folder: &str,
    cmd_tx: &Sender<UiCommand>,
    outcome: &mut FfmpegVersionsOutcome,
) {
    if state.ffmpeg_versions.scanning {
        // 扫描中按上游语义重启扫描以覆盖旧顺序。
        let generation = state.ffmpeg_versions.start_scan();
        let _ = cmd_tx.send(UiCommand::ScanFfmpegVersions { generation });
    } else {
        reorder_entries_custom(
            &mut state.ffmpeg_versions.entries,
            &state.settings.ffmpeg_versions,
        );
    }
    state.ffmpeg_versions.selected = Some(selected_folder.to_owned());
    state.ffmpeg_versions.kb_pending_scroll = Some(selected_folder.to_owned());
    outcome.changed = true;
    outcome.save_requested = true;
    apply_settings_change(state, cmd_tx, false);
}

/// F3/F4：上移/下移选中的自定义行；越界或非自定义行忽略。
fn move_selected_custom(
    state: &mut AppState,
    move_up: bool,
    cmd_tx: &Sender<UiCommand>,
    outcome: &mut FfmpegVersionsOutcome,
) {
    let Some(selected) = state.ffmpeg_versions.selected.clone() else {
        return;
    };
    let Some(entry) = state
        .ffmpeg_versions
        .entries
        .iter()
        .find(|entry| dirs_equal(&entry.folder, &selected))
        .cloned()
    else {
        return;
    };
    if entry.group != VersionGroup::Custom
        || !is_registered_custom(&state.settings.ffmpeg_versions, &entry.folder)
    {
        return;
    }
    let order = state.settings.ffmpeg_versions.custom_dirs.clone();
    let Some(index) = order.iter().position(|dir| dirs_equal(dir, &entry.folder)) else {
        return;
    };
    let target = if move_up {
        index.checked_sub(1)
    } else if index + 1 < order.len() {
        Some(index + 1)
    } else {
        None
    };
    let Some(target) = target else {
        return;
    };
    let mut next_order = order;
    next_order.swap(index, target);
    if !state.settings.ffmpeg_versions.set_custom_order(&next_order) {
        return;
    }
    finish_custom_reorder(state, &entry.folder, cmd_tx, outcome);
}

/// 拖动释放：把 `source` 移动到 `target` 前/后（仅登记的自定义目录）。
fn move_custom_relative(
    state: &mut AppState,
    source: &str,
    target: &str,
    before: bool,
    cmd_tx: &Sender<UiCommand>,
    outcome: &mut FfmpegVersionsOutcome,
) {
    if dirs_equal(source, target) {
        return;
    }
    let order = state.settings.ffmpeg_versions.custom_dirs.clone();
    let Some(from) = order.iter().position(|dir| dirs_equal(dir, source)) else {
        return;
    };
    if !order.iter().any(|dir| dirs_equal(dir, target)) {
        return;
    }
    let mut next_order = order;
    let moved = next_order.remove(from);
    let mut insert_at = next_order
        .iter()
        .position(|dir| dirs_equal(dir, target))
        .map_or(
            next_order.len(),
            |index| if before { index } else { index + 1 },
        );
    insert_at = insert_at.min(next_order.len());
    next_order.insert(insert_at, moved);
    if !state.settings.ffmpeg_versions.set_custom_order(&next_order) {
        return;
    }
    finish_custom_reorder(state, source, cmd_tx, outcome);
}

// ---------------------------------------------------------------------------
// 列表渲染
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisplayRow {
    Group(VersionGroup),
    Entry(usize),
}

fn extras_column(column: &TableColumn) -> Column {
    let column = match column.width {
        ColumnWidth::Fixed(width) => Column::exact(width),
        ColumnWidth::Initial(width) => Column::initial(width),
        ColumnWidth::Remainder => Column::remainder(),
    };
    column.clip(true)
}

fn row_heights(display_rows: &[DisplayRow], theme: &Theme, entry_height: f32) -> Vec<f32> {
    display_rows
        .iter()
        .map(|row| match row {
            DisplayRow::Group(_) => theme.table_group_height,
            DisplayRow::Entry(_) => entry_height,
        })
        .collect()
}

fn build_display_rows(entries: &[FfmpegVersionEntry]) -> Vec<DisplayRow> {
    let mut rows = Vec::new();
    for group in [
        VersionGroup::CurrentDir,
        VersionGroup::Environment,
        VersionGroup::Custom,
    ] {
        let mut group_indices = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.group == group)
            .map(|(index, _)| index)
            .peekable();
        if group_indices.peek().is_none() {
            continue;
        }
        rows.push(DisplayRow::Group(group));
        rows.extend(group_indices.map(DisplayRow::Entry));
    }
    rows
}

/// 能力不可用原因沿用既有「能力不可用：{原错误}」文案；FFmpeg 权限/不可执行错误
/// 保留原错误并追加 `chmod +x` 提示（不添加 Web 专属标签）。
#[cfg(any(target_arch = "wasm32", test))]
fn web_capability_error_text(error: &str) -> String {
    format!("能力不可用：{}", with_ffmpeg_permission_hint(error))
}

/// Web 端：无挂载/未配置 FFmpeg 的提示与能力不可用原因（置于列表上方，保证可见）。
#[cfg(target_arch = "wasm32")]
fn render_web_unavailable_hint(state: &AppState, ui: &mut egui::Ui) {
    let theme = state.theme;
    if let Some(hint) = state.ffmpeg_unconfigured_hint() {
        ui.add_space(8.0);
        egui::Frame::NONE
            .fill(theme.card)
            .stroke(egui::Stroke::new(1.0, theme.warning))
            .corner_radius(egui::CornerRadius::same(theme.radius_dialog))
            .inner_margin(egui::Margin::same(10))
            .show(ui, |ui| {
                widgets::wrapped_label(ui, hint.to_owned(), theme.warning, theme.font_small);
            });
        ui.add_space(4.0);
    }
    if let Some(error) = &state.capabilities_error {
        widgets::wrapped_label(
            ui,
            web_capability_error_text(error),
            theme.error,
            theme.font_small,
        );
    }
}

/// Web 端：可见功能（7 项，隐藏调试播放器）已解析路径表（每功能目录/ffmpeg/ffprobe/不可用标识）+ 容器内保存与
/// 功能分配控件（全部经 `FfmpegBackend`；原生页面不渲染本区）。
#[cfg(target_arch = "wasm32")]
fn render_web_resolution(
    state: &mut AppState,
    ui: &mut egui::Ui,
    cmd_tx: &Sender<UiCommand>,
    outcome: &mut FfmpegVersionsOutcome,
) {
    let theme = state.theme;
    ui.add_space(8.0);
    let capability_unavailable = state.capabilities_error.is_some();
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("已解析功能与路径")
                .size(theme.font_body)
                .strong()
                .color(theme.text),
        );
        let save = widgets::secondary_button(ui, "保存版本设置");
        record_anchor("ffmpeg.save", &save);
        if save.clicked() {
            let _ = cmd_tx.send(UiCommand::SaveSettings);
        }
    });
    widgets::wrapped_label(
        ui,
        "在上方列表中选择一个目录后，可在此为各功能分配/取消分配；右键列表行同样可分配。"
            .to_owned(),
        theme.text_secondary,
        theme.font_small,
    );

    let selected_folder = state
        .ffmpeg_versions
        .selected_entry()
        .map(|entry| entry.folder.clone());
    let mut toggles: Vec<(FfmpegFeature, Option<String>)> = Vec::new();
    for feature in web_visible_features() {
        let assigned = state
            .settings
            .ffmpeg_versions
            .assigned_dir(feature)
            .map(str::to_owned);
        let dir_label = state
            .settings
            .ffmpeg_versions
            .assigned_dir_with_fallback(feature)
            .map_or_else(|| "未分配（回退系统自动查找）".to_owned(), str::to_owned);
        let paths = state
            .ffmpeg_feature_paths
            .as_ref()
            .map(|table| table.get(feature));
        let ffmpeg_path = paths
            .as_ref()
            .map(|paths| paths.ffmpeg.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ffprobe_path = paths
            .as_ref()
            .map(|paths| paths.ffprobe.to_string_lossy().into_owned())
            .unwrap_or_default();
        let available =
            (!ffmpeg_path.is_empty() || !ffprobe_path.is_empty()) && !capability_unavailable;
        let assigned_matches_selected = selected_folder.as_deref().is_some_and(|selected| {
            assigned
                .as_deref()
                .is_some_and(|dir| dirs_equal(dir, selected))
        });
        let label =
            if assigned_matches_selected || (selected_folder.is_none() && assigned.is_some()) {
                "取消分配"
            } else {
                "分配选中目录"
            };
        let enabled = assigned_matches_selected || selected_folder.is_some() || assigned.is_some();
        egui::Frame::NONE
            .fill(theme.card)
            .stroke(egui::Stroke::new(1.0, theme.border))
            .corner_radius(egui::CornerRadius::same(theme.radius_lg))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(feature.title())
                            .size(theme.font_body)
                            .strong()
                            .color(theme.text),
                    );
                    if available {
                        status_badge(ui, "可用", StatusTone::Success);
                    } else {
                        status_badge(ui, "不可用", StatusTone::Danger);
                    }
                    ui.label(
                        egui::RichText::new(format!("目录：{dir_label}"))
                            .size(theme.font_small)
                            .color(theme.text_secondary),
                    );
                    let button = widgets::plain_button_enabled(ui, label, enabled);
                    record_anchor(&format!("ffmpeg.assign.{}", feature.id()), &button);
                    let button = if !enabled {
                        button.on_disabled_hover_text("请先在下方列表中选择或添加一个目录")
                    } else {
                        button
                    };
                    if button.clicked() {
                        if assigned_matches_selected {
                            toggles.push((feature, None));
                        } else if let Some(selected) = selected_folder.clone() {
                            toggles.push((feature, Some(selected)));
                        } else if assigned.is_some() {
                            toggles.push((feature, None));
                        }
                    }
                });
                let ffmpeg_text = if ffmpeg_path.is_empty() {
                    "—".to_owned()
                } else {
                    ffmpeg_path.clone()
                };
                let ffprobe_text = if ffprobe_path.is_empty() {
                    "—".to_owned()
                } else {
                    ffprobe_path.clone()
                };
                widgets::wrapped_label(
                    ui,
                    format!("ffmpeg：{ffmpeg_text}    ffprobe：{ffprobe_text}"),
                    theme.text_secondary,
                    theme.font_small,
                );
                if let Some(assigned) = &assigned {
                    ui.label(
                        egui::RichText::new(format!("已分配：{assigned}"))
                            .size(theme.font_small)
                            .color(theme.text),
                    );
                }
            });
        ui.add_space(4.0);
    }
    if !toggles.is_empty() {
        for (feature, target) in toggles {
            state
                .settings
                .ffmpeg_versions
                .set_feature_dir(feature, target.as_deref());
        }
        outcome.changed = true;
        outcome.save_requested = true;
        apply_settings_change(state, cmd_tx, false);
    }
}

fn render_list(
    state: &mut AppState,
    ui: &mut egui::Ui,
    cmd_tx: &Sender<UiCommand>,
    outcome: &mut FfmpegVersionsOutcome,
) {
    let theme = state.theme;
    let entries = state.ffmpeg_versions.entries.clone();
    if entries.is_empty() {
        if state.ffmpeg_versions.scanning {
            ui.horizontal(|ui| {
                widgets::spinner(ui);
                ui.label(
                    egui::RichText::new("正在扫描 FFmpeg 版本…")
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
            });
        } else {
            #[cfg(target_arch = "wasm32")]
            let empty_text = "暂无 FFmpeg 版本条目。请在页面顶部输入容器内 FFmpeg 目录（如 /opt/ffmpeg）并点击「添加并扫描」。";
            #[cfg(not(target_arch = "wasm32"))]
            let empty_text = "暂无 FFmpeg 版本条目。可点击「添加新 FFmpeg」或把包含 ffmpeg、ffprobe 或 ffplay 的文件夹拖到此处。";
            widgets::wrapped_label(
                ui,
                empty_text.to_owned(),
                theme.text_secondary,
                theme.font_small,
            );
        }
        return;
    }

    let settings = state.settings.ffmpeg_versions.clone();
    let display_rows = build_display_rows(&entries);
    let columns = [
        TableColumn::remainder("版本来源"),
        TableColumn::initial("包含组件", 200.0),
        TableColumn::initial("形式", 120.0),
        TableColumn::remainder("所用功能"),
    ];
    let entry_height = theme.row_height + theme.font_small;
    let heights = row_heights(&display_rows, &theme, entry_height);
    let header_height = theme.table_header_height;
    let chrome = theme.row_height * 4.0 + theme.table_header_height + theme.font_hero * 3.0;
    let screen_height = ui.ctx().content_rect().height();
    let list_height = (screen_height - chrome).max(theme.table_row_height * 4.0 + header_height);
    let body_max_height = (list_height - header_height).max(entry_height);

    let ctx = ui.ctx().clone();
    let mut selected = state.ffmpeg_versions.selected.clone();
    let mut drag_source = state.ffmpeg_versions.drag_source.clone();
    let mut kb_focused_entry = state.ffmpeg_versions.kb_focused_entry.clone();
    let mut kb_focused_id = state.ffmpeg_versions.kb_focused_id;
    let mut kb_menu_entry = state.ffmpeg_versions.kb_menu_entry.clone();
    let mut kb_menu_open = state.ffmpeg_versions.kb_menu_open;
    let mut kb_pending_focus = state.ffmpeg_versions.kb_pending_focus.clone();
    let mut kb_pending_scroll = state.ffmpeg_versions.kb_pending_scroll.clone();

    // 键盘导航：仅在行列持有焦点时消费（参考共享表格规则：无修饰键方向键/Home/End/PageUp/PageDown/
    // Enter/Space/Esc；Shift+F10 或菜单键打开同一份右键菜单）。
    if let (Some(focused_entry), Some(focused_id)) = (kb_focused_entry.clone(), kb_focused_id)
        && ctx.memory(|memory| memory.has_focus(focused_id))
    {
        let modifiers = ui.input(|input| input.modifiers);
        let mut nav_action: Option<NavAction> = None;
        if !modifiers.any() {
            nav_action = ui.input_mut(|input| {
                if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp) {
                    Some(NavAction::Up)
                } else if input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown) {
                    Some(NavAction::Down)
                } else if input.consume_key(egui::Modifiers::NONE, egui::Key::Home) {
                    Some(NavAction::Home)
                } else if input.consume_key(egui::Modifiers::NONE, egui::Key::End) {
                    Some(NavAction::End)
                } else if input.consume_key(egui::Modifiers::NONE, egui::Key::PageUp) {
                    Some(NavAction::PageUp)
                } else if input.consume_key(egui::Modifiers::NONE, egui::Key::PageDown) {
                    Some(NavAction::PageDown)
                } else if input.consume_key(egui::Modifiers::NONE, egui::Key::Menu) {
                    Some(NavAction::Menu)
                } else {
                    None
                }
            });
        } else if modifiers.shift
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::SHIFT, egui::Key::F10))
        {
            nav_action = Some(NavAction::Menu);
        }
        if let Some(action) = nav_action {
            match action {
                NavAction::Menu => {
                    let menu_target = selected.clone().or_else(|| Some(focused_entry.clone()));
                    if let Some(target) = menu_target {
                        kb_menu_entry = Some(target.clone());
                        kb_menu_open = true;
                        kb_pending_focus = Some(target);
                    }
                }
                other => {
                    let current = selected
                        .as_ref()
                        .and_then(|selected| {
                            entries
                                .iter()
                                .position(|entry| dirs_equal(&entry.folder, selected))
                        })
                        .or_else(|| {
                            entries
                                .iter()
                                .position(|entry| dirs_equal(&entry.folder, &focused_entry))
                        });
                    if let Some(current) = current {
                        let page_step = (((list_height - header_height) / entry_height).floor()
                            as usize)
                            .max(1);
                        let target = match other {
                            NavAction::Up => current.saturating_sub(1),
                            NavAction::Down => (current + 1).min(entries.len() - 1),
                            NavAction::Home => 0,
                            NavAction::End => entries.len() - 1,
                            NavAction::PageUp => current.saturating_sub(page_step),
                            NavAction::PageDown => (current + page_step).min(entries.len() - 1),
                            NavAction::Menu => current,
                        };
                        if target != current {
                            let folder = entries[target].folder.clone();
                            selected = Some(folder.clone());
                            kb_pending_focus = Some(folder.clone());
                            kb_pending_scroll = Some(folder);
                            kb_menu_entry = None;
                            kb_menu_open = false;
                        }
                    }
                }
            }
        }
        if ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            if let Some(id) = kb_focused_id {
                ctx.memory_mut(|memory| memory.surrender_focus(id));
            }
            kb_focused_entry = None;
            kb_focused_id = None;
        }
    }

    let scroll_row = kb_pending_scroll.as_ref().and_then(|folder| {
        display_rows.iter().position(|row| match row {
            DisplayRow::Entry(index) => dirs_equal(&entries[*index].folder, folder),
            DisplayRow::Group(_) => false,
        })
    });

    let mut header_cells: Vec<egui::Rect> = Vec::new();
    let mut entry_rects: Vec<(usize, egui::Rect)> = Vec::new();
    let mut list_body_rect = egui::Rect::NOTHING;
    let mut pending_assignments: Vec<(FfmpegFeature, Option<String>)> = Vec::new();
    let mut focused_entry_this_frame: Option<String> = None;
    let mut focused_id_this_frame: Option<egui::Id> = None;

    let _ = widgets::list_shell_frame(&theme).show(ui, |ui| {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            crate::table_layout::TableVisuals {
                selectable_labels: Some(false),
                hover_bg: Some(egui::Color32::TRANSPARENT),
                hover_weak_bg: Some(egui::Color32::TRANSPARENT),
                row_selected_bg: Some(egui::Color32::TRANSPARENT),
                ..Default::default()
            }
            .apply(ui);

            let mut builder = egui_extras::TableBuilder::new(ui)
                .id_salt("settings-ffmpeg-versions-table")
                .sense(egui::Sense::click_and_drag())
                .striped(false)
                .resizable(false)
                .vscroll(true)
                .min_scrolled_height(0.0)
                .max_scroll_height(body_max_height)
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .auto_shrink([false, false]);
            if let Some(row) = scroll_row {
                builder = builder.scroll_to_row(row, None);
            }
            for column in &columns {
                builder = builder.column(extras_column(column));
            }
            let table = builder.header(header_height, |mut header| {
                for column in &columns {
                    header.col(|ui| {
                        let rect = ui.max_rect();
                        header_cells.push(rect);
                        ui.add_space(widgets::DYN_TABLE_CELL_PADDING_LEFT);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(column.title)
                                    .size(theme.font_body)
                                    .color(theme.text),
                            )
                            .selectable(false),
                        );
                    });
                }
            });
            let body_output = table.body(|mut body| {
                let body_viewport = body.max_rect();
                #[cfg(test)]
                if crate::layout_probe::is_enabled() {
                    crate::layout_probe::record_bounds(
                        "version_table_body",
                        || "版本表表体".to_owned(),
                        body_viewport,
                    );
                }
                let row_painter = body
                    .ui_mut()
                    .painter()
                    .clone()
                    .with_clip_rect(body_viewport);
                let height_iter = heights.iter().copied();
                body.heterogeneous_rows(height_iter, |mut row| {
                    let display_index = row.index();
                    let Some(display_row) = display_rows.get(display_index).copied() else {
                        return;
                    };
                    match display_row {
                        DisplayRow::Group(group) => {
                            for column_index in 0..columns.len() {
                                row.col(|ui| {
                                    if column_index == 0 {
                                        ui.add_space(widgets::DYN_TABLE_CELL_PADDING_LEFT);
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(group.title())
                                                    .size(theme.font_body)
                                                    .strong()
                                                    .color(theme.accent),
                                            )
                                            .selectable(false),
                                        );
                                    }
                                });
                            }
                        }
                        DisplayRow::Entry(entry_index) => {
                            let entry = &entries[entry_index];
                            let slot = row_painter.add(egui::Shape::Noop);
                            let mut row_cells = egui::Rect::NOTHING;
                            row.col(|ui| {
                                row_cells = row_cells.union(ui.max_rect());
                                ui.add_space(widgets::DYN_TABLE_CELL_PADDING_LEFT);
                                let available = (ui.available_width() - 4.0).max(0.0);
                                let version_color = if entry.available {
                                    theme.success
                                } else {
                                    theme.error
                                };
                                let path_text = middle_ellipsized(
                                    ui,
                                    &entry.folder,
                                    available,
                                    theme.font_small,
                                    theme.text_secondary,
                                );
                                // 版本号与路径合并为一个两行 LayoutJob Label：作为单个控件由
                                // TableBuilder 的 cell_layout(left_to_right(Align::Center)) 整块
                                // 垂直居中；此前用 `ui.vertical` 子块会被顶到行顶。
                                let version_format = egui::TextFormat::simple(
                                    egui::FontId::proportional(theme.font_body),
                                    version_color,
                                );
                                let path_format = egui::TextFormat::simple(
                                    egui::FontId::proportional(theme.font_small),
                                    theme.text_secondary,
                                );
                                let mut job = egui::text::LayoutJob::default();
                                job.wrap.max_width = available;
                                job.wrap.max_rows = 2;
                                job.wrap.break_anywhere = true;
                                job.append(entry.version_text(), 0.0, version_format.clone());
                                job.append("\n", 0.0, version_format);
                                job.append(&path_text, 0.0, path_format);
                                let _label_response = ui
                                    .add(egui::Label::new(job).wrap().selectable(false))
                                    .on_hover_text(entry.folder.clone());
                                #[cfg(test)]
                                if crate::layout_probe::is_enabled() {
                                    crate::layout_probe::record_bounds(
                                        "version_source_text",
                                        || entry.folder.clone(),
                                        _label_response.rect,
                                    );
                                }
                            });
                            row.col(|ui| {
                                row_cells = row_cells.union(ui.max_rect());
                                ui.add_space(widgets::DYN_TABLE_CELL_PADDING_LEFT);
                                let available = (ui.available_width() - 4.0).max(0.0);
                                let names: Vec<&str> = entry
                                    .components
                                    .iter()
                                    .map(|component| component.base_name())
                                    .collect();
                                let (text, color) = if names.is_empty() {
                                    ("—".to_owned(), theme.text_weak)
                                } else {
                                    (names.join("、"), theme.text)
                                };
                                let shown = widgets::ellipsize(
                                    ui,
                                    &text,
                                    available,
                                    Some(egui::FontId::proportional(theme.font_body)),
                                );
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(shown)
                                            .size(theme.font_body)
                                            .color(color),
                                    )
                                    .selectable(false),
                                )
                                .on_hover_text(text);
                            });
                            row.col(|ui| {
                                row_cells = row_cells.union(ui.max_rect());
                                ui.add_space(widgets::DYN_TABLE_CELL_PADDING_LEFT);
                                if entry.shared {
                                    status_badge(ui, "共享 (Shared)", StatusTone::Warning);
                                } else {
                                    status_badge(ui, "独立", StatusTone::Neutral);
                                }
                            });
                            row.col(|ui| {
                                row_cells = row_cells.union(ui.max_rect());
                                ui.add_space(widgets::DYN_TABLE_CELL_PADDING_LEFT);
                                let available = (ui.available_width() - 4.0).max(0.0);
                                let (text, weak) = used_features_text(&settings, &entry.folder);
                                let color = if weak { theme.text_weak } else { theme.text };
                                let shown = widgets::ellipsize(
                                    ui,
                                    &text,
                                    available,
                                    Some(egui::FontId::proportional(theme.font_body)),
                                );
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(shown)
                                            .size(theme.font_body)
                                            .color(color),
                                    )
                                    .selectable(false),
                                )
                                .on_hover_text(text);
                            });

                            let response = row.response();
                            // 用四列单元格矩形并集作为整行矩形（与共享表格 `DynTableRow`
                            // 同口径）；`row.response().rect` 可能含表格空白/滚动槽而越出表体。
                            let row_rect = if row_cells.is_positive() {
                                row_cells
                            } else {
                                response.rect
                            };
                            record_rect(&format!("ffmpeg.entry.{}", entry.folder), row_rect);
                            let is_selected = selected
                                .as_deref()
                                .is_some_and(|selected| dirs_equal(selected, &entry.folder));
                            let highlight_rect = version_row_highlight_rect(row_rect);
                            #[cfg(test)]
                            if crate::layout_probe::is_enabled() {
                                crate::layout_probe::record_bounds(
                                    "version_row",
                                    || entry.folder.clone(),
                                    row_rect,
                                );
                                if is_selected || response.hovered() {
                                    crate::layout_probe::record_bounds(
                                        "version_row_highlight",
                                        || entry.folder.clone(),
                                        highlight_rect,
                                    );
                                }
                            }
                            if is_selected || response.hovered() {
                                let fill = if is_selected {
                                    theme.list_surface_row_selected
                                } else {
                                    theme.list_surface_row_hover
                                };
                                row_painter.set(
                                    slot,
                                    egui::Shape::rect_filled(
                                        highlight_rect,
                                        egui::CornerRadius::same(theme.table_row_radius),
                                        fill,
                                    ),
                                );
                            }
                            if row_rect.is_positive() {
                                entry_rects.push((entry_index, row_rect));
                            }
                            if response.clicked() {
                                selected = Some(entry.folder.clone());
                                response.request_focus();
                            }
                            if kb_pending_focus
                                .as_deref()
                                .is_some_and(|folder| dirs_equal(folder, &entry.folder))
                            {
                                response.request_focus();
                                kb_pending_focus = None;
                            }
                            if response.has_focus() {
                                focused_entry_this_frame = Some(entry.folder.clone());
                                focused_id_this_frame = ctx.memory(|memory| memory.focused());
                            }
                            if response.secondary_clicked() {
                                selected = Some(entry.folder.clone());
                                response.request_focus();
                            }
                            if response.drag_started()
                                && entry.group == VersionGroup::Custom
                                && is_registered_custom(&settings, &entry.folder)
                            {
                                drag_source = Some(entry.folder.clone());
                                selected = Some(entry.folder.clone());
                            }
                            // 右键菜单：点击功能项不关闭（CloseOnClickOutside），可连续切换多个功能。
                            if response.secondary_clicked() || response.context_menu_opened() {
                                egui::Popup::context_menu(&response)
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                    .show(|ui| {
                                        render_feature_menu(
                                            ui,
                                            &settings,
                                            entry,
                                            &mut pending_assignments,
                                        );
                                    });
                            }
                            // 键盘菜单（Shift+F10 / 菜单键）：与右键菜单同一份内容。
                            if kb_menu_entry
                                .as_deref()
                                .is_some_and(|folder| dirs_equal(folder, &entry.folder))
                            {
                                let mut open = kb_menu_open;
                                egui::Popup::menu(&response)
                                    .open_bool(&mut open)
                                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                                    .show(|ui| {
                                        render_feature_menu(
                                            ui,
                                            &settings,
                                            entry,
                                            &mut pending_assignments,
                                        );
                                    });
                                kb_menu_open = open;
                                if !open {
                                    kb_menu_entry = None;
                                }
                            }
                        }
                    }
                });
            });
            list_body_rect = body_output.inner_rect;
            crate::wheel::record_scroll_target(
                ui,
                &body_output,
                crate::wheel::TargetKind::Rows,
                entry_height,
            );
        });
    });

    // 表头分隔线（与共享表格同主题 token：2px 列表分隔色、底部横线左右缩进、竖线不伸到圆角）。
    if let (Some(first), Some(last)) = (header_cells.first().copied(), header_cells.last().copied())
    {
        let painter = ui.painter();
        let separator = theme.list_header_separator;
        for pair in header_cells.windows(2) {
            let x = pair[1].left();
            let line_rect = egui::Rect::from_min_max(
                egui::pos2(x - 1.0, first.top() + 4.0),
                egui::pos2(x + 1.0, first.bottom() - 4.0),
            );
            painter.rect_filled(line_rect, egui::CornerRadius::ZERO, separator);
        }
        let bottom_line = egui::Rect::from_min_max(
            egui::pos2(first.left() + 10.0, last.bottom() - 2.0),
            egui::pos2(last.right() - 10.0, last.bottom()),
        );
        painter.rect_filled(bottom_line, egui::CornerRadius::ZERO, separator);
    }

    // 拖动排序：前景插入指示线 + 释放提交（仅自定义组已登记目录）。
    if let Some(source) = drag_source.clone() {
        let pointer = ui.input(|input| input.pointer.hover_pos());
        let mut target: Option<(String, bool)> = None;
        if let Some(pointer) = pointer {
            for (entry_index, rect) in &entry_rects {
                if !rect.y_range().contains(pointer.y) {
                    continue;
                }
                let entry = &entries[*entry_index];
                if entry.group != VersionGroup::Custom
                    || !is_registered_custom(&settings, &entry.folder)
                {
                    break;
                }
                let before = pointer.y < rect.center().y;
                let y = if before { rect.top() } else { rect.bottom() };
                let painter = ui.ctx().layer_painter(egui::LayerId::new(
                    egui::Order::Foreground,
                    egui::Id::unique("ffmpeg-versions-drag-insert-line"),
                ));
                let left = list_body_rect.left();
                let right = list_body_rect.right();
                painter.hline(
                    egui::Rangef::new(left, right),
                    y,
                    egui::Stroke::new(2.0, theme.accent),
                );
                target = Some((entry.folder.clone(), before));
                break;
            }
        }
        if ui.input(|input| input.pointer.any_released()) {
            if let Some((target_folder, before)) = target {
                move_custom_relative(state, &source, &target_folder, before, cmd_tx, outcome);
            }
            drag_source = None;
        }
    }

    // 写回页面状态（所有借用结束后）。
    state.ffmpeg_versions.selected = selected;
    state.ffmpeg_versions.drag_source = drag_source;
    state.ffmpeg_versions.kb_focused_entry = focused_entry_this_frame.or(kb_focused_entry);
    state.ffmpeg_versions.kb_focused_id = focused_id_this_frame.or(kb_focused_id);
    state.ffmpeg_versions.kb_menu_entry = kb_menu_entry;
    state.ffmpeg_versions.kb_menu_open = kb_menu_open;
    state.ffmpeg_versions.kb_pending_focus = kb_pending_focus;
    if kb_pending_scroll.is_some() {
        state.ffmpeg_versions.kb_pending_scroll = None;
    }

    // 右键菜单点击：应用分配/取消分配并立即保存（不重扫）。
    if !pending_assignments.is_empty() {
        let mut changed = false;
        for (feature, dir) in pending_assignments {
            state
                .settings
                .ffmpeg_versions
                .set_feature_dir(feature, dir.as_deref());
            changed = true;
        }
        if changed {
            outcome.changed = true;
            outcome.save_requested = true;
            apply_settings_change(state, cmd_tx, false);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavAction {
    Up,
    Down,
    Home,
    End,
    PageUp,
    PageDown,
    Menu,
}

fn render_feature_menu(
    ui: &mut egui::Ui,
    settings: &FfmpegVersionSettings,
    entry: &FfmpegVersionEntry,
    pending: &mut Vec<(FfmpegFeature, Option<String>)>,
) {
    menu_item(ui, MENU_FALLBACK_NOTE, false, None);
    menu_separator(ui);
    for item in feature_menu_items(settings, entry) {
        let response = menu_item_checked(
            ui,
            &item.label,
            item.checked,
            item.enabled,
            item.disabled_reason.as_deref(),
        );
        if response.clicked() {
            if item.checked {
                pending.push((item.feature, None));
            } else if item.enabled {
                pending.push((item.feature, Some(entry.folder.clone())));
            }
        }
    }
}

/// 长路径中间省略（保留开头与结尾）；返回展示文本，完整路径由调用方 tooltip 提供。
fn middle_ellipsized(
    ui: &egui::Ui,
    text: &str,
    max_width: f32,
    font_size: f32,
    color: egui::Color32,
) -> String {
    let font = egui::FontId::proportional(font_size);
    let measure = |candidate: &str| {
        ui.painter()
            .layout_no_wrap(candidate.to_owned(), font.clone(), color)
            .size()
            .x
    };
    if max_width <= 0.0 || text.is_empty() || measure(text) <= max_width {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut prefix = chars.len() / 2;
    let mut suffix = chars.len() - prefix;
    loop {
        let mut candidate = String::new();
        candidate.extend(&chars[..prefix]);
        candidate.push('…');
        candidate.extend(&chars[chars.len() - suffix..]);
        if measure(&candidate) <= max_width {
            return candidate;
        }
        if prefix == 0 && suffix == 0 {
            return "…".to_owned();
        }
        if prefix >= suffix && prefix > 0 {
            prefix -= 1;
        } else if suffix > 0 {
            suffix -= 1;
        } else {
            prefix -= 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    use ffmpegfreeui_rs_core::ffmpeg::FfmpegComponent;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn entry(folder: &str, group: VersionGroup) -> FfmpegVersionEntry {
        FfmpegVersionEntry {
            folder: folder.to_owned(),
            group,
            version: Some("9.0.0".to_owned()),
            components: vec![
                FfmpegComponent::Ffmpeg,
                FfmpegComponent::Ffprobe,
                FfmpegComponent::Ffplay,
            ],
            shared: false,
            available: true,
        }
    }

    #[test]
    fn ffmpeg_versions_scan_state_machine_generation_cancel() {
        let mut page = FfmpegVersionsPageState::default();
        assert!(!page.scanning && !page.scan_started);
        let gen1 = page.begin_scan_if_needed().expect("首次进入应启动扫描");
        assert_eq!(gen1, 1);
        assert!(page.scanning && page.scan_started);
        let flag1 = page.cancel.clone().expect("应有取消标志");
        assert!(!flag1.load(Ordering::Relaxed));
        assert_eq!(page.begin_scan_if_needed(), None, "已启动时不重复扫描");

        // 重启扫描：旧代次取消、代次 +1。
        let gen2 = page.start_scan();
        assert_eq!(gen2, 2);
        assert!(flag1.load(Ordering::Relaxed), "旧扫描应被取消");
        assert!(page.scanning && page.scan_started);

        let entries = vec![entry("/opt/a", VersionGroup::Custom)];
        // 过期结果（旧代次）丢弃，且不终止当前扫描。
        assert_eq!(
            page.handle_result(gen1, FfmpegVersionScanResult::Entries(entries.clone())),
            None
        );
        assert!(page.entries.is_empty(), "旧代次结果不得覆盖列表");
        assert!(page.scanning, "过期结果不得结束当前扫描");

        // 离开页面：取消当前扫描并标记未启动；迟到结果丢弃。
        let flag2 = page.cancel.clone().expect("应有当前取消标志");
        page.leave();
        assert!(flag2.load(Ordering::Relaxed));
        assert!(!page.scanning && !page.scan_started);
        assert_eq!(
            page.handle_result(gen2, FfmpegVersionScanResult::Entries(entries.clone())),
            None
        );
        assert!(page.entries.is_empty(), "离开后迟到结果应丢弃");

        // 再次进入：新代次；成功后按目录匹配保留选中项。
        let gen3 = page.begin_scan_if_needed().expect("重新进入应再次扫描");
        assert_eq!(gen3, 3);
        page.selected = Some("/opt/a".to_owned());
        assert_eq!(
            page.handle_result(gen3, FfmpegVersionScanResult::Entries(entries.clone())),
            None
        );
        assert!(!page.scanning && page.error.is_none());
        assert_eq!(page.entries, entries);
        assert_eq!(page.selected.as_deref(), Some("/opt/a"));

        // 新结果中选中目录消失 → 清空选择。
        let gen4 = page.start_scan();
        page.selected = Some("/opt/gone".to_owned());
        let replaced = vec![entry("/opt/b", VersionGroup::Environment)];
        page.handle_result(gen4, FfmpegVersionScanResult::Entries(replaced.clone()));
        assert!(page.selected.is_none(), "选中行消失应清空选择");
        assert_eq!(page.entries, replaced);

        // 失败：保留旧列表、记录错误并返回通知文本。
        let gen5 = page.start_scan();
        let before = page.entries.clone();
        let error =
            page.handle_result(gen5, FfmpegVersionScanResult::Failed("线程失败".to_owned()));
        assert_eq!(error.as_deref(), Some("扫描 FFmpeg 版本失败：线程失败"));
        assert_eq!(
            page.error.as_deref(),
            Some("扫描 FFmpeg 版本失败：线程失败")
        );
        assert_eq!(page.entries, before, "失败时保留旧列表");
        assert!(!page.scanning);

        // 当前代次被取消：静默结束，无错误。
        let gen6 = page.start_scan();
        page.error = Some("旧错误".to_owned());
        assert_eq!(
            page.handle_result(gen6, FfmpegVersionScanResult::Cancelled),
            None
        );
        assert!(!page.scanning);
        assert_eq!(
            page.error.as_deref(),
            Some("旧错误"),
            "取消不清空旧错误字段"
        );
    }

    #[cfg(unix)]
    fn write_tools(dir: &std::path::Path, names: &[&str]) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).expect("创建工具目录");
        for name in names {
            let path = dir.join(name);
            std::fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("写测试脚本");
            let mut permissions = std::fs::metadata(&path).expect("元数据").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&path, permissions).expect("设置可执行权限");
        }
    }

    #[cfg(not(unix))]
    fn write_tools(dir: &std::path::Path, names: &[&str]) {
        std::fs::create_dir_all(dir).expect("创建工具目录");
        for name in names {
            std::fs::write(dir.join(name), b"").expect("写测试文件");
        }
    }

    fn collect_text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    egui::Rect::from_min_size(text.pos, text.galley.size()),
                )),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    #[test]
    fn ffmpeg_versions_context_menu_toggles_feature_without_closing() {
        let (cmd_tx, _cmd_rx) = mpsc::channel::<UiCommand>();
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-versions-menu-{}",
                std::process::id()
            ))),
            Settings::default(),
        );
        state
            .settings
            .ffmpeg_versions
            .add_custom_dir("/opt/custom/ffmpeg");
        state.ffmpeg_versions.entries = vec![entry("/opt/custom/ffmpeg", VersionGroup::Custom)];
        state.settings_page = crate::state::SettingsPage::FfmpegVersions;
        state.page = crate::state::Page::Settings;
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 1100.0));
        let run = |events: Vec<egui::Event>, state: &mut AppState| {
            let input = egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                crate::pages::settings::show(state, ui, &cmd_tx);
            });
            let rects = collect_text_rects(&output);
            output.textures_delta.clear();
            rects
        };
        let press = |pos: egui::Pos2, button: egui::PointerButton, pressed: bool| {
            egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }
        };

        // 首帧定位行文本，右键打开菜单。
        let rects = run(Vec::new(), &mut state);
        let row_anchor = rects
            .iter()
            .find(|(text, _)| text.lines().next() == Some("9.0.0"))
            .map(|(_, rect)| *rect)
            .expect("应渲染版本行");
        let row_point = egui::pos2(row_anchor.left() + 40.0, row_anchor.center().y + 6.0);
        let _ = run(vec![egui::Event::PointerMoved(row_point)], &mut state);
        let _ = run(
            vec![press(row_point, egui::PointerButton::Secondary, true)],
            &mut state,
        );
        let _ = run(
            vec![press(row_point, egui::PointerButton::Secondary, false)],
            &mut state,
        );
        let rects = run(Vec::new(), &mut state);
        assert!(
            rects
                .iter()
                .any(|(text, _)| text.contains("未指定功能的版本时")),
            "右键应打开功能分配菜单：{rects:#?}"
        );
        for title in [
            "主要编码任务",
            "媒体信息",
            "调试播放器",
            "合并",
            "混流",
            "抽流",
            "质量评测",
            "比特率可视化",
        ] {
            assert!(
                rects.iter().any(|(text, _)| text.trim() == title),
                "菜单应列出功能「{title}」：{rects:#?}"
            );
        }
        let _ = run(Vec::new(), &mut state);
        let rects = run(Vec::new(), &mut state);
        let media_item = rects
            .iter()
            .find(|(text, _)| text.trim() == "媒体信息")
            .map(|(_, rect)| *rect)
            .expect("菜单应保持打开并渲染功能项");
        let item_point = media_item.center();
        // 点击「媒体信息」：分配并保持菜单打开（可连续切换）。
        let _ = run(
            vec![
                egui::Event::PointerMoved(item_point),
                press(item_point, egui::PointerButton::Primary, true),
            ],
            &mut state,
        );
        let rects = run(
            vec![press(item_point, egui::PointerButton::Primary, false)],
            &mut state,
        );
        assert_eq!(
            state
                .settings
                .ffmpeg_versions
                .assigned_dir(ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature::MediaInfo),
            Some("/opt/custom/ffmpeg"),
            "点击功能项应把当前行目录分配给该功能"
        );
        assert!(
            rects
                .iter()
                .any(|(text, _)| text.contains("未指定功能的版本时")),
            "点击功能项后菜单不应自动关闭：{rects:#?}"
        );
        let rects = run(Vec::new(), &mut state);
        assert!(
            rects
                .iter()
                .any(|(text, _)| text.contains("√ 媒体信息") || text.trim() == "√ 媒体信息"),
            "菜单应刷新为已勾选状态：{rects:#?}"
        );
        // Esc 关闭菜单。
        let escape = egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = run(vec![escape], &mut state);
        let rects = run(Vec::new(), &mut state);
        assert!(
            !rects
                .iter()
                .any(|(text, _)| text.contains("未指定功能的版本时")),
            "Esc 应关闭功能菜单"
        );
    }

    #[test]
    fn ffmpeg_versions_web_hides_debug_player_from_visible_list_menus_and_feature_text() {
        // 原生 8 项：顺序与 ALL_FFMPEG_FEATURES 一致，含调试播放器。
        assert_eq!(visible_features_for(false), ALL_FFMPEG_FEATURES.to_vec());
        // Web 7 项：隐藏调试播放器，其余顺序不变。
        let web = visible_features_for(true);
        assert_eq!(
            web,
            vec![
                FfmpegFeature::PrimaryEncode,
                FfmpegFeature::MediaInfo,
                FfmpegFeature::Concat,
                FfmpegFeature::Mux,
                FfmpegFeature::Extract,
                FfmpegFeature::Quality,
                FfmpegFeature::Bitrate,
            ]
        );
        assert_eq!(web_visible_features(), web);
        let web_titles: Vec<&str> = web.iter().map(|feature| feature.title()).collect();
        assert_eq!(
            web_titles,
            [
                "主要编码任务",
                "媒体信息",
                "合并",
                "混流",
                "抽流",
                "质量评测",
                "比特率可视化",
            ]
        );
        assert!(!web.contains(&FfmpegFeature::DebugPlayer));

        // 右键/键盘菜单共用模型：原生 8 项含调试播放器；Web 7 项且任何标签都不含它。
        let settings = FfmpegVersionSettings::default();
        let custom = entry("/opt/custom/ffmpeg", VersionGroup::Custom);
        let native_items = feature_menu_items_for(&settings, &custom, false);
        assert_eq!(native_items.len(), 8);
        assert_eq!(native_items[2].feature, FfmpegFeature::DebugPlayer);
        assert_eq!(native_items[2].label, "调试播放器");
        let web_items = feature_menu_items_for(&settings, &custom, true);
        assert_eq!(web_items.len(), 7);
        assert!(
            web_items
                .iter()
                .all(|item| item.feature != FfmpegFeature::DebugPlayer
                    && !item.label.contains("调试播放器")),
            "Web 菜单模型不得暴露调试播放器：{web_items:?}"
        );
        let web_menu_titles: Vec<&str> =
            web_items.iter().map(|item| item.feature.title()).collect();
        assert_eq!(web_menu_titles, web_titles);

        // 旧设置残留 debug_player 分配：Web 不崩溃、不显示；原生仍显示该分配。
        let mut legacy = FfmpegVersionSettings::default();
        legacy.set_feature_dir(FfmpegFeature::DebugPlayer, Some("/opt/custom/ffmpeg"));
        assert_eq!(
            explicit_features_for(&legacy, "/opt/custom/ffmpeg", false),
            vec![FfmpegFeature::DebugPlayer]
        );
        assert!(
            explicit_features_for(&legacy, "/opt/custom/ffmpeg", true).is_empty(),
            "Web 不应列出已隐藏的调试播放器分配"
        );
        assert_eq!(
            used_features_text_for(&legacy, "/opt/custom/ffmpeg", true).0,
            "未分配"
        );
        assert_eq!(
            used_features_text_for(&legacy, "/opt/custom/ffmpeg", false).0,
            "调试播放器"
        );
        let legacy_web_items = feature_menu_items_for(&legacy, &custom, true);
        assert_eq!(legacy_web_items.len(), 7);
        assert!(
            legacy_web_items
                .iter()
                .all(|item| item.feature != FfmpegFeature::DebugPlayer
                    && !item.label.contains("调试播放器")),
            "旧分配存在时 Web 菜单仍不得暴露调试播放器：{legacy_web_items:?}"
        );
    }

    #[test]
    fn ffmpeg_versions_add_remove_reset_and_custom_reorder() {
        let _guard = crate::state::runtime_ffmpeg_test_lock();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-versions-page-{}-{nanos}",
            std::process::id()
        ));
        let dir_a = root.join("a");
        let dir_b = root.join("b");
        let empty = root.join("empty");
        write_tools(&dir_a, &["ffmpeg", "ffprobe", "ffplay"]);
        write_tools(&dir_b, &["ffmpeg", "ffprobe", "ffplay"]);
        std::fs::create_dir_all(&empty).expect("创建空目录");

        let (cmd_tx, cmd_rx) = mpsc::channel::<UiCommand>();
        let mut state = AppState::new(DataPaths::from_root(root.join("data")), Settings::default());
        // 模拟启动时已应用 Primary 解析结果（添加自定义目录本身不应改变 Primary）。
        let primary_changed = state.apply_ffmpeg_version_settings();
        assert!(primary_changed, "首次应用应写入 Primary 结果");
        let mut outcome = FfmpegVersionsOutcome::default();

        // 添加：目录识别 → 登记自定义 → 保存并触发扫描。
        add_ffmpeg_folders(
            &mut state,
            &[dir_a.clone(), dir_b.clone()],
            &mut outcome,
            &cmd_tx,
        );
        assert_eq!(state.settings.ffmpeg_versions.custom_dirs.len(), 2);
        assert!(outcome.changed && outcome.save_requested);
        assert!(
            state
                .notifications
                .back()
                .is_some_and(|notice| notice.text.contains("已识别 2 个 FFmpeg 目录"))
        );
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(UiCommand::ScanFfmpegVersions { generation: 1 })
        ));
        assert!(state.ffmpeg_versions.scanning && state.ffmpeg_versions.scan_started);

        // 无组件目录：提示但不变更设置。
        let mut no_component = FfmpegVersionsOutcome::default();
        add_ffmpeg_folders(
            &mut state,
            std::slice::from_ref(&empty),
            &mut no_component,
            &cmd_tx,
        );
        assert!(!no_component.changed && !no_component.save_requested);
        assert_eq!(state.settings.ffmpeg_versions.custom_dirs.len(), 2);
        let no_component_text =
            with_no_component_hint("这个文件夹中没有 ffmpeg、ffprobe 或 ffplay");
        assert_eq!(
            state
                .notifications
                .back()
                .map(|notice| notice.text.as_str()),
            Some(no_component_text.as_str())
        );
        assert!(cmd_rx.try_recv().is_err(), "未识别到目录不触发扫描/保存");

        // 重置功能：清除该目录所有显式分配，保留自定义登记。
        let folder_a = state.settings.ffmpeg_versions.custom_dirs[0].clone();
        let folder_b = state.settings.ffmpeg_versions.custom_dirs[1].clone();
        state
            .settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&folder_a));
        state
            .settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Mux, Some(&folder_a));
        let mut reset_outcome = FfmpegVersionsOutcome::default();
        reset_folder_features(&mut state, &folder_a, &cmd_tx, &mut reset_outcome);
        assert!(
            state
                .settings
                .ffmpeg_versions
                .assigned_dir(FfmpegFeature::PrimaryEncode)
                .is_none()
        );
        assert!(
            state
                .settings
                .ffmpeg_versions
                .assigned_dir(FfmpegFeature::Mux)
                .is_none()
        );
        assert!(
            state
                .settings
                .ffmpeg_versions
                .custom_dirs
                .contains(&folder_a)
        );
        assert!(reset_outcome.changed && reset_outcome.save_requested);

        // 移除：清登记与分配；选中该行时清空选择；触发重扫。
        state.ffmpeg_versions.selected = Some(folder_b.clone());
        state.ffmpeg_versions.scanning = false;
        state.ffmpeg_versions.scan_started = false;
        let mut remove_outcome = FfmpegVersionsOutcome::default();
        remove_custom_folder(&mut state, &folder_b, &cmd_tx, &mut remove_outcome);
        assert_eq!(
            state.settings.ffmpeg_versions.custom_dirs,
            vec![folder_a.clone()]
        );
        assert!(state.ffmpeg_versions.selected.is_none());
        assert!(state.ffmpeg_versions.scanning, "移除后应重新扫描");
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(UiCommand::ScanFfmpegVersions { .. })
        ));

        // F3/F4：仅自定义已登记行；移动后保持选中、更新列表顺序并保存。
        state.settings.ffmpeg_versions.add_custom_dir(&folder_b);
        state
            .settings
            .ffmpeg_versions
            .set_custom_order(&[folder_a.clone(), folder_b.clone()]);
        state.ffmpeg_versions.entries = vec![
            entry(&folder_a, VersionGroup::Custom),
            entry(&folder_b, VersionGroup::Custom),
        ];
        state.ffmpeg_versions.scanning = false;
        state.ffmpeg_versions.scan_started = false;
        state.ffmpeg_versions.selected = Some(folder_b.clone());
        let mut reorder_outcome = FfmpegVersionsOutcome::default();
        move_selected_custom(&mut state, true, &cmd_tx, &mut reorder_outcome);
        assert_eq!(
            state.settings.ffmpeg_versions.custom_dirs,
            vec![folder_b.clone(), folder_a.clone()]
        );
        let folders: Vec<&str> = state
            .ffmpeg_versions
            .entries
            .iter()
            .map(|entry| entry.folder.as_str())
            .collect();
        assert_eq!(folders, vec![folder_b.as_str(), folder_a.as_str()]);
        assert_eq!(
            state.ffmpeg_versions.selected.as_deref(),
            Some(folder_b.as_str())
        );
        assert!(reorder_outcome.changed && reorder_outcome.save_requested);
        // 已在最前时上移越界不动。
        let mut out_of_bounds = FfmpegVersionsOutcome::default();
        move_selected_custom(&mut state, true, &cmd_tx, &mut out_of_bounds);
        assert!(!out_of_bounds.changed);
        assert_eq!(
            state.settings.ffmpeg_versions.custom_dirs,
            vec![folder_b.clone(), folder_a.clone()]
        );

        // 非自定义行（当前目录组）不参与 F3/F4。
        state.ffmpeg_versions.entries = vec![entry("/opt/current", VersionGroup::CurrentDir)];
        state.ffmpeg_versions.selected = Some("/opt/current".to_owned());
        let mut current_outcome = FfmpegVersionsOutcome::default();
        move_selected_custom(&mut state, false, &cmd_tx, &mut current_outcome);
        assert!(!current_outcome.changed);

        // 拖动相对移动：把 b 移到 a 之后。
        state
            .settings
            .ffmpeg_versions
            .set_custom_order(&[folder_b.clone(), folder_a.clone()]);
        state.ffmpeg_versions.scanning = false;
        state.ffmpeg_versions.entries = vec![
            entry(&folder_b, VersionGroup::Custom),
            entry(&folder_a, VersionGroup::Custom),
        ];
        let mut drag_outcome = FfmpegVersionsOutcome::default();
        move_custom_relative(
            &mut state,
            &folder_b,
            &folder_a,
            false,
            &cmd_tx,
            &mut drag_outcome,
        );
        assert_eq!(
            state.settings.ffmpeg_versions.custom_dirs,
            vec![folder_a, folder_b]
        );
        assert!(drag_outcome.changed && drag_outcome.save_requested);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn inline_scan_error_keeps_original_and_adds_chmod_hint_for_permission_errors() {
        let (cmd_tx, _cmd_rx) = mpsc::channel::<UiCommand>();
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-versions-scan-error-{}",
                std::process::id()
            ))),
            Settings::default(),
        );
        state.settings_page = crate::state::SettingsPage::FfmpegVersions;
        state.page = crate::state::Page::Settings;
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1400.0, 1100.0));
        let render_texts = |state: &mut AppState| {
            let mut texts = Vec::new();
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    ..egui::RawInput::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    crate::pages::settings::show(state, ui, &cmd_tx);
                });
                texts = collect_text_rects(&output)
                    .into_iter()
                    .map(|(text, _)| text)
                    .collect();
                output.textures_delta.clear();
            }
            texts
        };

        // Permission denied 扫描错误：内联显示保留原错误，并追加 chmod +x 提示。
        let denied = "扫描 FFmpeg 版本失败：Permission denied (os error 13)";
        state.ffmpeg_versions.error = Some(denied.to_owned());
        let texts = render_texts(&mut state);
        assert!(
            texts.iter().any(|text| text.contains(denied)
                && text.contains("chmod +x")
                && text.contains("ffmpeg")
                && text.contains("ffprobe")
                && text.contains("ffplay")),
            "扫描错误内联应保留原错误并给出 chmod 提示：{texts:#?}"
        );

        // 组件不可执行（非 Permission denied 字样）同样给出提示。
        let not_executable = "扫描 FFmpeg 版本失败：无法运行 FFmpeg 滤镜查询（ffmpeg 不可执行）";
        state.ffmpeg_versions.error = Some(not_executable.to_owned());
        let texts = render_texts(&mut state);
        assert!(
            texts
                .iter()
                .any(|text| text.contains(not_executable) && text.contains("chmod +x")),
            "不可执行错误内联应给出 chmod 提示：{texts:#?}"
        );

        // 非权限类扫描错误保持原文，不追加提示。
        let other = "扫描 FFmpeg 版本失败：线程失败";
        state.ffmpeg_versions.error = Some(other.to_owned());
        let texts = render_texts(&mut state);
        assert!(texts.iter().any(|text| text == other));
        assert!(!texts.iter().any(|text| text.contains("chmod +x")));
    }

    #[test]
    fn web_capability_error_text_keeps_original_and_adds_chmod_hint() {
        let denied = "探测 FFmpeg 能力失败（/opt/ffmpeg）：无法启动 ffmpeg（/opt/ffmpeg）：\
                      Permission denied (os error 13)";
        let text = web_capability_error_text(denied);
        assert!(
            text.starts_with("能力不可用："),
            "沿用现有能力不可用文案，不新增 Web 专属标签：{text}"
        );
        assert!(text.contains(denied), "必须保留原错误信息：{text}");
        assert!(text.contains("chmod +x"), "应给出 chmod 提示：{text}");
        for component in ["ffmpeg", "ffprobe", "ffplay"] {
            assert!(text.contains(component), "应列出组件 {component}：{text}");
        }

        let not_executable = "探测 FFmpeg 能力失败（/opt/ffmpeg）：ffmpeg 不可执行";
        let text = web_capability_error_text(not_executable);
        assert!(text.contains(not_executable));
        assert!(text.contains("chmod +x"));

        // 非权限/不可执行错误保持原文，不追加提示。
        let missing = "探测 FFmpeg 能力失败（/opt/ffmpeg）：No such file or directory (os error 2)";
        let text = web_capability_error_text(missing);
        assert_eq!(text, format!("能力不可用：{missing}"));
        assert!(!text.contains("chmod +x"));
    }

    #[test]
    fn no_component_warning_keeps_original_and_adds_chmod_hint() {
        let original = "这个文件夹中没有 ffmpeg、ffprobe 或 ffplay";
        let text = with_no_component_hint(original);
        assert!(text.starts_with(original), "必须保留原提示信息：{text}");
        assert!(text.contains("chmod +x"), "应给出 chmod 提示：{text}");
        for component in ["ffmpeg", "ffprobe", "ffplay"] {
            assert!(text.contains(component), "应列出组件 {component}：{text}");
        }
        assert!(
            text.contains("缺少执行权限"),
            "应与已有权限提示使用同一说明：{text}"
        );
        assert_eq!(
            with_no_component_hint(text.clone()),
            text,
            "已带提示的消息应幂等，不重复追加"
        );
    }
}
