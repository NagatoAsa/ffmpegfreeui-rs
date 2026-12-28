//! 预设管理：来源、保存新预设/覆盖保存/复制、导入/导出、拖拽排序、变更名称/备注、
//! 重置整个面板与只读预览。
//!
//! 对齐 3FUI 6.6.8 `Form_v6_参数面板_预设管理(.Designer).vb`：
//! - 工具条两行：来源 + `保存新预设` + `额外保存输出位置` + `导入` + `导出` +
//!   `重置整个面板`；第二行：`复制` + `覆盖保存当前` + 预设名称 + `变更名称`；
//!   底部：预设备注 + `变更备注`；
//! - 单击列表项 = 预览（右侧参数总览/命令行预览），双击 = 读取到参数面板；
//! - `保存新预设` 永远创建新文件：重名自动追加 `-2`、`-3`…，绝不覆盖已有文件；
//! - `覆盖保存当前` 只对“用户自定义”来源且已选中项可用，执行前二次确认；
//! - 用户来源可拖拽排序（顺序写入 `.preset-order.txt`）；内置/社区来源顺序固定；
//! - 用户/社区预设选中后按 Delete 删除；Linux 无回收站，本实现永久删除且删除前确认。
//!
//! 全部读写操作经 [`PresetBackend`]（原生 = 包装 `PresetStore` 的
//! `LocalPresetBackend`，浏览器 = `HttpPresetBackend`）；本文件不再直接读写预设存储，
//! 通过每帧 `take_events()` 消费后端事件更新列表/当前预设/预览/通知/加载态。
//!
//! 移植差异：三栏比例、提示条位置、Linux 永久删除语义（见 合理差异）。
//! 上游 6.6.8 已移除旧“读取”按钮，加载改为双击列表项；本实现同步移除。

use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

use eframe::egui;

use ffmpegfreeui_rs_core::preset::PresetV6;
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::preset::io::PresetStore;
use ffmpegfreeui_rs_core::preset::overview::OverviewDocument;

use crate::components::overview::{OverviewSurface, OverviewViewConfig, show_document};
use crate::events::UiCommand;
use crate::highlight::{HighlightedText, HighlightedTextStyle};
use crate::pages::preset_panel::{preset_command_preview, preset_overview_lines};
#[cfg(not(target_arch = "wasm32"))]
use crate::remote::presets::LocalPresetBackend;
use crate::remote::presets::{PresetBackend, PresetBackendEvent};
use crate::state::{AppState, PresetListEntry, PresetSource};
use crate::theme::Theme;
use crate::widgets;

/// 预览缓存 key（egui 临时存储，不写入 `AppState`）。
const PREVIEW_KEY: &str = "preset-manager-preview";
/// 待确认操作 key（保存新预设/覆盖保存/加载/重置整个面板/删除）。
const PENDING_KEY: &str = "preset-manager-pending";
/// 拖拽排序临时状态 key（仅用户来源）。
const DRAG_KEY: &str = "preset-manager-drag";
/// 管理页进行中的操作（加载态/重复操作禁用；不写入 `AppState`）。
const OPS_KEY: &str = "preset-manager-pending-ops";
/// 进行中的加载/预览请求意图（`Loaded` 事件据此区分“加载到面板”与“只预览”）。
const REQUESTS_KEY: &str = "preset-manager-load-requests";
/// 删除完成后待选中的旧下标。
const POST_DELETE_KEY: &str = "preset-manager-post-delete";
/// 原生导入/导出文件选择器的触发标记（仅桌面）。
#[cfg(not(target_arch = "wasm32"))]
const IMPORT_TRIGGER_KEY: &str = "preset-manager-import-request";
/// 原生导出文件选择器的触发标记（仅桌面）。
#[cfg(not(target_arch = "wasm32"))]
const EXPORT_TRIGGER_KEY: &str = "preset-manager-export-request";

/// 页面说明（语义对齐上游 Designer:437，按平台差异重写，不照抄文案）。
const PAGE_DESC: &str = "先选择预设来源，双击列表项加载（Tab 聚焦行后 Enter/Space 同效）；用户预设可拖拽排序或 Alt+↑/↓ 调整顺序；Delete 删除选中项（Linux 为永久删除，删除前确认；仅在文本输入框聚焦时不响应）";
/// 保存按钮说明（保存新预设与覆盖保存的语义差异）。
const NOTE_SAVE: &str = "保存新预设会创建新文件（重名自动追加序号，不会覆盖）；覆盖保存当前会改写选中的用户预设文件，需确认";
/// 名称输入框水印。
const WATER_NAME: &str = "这里显示选中的预设项名称，主用于显示完整名称，也可在此直接重命名";
/// 备注输入框水印。
const WATER_NOTE: &str =
    "这里显示选中的预设项备注，备注会在鼠标移上时显示在侧边，如果有相同的名称则会显示一样的";
/// 参数总览预览空态/无选择回退文本。
const PREVIEW_EMPTY_TEXT: &str = "选择预设后显示参数总览";
/// 预览读取中的占位文本。
const PREVIEW_LOADING_TEXT: &str = "正在读取预设…";
/// 预设来源下拉说明。
const SOURCE_TOOLTIP: &str =
    "选择预设来源：开发者内置只读；用户自定义可保存、覆盖与拖拽排序；从社区下载只读";

/// 行 B 名称输入框的最小宽度（再窄就无法辨认完整名称）。
const NAME_ROW_MIN_WIDTH: f32 = 160.0;
/// 行 B 相邻控件间距：item_spacing.x(8)+ 显式 `add_space(8)`。
const NAME_ROW_GAP: f32 = 16.0;
/// 宽度预算的安全余量（文字 galley 的亚像素取整）。
const NAME_ROW_SAFETY: f32 = 4.0;
/// 主区三栏间距（逻辑像素；水平布局已清零 item_spacing，不会重复叠加）。
const MANAGER_COLUMN_GAP: f32 = 10.0;
/// 三栏并排的最小栏宽；低于三栏最小总宽时回退为纵向堆叠。
const MANAGER_MIN_COLUMN_WIDTH: f32 = 180.0;

/// 3FUI `MCB_预设来源` 三项文案(Designer:418-420)。
#[must_use]
pub fn source_label(source: PresetSource) -> &'static str {
    match source {
        PresetSource::Builtin => "开发者内置",
        PresetSource::User => "用户自定义",
        PresetSource::Community => "从社区下载",
    }
}

/// 待确认操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PendingKind {
    /// 保存新预设（确认框显示最终唯一名/请求名称）。
    SaveNew,
    /// 覆盖保存当前预设。
    Overwrite,
    /// 重置整个参数面板（`Default` 仅为 egui 临时数据移除所需的占位值）。
    #[default]
    Reset,
    /// 删除选中预设。
    Delete,
    /// 加载预设到参数面板（当前参数面板有未保存修改时）。
    Load,
}

/// 待确认操作（确认框正文 + 目标名称）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct PendingConfirm {
    kind: PendingKind,
    /// 目标预设名称（重置整个面板时无意义，为空）。
    name: String,
}

impl PendingConfirm {
    /// 确认框正文（语义对齐上游，中文自写）。
    fn message(&self) -> String {
        match self.kind {
            PendingKind::SaveNew => {
                if self.name.trim().is_empty() {
                    "确认新建用户预设（名称将自动生成）？".to_owned()
                } else {
                    format!("确认新建用户预设：{}？", self.name)
                }
            }
            PendingKind::Overwrite => format!("确认覆盖当前预设：{}？", self.name),
            PendingKind::Reset => "确认重置当前参数面板的全部参数？".to_owned(),
            PendingKind::Delete => {
                #[cfg(target_arch = "wasm32")]
                {
                    format!("确认删除预设：{}？（删除后不可恢复）", self.name)
                }
                #[cfg(not(target_arch = "wasm32"))]
                {
                    format!(
                        "确认删除预设：{}？（Linux 为永久删除，不可恢复）",
                        self.name
                    )
                }
            }
            PendingKind::Load => {
                format!("当前参数面板有未保存修改，确认加载预设：{}？", self.name)
            }
        }
    }
}

/// 拖拽排序临时状态：`from` 为拖动项下标，`insert_at` 为插入位置（0..=列表长度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct DragState {
    from: usize,
    insert_at: usize,
}

// ---------------------------------------------------------------------------
// 后端包装 / 临时状态
// ---------------------------------------------------------------------------

/// 预设管理页当前使用的后端。
enum ManagerBackend {
    /// 原生：包装 `PresetStore` 的同步本地后端（保留重名避让名称预览等桌面行为）。
    #[cfg(not(target_arch = "wasm32"))]
    Local(Arc<LocalPresetBackend>),
    /// 浏览器：由 `ui-web` 在启动时安装的 HTTP 后端。
    #[cfg(target_arch = "wasm32")]
    Installed(Arc<dyn PresetBackend>),
}

impl ManagerBackend {
    fn as_trait(&self) -> &dyn PresetBackend {
        match self {
            #[cfg(not(target_arch = "wasm32"))]
            ManagerBackend::Local(backend) => backend.as_ref(),
            #[cfg(target_arch = "wasm32")]
            ManagerBackend::Installed(backend) => backend.as_ref(),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn local(&self) -> &LocalPresetBackend {
        match self {
            ManagerBackend::Local(backend) => backend,
        }
    }

    /// 本地后端可用 `PresetStore::unique_user_name` 预览最终唯一名；
    /// 浏览器端由服务端决定实际名称（`None`，确认框显示请求的基名）。
    fn unique_user_name(&self, base: &str) -> Option<Result<String, String>> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Some(self.local().unique_user_name(base))
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = base;
            None
        }
    }
}

/// 解析当前渲染使用的预设后端（浏览器未安装适配器时返回 `None`）。
fn resolve_backend(_state: &AppState) -> Option<ManagerBackend> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        Some(ManagerBackend::Local(Arc::new(LocalPresetBackend::new(
            PresetStore::new(_state.data.preset_dir.clone()),
        ))))
    }
    #[cfg(target_arch = "wasm32")]
    {
        crate::remote::presets::preset_backend().map(ManagerBackend::Installed)
    }
}

/// 管理页进行中的操作（用于加载态与阻止重复提交 UI）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ManagerPending {
    list: bool,
    load: bool,
    preview: bool,
    save_new: bool,
    overwrite: bool,
    copy: bool,
    delete: bool,
    rename: bool,
    update_note: bool,
    reorder: bool,
}

impl ManagerPending {
    /// 是否有会改动服务端/本机预设存储的操作在进行中。
    fn any_mutation(self) -> bool {
        self.save_new
            || self.overwrite
            || self.copy
            || self.delete
            || self.rename
            || self.update_note
            || self.reorder
    }
}

/// 一次 `request_load` 的用途。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LoadPurpose {
    /// 仅读取选中项预览（不加载到参数面板）。
    Preview,
    /// 加载到参数面板。
    Load,
}

/// 一次加载/预览请求（在途或排队）。
///
/// 后端 `Loaded`/`Failed{action:"load"}` 事件不带请求 id（`Failed` 甚至没有名称），
/// 因此管理页串行化 load 系列请求：同一时刻至多一个在途请求，事件可无歧义归属；
/// 被新意图取代的在途请求标记 `superseded`，其结果（成功或失败）直接忽略。
#[derive(Debug, Clone, PartialEq, Eq)]
struct LoadFlight {
    source: PresetSource,
    name: String,
    purpose: LoadPurpose,
    superseded: bool,
}

/// 进行中的加载/预览请求状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LoadRequests {
    /// 唯一在途的 `request_load`（等待结果）。
    active: Option<LoadFlight>,
    /// 在途请求结束后要发出的最新意图。
    pending: Option<LoadFlight>,
}

fn ops_id() -> egui::Id {
    egui::Id::unique(OPS_KEY)
}

fn requests_id() -> egui::Id {
    egui::Id::unique(REQUESTS_KEY)
}

fn post_delete_id() -> egui::Id {
    egui::Id::unique(POST_DELETE_KEY)
}

fn load_ops(ctx: &egui::Context) -> ManagerPending {
    ctx.data(|data| data.get_temp(ops_id()).unwrap_or_default())
}

fn store_ops(ctx: &egui::Context, ops: ManagerPending) {
    ctx.data_mut(|data| {
        data.insert_temp(ops_id(), ops);
    });
}

fn update_ops(ctx: &egui::Context, update: impl FnOnce(&mut ManagerPending)) {
    let mut ops = load_ops(ctx);
    update(&mut ops);
    store_ops(ctx, ops);
}

fn load_requests(ctx: &egui::Context) -> LoadRequests {
    ctx.data(|data| data.get_temp(requests_id()).unwrap_or_default())
}

fn store_requests(ctx: &egui::Context, requests: LoadRequests) {
    ctx.data_mut(|data| {
        data.insert_temp(requests_id(), requests);
    });
}

fn take_post_delete(ctx: &egui::Context) -> Option<usize> {
    ctx.data_mut(|data| data.remove_temp::<usize>(post_delete_id()))
}

fn store_post_delete(ctx: &egui::Context, index: usize) {
    ctx.data_mut(|data| {
        data.insert_temp(post_delete_id(), index);
    });
}

fn pending_id() -> egui::Id {
    egui::Id::unique(PENDING_KEY)
}

fn drag_id() -> egui::Id {
    egui::Id::unique(DRAG_KEY)
}

fn load_pending(ui: &egui::Ui) -> Option<PendingConfirm> {
    ui.data(|data| data.get_temp(pending_id()))
}

fn store_pending(ui: &egui::Ui, pending: Option<PendingConfirm>) {
    ui.data_mut(|data| match pending {
        Some(pending) => {
            data.insert_temp(pending_id(), pending);
        }
        None => {
            data.remove_temp::<PendingConfirm>(pending_id());
        }
    });
}

fn clear_drag(ui: &egui::Ui) {
    ui.data_mut(|data| data.remove_temp::<DragState>(drag_id()));
}

/// e2e 锚点记录（仅 `e2e` feature 生效；非 e2e 构建为空操作）。
#[cfg(feature = "e2e")]
fn record_anchor(name: &str, response: &egui::Response) {
    crate::e2e::record_control(name, response.rect);
}

/// e2e 锚点记录（仅 `e2e` feature 生效；非 e2e 构建为空操作）。
#[cfg(not(feature = "e2e"))]
fn record_anchor(_name: &str, _response: &egui::Response) {}

/// 给按钮/复选框加 tooltip：启用时提示用途，禁用时说明原因。
fn button_tooltip(
    response: egui::Response,
    enabled_text: &str,
    disabled_text: &str,
) -> egui::Response {
    if response.enabled() {
        response.on_hover_text(enabled_text)
    } else {
        response.on_disabled_hover_text(disabled_text)
    }
}

/// 行 B「预设名称」输入框的布局。
#[derive(Debug, Clone, Copy, PartialEq)]
struct NameRowLayout {
    /// 名称输入框宽度。
    name_width: f32,
    /// 名称输入框与「变更名称」是否另起一行（窄窗口兜底，绝不裁掉按钮）。
    on_own_row: bool,
}

/// 计算行 B 名称输入框布局（纯函数，供几何回归测试）。
///
/// - `available_width`：行 B 当前行剩余宽度（`available_rect_before_wrap`；注意
///   `horizontal_wrapped` 的 `available_width` 返回整行最大宽度，不能直接用）；
/// - `content_width`：整行可用宽度（另起一行时使用）；
/// - `rename_width`：「变更名称」按钮的实际测量宽度。
fn name_row_layout(available_width: f32, content_width: f32, rename_width: f32) -> NameRowLayout {
    let available_width = available_width.max(0.0);
    let same_row_name = available_width - rename_width - NAME_ROW_GAP - NAME_ROW_SAFETY;
    if same_row_name >= NAME_ROW_MIN_WIDTH {
        NameRowLayout {
            name_width: same_row_name.min(1200.0),
            on_own_row: false,
        }
    } else {
        NameRowLayout {
            name_width: (content_width - rename_width - NAME_ROW_GAP - NAME_ROW_SAFETY)
                .clamp(120.0, 1200.0),
            on_own_row: true,
        }
    }
}

/// 估算按钮宽度（文本 galley + theme 的按钮水平 padding），用于名称行宽度预算。
fn button_width_for(ui: &egui::Ui, text: &str, font_size: f32) -> f32 {
    let padding = ui.style().spacing.button_padding.x;
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        egui::FontId::proportional(font_size),
        crate::theme::current(ui.ctx()).text,
    );
    galley.size().x + padding * 2.0
}

/// 在折行工具条中放置一项：当前行剩余宽度不足（含前置显式间距）时先 `end_row`。
///
/// `add_enabled_ui`/`scope` 内的控件是子 `Ui`，不会触发 `horizontal_wrapped` 的自动折行，
/// 而是被剩余窄宽度压成竖排文字并撑出右界；窄窗按实测/估算宽度显式折行。
fn wrapped_row_item<R>(
    ui: &mut egui::Ui,
    gap_before: f32,
    width: f32,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let left = ui.max_rect().left();
    let right = ui.max_rect().right();
    let cursor = ui.cursor().min.x;
    let at_row_start = cursor <= left + 0.5;
    if !at_row_start && right - cursor + 0.5 < gap_before + width {
        ui.end_row();
    } else if gap_before > 0.0 {
        ui.add_space(gap_before);
    }
    add_contents(ui)
}

/// 复选框估算宽度（与 `widgets::param_checkbox` 的 size + gap + galley 同口径）。
fn checkbox_width_for(ui: &egui::Ui, text: &str, theme: &Theme) -> f32 {
    let galley = ui.painter().layout_no_wrap(
        text.to_owned(),
        egui::FontId::proportional(theme.font_body),
        theme.text,
    );
    theme.checkbox_size + widgets::CHECKBOX_TEXT_GAP + galley.size().x
}

/// 当前来源是否只读（内置恒只读；浏览器端社区只读；原生社区保持可改名/备注/删除的旧行为）。
fn edit_disabled_reason(backend: &dyn PresetBackend, source: PresetSource) -> Option<&'static str> {
    match source {
        PresetSource::Builtin => Some("内置预设只读：切换到“用户自定义”后操作"),
        PresetSource::Community if backend.supports_browser_io() => {
            Some("社区预设只读：请先复制到“用户自定义”后再修改")
        }
        _ => None,
    }
}

/// 预设来源下拉。
///
/// 非 e2e 构建直接复用 `widgets::combo_enum_field`（保持桌面外观不变）；e2e 构建用同一
/// 视觉参数自绘以记录每个选项的锚点（`preset.sources.*`），供 Playwright 选择来源。
#[cfg(not(feature = "e2e"))]
fn preset_source_combo(
    ui: &mut egui::Ui,
    current: &mut PresetSource,
    width: f32,
) -> widgets::FieldResponse {
    let options = [
        (PresetSource::Builtin, source_label(PresetSource::Builtin)),
        (PresetSource::User, source_label(PresetSource::User)),
        (
            PresetSource::Community,
            source_label(PresetSource::Community),
        ),
    ];
    widgets::combo_enum_field(
        ui,
        "preset-source",
        current,
        &options,
        width,
        Some(SOURCE_TOOLTIP),
    )
}

/// 预设来源下拉（e2e 构建：与 `widgets::combo_enum_field` 相同视觉，额外记录选项锚点）。
#[cfg(feature = "e2e")]
fn preset_source_combo(
    ui: &mut egui::Ui,
    current: &mut PresetSource,
    width: f32,
) -> widgets::FieldResponse {
    let theme = crate::theme::current(ui.ctx());
    let mut changed = false;
    let options = [
        (
            PresetSource::Builtin,
            source_label(PresetSource::Builtin),
            "builtin",
        ),
        (PresetSource::User, source_label(PresetSource::User), "user"),
        (
            PresetSource::Community,
            source_label(PresetSource::Community),
            "community",
        ),
    ];
    let response = ui
        .push_id("preset-source", |ui| {
            ui.scope(|ui| {
                // 复用共享下拉表面；e2e/来源锚点差异仅限于记录锚点。
                widgets::apply_combo_control_visuals(ui, &theme);
                let selected = options
                    .iter()
                    .find(|(value, _, _)| value == current)
                    .map(|(_, label, _)| (*label).to_owned())
                    .unwrap_or_else(|| "（未知）".to_owned());
                let combo = egui::ComboBox::from_id_salt("enum-field")
                    .width(width)
                    .selected_text(
                        egui::RichText::new(selected)
                            .size(theme.font_body)
                            .color(theme.text),
                    )
                    .show_ui(ui, |ui| {
                        ui.set_min_width(width);
                        widgets::apply_popup_item_visuals(ui, &theme);
                        for (value, label, anchor) in options {
                            let response = ui.selectable_value(current, value, label);
                            record_anchor(&format!("preset.sources.{anchor}"), &response);
                            if response.changed() {
                                changed = true;
                            }
                        }
                    });
                record_anchor("preset.sources", &combo.response);
                combo.response
            })
            .inner
        })
        .inner;
    let response = response.on_hover_text(SOURCE_TOOLTIP);
    widgets::FieldResponse { response, changed }
}

/// 行 B 的「预设名称输入框 + 变更名称按钮」片段（同一行或独立一行复用）。
fn preset_name_and_rename(
    ui: &mut egui::Ui,
    state: &mut AppState,
    ctx: &egui::Context,
    backend: &dyn PresetBackend,
    editable: bool,
    disabled_reason: &str,
    name_width: f32,
) {
    // 只读来源下名称只读（3FUI `更新操作可用状态`），避免误以为可改名。
    let name = ui
        .add_enabled_ui(editable, |ui| {
            widgets::text_field(
                ui,
                "preset-name",
                &mut state.preset_name_input,
                WATER_NAME,
                name_width,
            )
        })
        .inner;
    record_anchor("preset.name", &name);
    ui.add_space(8.0);
    let rename = ui
        .add_enabled_ui(editable, |ui| widgets::secondary_button(ui, "变更名称"))
        .inner;
    record_anchor("preset.rename", &rename);
    let rename = button_tooltip(
        rename,
        "把选中预设重命名为名称输入框中的名称",
        disabled_reason,
    );
    if rename.clicked() {
        rename_preset(ctx, state, backend);
    }
}

/// 覆盖保存是否可用：仅“用户自定义”来源且已选中文件。
fn can_overwrite(state: &AppState) -> bool {
    state.preset_source == PresetSource::User && state.selected_preset_name.is_some()
}

/// `保存新预设` 的基名：取名称输入框（3FUI `Trim` 后作为基名）。
///
/// 输入框为空时返回空串，由 `safe_file_name` 回退时间戳名 `预设-yyyyMMdd-HHmmss`
/// （选中列表项时名称输入框会自动回填，因此常规路径仍以选中项名称为基名并自动避让）。
fn requested_save_name(state: &AppState) -> String {
    state.preset_name_input.trim().to_owned()
}

/// 预设管理页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let Some(backend) = resolve_backend(state) else {
        render_missing_backend(ui);
        return;
    };
    let ctx = ui.ctx().clone();
    let backend_trait = backend.as_trait();
    // 原生导入/导出文件选择器结果先转成后端事件；浏览器端由 HttpPresetBackend 内部处理。
    #[cfg(not(target_arch = "wasm32"))]
    poll_preset_pickers(state, &ctx, backend.local());
    apply_preset_events(state, &ctx, backend_trait);
    if state.preset_list_dirty {
        // 列表内容变化（来源切换/刷新/保存后）时取消进行中的拖拽，避免用旧下标写排序文件。
        clear_drag(ui);
        request_preset_list(state, &ctx, backend_trait);
    }
    // 选中项的预览只依赖预设内容；选择变化时按需读取一次（与 3FUI 选中即预览一致）。
    ensure_preview(&ctx, state, backend_trait);
    if state.selected_preset_name.is_none() {
        clear_preview(&ctx);
    }
    let preview = load_preview(&ctx);
    let theme = state.theme;
    let mut pending = load_pending(ui);
    let mutating = load_ops(&ctx).any_mutation();
    let edit_reason = edit_disabled_reason(backend_trait, state.preset_source);
    let editable = edit_reason.is_none();
    let builtin = state.preset_source == PresetSource::Builtin;
    let export_readonly_web =
        backend_trait.supports_browser_io() && state.preset_source == PresetSource::Community;

    widgets::page_scroll(ui, "param-manager", |ui| {
        let viewport = ui.available_size();
        // 内容占满滚动区可用宽；与滚动条的间距由全局 `bar_inner_margin` 统一提供。
        let content_width = viewport.x.max(1.0);
        ui.allocate_ui_with_layout(
            egui::vec2(content_width, viewport.y.max(1.0)),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(content_width);
                ui.set_max_width(content_width);
                widgets::inline_title_description(
                    ui,
                    "预设管理",
                    "先选择预设来源，双击列表加载，拖拽可排序，Delete 删除选中项",
                )
                .on_hover_text(PAGE_DESC);

                // ---- 工具条（3FUI `Panel1` 两行）----
                widgets::param_flat_card(ui, |ui| {
                    // 行 A：来源 → 保存新预设 → 额外保存输出位置 → 导入 → 导出 → 重置整个面板。
                    // 窄窗口下按剩余宽度整项折行（960×540@2.0 不越界）：`add_enabled_ui`
                    // 内的按钮是子 Ui，不会触发 egui 自动折行，必须显式 `end_row`。
                    ui.horizontal_wrapped(|ui| {
                        let mut source = state.preset_source;
                        let response = wrapped_row_item(ui, 0.0, 150.0, |ui| {
                            preset_source_combo(ui, &mut source, 150.0)
                        });
                        record_anchor("preset.sources", &response.response);
                        if response.changed && source != state.preset_source {
                            state.preset_source = source;
                            state.preset_list_dirty = true;
                            state.selected_preset_name = None;
                            state.preset_name_input.clear();
                            pending = None;
                            store_pending(ui, None);
                            clear_preview(&ctx);
                            cancel_all_requests(&ctx);
                        }

                        // 保存新预设（永不覆盖，重名自动避让）。
                        let save_new_width = button_width_for(ui, "保存新预设", theme.font_button);
                        let save_new = wrapped_row_item(ui, 8.0, save_new_width, |ui| {
                            ui.add_enabled_ui(!builtin && !mutating, |ui| {
                                widgets::secondary_button(ui, "保存新预设")
                            })
                            .inner
                        });
                        record_anchor("preset.save_new", &save_new);
                        record_anchor("param.save_as", &save_new);
                        record_anchor("param.save_new", &save_new);
                        let save_new = button_tooltip(
                            save_new,
                            "创建新的用户预设文件：重名自动追加 -2/-3…，绝不覆盖已有文件",
                            if builtin {
                                "内置预设只读：切换到“用户自定义”后可保存"
                            } else {
                                "正在处理预设操作，请稍候"
                            },
                        );
                        if save_new.clicked() {
                            pending = request_save_new(state, &backend);
                        }

                        // 额外保存输出位置（复选框语义：是否把输出目录/起始点/机器名写入预设）。
                        let extra_width = checkbox_width_for(ui, "额外保存输出位置", &theme);
                        let extra = wrapped_row_item(ui, 0.0, extra_width, |ui| {
                            ui.add_enabled_ui(!builtin, |ui| {
                                widgets::param_checkbox(
                                    ui,
                                    "额外保存输出位置",
                                    &mut state.preset.extra_save_output_location,
                                )
                            })
                            .inner
                        });
                        record_anchor("preset.extra_save_output_location", &extra);
                        let _ = button_tooltip(
                            extra,
                            "把输出目录、保留子文件夹结构的起始点与计算机名一并写入预设",
                            "内置预设只读：切换到“用户自定义”后可修改",
                        );

                        let import_width = button_width_for(ui, "导入", theme.font_button);
                        let import = wrapped_row_item(ui, 0.0, import_width, |ui| {
                            ui.add_enabled_ui(!builtin && !mutating, |ui| {
                                widgets::secondary_button(ui, "导入")
                            })
                            .inner
                        });
                        record_anchor("preset.import", &import);
                        let import = button_tooltip(
                            import,
                            "从 3FUI 预设 JSON 导入到用户目录（同名自动追加序号，不覆盖）",
                            if builtin {
                                "内置预设只读：切换到“用户自定义”后可导入"
                            } else {
                                "正在处理预设操作，请稍候"
                            },
                        );
                        if import.clicked() {
                            import_preset(state, &ctx, backend_trait);
                        }

                        let export_width = button_width_for(ui, "导出", theme.font_button);
                        let export = wrapped_row_item(ui, 0.0, export_width, |ui| {
                            ui.add_enabled_ui(!builtin && !export_readonly_web, |ui| {
                                widgets::secondary_button(ui, "导出")
                            })
                            .inner
                        });
                        record_anchor("preset.export", &export);
                        let export = button_tooltip(
                            export,
                            "把选中的用户/社区预设复制导出为 JSON 文件",
                            if builtin {
                                "内置预设只读：切换到“用户自定义”后可导出"
                            } else {
                                "社区预设只读：请先复制到“用户自定义”后再导出"
                            },
                        );
                        if export.clicked() {
                            export_preset(state, &ctx, backend_trait);
                        }

                        let reset_width = button_width_for(ui, "重置整个面板", theme.font_button);
                        let reset = wrapped_row_item(ui, 0.0, reset_width, |ui| {
                            widgets::secondary_button(ui, "重置整个面板")
                        });
                        record_anchor("preset.reset", &reset);
                        let reset = button_tooltip(
                            reset,
                            "把当前参数面板的全部参数页恢复默认值，并清空预设名称（重置前需确认）",
                            "",
                        );
                        if reset.clicked() {
                            pending = Some(PendingConfirm {
                                kind: PendingKind::Reset,
                                name: String::new(),
                            });
                        }
                    });

                    // 行 B：复制 → 覆盖保存当前 → 预设名称 → 变更名称。
                    // `horizontal_wrapped` 的 `available_width` 返回整行最大宽度（不是当前行
                    // 剩余宽度），不能用来算名称框；改用 `available_rect_before_wrap` + 按钮实测
                    // 宽度，窄窗口让名称输入与「变更名称」独立成行，保证按钮始终可见。
                    ui.add_space(2.0);
                    let content_width = ui.available_width();
                    let rename_width = button_width_for(ui, "变更名称", theme.font_button);
                    let mut row_layout = NameRowLayout {
                        name_width: NAME_ROW_MIN_WIDTH,
                        on_own_row: false,
                    };
                    ui.horizontal_wrapped(|ui| {
                let copy_width = button_width_for(ui, "复制", theme.font_button);
                let can_copy = state.selected_preset_name.is_some() && !mutating;
                let copy = wrapped_row_item(ui, 0.0, copy_width, |ui| {
                    ui.add_enabled_ui(can_copy, |ui| widgets::secondary_button(ui, "复制"))
                        .inner
                });
                record_anchor("preset.copy", &copy);
                let copy = button_tooltip(
                    copy,
                    "复制选中的预设为新的用户预设（重名自动追加 -2/-3…；不改变当前参数面板内容）",
                    "请先在列表中选择预设",
                );
                if copy.clicked() {
                    copy_preset(&ctx, state, backend_trait);
                }
                ui.add_space(8.0);
                let overwrite_enabled = can_overwrite(state) && !mutating;
                let overwrite = ui
                    .add_enabled_ui(overwrite_enabled, |ui| {
                        widgets::secondary_button(ui, "覆盖保存当前")
                    })
                    .inner;
                record_anchor("preset.overwrite", &overwrite);
                record_anchor("param.save", &overwrite);
                record_anchor("param.overwrite", &overwrite);
                let overwrite = button_tooltip(
                    overwrite,
                    "用当前参数面板内容覆盖选中的用户预设文件（需二次确认）",
                    if can_overwrite(state) {
                        "正在处理预设操作，请稍候"
                    } else {
                        "仅“用户自定义”预设可覆盖：请先在左侧列表选择一个用户预设"
                    },
                );
                if overwrite.clicked() {
                    pending = request_overwrite(state, backend_trait);
                }
                // Web：用当前参数面板预设（已保存用预设名/未保存用 preset_json）把准备
                // 页文件加入编码队列；在保存/另存旁提供「应用到队列」入口（原生布局不变）。
                #[cfg(target_arch = "wasm32")]
                {
                    let apply_width = button_width_for(ui, "应用到队列", theme.font_button);
                    let apply = wrapped_row_item(ui, 8.0, apply_width, |ui| {
                        ui.add_enabled_ui(!mutating && !state.prepare_join_pending(), |ui| {
                            widgets::secondary_button(ui, "应用到队列")
                        })
                        .inner
                    });
                    record_anchor("param.apply_queue", &apply);
                    if apply.clicked() {
                        let bridge = crate::pages::queue::bridge();
                        match crate::pages::prepare::apply_current_preset_to_queue(
                            state,
                            bridge.as_deref(),
                        ) {
                            Ok(_) => {}
                            Err(message)
                                if message.starts_with("准备文件列表为空") =>
                            {
                                state.info(message);
                            }
                            Err(message) => {
                                state.error(crate::state::batch_add_failure_tip(&message));
                            }
                        }
                    }
                    ui.add_space(8.0);
                }
                ui.add_space(8.0);
                row_layout = name_row_layout(
                    ui.available_rect_before_wrap().width(),
                    content_width,
                    rename_width,
                );
                if !row_layout.on_own_row {
                    preset_name_and_rename(
                        ui,
                        state,
                        &ctx,
                        backend_trait,
                        editable,
                        edit_reason.unwrap_or("内置预设只读：切换到“用户自定义”后可改名"),
                        row_layout.name_width,
                    );
                }
            });
                    if row_layout.on_own_row {
                        ui.horizontal_wrapped(|ui| {
                            preset_name_and_rename(
                                ui,
                                state,
                                &ctx,
                                backend_trait,
                                editable,
                                edit_reason.unwrap_or("内置预设只读：切换到“用户自定义”后可改名"),
                                row_layout.name_width,
                            );
                        });
                    }
                    widgets::wrapped_label(ui, NOTE_SAVE, theme.text_secondary, theme.font_small);
                    if mutating {
                        widgets::wrapped_label(
                            ui,
                            "正在处理预设操作…",
                            theme.text_secondary,
                            theme.font_small,
                        );
                    }

                    // 二次确认区（保存新预设 / 覆盖保存 / 加载 / 重置整个面板；删除确认也在列表触发后显示）。
                    if let Some(confirm) = pending.clone() {
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            widgets::wrapped_label(
                                ui,
                                confirm.message(),
                                theme.warning,
                                theme.font_small,
                            );
                            let confirmed = match confirm.kind {
                                PendingKind::SaveNew => {
                                    let button = widgets::secondary_button(ui, "保存");
                                    record_anchor("preset.save_new.confirm", &button);
                                    button.clicked()
                                }
                                PendingKind::Overwrite => {
                                    let button = widgets::danger_button(ui, "覆盖");
                                    record_anchor("preset.overwrite.confirm", &button);
                                    button.clicked()
                                }
                                PendingKind::Reset => {
                                    let button = widgets::danger_button(ui, "重置");
                                    record_anchor("preset.reset.confirm", &button);
                                    button.clicked()
                                }
                                PendingKind::Delete => {
                                    let button = widgets::danger_button(ui, "删除");
                                    record_anchor("preset.delete", &button);
                                    record_anchor("preset.delete.confirm", &button);
                                    button.clicked()
                                }
                                PendingKind::Load => {
                                    let button = widgets::secondary_button(ui, "加载");
                                    record_anchor("preset.load.confirm", &button);
                                    button.clicked()
                                }
                            };
                            if confirmed {
                                match confirm.kind {
                                    PendingKind::SaveNew => {
                                        perform_save_new(&ctx, state, backend_trait, &confirm.name);
                                    }
                                    PendingKind::Overwrite => {
                                        perform_overwrite(
                                            &ctx,
                                            state,
                                            backend_trait,
                                            &confirm.name,
                                        );
                                    }
                                    PendingKind::Reset => reset_panel(state),
                                    PendingKind::Delete => {
                                        delete_preset(&ctx, state, backend_trait, &confirm.name);
                                    }
                                    PendingKind::Load => {
                                        confirm_load_pending(
                                            &ctx,
                                            state,
                                            backend_trait,
                                            &confirm.name,
                                        );
                                    }
                                }
                                pending = None;
                            }
                            let cancel = widgets::secondary_button(ui, "取消");
                            record_anchor("preset.confirm.cancel", &cancel);
                            if cancel.clicked() {
                                pending = None;
                            }
                        });
                    }
                });
                store_pending(ui, pending.clone());
                ui.add_space(10.0);

                // ---- 主区三栏：预设列表 | 参数总览（只读） | 命令行预览（只读）----
                let available = ui.available_size();
                let column_height = (available.y - 110.0).max(300.0);
                let total_gap = MANAGER_COLUMN_GAP * 2.0;
                let three_columns = available.x >= 3.0 * MANAGER_MIN_COLUMN_WIDTH + total_gap;
                if three_columns {
                    // 三栏等宽等高；间距只由 MANAGER_COLUMN_GAP 提供（清零父级 item_spacing，
                    // 避免 add_space + 默认 item_spacing 双重叠加把第三栏顶出右界）。
                    let column_width = ((available.x - total_gap) / 3.0).max(1.0);
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.allocate_ui_with_layout(
                            egui::vec2(column_width, column_height),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| list_column(ui, state, backend_trait, theme, column_height),
                        );
                        ui.add_space(MANAGER_COLUMN_GAP);
                        ui.allocate_ui_with_layout(
                            egui::vec2(column_width, column_height),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| overview_preview_card(ui, preview.as_ref(), theme, column_height),
                        );
                        ui.add_space(MANAGER_COLUMN_GAP);
                        ui.allocate_ui_with_layout(
                            egui::vec2(column_width, column_height),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| command_preview_card(ui, preview.as_ref(), theme, column_height),
                        );
                    });
                } else {
                    // 窄窗口无法容纳三栏时纵向堆叠，各栏占满可用宽并保留相同内容高度。
                    let column_width = ui.available_width().max(1.0);
                    ui.vertical(|ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(column_width, column_height),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| list_column(ui, state, backend_trait, theme, column_height),
                        );
                        ui.add_space(MANAGER_COLUMN_GAP);
                        ui.allocate_ui_with_layout(
                            egui::vec2(column_width, column_height),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| overview_preview_card(ui, preview.as_ref(), theme, column_height),
                        );
                        ui.add_space(MANAGER_COLUMN_GAP);
                        ui.allocate_ui_with_layout(
                            egui::vec2(column_width, column_height),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| command_preview_card(ui, preview.as_ref(), theme, column_height),
                        );
                    });
                }
                ui.add_space(10.0);

                // ---- 底部行：预设备注（Fill，单行水印）+ 变更备注(3FUI Panel4)----
                widgets::param_flat_card(ui, |ui| {
                    let note_reason = edit_disabled_reason(backend_trait, state.preset_source);
                    let note_editable = note_reason.is_none();
                    let note_disabled_hint =
                        note_reason.unwrap_or("内置预设只读：切换到“用户自定义”后可修改备注");
                    let row_height = theme.row_height;
                    let row_width = ui.available_width();
                    let gap = 10.0;
                    let note_button_width = button_width_for(ui, "变更备注", theme.font_button);
                    let min_field_width = 120.0;
                    if row_width >= min_field_width + gap + note_button_width {
                        let note_width = (row_width - gap - note_button_width).clamp(120.0, 1200.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(row_width, row_height),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                // 只读来源下备注只读（3FUI `更新操作可用状态`）；水印语义见 WATER_NOTE。
                                let note_field = ui
                                    .add_enabled_ui(note_editable, |ui| {
                                        widgets::text_field(
                                            ui,
                                            "preset-note",
                                            &mut state.preset.preset_note,
                                            WATER_NOTE,
                                            note_width,
                                        )
                                    })
                                    .inner;
                                record_anchor("preset.note", &note_field);
                                ui.add_space(gap);
                                let note = ui
                                    .add_enabled_ui(note_editable, |ui| {
                                        widgets::secondary_button(ui, "变更备注")
                                    })
                                    .inner;
                                record_anchor("preset.note_save", &note);
                                let note = button_tooltip(
                                    note,
                                    "把备注写回选中的用户/社区预设文件",
                                    note_disabled_hint,
                                );
                                if note.clicked() {
                                    update_note(&ctx, state, backend_trait);
                                }
                            },
                        );
                    } else {
                        ui.vertical(|ui| {
                            let note_field = ui
                                .add_enabled_ui(note_editable, |ui| {
                                    widgets::text_field(
                                        ui,
                                        "preset-note",
                                        &mut state.preset.preset_note,
                                        WATER_NOTE,
                                        row_width.max(48.0),
                                    )
                                })
                                .inner;
                            record_anchor("preset.note", &note_field);
                            ui.add_space(4.0);
                            let note = ui
                                .add_enabled_ui(note_editable, |ui| {
                                    widgets::secondary_button(ui, "变更备注")
                                })
                                .inner;
                            record_anchor("preset.note_save", &note);
                            let note = button_tooltip(
                                note,
                                "把备注写回选中的用户/社区预设文件",
                                note_disabled_hint,
                            );
                            if note.clicked() {
                                update_note(&ctx, state, backend_trait);
                            }
                        });
                    }
                });
            },
        );
    });
}

/// 预设后端未安装时的错误页（不得静默退化为本地预设目录）。
fn render_missing_backend(ui: &mut egui::Ui) {
    let theme = crate::theme::current(ui.ctx());
    widgets::page_scroll(ui, "param-manager", |ui| {
        widgets::inline_title_description(ui, "预设管理", "预设服务不可用");
        widgets::wrapped_label(
            ui,
            "无法加载预设：预设服务不可用",
            theme.error,
            theme.font_body,
        );
    });
}

/// 左侧预设列表栏（单击预览、双击加载、用户来源拖拽排序、Delete 删除）。
fn list_column(
    ui: &mut egui::Ui,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    theme: Theme,
    height: f32,
) {
    let ctx = ui.ctx().clone();
    let list_loading = load_ops(&ctx).list;
    let list_frame = widgets::list_shell_frame(&theme)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height((height - 20.0).max(160.0));
            widgets::param_group_title(
                ui,
                format!(
                    "{}预设（{}）",
                    source_label(state.preset_source),
                    state.preset_list.len()
                ),
            );
            if list_loading {
                widgets::wrapped_label(
                    ui,
                    "正在加载预设列表…",
                    theme.text_secondary,
                    theme.font_small,
                );
            }
            ui.add_space(4.0);
            let can_drag = state.preset_source == PresetSource::User;
            let list_height = (height - 92.0).max(180.0);
            let mut drag = ui.data(|data| data.get_temp::<DragState>(drag_id()));
            let mut drag_released = false;
            let preset_scroll = egui::ScrollArea::vertical()
                .id_salt("preset-list")
                .auto_shrink([false, false])
                .max_height(list_height)
                .show(ui, |ui| {
                    let entries = state.preset_list.clone();
                    let mut row_rects: Vec<egui::Rect> = Vec::with_capacity(entries.len());
                    for (index, entry) in entries.iter().enumerate() {
                        let selected = state
                            .selected_preset_name
                            .as_deref()
                            .is_some_and(|name| name == entry.name);
                        let name_text =
                            widgets::ellipsize(ui, &entry.name, ui.available_width() - 12.0, None);
                        let mut button = egui::Button::selectable(
                            selected,
                            egui::RichText::new(name_text).size(theme.font_body),
                        );
                        if can_drag {
                            button = button.sense(egui::Sense::click_and_drag());
                        }
                        let response = ui.add(button);
                        record_anchor(&format!("preset.row.{index}"), &response);
                        if selected {
                            record_anchor("preset.load", &response);
                        }
                        let response = if entry.note.trim().is_empty() {
                            response
                        } else {
                            response.on_hover_text(entry.note.trim())
                        };
                        row_rects.push(response.rect);
                        if can_drag {
                            if response.drag_started() {
                                drag = Some(DragState {
                                    from: index,
                                    insert_at: index,
                                });
                            }
                            if response.drag_stopped() {
                                drag_released = true;
                            }
                        }
                        // Enter/Space 在焦点行上 = 选中 + 加载（等价双击）。egui 按钮对 Enter/Space
                        // 的假点击只等价单击，所以这里显式补“加载”，与双击语义一致。
                        let keyboard_activate = response.has_focus()
                            && ui.input(|input| {
                                input.key_pressed(egui::Key::Enter)
                                    || input.key_pressed(egui::Key::Space)
                            });
                        if response.double_clicked() || keyboard_activate {
                            if let Some(confirm) = request_load_entry(&ctx, state, backend, entry) {
                                store_pending(ui, Some(confirm));
                            }
                        } else if response.clicked() {
                            select_entry(&ctx, state, backend, entry);
                        }
                        ui.add_space(2.0);
                    }

                    // 拖拽落点指示与排序落盘（仅用户来源；顺序写入 `.preset-order.txt`）。
                    if can_drag && let Some(mut active) = drag {
                        if let Some(pointer_y) = ui
                            .ctx()
                            .input(|input| input.pointer.interact_pos())
                            .map(|pos| pos.y)
                        {
                            active.insert_at = drop_index(pointer_y, &row_rects);
                        }
                        if let Some(first) = row_rects.first() {
                            let boundary = row_rects.get(active.insert_at).map_or_else(
                                || {
                                    row_rects
                                        .last()
                                        .map_or_else(|| first.bottom(), |rect| rect.bottom())
                                },
                                |rect| rect.top(),
                            );
                            ui.painter().hline(
                                first.x_range(),
                                boundary,
                                egui::Stroke::new(2.0, theme.accent),
                            );
                        }
                        if drag_released {
                            if !reorder_is_noop(active.from, active.insert_at) {
                                let reordered = reordered_entries(
                                    &state.preset_list,
                                    active.from,
                                    active.insert_at,
                                );
                                commit_reorder(&ctx, state, backend, reordered);
                            }
                            drag = None;
                        } else {
                            drag = Some(active);
                        }
                    }
                });
            crate::wheel::record_scroll_target(
                ui,
                &preset_scroll,
                crate::wheel::TargetKind::Rows,
                theme.item_height,
            );
            ui.data_mut(|data| match drag {
                Some(active) => {
                    data.insert_temp(drag_id(), active);
                }
                None => {
                    data.remove_temp::<DragState>(drag_id());
                }
            });

            // 3FUI `MLB_预设列表.KeyDown`：Delete 删除选中项。
            // 守卫收窄为「文本输入获得焦点」（名称/备注框等）：预设列表行自身持有键盘焦点时
            // Delete/Alt+↑/↓ 仍然可用；拖拽中不响应。
            let typing = ui.ctx().text_edit_focused();
            if !typing
                && drag.is_none()
                && ui.input(|input| input.key_pressed(egui::Key::Delete))
                && let Some(confirm) = request_delete(state, backend)
            {
                store_pending(ui, Some(confirm));
            }
            // 拖拽排序的键盘替代：用户来源下 Alt+↑/↓ 移动选中预设（写入同一排序文件）。
            if can_drag && !typing && drag.is_none() {
                let alt_up = ui
                    .input_mut(|input| input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp));
                let alt_down = ui.input_mut(|input| {
                    input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown)
                });
                if alt_up || alt_down {
                    ui.ctx()
                        .memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
                    let index = state.selected_preset_name.as_deref().and_then(|name| {
                        state
                            .preset_list
                            .iter()
                            .position(|entry| entry.name == name)
                    });
                    if let Some(from) = index
                        && let Some(insert_at) =
                            keyboard_reorder_insert_at(from, state.preset_list.len(), alt_up)
                    {
                        let reordered = reordered_entries(&state.preset_list, from, insert_at);
                        commit_reorder(&ctx, state, backend, reordered);
                    }
                }
            }
        });
    record_anchor("preset.list", &list_frame.response);
}

/// 参数总览只读预览栏：经共享 `components::overview` 渲染（类别着色、无行号、`surface=None`）。
fn overview_preview_card(
    ui: &mut egui::Ui,
    preview: Option<&PresetPreview>,
    theme: Theme,
    height: f32,
) {
    widgets::list_shell_frame(&theme)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height((height - 20.0).max(160.0));
            widgets::param_group_title(ui, "参数总览");
            if let Some(error) = preview.and_then(|preview| preview.error.as_ref()) {
                widgets::wrapped_label(ui, error.clone(), theme.error, theme.font_small);
                return;
            }
            if preview.is_some_and(|preview| preview.loading) {
                widgets::wrapped_label(
                    ui,
                    PREVIEW_LOADING_TEXT,
                    theme.text_secondary,
                    theme.font_small,
                );
                return;
            }
            let empty = OverviewDocument::from_lines(Vec::new(), PREVIEW_EMPTY_TEXT);
            let document = preview.map_or(&empty, |preview| &preview.overview);
            let view_height = (height - 74.0).max(140.0);
            let view_width = ui.available_width().max(1.0);
            let (view_rect, _) =
                ui.allocate_exact_size(egui::vec2(view_width, view_height), egui::Sense::hover());
            let mut view_ui = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("preset-overview-preview-ui")
                    .max_rect(view_rect)
                    .layout(egui::Layout::top_down(egui::Align::Min)),
            );
            view_ui.set_clip_rect(view_rect);
            let _ = show_document(
                &mut view_ui,
                theme,
                document,
                "preset-overview-preview",
                OverviewViewConfig {
                    show_line_numbers: false,
                    surface: OverviewSurface::None,
                    padding: egui::Margin::ZERO,
                    font: egui::FontId::proportional(theme.font_small),
                    line_height: None,
                    wrap: true,
                    gutter_min_width: 29.0,
                    gutter_gap: 10.0,
                },
            );
        });
}

/// 命令行预览高亮缓存：页面唯一实例，按稳定 id 存 egui 临时数据。
///
/// 命令行文本复用共享任务日志高亮器（`highlight::HighlightedText`，规则与颜色
/// 均来自 core `highlight_spans` / `Theme::log_colors`）；超过高亮长度守卫时
/// `highlight_spans` 返回空片段，自动退回完整纯文本，文本保持可选中复制。
#[derive(Clone, Default)]
struct CommandPreviewHighlight(Arc<Mutex<HighlightedText>>);

impl CommandPreviewHighlight {
    fn for_page(ui: &egui::Ui) -> Self {
        ui.data_mut(|data| {
            data.get_temp_mut_or_default::<Self>(egui::Id::unique(
                "ffmpegfreeui-rs-preset-manager-command-highlight",
            ))
            .clone()
        })
    }

    fn show(&self, ui: &mut egui::Ui, text: &str, theme: &Theme, style: &HighlightedTextStyle) {
        let mut highlight = self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let _ = highlight.show(ui, "preset-manager-command", text, theme, style);
    }
}

/// 命令行预览只读栏。
fn command_preview_card(
    ui: &mut egui::Ui,
    preview: Option<&PresetPreview>,
    theme: Theme,
    height: f32,
) {
    widgets::list_shell_frame(&theme)
        .inner_margin(egui::Margin::same(10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.set_min_height((height - 20.0).max(160.0));
            widgets::param_group_title(ui, "命令行预览");
            let Some(preview) = preview else {
                widgets::wrapped_label(
                    ui,
                    "选择预设后显示命令行预览",
                    theme.text_secondary,
                    theme.font_small,
                );
                return;
            };
            if let Some(error) = &preview.error {
                widgets::wrapped_label(ui, error.clone(), theme.error, theme.font_small);
                return;
            }
            if preview.loading {
                widgets::wrapped_label(
                    ui,
                    PREVIEW_LOADING_TEXT,
                    theme.text_secondary,
                    theme.font_small,
                );
                return;
            }
            let wrap_width = (ui.available_width() - 8.0).max(120.0);
            let preview_line_height =
                ui.fonts_mut(|fonts| fonts.row_height(&egui::FontId::monospace(theme.font_mono)));
            let preview_highlight = CommandPreviewHighlight::for_page(ui);
            let preview_scroll = egui::ScrollArea::vertical()
                .id_salt("preset-command-preview")
                .auto_shrink([false, false])
                .max_height((height - 74.0).max(140.0))
                .show(ui, |ui| {
                    let style = HighlightedTextStyle {
                        font: egui::FontId::monospace(theme.font_mono),
                        base_color: theme.text,
                        wrap_width,
                        line_height: None,
                        selectable: true,
                    };
                    preview_highlight.show(ui, &preview.command, &theme, &style);
                });
            crate::wheel::record_scroll_target(
                ui,
                &preview_scroll,
                crate::wheel::TargetKind::Text,
                preview_line_height,
            );
        });
}

/// 预览数据（选中预设的总览/命令行；不修改当前参数面板）。
#[derive(Debug, Clone, Default)]
struct PresetPreview {
    /// 预览对应的预设名（用于判断缓存是否仍匹配选中项）。
    name: String,
    /// 参数总览文档（行 + 回退文本；类别/警告元数据来自 core）。
    overview: OverviewDocument,
    /// 命令行预览。
    command: String,
    /// 读取失败原因（成功时为 `None`）。
    error: Option<String>,
    /// 正在从后端读取（显示“正在读取预设…”占位而不是旧预览）。
    loading: bool,
}

fn preview_id() -> egui::Id {
    egui::Id::unique(PREVIEW_KEY)
}

fn load_preview(ctx: &egui::Context) -> Option<PresetPreview> {
    ctx.data(|data| data.get_temp::<PresetPreview>(preview_id()))
}

fn store_preview(ctx: &egui::Context, preview: PresetPreview) {
    ctx.data_mut(|data| data.insert_temp(preview_id(), preview));
}

fn clear_preview(ctx: &egui::Context) {
    ctx.data_mut(|data| data.remove_temp::<PresetPreview>(preview_id()));
}

/// 预览来自当前 `state.preset`（读取成功后使用，避免再次读取）。
fn preview_from_loaded(name: &str, preset: &PresetV6) -> PresetPreview {
    PresetPreview {
        name: name.to_owned(),
        overview: OverviewDocument::from_lines(preset_overview_lines(preset), PREVIEW_EMPTY_TEXT),
        command: preset_command_preview(preset),
        error: None,
        loading: false,
    }
}

/// 预览读取失败（`error` 为后端失败原因；与旧行为一致显示“读取失败：…”）。
fn preview_error(name: &str, message: &str) -> PresetPreview {
    PresetPreview {
        name: name.to_owned(),
        overview: OverviewDocument::from_lines(Vec::new(), PREVIEW_EMPTY_TEXT),
        command: String::new(),
        error: Some(format!("读取失败：{message}")),
        loading: false,
    }
}

/// 若选中项与预览缓存不一致，重新读取一次（选择/刷新后调用）。
fn ensure_preview(ctx: &egui::Context, state: &mut AppState, backend: &dyn PresetBackend) {
    let Some(selected) = state.selected_preset_name.clone() else {
        return;
    };
    if load_preview(ctx)
        .as_ref()
        .is_some_and(|preview| preview.name == selected && !preview.loading)
    {
        return;
    }
    let source = state
        .preset_list
        .iter()
        .find(|entry| entry.name == selected)
        .map_or(state.preset_source, |entry| entry.source);
    let requests = load_requests(ctx);
    let is_target = |flight: &LoadFlight| {
        flight.source == source && flight.name.eq_ignore_ascii_case(&selected) && !flight.superseded
    };
    if requests.active.as_ref().is_some_and(is_target)
        || requests.pending.as_ref().is_some_and(is_target)
    {
        return;
    }
    request_preview(ctx, state, backend, source, &selected);
    apply_preset_events(state, ctx, backend);
}

// ---------------------------------------------------------------------------
// 事件消费与操作
// ---------------------------------------------------------------------------

/// 消费已安装预设后端的 `take_events()` 并更新 `AppState`/预览缓存/通知/加载态。
///
/// 管理页每次渲染调用；浏览器壳在登录后的每一帧也调用一次，保证离开管理页期间到达的
/// 异步结果仍能更新状态。事件处理会按需通过同一后端触发后续请求（列表刷新/预览读取），
/// 并按 FIFO 继续消费它们同步产生的事件（最多 64 轮，防止事件风暴）。
pub fn apply_preset_events(state: &mut AppState, ctx: &egui::Context, backend: &dyn PresetBackend) {
    for _ in 0..64 {
        let events = backend.take_events();
        if events.is_empty() {
            break;
        }
        for event in events {
            handle_preset_event(state, ctx, backend, event);
        }
    }
}

fn clear_op(ctx: &egui::Context, action: &str) {
    update_ops(ctx, |ops| match action {
        "list" => ops.list = false,
        "load" => ops.load = false,
        "save_new" => ops.save_new = false,
        "overwrite" => ops.overwrite = false,
        "copy" => ops.copy = false,
        "delete" => ops.delete = false,
        "rename" => ops.rename = false,
        "update_note" => ops.update_note = false,
        "reorder" => ops.reorder = false,
        _ => {}
    });
}

/// 失败消息加操作前缀（原生与浏览器后端统一口径；已带前缀的不重复叠加）。
fn failure_text(action: &str, message: &str) -> String {
    let prefix = match action {
        "load" => "读取预设失败：",
        "save_new" => "新建预设失败：",
        "overwrite" => "覆盖保存失败：",
        "copy" => "复制预设失败：",
        "delete" => "删除预设失败：",
        "rename" => "重命名失败：",
        "update_note" => "更新备注失败：",
        "reorder" => "保存预设排序失败：",
        "import" => "导入预设失败：",
        "export" => "导出预设失败：",
        "list" => "读取预设列表失败：",
        _ => "预设操作失败：",
    };
    let marker = prefix.trim_end_matches('：');
    if message.starts_with(marker) {
        message.to_owned()
    } else {
        format!("{prefix}{message}")
    }
}

/// 请求列表（不消费事件；供事件处理内部触发后续刷新）。
fn begin_list_request(ctx: &egui::Context, state: &mut AppState, backend: &dyn PresetBackend) {
    let source = state.preset_source;
    state.preset_list_dirty = false;
    update_ops(ctx, |ops| ops.list = true);
    backend.request_list(source);
}

/// 请求刷新当前来源列表并消费同步事件。
pub fn request_preset_list(state: &mut AppState, ctx: &egui::Context, backend: &dyn PresetBackend) {
    begin_list_request(ctx, state, backend);
    apply_preset_events(state, ctx, backend);
}

/// 加载/预览在途状态变化后同步 UI 加载标记（仅供加载态/诊断；不影响操作门控）。
fn sync_load_ops(ctx: &egui::Context, requests: &LoadRequests) {
    let active_load = requests
        .active
        .as_ref()
        .is_some_and(|flight| !flight.superseded && flight.purpose == LoadPurpose::Load);
    let active_preview = requests
        .active
        .as_ref()
        .is_some_and(|flight| !flight.superseded && flight.purpose == LoadPurpose::Preview);
    let pending_load = requests
        .pending
        .as_ref()
        .is_some_and(|flight| flight.purpose == LoadPurpose::Load);
    let pending_preview = requests
        .pending
        .as_ref()
        .is_some_and(|flight| flight.purpose == LoadPurpose::Preview);
    update_ops(ctx, |ops| {
        ops.load = active_load || pending_load;
        ops.preview = active_preview || pending_preview;
    });
}

fn preview_loading(name: &str) -> PresetPreview {
    PresetPreview {
        name: name.to_owned(),
        overview: OverviewDocument::from_lines(Vec::new(), PREVIEW_EMPTY_TEXT),
        command: String::new(),
        error: None,
        loading: true,
    }
}

/// 取消排队/在途的预览请求（选中的预设已不存在）：在途请求标记忽略，加载意图保留。
fn cancel_preview_request(ctx: &egui::Context) {
    let mut requests = load_requests(ctx);
    let mut changed = false;
    if requests
        .pending
        .as_ref()
        .is_some_and(|flight| flight.purpose == LoadPurpose::Preview)
    {
        requests.pending = None;
        changed = true;
    }
    if let Some(active) = requests.active.as_mut()
        && active.purpose == LoadPurpose::Preview
        && !active.superseded
    {
        active.superseded = true;
        changed = true;
    }
    if changed {
        store_requests(ctx, requests);
        sync_load_ops(ctx, &load_requests(ctx));
    }
}

/// 取消全部排队/在途的加载与预览意图（来源切换）：在途请求标记忽略，结果不再影响 UI。
fn cancel_all_requests(ctx: &egui::Context) {
    let mut requests = load_requests(ctx);
    if let Some(active) = requests.active.as_mut()
        && !active.superseded
    {
        active.superseded = true;
    }
    requests.pending = None;
    store_requests(ctx, requests);
    sync_load_ops(ctx, &load_requests(ctx));
}

/// 在途请求结束后发出排队的下一意图（同一时刻仍至多一个在途请求）。
fn start_next_load_request(ctx: &egui::Context, state: &AppState, backend: &dyn PresetBackend) {
    let mut requests = load_requests(ctx);
    if requests.active.is_some() {
        return;
    }
    let Some(mut next) = requests.pending.take() else {
        store_requests(ctx, requests);
        sync_load_ops(ctx, &load_requests(ctx));
        return;
    };
    if next.purpose == LoadPurpose::Preview
        && !state
            .selected_preset_name
            .as_deref()
            .is_some_and(|selected| selected.eq_ignore_ascii_case(&next.name))
    {
        // 选中项已变化：这个排队中的预览已过期，ensure_preview 会按当前选中重新请求。
        store_requests(ctx, requests);
        sync_load_ops(ctx, &load_requests(ctx));
        return;
    }
    next.superseded = false;
    requests.active = Some(next.clone());
    store_requests(ctx, requests);
    sync_load_ops(ctx, &load_requests(ctx));
    backend.request_load(next.source, &next.name);
}

/// 开始一次预览读取（不消费事件）：写入“读取中”占位并排队/发出 `request_load`。
fn request_preview(
    ctx: &egui::Context,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    source: PresetSource,
    name: &str,
) {
    let mut requests = load_requests(ctx);
    let target = LoadFlight {
        source,
        name: name.to_owned(),
        purpose: LoadPurpose::Preview,
        superseded: false,
    };
    if let Some(active) = requests.active.as_mut() {
        let same = active.source == target.source && active.name.eq_ignore_ascii_case(&target.name);
        if same && !active.superseded {
            // 同一目标已有在途请求：加载会同时更新预览，预览本身即所需结果。
            return;
        }
        if active.purpose == LoadPurpose::Load && !active.superseded {
            // 不打断用户已请求的加载；在其完成后补一次预览（除非排队中已是加载）。
            if requests.pending.as_ref().is_some_and(|pending| {
                pending.purpose == LoadPurpose::Load
                    || (pending.source == target.source
                        && pending.name.eq_ignore_ascii_case(&target.name))
            }) {
                return;
            }
            requests.pending = Some(target);
            store_requests(ctx, requests);
            store_preview(ctx, preview_loading(name));
            sync_load_ops(ctx, &load_requests(ctx));
            return;
        }
        // 在途的是旧预览（或已取代的请求）：忽略其结果，排队最新预览。
        if !active.superseded {
            active.superseded = true;
        }
        requests.pending = Some(target);
        store_requests(ctx, requests);
        store_preview(ctx, preview_loading(name));
        sync_load_ops(ctx, &load_requests(ctx));
        return;
    }
    if requests
        .pending
        .as_ref()
        .is_some_and(|pending| pending.purpose == LoadPurpose::Load)
    {
        // 不应发生（队列加载会在 active 结束时立刻发出）；绝不因预览丢弃加载意图。
        return;
    }
    requests.pending = Some(target);
    let pending = requests.pending.take().expect("刚写入的预览意图");
    requests.active = Some(pending.clone());
    store_requests(ctx, requests);
    store_preview(ctx, preview_loading(name));
    sync_load_ops(ctx, &load_requests(ctx));
    let _ = state;
    backend.request_load(pending.source, &pending.name);
}

/// 选中列表项（只更新名称/备注并请求预览，不加载到参数面板；不消费事件）。
fn select_entry_now(
    ctx: &egui::Context,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    entry: &PresetListEntry,
) {
    state.selected_preset_name = Some(entry.name.clone());
    state.preset_name_input = entry.name.clone();
    state.preset.preset_note = entry.note.clone();
    request_preview(ctx, state, backend, entry.source, &entry.name);
}

/// 选中列表项（单击）：更新名称/备注、请求预览并消费同步事件。
pub fn select_entry(
    ctx: &egui::Context,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    entry: &PresetListEntry,
) {
    select_entry_now(ctx, state, backend, entry);
    apply_preset_events(state, ctx, backend);
}

/// 请求把预设加载到参数面板并消费同步事件（调用方已完成未保存修改确认）。
///
/// 若同一预设在途的只是一次预览请求，则直接将其升级为加载（一次响应同时加载并更新预览）；
/// 否则取代旧意图并排队，保证同一时刻只有一个在途 `request_load`。
pub fn request_preset_load(
    ctx: &egui::Context,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    source: PresetSource,
    name: &str,
) {
    let mut requests = load_requests(ctx);
    let target = LoadFlight {
        source,
        name: name.to_owned(),
        purpose: LoadPurpose::Load,
        superseded: false,
    };
    if let Some(active) = requests.active.as_mut() {
        let same = active.source == target.source && active.name.eq_ignore_ascii_case(&target.name);
        if same && !active.superseded && active.purpose == LoadPurpose::Preview {
            active.purpose = LoadPurpose::Load;
            requests.pending = None;
            store_requests(ctx, requests);
            sync_load_ops(ctx, &load_requests(ctx));
            apply_preset_events(state, ctx, backend);
            return;
        }
        if same && !active.superseded && active.purpose == LoadPurpose::Load {
            requests.pending = None;
            store_requests(ctx, requests);
            sync_load_ops(ctx, &load_requests(ctx));
            apply_preset_events(state, ctx, backend);
            return;
        }
        if !active.superseded {
            active.superseded = true;
        }
        requests.pending = Some(target);
        store_requests(ctx, requests);
        sync_load_ops(ctx, &load_requests(ctx));
        apply_preset_events(state, ctx, backend);
        return;
    }
    requests.pending = Some(target);
    let pending = requests.pending.take().expect("刚写入的加载意图");
    requests.active = Some(pending.clone());
    store_requests(ctx, requests);
    sync_load_ops(ctx, &load_requests(ctx));
    backend.request_load(pending.source, &pending.name);
    apply_preset_events(state, ctx, backend);
}

fn confirm_load_pending(
    ctx: &egui::Context,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    name: &str,
) {
    let (source, actual_name) = state
        .preset_list
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(name))
        .map_or((state.preset_source, name.to_owned()), |entry| {
            (entry.source, entry.name.clone())
        });
    request_preset_load(ctx, state, backend, source, &actual_name);
}

/// 双击/Enter：有未保存修改时先要求确认，否则直接加载。
fn request_load_entry(
    ctx: &egui::Context,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    entry: &PresetListEntry,
) -> Option<PendingConfirm> {
    if state.preset_modified {
        return Some(PendingConfirm {
            kind: PendingKind::Load,
            name: entry.name.clone(),
        });
    }
    request_preset_load(ctx, state, backend, entry.source, &entry.name);
    None
}

/// 刷新用户列表与选中项预览（保存新/覆盖/复制/重命名/备注/导入共用；不消费事件）。
fn refresh_user_list_and_preview(
    ctx: &egui::Context,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    name: &str,
) {
    state.preset_source = PresetSource::User;
    state.selected_preset_name = Some(name.to_owned());
    state.preset_name_input = name.to_owned();
    begin_list_request(ctx, state, backend);
    request_preview(ctx, state, backend, PresetSource::User, name);
}

fn handle_load_failure(
    state: &mut AppState,
    ctx: &egui::Context,
    backend: &dyn PresetBackend,
    message: &str,
) {
    let mut requests = load_requests(ctx);
    let Some(active) = requests.active.take() else {
        // 无在途请求（已取消/已重置/过期）：不打扰用户，也不影响后续请求。
        return;
    };
    store_requests(ctx, requests);
    if active.superseded {
        // 被取代的请求失败：静默丢弃，继续发出排队中的最新意图。
        start_next_load_request(ctx, state, backend);
        return;
    }
    match active.purpose {
        LoadPurpose::Load => state.error(failure_text("load", message)),
        LoadPurpose::Preview => {
            if state
                .selected_preset_name
                .as_deref()
                .is_some_and(|selected| selected.eq_ignore_ascii_case(&active.name))
            {
                store_preview(ctx, preview_error(&active.name, message));
            }
        }
    }
    // 加载失败只结束当前加载；若排队中有预览/加载意图则继续（预失败不会清掉加载意图）。
    start_next_load_request(ctx, state, backend);
}

fn handle_preset_event(
    state: &mut AppState,
    ctx: &egui::Context,
    backend: &dyn PresetBackend,
    event: PresetBackendEvent,
) {
    match event {
        PresetBackendEvent::Listed { source, entries } => {
            if source != state.preset_source {
                return;
            }
            update_ops(ctx, |ops| ops.list = false);
            state.preset_list_dirty = false;
            state.preset_list = entries;
            if let Some(index) = take_post_delete(ctx) {
                if state.preset_list.is_empty() {
                    state.selected_preset_name = None;
                    state.preset_name_input.clear();
                    clear_preview(ctx);
                    cancel_preview_request(ctx);
                } else {
                    let next = index.min(state.preset_list.len() - 1);
                    let entry = state.preset_list[next].clone();
                    select_entry_now(ctx, state, backend, &entry);
                }
                return;
            }
            if let Some(selected) = state.selected_preset_name.clone()
                && !state
                    .preset_list
                    .iter()
                    .any(|entry| entry.name.eq_ignore_ascii_case(&selected))
            {
                state.selected_preset_name = None;
                if state.preset_name_input == selected {
                    state.preset_name_input.clear();
                }
                clear_preview(ctx);
                cancel_preview_request(ctx);
            }
        }
        PresetBackendEvent::Loaded {
            source,
            name,
            preset,
        } => {
            let mut requests = load_requests(ctx);
            let Some(active) = requests.active.take() else {
                // 无在途请求（已取消/已重置/过期）：不覆盖当前选择与预设。
                return;
            };
            if active.source != source || !active.name.eq_ignore_ascii_case(&name) {
                // 不匹配当前在途请求的迟到事件：保持在途请求继续等待自己的结果。
                requests.active = Some(active);
                store_requests(ctx, requests);
                return;
            }
            store_requests(ctx, requests);
            if !active.superseded {
                match active.purpose {
                    LoadPurpose::Load => {
                        state.preset = *preset;
                        state.selected_preset_name = Some(name.clone());
                        state.preset_name_input = name.clone();
                        state.preset_modified = false;
                        store_preview(ctx, preview_from_loaded(&name, &state.preset));
                        state.info(format!("已读取预设：{name}"));
                    }
                    LoadPurpose::Preview => {
                        if state
                            .selected_preset_name
                            .as_deref()
                            .is_some_and(|selected| selected.eq_ignore_ascii_case(&name))
                        {
                            store_preview(ctx, preview_from_loaded(&name, &preset));
                        }
                    }
                }
            }
            start_next_load_request(ctx, state, backend);
        }
        PresetBackendEvent::SavedNew { name } => {
            update_ops(ctx, |ops| ops.save_new = false);
            state.preset_modified = false;
            refresh_user_list_and_preview(ctx, state, backend, &name);
            state.info(format!("已新建预设：{name}"));
        }
        PresetBackendEvent::Saved { name } => {
            update_ops(ctx, |ops| ops.overwrite = false);
            state.preset_modified = false;
            refresh_user_list_and_preview(ctx, state, backend, &name);
            state.info(format!("已覆盖保存预设：{name}"));
        }
        PresetBackendEvent::Copied { source: _, name } => {
            update_ops(ctx, |ops| ops.copy = false);
            refresh_user_list_and_preview(ctx, state, backend, &name);
            state.info(format!("已复制预设：{name}"));
        }
        PresetBackendEvent::Deleted { name } => {
            update_ops(ctx, |ops| ops.delete = false);
            let index = state
                .preset_list
                .iter()
                .position(|entry| entry.name.eq_ignore_ascii_case(&name))
                .unwrap_or(0);
            store_post_delete(ctx, index);
            begin_list_request(ctx, state, backend);
            state.info(format!("已删除预设：{name}"));
        }
        PresetBackendEvent::Renamed {
            old_name: _,
            new_name,
        } => {
            update_ops(ctx, |ops| ops.rename = false);
            refresh_user_list_and_preview(ctx, state, backend, &new_name);
            state.info(format!("已变更预设名称：{new_name}"));
        }
        PresetBackendEvent::NoteSaved { name, note } => {
            update_ops(ctx, |ops| ops.update_note = false);
            state.preset.preset_note = note;
            refresh_user_list_and_preview(ctx, state, backend, &name);
            state.info("已更新预设备注");
        }
        PresetBackendEvent::OrderSaved { source } => {
            update_ops(ctx, |ops| ops.reorder = false);
            if source == PresetSource::User {
                state.info("已更新用户预设排序");
            }
        }
        PresetBackendEvent::Imported { name } => {
            refresh_user_list_and_preview(ctx, state, backend, &name);
            state.info(format!("已导入预设：{name}"));
        }
        PresetBackendEvent::Exported { .. } => {
            state.info("已导出预设");
        }
        PresetBackendEvent::Failed { action, message } => {
            clear_op(ctx, &action);
            match action.as_str() {
                "load" => handle_load_failure(state, ctx, backend, &message),
                "overwrite" => {
                    // 文件/预设已不存在（或覆盖失败）：与桌面一致刷新列表并提示。
                    state.error(if message.contains("已不存在") {
                        message
                    } else {
                        failure_text("overwrite", &message)
                    });
                    begin_list_request(ctx, state, backend);
                }
                "reorder" => {
                    state.error(failure_text("reorder", &message));
                    // 失败时回退为列表顺序（下一次列表事件重新读取顺序文件）。
                    state.preset_list_dirty = true;
                    begin_list_request(ctx, state, backend);
                }
                "list" => {
                    state.error(format!(
                        "读取{}预设列表失败：{}",
                        state.preset_source.title(),
                        message
                    ));
                }
                _ => state.error(failure_text(&action, &message)),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 用户操作（经后端 + 事件）
// ---------------------------------------------------------------------------

/// “保存新预设”点击：计算最终唯一名（本地）或请求基名（Web）并请求确认。
fn request_save_new(state: &mut AppState, backend: &ManagerBackend) -> Option<PendingConfirm> {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return None;
    }
    let base = requested_save_name(state);
    let name = match backend.unique_user_name(&base) {
        Some(Ok(name)) => name,
        Some(Err(error)) => {
            state.error(format!("无法为预设生成唯一名称：{error}"));
            return None;
        }
        None => base,
    };
    Some(PendingConfirm {
        kind: PendingKind::SaveNew,
        name,
    })
}

/// 确认后创建新用户预设（绝不覆盖；成功后切到用户来源并选中返回实际名称）。
pub fn perform_save_new(
    ctx: &egui::Context,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    name: &str,
) {
    update_ops(ctx, |ops| ops.save_new = true);
    backend.save_new(name, &state.preset, state.preset.extra_save_output_location);
    apply_preset_events(state, ctx, backend);
}

/// “覆盖保存当前”点击：只允许用户来源且已选中，请求二次确认。
fn request_overwrite(state: &mut AppState, backend: &dyn PresetBackend) -> Option<PendingConfirm> {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return None;
    }
    if state.preset_source == PresetSource::Community {
        if backend.supports_browser_io() {
            state.error("社区预设只读：请先用“复制”另存到用户自定义，再修改");
        } else {
            state.error("社区预设只读：请先用“保存新预设”另存到用户自定义，再修改");
        }
        return None;
    }
    let name = state.selected_preset_name.clone()?;
    Some(PendingConfirm {
        kind: PendingKind::Overwrite,
        name,
    })
}

/// 确认后覆盖选中用户预设（文件已不存在时由后端失败事件刷新列表并提示）。
pub fn perform_overwrite(
    ctx: &egui::Context,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    name: &str,
) {
    update_ops(ctx, |ops| ops.overwrite = true);
    backend.overwrite(name, &state.preset, state.preset.extra_save_output_location);
    apply_preset_events(state, ctx, backend);
}

/// 复制选中的预设为新的用户预设（源可为内置/用户/社区；实际新名见 `Copied` 事件）。
fn copy_preset(ctx: &egui::Context, state: &mut AppState, backend: &dyn PresetBackend) {
    let Some(name) = state
        .selected_preset_name
        .clone()
        .filter(|name| !name.trim().is_empty())
    else {
        state.error("请先在列表中选择预设");
        return;
    };
    let source = state
        .preset_list
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(&name))
        .map_or(state.preset_source, |entry| entry.source);
    update_ops(ctx, |ops| ops.copy = true);
    backend.copy(source, &name);
    apply_preset_events(state, ctx, backend);
}

/// 删除请求：只做校验并返回待确认操作（Linux 永久删除前确认）。
fn request_delete(state: &mut AppState, backend: &dyn PresetBackend) -> Option<PendingConfirm> {
    let Some(name) = state.selected_preset_name.clone() else {
        state.error("请先在列表中选择要删除的预设");
        return None;
    };
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设不能删除");
        return None;
    }
    if backend.supports_browser_io() && state.preset_source == PresetSource::Community {
        state.error("社区预设只读：请先用“复制”另存到用户自定义，再删除");
        return None;
    }
    Some(PendingConfirm {
        kind: PendingKind::Delete,
        name,
    })
}

/// 变更选中预设的文件名（3FUI `变更名称`）。
fn rename_preset(ctx: &egui::Context, state: &mut AppState, backend: &dyn PresetBackend) {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return;
    }
    if backend.supports_browser_io() && state.preset_source == PresetSource::Community {
        state.error("社区预设只读：请先用“复制”另存到用户自定义，再修改");
        return;
    }
    let Some(old_name) = state.selected_preset_name.clone() else {
        state.error("请先在列表中选择预设");
        return;
    };
    let new_name = state.preset_name_input.trim().to_owned();
    if new_name.is_empty() {
        state.error("预设名称不能为空");
        return;
    }
    update_ops(ctx, |ops| ops.rename = true);
    backend.rename(&old_name, &new_name);
    apply_preset_events(state, ctx, backend);
}

/// 更新选中预设的备注（3FUI `变更备注`；原生社区预设会复制到用户目录）。
fn update_note(ctx: &egui::Context, state: &mut AppState, backend: &dyn PresetBackend) {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return;
    }
    if backend.supports_browser_io() && state.preset_source == PresetSource::Community {
        state.error("社区预设只读：请先用“复制”另存到用户自定义，再修改");
        return;
    }
    let Some(name) = state.selected_preset_name.clone() else {
        state.error("请先在列表中选择预设");
        return;
    };
    let note = state.preset.preset_note.trim().to_owned();
    update_ops(ctx, |ops| ops.update_note = true);
    backend.update_note(&name, &note);
    apply_preset_events(state, ctx, backend);
}

/// 删除指定用户/社区预设（内置只读；确认后调用）。
///
/// 3FUI 删除到 Windows 回收站；Linux 没有等价回收站且本仓库未引入回收站依赖，
/// 因此这里调用后端删除（平台限制）。
fn delete_preset(
    ctx: &egui::Context,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    name: &str,
) {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设不能删除");
        return;
    }
    if backend.supports_browser_io() && state.preset_source == PresetSource::Community {
        state.error("社区预设只读：请先用“复制”另存到用户自定义，再删除");
        return;
    }
    update_ops(ctx, |ops| ops.delete = true);
    backend.delete(name);
    apply_preset_events(state, ctx, backend);
}

/// 请求导入 3FUI 预设（浏览器：经后端打开隐藏 `<input type=file>`；原生：系统选择器）。
fn import_preset(state: &mut AppState, ctx: &egui::Context, backend: &dyn PresetBackend) {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return;
    }
    if backend.supports_browser_io() {
        backend.begin_import();
        apply_preset_events(state, ctx, backend);
    } else {
        #[cfg(not(target_arch = "wasm32"))]
        ctx.data_mut(|data| {
            data.insert_temp(egui::Id::unique(IMPORT_TRIGGER_KEY), true);
        });
        #[cfg(target_arch = "wasm32")]
        state.error("预设服务不可用");
    }
}

/// 请求导出选中的用户/社区预设（浏览器：经 `BrowserOps::download`；原生：系统保存框）。
fn export_preset(state: &mut AppState, ctx: &egui::Context, backend: &dyn PresetBackend) {
    if state.preset_source == PresetSource::Builtin {
        state.error("内置预设只能读取");
        return;
    }
    if backend.supports_browser_io() && state.preset_source == PresetSource::Community {
        state.error("社区预设只读：请先复制到“用户自定义”后再导出");
        return;
    }
    let Some(name) = state
        .selected_preset_name
        .clone()
        .filter(|name| !name.trim().is_empty())
    else {
        state.error("请先在列表中选择预设");
        return;
    };
    let source = state
        .preset_list
        .iter()
        .find(|entry| entry.name.eq_ignore_ascii_case(&name))
        .map_or(state.preset_source, |entry| entry.source);
    if backend.supports_browser_io() {
        backend.begin_export(source, &name);
        apply_preset_events(state, ctx, backend);
    } else {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = source;
            ctx.data_mut(|data| {
                data.insert_temp(egui::Id::unique(EXPORT_TRIGGER_KEY), true);
            });
        }
        #[cfg(target_arch = "wasm32")]
        state.error("预设服务不可用");
    }
}

/// 原生统一选择器入口：每帧轮询导入/导出选择结果并转成后端事件。
#[cfg(not(target_arch = "wasm32"))]
fn poll_preset_pickers(state: &mut AppState, ctx: &egui::Context, backend: &LocalPresetBackend) {
    let import_trigger = ctx.data_mut(|data| {
        data.remove_temp::<bool>(egui::Id::unique(IMPORT_TRIGGER_KEY))
            .unwrap_or(false)
    });
    if let Some(paths) = crate::native_picker::pick_paths(
        ctx,
        egui::Id::unique("preset-manager-import-picker"),
        crate::native_picker::FallbackPickKind::Files,
        "导入预设",
        &[("JSON 预设", &["json"])],
        None,
        None,
        import_trigger,
    ) {
        backend.import_paths(&paths);
    }

    let export_trigger = ctx.data_mut(|data| {
        data.remove_temp::<bool>(egui::Id::unique(EXPORT_TRIGGER_KEY))
            .unwrap_or(false)
    });
    let default_name = state
        .selected_preset_name
        .as_ref()
        .map(|name| format!("{name}.json"))
        .unwrap_or_default();
    if let Some(paths) = crate::native_picker::pick_paths(
        ctx,
        egui::Id::unique("preset-manager-export-picker"),
        crate::native_picker::FallbackPickKind::Save,
        "导出预设",
        &[("JSON 预设", &["json"])],
        None,
        Some(&default_name),
        export_trigger,
    ) && let Some(path) = paths.into_iter().next()
    {
        let Some(name) = state.selected_preset_name.clone() else {
            state.error("请先在列表中选择预设");
            return;
        };
        let source = state
            .preset_list
            .iter()
            .find(|entry| entry.name.eq_ignore_ascii_case(&name))
            .map_or(state.preset_source, |entry| entry.source);
        backend.export_to(source, &name, &path);
    }
}

fn reset_panel(state: &mut AppState) {
    state.preset = PresetV6::default();
    state.preset_name_input.clear();
    state.preset_modified = true;
    state.info("已重置参数面板");
}

/// 清理管理页临时状态（预览缓存、待确认、拖拽、请求意图）；登出/401/会话结束时调用。
pub fn reset_transient_state(ctx: &egui::Context) {
    clear_preview(ctx);
    ctx.data_mut(|data| {
        data.remove_temp::<PendingConfirm>(pending_id());
        data.remove_temp::<DragState>(drag_id());
        data.remove_temp::<usize>(post_delete_id());
    });
    store_ops(ctx, ManagerPending::default());
    store_requests(ctx, LoadRequests::default());
}

/// 拖拽落点下标（`0..=行数`）：按指针纵坐标与各行中心比较。
fn drop_index(pointer_y: f32, rows: &[egui::Rect]) -> usize {
    rows.iter()
        .position(|rect| pointer_y < rect.center().y)
        .unwrap_or(rows.len())
}

/// 键盘排序（Alt+↑/↓）在 `reordered_entries` 里的落点；越界返回 `None`。
///
/// `insert_at` 是“删除前坐标”：上移落到 `from-1`，下移落到 `from+2`（等价于向后一位）。
fn keyboard_reorder_insert_at(from: usize, len: usize, up: bool) -> Option<usize> {
    if len == 0 || from >= len {
        return None;
    }
    if up {
        from.checked_sub(1)
    } else {
        (from + 2 <= len).then_some(from + 2)
    }
}

/// 落点是否为“无变化”（落在自身之前或之后紧邻位置）。
fn reorder_is_noop(from: usize, insert_at: usize) -> bool {
    insert_at == from || insert_at == from + 1
}

/// 按拖拽结果重排列表（`insert_at` 为删除前坐标，`0..=len`）。
fn reordered_entries(
    entries: &[PresetListEntry],
    from: usize,
    insert_at: usize,
) -> Vec<PresetListEntry> {
    if from >= entries.len() || reorder_is_noop(from, insert_at) {
        return entries.to_vec();
    }
    let mut result = entries.to_vec();
    let item = result.remove(from);
    let target = if insert_at > from {
        insert_at - 1
    } else {
        insert_at
    };
    result.insert(target.min(result.len()), item);
    result
}

/// 排序文件行格式：每行一个含扩展名的文件名（上游 `.preset-order.txt`）。
fn order_file_names(entries: &[PresetListEntry]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| format!("{}.json", entry.name))
        .collect()
}

/// 把重排结果写回 `.preset-order.txt` 并更新内存列表（拖拽与键盘 Alt+↑/↓ 共用）。
fn commit_reorder(
    ctx: &egui::Context,
    state: &mut AppState,
    backend: &dyn PresetBackend,
    reordered: Vec<PresetListEntry>,
) {
    let names = order_file_names(&reordered);
    update_ops(ctx, |ops| ops.reorder = true);
    backend.reorder(PresetSource::User, &names);
    state.preset_list = reordered;
    apply_preset_events(state, ctx, backend);
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::preset::builtin::builtin_presets;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn test_state(tag: &str) -> AppState {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-{tag}-{}",
            std::process::id()
        ));
        // 保证默认“用户自定义”来源下的用户目录为空，避免历史残留影响列表断言。
        let _ = std::fs::remove_dir_all(&root);
        AppState::new(DataPaths::from_root(&root), Settings::default())
    }

    /// 与 `state` 使用同一数据目录的原生本地预设后端（测试直接驱动管理页操作）。
    fn test_backend(state: &AppState) -> LocalPresetBackend {
        LocalPresetBackend::new(PresetStore::new(state.data.preset_dir.clone()))
    }

    /// 跑两帧无输入事件的管理器页（用于默认来源/列表刷新断言）。
    fn render_manager_two_frames(state: &mut AppState) {
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<crate::events::UiCommand>();
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render(state, ui, &cmd_tx);
            });
            output.textures_delta.clear();
        }
    }

    fn entry(name: &str, source: PresetSource) -> PresetListEntry {
        PresetListEntry {
            name: name.to_owned(),
            note: String::new(),
            source,
        }
    }

    fn last_notice(state: &AppState) -> &str {
        state
            .notifications
            .back()
            .map_or("", |notice| notice.text.as_str())
    }

    #[test]
    fn source_labels_match_3fui_designer() {
        assert_eq!(source_label(PresetSource::Builtin), "开发者内置");
        assert_eq!(source_label(PresetSource::User), "用户自定义");
        assert_eq!(source_label(PresetSource::Community), "从社区下载");
    }

    #[test]
    fn pending_confirm_messages_are_actionable() {
        assert_eq!(
            PendingConfirm {
                kind: PendingKind::SaveNew,
                name: "我的预设-2".to_owned(),
            }
            .message(),
            "确认新建用户预设：我的预设-2？"
        );
        assert_eq!(
            PendingConfirm {
                kind: PendingKind::Overwrite,
                name: "我的预设".to_owned(),
            }
            .message(),
            "确认覆盖当前预设：我的预设？"
        );
        assert_eq!(
            PendingConfirm {
                kind: PendingKind::Reset,
                name: String::new(),
            }
            .message(),
            "确认重置当前参数面板的全部参数？"
        );
        assert_eq!(
            PendingConfirm {
                kind: PendingKind::Delete,
                name: "旧预设".to_owned(),
            }
            .message(),
            "确认删除预设：旧预设？（Linux 为永久删除，不可恢复）"
        );
        assert_eq!(
            PendingConfirm {
                kind: PendingKind::Load,
                name: "我的预设".to_owned(),
            }
            .message(),
            "当前参数面板有未保存修改，确认加载预设：我的预设？"
        );
        assert_eq!(
            PendingConfirm {
                kind: PendingKind::SaveNew,
                name: String::new(),
            }
            .message(),
            "确认新建用户预设（名称将自动生成）？"
        );
    }

    #[test]
    fn can_overwrite_only_for_user_source_with_selection() {
        let mut state = test_state("overwrite-gate");
        state.preset_source = PresetSource::User;
        assert!(!can_overwrite(&state), "未选中时不可覆盖");
        state.selected_preset_name = Some("甲".to_owned());
        assert!(can_overwrite(&state));
        state.preset_source = PresetSource::Community;
        assert!(!can_overwrite(&state), "社区预设只读");
        state.preset_source = PresetSource::Builtin;
        assert!(!can_overwrite(&state), "内置预设只读");
        assert_eq!(
            requested_save_name(&state),
            "",
            "名称输入为空时交给 safe_file_name 回退时间戳名"
        );
        state.preset_name_input = "  新名字  ".to_owned();
        assert_eq!(
            requested_save_name(&state),
            "新名字",
            "名称输入优先并清理空白"
        );
    }

    #[test]
    fn drop_index_maps_pointer_to_insert_position() {
        let rows: Vec<egui::Rect> = (0..3)
            .map(|index| {
                egui::Rect::from_min_size(
                    egui::pos2(0.0, index as f32 * 22.0),
                    egui::vec2(200.0, 20.0),
                )
            })
            .collect();
        assert_eq!(drop_index(-5.0, &rows), 0, "列表上方 → 最前");
        assert_eq!(drop_index(5.0, &rows), 0, "第一行上半 → 最前");
        assert_eq!(drop_index(15.0, &rows), 1, "第一行下半 → 第二行之前");
        assert_eq!(drop_index(35.0, &rows), 2);
        assert_eq!(drop_index(100.0, &rows), 3, "列表下方 → 末尾");
        assert_eq!(drop_index(0.0, &[]), 0, "空列表 → 0");
    }

    #[test]
    fn reordered_entries_moves_item_to_drop_position() {
        let entries = vec![
            entry("甲", PresetSource::User),
            entry("乙", PresetSource::User),
            entry("丙", PresetSource::User),
            entry("丁", PresetSource::User),
        ];
        fn names(entries: &[PresetListEntry]) -> Vec<&str> {
            entries.iter().map(|entry| entry.name.as_str()).collect()
        }
        // 甲 拖到 丙 之前（落点在原始列表下标 2）。
        let moved = reordered_entries(&entries, 0, 2);
        assert_eq!(names(&moved), vec!["乙", "甲", "丙", "丁"]);
        // 丁 拖到最前。
        let moved = reordered_entries(&entries, 3, 0);
        assert_eq!(names(&moved), vec!["丁", "甲", "乙", "丙"]);
        // 乙 拖到末尾。
        let moved = reordered_entries(&entries, 1, 4);
        assert_eq!(names(&moved), vec!["甲", "丙", "丁", "乙"]);
        // 落在自身前后 = 无变化。
        assert_eq!(names(&reordered_entries(&entries, 1, 1)), names(&entries));
        assert_eq!(names(&reordered_entries(&entries, 1, 2)), names(&entries));
        assert!(reorder_is_noop(3, 4));
        assert!(!reorder_is_noop(0, 4));
        // 排序文件行格式：含扩展名的文件名。
        assert_eq!(
            order_file_names(&entries),
            vec!["甲.json", "乙.json", "丙.json", "丁.json"]
        );
    }

    /// 拖拽重排后的顺序写入 `.preset-order.txt`，重新读取列表时保持。
    #[test]
    fn drag_order_is_persisted_and_reloaded() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-drag-order-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        for name in ["甲", "乙", "丙"] {
            store
                .save(name, &PresetV6::default())
                .expect("保存排序测试预设");
        }
        let list: Vec<PresetListEntry> = store
            .list_user()
            .expect("列出用户预设")
            .into_iter()
            .map(|entry| PresetListEntry {
                name: entry.name,
                note: entry.note,
                source: PresetSource::User,
            })
            .collect();
        assert_eq!(
            list.iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["甲", "乙", "丙"]
        );
        // 把“丙”拖到最前并落盘。
        let reordered = reordered_entries(&list, 2, 0);
        store
            .write_order(&order_file_names(&reordered))
            .expect("写入排序");
        let reloaded = store.list_user().expect("重新列出用户预设");
        assert_eq!(
            reloaded
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["丙", "甲", "乙"]
        );
        // 新建预设仍追加到排序末尾，不破坏拖拽结果。
        store
            .save_new("丁", &PresetV6::default(), false)
            .expect("保存新预设");
        let after_new = store.list_user().expect("新建后列表");
        assert_eq!(
            after_new
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["丙", "甲", "乙", "丁"]
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn save_new_flow_uses_unique_name_and_selects_it() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-save-new-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        store
            .save("甲", &PresetV6::default())
            .expect("保存既有预设");
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        state.preset_source = PresetSource::User;
        state.preset.preset_note = "新内容".to_owned();
        state.preset_name_input = "甲".to_owned();

        let backend = ManagerBackend::Local(Arc::new(test_backend(&state)));
        let ctx = egui::Context::default();
        let pending = request_save_new(&mut state, &backend).expect("保存新预设应进入确认流程");
        assert_eq!(pending.kind, PendingKind::SaveNew);
        assert_eq!(pending.name, "甲-2", "确认框应显示最终唯一名");
        assert!(store.user_dir().join("甲.json").is_file());
        assert!(
            !store.user_dir().join("甲-2.json").exists(),
            "确认前不得写入"
        );

        perform_save_new(&ctx, &mut state, backend.as_trait(), &pending.name);
        assert!(store.user_dir().join("甲-2.json").is_file());
        assert_eq!(
            store.load("甲-2").expect("读取新预设").preset_note,
            "新内容"
        );
        assert_eq!(state.selected_preset_name.as_deref(), Some("甲-2"));
        assert_eq!(state.preset_source, PresetSource::User);
        assert!(!state.preset_modified);
        assert!(state.preset_list.iter().any(|entry| entry.name == "甲-2"));
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn delete_waits_for_confirmation_and_removes_after() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-delete-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        store.save("待删", &PresetV6::default()).expect("保存预设");
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        state.preset_source = PresetSource::User;
        state.selected_preset_name = Some("待删".to_owned());
        state.preset_name_input = "待删".to_owned();
        state.preset_list = vec![entry("待删", PresetSource::User)];

        let backend = test_backend(&state);
        let ctx = egui::Context::default();
        let pending = request_delete(&mut state, &backend).expect("删除应进入确认流程");
        assert_eq!(pending.kind, PendingKind::Delete);
        assert_eq!(pending.name, "待删");
        assert!(
            store.user_dir().join("待删.json").is_file(),
            "确认前不得删除"
        );

        delete_preset(&ctx, &mut state, &backend, &pending.name);
        assert!(!store.user_dir().join("待删.json").exists());
        assert!(state.preset_list.is_empty());
        assert!(state.selected_preset_name.is_none());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn overwrite_missing_file_refreshes_list_and_reports_error() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-overwrite-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        state.preset_source = PresetSource::User;
        state.selected_preset_name = Some("已消失".to_owned());

        let backend = test_backend(&state);
        let ctx = egui::Context::default();
        perform_overwrite(&ctx, &mut state, &backend, "已消失");
        assert!(!store.user_dir().join("已消失.json").exists());
        assert!(!state.preset_list_dirty, "刷新列表后清空脏标记");
        let last = state.notifications.back().expect("应提示文件已不存在");
        assert!(last.text.contains("已不存在"), "提示：{}", last.text);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 断损坏的预设文件时，预览区显示“读取失败：…”而不是静默空白。
    #[test]
    fn broken_preset_preview_reports_read_failure() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-broken-preview-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        std::fs::create_dir_all(store.user_dir()).expect("创建用户目录");
        std::fs::write(store.user_dir().join("损坏.json"), b"{ not json").expect("写坏文件");
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        let backend = test_backend(&state);
        let ctx = egui::Context::default();
        select_entry(
            &ctx,
            &mut state,
            &backend,
            &entry("损坏", PresetSource::User),
        );
        let preview = load_preview(&ctx).expect("应缓存预览结果");
        let error = preview.error.expect("应报告读取失败");
        assert!(error.starts_with("读取失败："), "提示：{error}");
        assert!(preview.overview.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    /// 默认来源“用户自定义”+ 空用户目录：首帧列表为空、无选中、不 panic。
    #[test]
    fn renders_manager_page_with_default_user_source_and_empty_dir() {
        let mut state = test_state("ui-user-empty");
        assert_eq!(state.preset_source, PresetSource::User);
        render_manager_two_frames(&mut state);
        assert!(
            state.preset_list.is_empty(),
            "空用户目录应显示空列表：{:?}",
            state.preset_list
        );
        assert!(!state.preset_list_dirty, "渲染后应完成列表刷新");
        // 首次刷新列表不自动选中（3FUI 空白选择 + 空预览）。
        assert!(state.selected_preset_name.is_none());
    }

    /// 内置来源：列表加载开发者内置预设、不自动选中；只读门控仍生效。
    #[test]
    fn renders_manager_page_with_builtin_source_read_only() {
        let mut state = test_state("ui-builtin");
        state.preset_source = PresetSource::Builtin;
        render_manager_two_frames(&mut state);
        assert_eq!(state.preset_source, PresetSource::Builtin);
        assert!(!state.preset_list.is_empty(), "内置来源应有开发者内置预设");
        assert!(
            state
                .preset_list
                .iter()
                .all(|entry| entry.source == PresetSource::Builtin)
        );
        assert!(state.selected_preset_name.is_none(), "首帧不自动选中");
        assert!(!can_overwrite(&state), "内置来源不可覆盖");
    }

    #[test]
    fn reset_panel_restores_default_preset_and_clears_name() {
        let mut state = test_state("reset");
        state.preset.output_container = ".mkv".to_owned();
        state.preset_name_input = "我的预设".to_owned();
        state.selected_preset_name = Some("我的预设".to_owned());
        reset_panel(&mut state);
        assert_eq!(state.preset, PresetV6::default());
        assert!(state.preset_name_input.is_empty());
        // 3FUI `重置面板` 只清名称输入，列表选中项保留。
        assert_eq!(state.selected_preset_name.as_deref(), Some("我的预设"));
        assert!(state.preset_modified);
    }

    #[test]
    fn user_preset_select_preview_rename_note_and_delete() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-user-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        let preset = PresetV6 {
            output_container: ".mkv".to_owned(),
            preset_note: "备注".to_owned(),
            ..PresetV6::default()
        };
        store.save("甲", &preset).expect("保存测试预设");

        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        state.preset_source = PresetSource::User;
        state.preset_list_dirty = true;
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 900.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(raw(), |ui| {
            render(&mut state, ui, &cmd_tx);
        });
        output.textures_delta.clear();
        assert_eq!(state.preset_list.len(), 1);
        assert!(state.selected_preset_name.is_none());

        let backend = test_backend(&state);

        // 单击选中：只预览 + 回填名称/备注，不加载参数面板。
        let entry = state.preset_list[0].clone();
        select_entry(&ctx, &mut state, &backend, &entry);
        let preview = load_preview(&ctx).expect("应生成预览");
        assert_eq!(preview.name, "甲");
        assert!(!preview.overview.is_empty());
        assert_eq!(state.preset_name_input, "甲");
        assert_eq!(state.preset.preset_note, "备注");
        assert_eq!(state.preset.output_container, "");

        // 变更名称：用户预设改名后旧文件删除、新文件存在。
        state.preset_name_input = "乙".to_owned();
        rename_preset(&ctx, &mut state, &backend);
        assert!(store.user_dir().join("乙.json").is_file());
        assert!(!store.user_dir().join("甲.json").exists());

        // 变更备注：写回选中预设文件。
        state.preset.preset_note = "新备注".to_owned();
        update_note(&ctx, &mut state, &backend);
        assert_eq!(store.load("乙").expect("读取预设").preset_note, "新备注");

        // Delete：Linux 无回收站 → 永久删除（平台限制）。
        delete_preset(&ctx, &mut state, &backend, "乙");
        assert!(!store.user_dir().join("乙.json").exists());
        assert!(state.preset_list.is_empty());
        std::fs::remove_dir_all(&root).ok();
    }

    /// 收集一帧中所有文本形状的文本 + 实际矩形（布局几何断言用）。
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
        let mut texts = Vec::new();
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    /// 名称行布局预算——1184×661 最小窗口下名称框 ≥160 且名称+按钮+间距不超行宽。
    #[test]
    fn name_row_layout_keeps_rename_button_inside_row() {
        const CONTENT_WIDTH: f32 = 734.0; // 1184 窗口 - 侧栏 200 - 二级导航 210 - 边距 40
        const OVERWRITE_WIDTH: f32 = 100.0;
        const RENAME_WIDTH: f32 = 74.0;
        let available = CONTENT_WIDTH - OVERWRITE_WIDTH - NAME_ROW_GAP;
        let layout = name_row_layout(available, CONTENT_WIDTH, RENAME_WIDTH);
        assert!(!layout.on_own_row, "最小窗口下名称框仍可与按钮同行");
        assert!(
            layout.name_width >= NAME_ROW_MIN_WIDTH,
            "名称框过窄：{}",
            layout.name_width
        );
        assert!(
            OVERWRITE_WIDTH + NAME_ROW_GAP + layout.name_width + NAME_ROW_GAP + RENAME_WIDTH
                <= CONTENT_WIDTH,
            "名称行总宽超出可用宽度：{:?}",
            layout
        );

        // 极窄窗口：名称输入与按钮独立成行，按钮不得被裁掉。
        let layout = name_row_layout(140.0, 300.0, RENAME_WIDTH);
        assert!(layout.on_own_row);
        assert!(layout.name_width >= 120.0);
        assert!(layout.name_width + NAME_ROW_GAP + RENAME_WIDTH <= 300.0);
    }

    /// 渲染回归：1184×661 最小窗口（内容宽 734）下「变更名称」按钮仍在可视区内。
    #[test]
    fn rename_button_stays_visible_at_min_window_width() {
        const CONTENT_WIDTH: f32 = 734.0;
        let mut state = test_state("rename-visible");
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let ctx = egui::Context::default();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 661.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(CONTENT_WIDTH, 661.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            texts = collect_text_rects(&output);
            output.textures_delta.clear();
        }
        let (_, rename_rect) = texts
            .iter()
            .find(|(text, _)| text == "变更名称")
            .expect("预设管理行 B 应渲染「变更名称」按钮");
        assert!(
            rename_rect.right() <= CONTENT_WIDTH,
            "「变更名称」被挤出可视区：{rename_rect:?}，内容宽 {CONTENT_WIDTH}"
        );
        assert!(rename_rect.width() > 20.0, "「变更名称」宽度异常");
        assert!(
            texts.iter().any(|(text, _)| text == WATER_NAME),
            "名称输入框水印应可见（保证名称控件已渲染）"
        );
    }

    /// 960×540@2.0 等效逻辑宽：工具条按钮整项折行，不压成竖排、不越出右安全区。
    #[test]
    fn toolbar_buttons_wrap_inside_at_960_logical_width() {
        for theme in [Theme::dark(), Theme::light()] {
            let output = render_manager_shell(theme, 960.0, 1400.0, "dpi200", |_| {});
            let texts = collect_text_rects(&output);
            let reserve = theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
            let limit = 960.0 - 20.0 - reserve;
            let find = |needle: &str| -> egui::Rect {
                texts
                    .iter()
                    .find(|(text, _)| text == needle)
                    .map(|(_, rect)| *rect)
                    .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
            };
            // 底部「变更备注」在 960 宽时因三栏纵向堆叠落到滚动区下方，由
            // layout_probe 矩阵 B（完整记录控件矩形）覆盖；这里验证首屏工具条按钮。
            for button in ["保存新预设", "重置整个面板", "变更名称", "导出"] {
                let rect = find(button);
                assert!(
                    rect.right() <= limit,
                    "按钮「{button}」超出右安全区：{rect:?}（上限 {limit}）"
                );
                assert!(
                    rect.height() <= 30.0,
                    "按钮「{button}」文字不应被压成竖排多行：{rect:?}"
                );
            }
            // 行 A 在窄窗必须折行：导出/重置整项落到第二行，顺序仍为 导出 → 重置。
            let save = find("保存新预设");
            let export = find("导出");
            let reset = find("重置整个面板");
            assert!(
                export.center().y > save.center().y + 10.0,
                "行 A 应在窄窗折行：{save:?} vs {export:?}"
            );
            assert!(
                (reset.center().y - export.center().y).abs() <= 2.0
                    && reset.left() > export.right(),
                "折行后「重置整个面板」应紧随「导出」同行：{export:?} vs {reset:?}"
            );
        }
    }

    /// 6.6.8：行 A「来源 → 保存新预设 → 额外保存输出位置 → 导入 → 导出 → 重置整个面板」
    /// 与行 B「覆盖保存当前 → 名称 → 变更名称」各一行；底部备注行「备注(Fill)→ 变更备注」。
    #[test]
    fn toolbar_row_order_matches_6_6_8_spec() {
        const CONTENT_WIDTH: f32 = 734.0;
        let mut state = test_state("toolbar-order");
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(CONTENT_WIDTH, 900.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            texts = collect_text_rects(&output);
            output.textures_delta.clear();
        }
        let find = |needle: &str| -> egui::Rect {
            texts
                .iter()
                .find(|(text, _)| text == needle)
                .map(|(_, rect)| *rect)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
        };
        // 行 A：6.6.8 指定顺序（保存新预设 → 额外保存输出位置 → 导入 → 导出 → 重置整个面板）。
        let row_a = [
            find("保存新预设"),
            find("额外保存输出位置"),
            find("导入"),
            find("导出"),
            find("重置整个面板"),
        ];
        for pair in row_a.windows(2) {
            assert!(
                (pair[1].center().y - pair[0].center().y).abs() <= 2.0,
                "行 A 控件应同行：{pair:?}"
            );
            assert!(
                pair[1].left() > pair[0].right(),
                "行 A 顺序应为 保存新预设→额外保存输出位置→导入→导出→重置整个面板：{pair:?}"
            );
        }
        // 行 B：覆盖保存当前 → 名称(Fill)→ 变更名称。
        let overwrite = find("覆盖保存当前");
        let name = find(WATER_NAME);
        let rename = find("变更名称");
        for (left, right) in [(&overwrite, &name), (&name, &rename)] {
            assert!(
                (right.center().y - left.center().y).abs() <= 2.0,
                "行 B 控件应同行：{left:?} vs {right:?}"
            );
            assert!(
                right.left() > left.right(),
                "行 B 顺序错误：{left:?} vs {right:?}"
            );
        }
        assert!(
            name.width() > 200.0,
            "名称输入框应为 Fill 宽（>200），实际 {}",
            name.width()
        );
        assert!(
            row_a[0].top() < overwrite.top()
                && (overwrite.center().y - name.center().y).abs() <= 2.0,
            "行 A 应在行 B 之上且行 B 内控件同行：保存新预设={:?} 覆盖保存当前={:?} 名称={:?}",
            row_a[0],
            overwrite,
            name
        );
        // 底部备注行：备注(Fill)→ 变更备注；在行 B 之下。
        let note = find(WATER_NOTE);
        let note_button = {
            let mut rect = None;
            for (text, rect_) in &texts {
                if text == "变更备注" {
                    rect = Some(*rect_);
                    break;
                }
            }
            rect.expect("应渲染「变更备注」按钮")
        };
        assert!(
            (note.center().y - note_button.center().y).abs() <= 2.0,
            "备注行应同行：{note:?} vs {note_button:?}"
        );
        assert!(
            note.left() < note_button.left() && note.right() < note_button.left(),
            "备注输入应在变更备注左侧"
        );
        assert!(
            note.top() > rename.bottom(),
            "备注行应在行 B 之下：{note:?} vs {rename:?}"
        );
    }

    /// 备注行宽度预算：1184×661 最小窗口下备注框为 Fill(>400)，「变更备注」完整可见。
    #[test]
    fn note_row_keeps_remark_button_visible_at_min_window() {
        use crate::layout_probe::{KIND_SECONDARY_BUTTON, KIND_TEXT_FIELD, ProbeSession};
        use crate::state::{Page, ParamPage};

        let mut state = test_state("note-probe");
        state.page = Page::ParameterPanel;
        state.param_page = ParamPage::Manager;
        let session = ProbeSession::new(1.0);
        let records = session.render(&mut state, 1184.0, 661.0);
        let note = records
            .iter()
            .find(|record| record.kind == KIND_TEXT_FIELD && record.label.contains("preset-note"))
            .expect("备注输入框应记录到 probe");
        let button = records
            .iter()
            .find(|record| {
                record.kind == KIND_SECONDARY_BUTTON && record.label.contains("变更备注")
            })
            .expect("变更备注按钮应记录到 probe");
        assert!(
            note.rect.width() > 400.0,
            "备注输入框应为 Fill 宽，实际 {}",
            note.rect.width()
        );
        assert!(
            (note.rect.center().y - button.rect.center().y).abs() <= 2.0,
            "备注输入框与变更备注应同行：{:?} vs {:?}",
            note.rect,
            button.rect
        );
        assert!(
            note.rect.right() < button.rect.left(),
            "变更备注应在备注输入框右侧且不重叠"
        );
        assert!(
            button.rect.right() <= 1184.0,
            "变更备注被挤出窗口：{:?}",
            button.rect
        );
    }

    #[test]
    fn keyboard_reorder_insert_at_moves_one_step_and_writes_same_order() {
        // 上移 insert_at=from-1；下移 insert_at=from+2（删除前坐标）；首尾越界不移动。
        assert_eq!(keyboard_reorder_insert_at(0, 4, true), None);
        assert_eq!(keyboard_reorder_insert_at(3, 4, false), None);
        assert_eq!(keyboard_reorder_insert_at(2, 4, true), Some(1));
        assert_eq!(keyboard_reorder_insert_at(2, 4, false), Some(4));
        assert_eq!(keyboard_reorder_insert_at(0, 0, true), None);
        // 与拖拽共用 reordered_entries：Alt+↑/↓ 的顺序结果与落盘数据一致。
        let entries = vec![
            entry("甲", PresetSource::User),
            entry("乙", PresetSource::User),
            entry("丙", PresetSource::User),
        ];
        fn names(entries: &[PresetListEntry]) -> Vec<&str> {
            entries.iter().map(|entry| entry.name.as_str()).collect()
        }
        let insert = keyboard_reorder_insert_at(2, 3, true).expect("丙可上移");
        let moved = reordered_entries(&entries, 2, insert);
        assert_eq!(names(&moved), vec!["甲", "丙", "乙"]);
        let insert = keyboard_reorder_insert_at(0, 3, false).expect("甲可下移");
        let moved = reordered_entries(&entries, 0, insert);
        assert_eq!(names(&moved), vec!["乙", "甲", "丙"]);
        // 键盘排序提示写进页面说明（可发现性）。
        assert!(PAGE_DESC.contains("Alt+↑/↓"));
    }

    // -----------------------------------------------------------------------
    // 键盘无障碍：预设行 Enter/Space 加载、Delete/Alt 守卫、事件级断言
    // -----------------------------------------------------------------------

    fn keyboard_input(events: Vec<egui::Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            events,
            ..egui::RawInput::default()
        }
    }

    fn key_event(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    /// 只渲染左侧预设列表一帧（注入键盘事件）；返回本帧读到的待确认操作。
    ///
    /// `focus_text_edit=true` 时在列表前放一个聚焦的文本框，用于验证「文本输入焦点」守卫。
    fn render_list_frame(
        ctx: &egui::Context,
        state: &mut AppState,
        backend: &dyn PresetBackend,
        events: Vec<egui::Event>,
        focus_text_edit: bool,
    ) -> Option<PendingConfirm> {
        let theme = state.theme;
        let mut pending_after = None;
        let mut text = String::new();
        let mut output = ctx.run_ui(keyboard_input(events), |ui| {
            if focus_text_edit {
                let edit = ui.add(egui::TextEdit::singleline(&mut text));
                edit.request_focus();
            }
            list_column(ui, state, backend, theme, 420.0);
            pending_after = load_pending(ui);
        });
        output.textures_delta.clear();
        pending_after
    }

    fn builtin_entries(count: usize) -> Vec<PresetListEntry> {
        builtin_presets()
            .into_iter()
            .take(count)
            .map(|(name, _)| PresetListEntry {
                name: name.to_owned(),
                note: String::new(),
                source: PresetSource::Builtin,
            })
            .collect()
    }

    fn builtin_preset(name: &str) -> PresetV6 {
        builtin_presets()
            .into_iter()
            .find(|(candidate, _)| *candidate == name)
            .map(|(_, preset)| preset)
            .expect("内置预设应存在")
    }

    #[test]
    fn preset_row_enter_loads_preset_and_updates_preview() {
        let ctx = egui::Context::default();
        let mut state = test_state("enter-load");
        let backend = test_backend(&state);
        let entries = builtin_entries(2);
        let first = entries[0].name.clone();
        state.preset_source = PresetSource::Builtin;
        state.preset_list = entries;
        state.preset = PresetV6::default();
        let before = state.preset.clone();
        // 帧 1：Tab 聚焦列表首行；帧 2：Enter = 选中 + 加载（不是只选中）。
        render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        assert!(
            ctx.memory(|memory| memory.focused().is_some()),
            "Tab 应把焦点移到预设行"
        );
        assert_eq!(state.preset, before, "仅聚焦不应加载预设");
        render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            false,
        );
        assert_eq!(
            state.selected_preset_name.as_deref(),
            Some(first.as_str()),
            "Enter 应选中焦点行"
        );
        assert_eq!(state.preset, builtin_preset(&first), "Enter 应真正加载预设");
        assert_ne!(state.preset, before);
        let preview: Option<PresetPreview> = ctx.data(|data| data.get_temp(preview_id()));
        let preview = preview.expect("加载后应写入预览缓存");
        assert_eq!(preview.name, first);
        assert!(
            !preview.overview.is_empty() || !preview.command.is_empty(),
            "预览内容应随加载更新：{preview:?}"
        );
    }

    #[test]
    fn preset_row_space_loads_focused_second_row() {
        let ctx = egui::Context::default();
        let mut state = test_state("space-load");
        let backend = test_backend(&state);
        let entries = builtin_entries(2);
        let second = entries[1].name.clone();
        state.preset_source = PresetSource::Builtin;
        state.preset_list = entries;
        state.preset = PresetV6::default();
        // Tab 两次：焦点落到第二行；Space = 选中 + 加载。
        render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![key_event(egui::Key::Space, egui::Modifiers::NONE)],
            false,
        );
        assert_eq!(state.selected_preset_name.as_deref(), Some(second.as_str()));
        assert_eq!(state.preset, builtin_preset(&second));
    }

    #[test]
    fn loading_with_unsaved_changes_requires_confirmation() {
        let ctx = egui::Context::default();
        let mut state = test_state("load-confirm");
        let backend = test_backend(&state);
        let entries = builtin_entries(2);
        let first = entries[0].name.clone();
        state.preset_source = PresetSource::Builtin;
        state.preset_list = entries;
        state.preset = PresetV6::default();
        state.preset_modified = true;
        render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        let pending = render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![key_event(egui::Key::Enter, egui::Modifiers::NONE)],
            false,
        )
        .expect("有未保存修改时加载必须先确认");
        assert_eq!(pending.kind, PendingKind::Load);
        assert_eq!(pending.name, first);
        assert_eq!(
            state.preset,
            PresetV6::default(),
            "确认前不得用目标预设覆盖当前编辑"
        );
        assert!(state.preset_modified, "取消/确认前保持未保存标记");

        confirm_load_pending(&ctx, &mut state, &backend, &pending.name);
        assert_eq!(state.preset, builtin_preset(&first), "确认后加载目标预设");
        assert_eq!(state.selected_preset_name.as_deref(), Some(first.as_str()));
        assert!(!state.preset_modified, "加载成功后清除未保存标记");
    }

    #[test]
    fn copy_creates_user_preset_and_selects_actual_name() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-copy-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        let preset = PresetV6 {
            preset_note: "原件".to_owned(),
            ..PresetV6::default()
        };
        store.save("甲", &preset).expect("保存源预设");
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        state.preset_source = PresetSource::User;
        state.preset_list = vec![entry("甲", PresetSource::User)];
        state.selected_preset_name = Some("甲".to_owned());
        state.preset_name_input = "甲".to_owned();
        let backend = test_backend(&state);
        let ctx = egui::Context::default();

        copy_preset(&ctx, &mut state, &backend);

        assert!(
            store.user_dir().join("甲-2.json").is_file(),
            "复制应创建新文件"
        );
        assert_eq!(store.load("甲-2").expect("读取副本").preset_note, "原件");
        assert_eq!(
            state.selected_preset_name.as_deref(),
            Some("甲-2"),
            "复制后选中服务端/存储返回的实际新名称"
        );
        assert_eq!(state.preset_name_input, "甲-2");
        assert_eq!(state.preset_source, PresetSource::User);
        assert!(
            state.preset_list.iter().any(|entry| entry.name == "甲-2"),
            "复制后刷新列表：{:?}",
            state.preset_list
        );
        assert_eq!(state.preset, PresetV6::default(), "复制不改变当前参数面板");
        assert!(
            last_notice(&state).contains("已复制预设：甲-2"),
            "提示：{}",
            last_notice(&state)
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn import_and_export_events_update_list_and_notify() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-import-export-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let store = PresetStore::new(root.join("Preset_v6"));
        std::fs::create_dir_all(&root).expect("创建测试数据目录");
        let source = root.join("导入文件.json");
        std::fs::write(&source, r#"{"预设备注":"导入备注","输出容器":".mp4"}"#)
            .expect("写导入文件");
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        let backend = test_backend(&state);
        let ctx = egui::Context::default();

        backend.import_paths(&[source]);
        apply_preset_events(&mut state, &ctx, &backend);
        assert!(store.user_dir().join("导入文件.json").is_file());
        assert_eq!(state.preset_source, PresetSource::User);
        assert_eq!(state.selected_preset_name.as_deref(), Some("导入文件"));
        assert!(
            state
                .preset_list
                .iter()
                .any(|entry| entry.name == "导入文件")
        );
        assert!(
            last_notice(&state).contains("已导入预设：导入文件"),
            "提示：{}",
            last_notice(&state)
        );

        let dest = root.join("导出文件.json");
        backend.export_to(PresetSource::User, "导入文件", &dest);
        apply_preset_events(&mut state, &ctx, &backend);
        assert!(dest.is_file(), "导出应写出目标 JSON 文件");
        assert!(last_notice(&state).contains("已导出预设"));
        std::fs::remove_dir_all(&root).ok();
    }

    /// 只记录 `request_load`、由测试手动推送事件的后端（验证加载/预览串行状态机）。
    #[derive(Default)]
    struct DelayedBackend {
        events: std::sync::Mutex<std::collections::VecDeque<PresetBackendEvent>>,
        load_calls: std::sync::Mutex<Vec<(PresetSource, String)>>,
    }

    impl DelayedBackend {
        fn push(&self, event: PresetBackendEvent) {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_back(event);
        }

        fn load_calls(&self) -> Vec<(PresetSource, String)> {
            self.load_calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl PresetBackend for DelayedBackend {
        fn request_list(&self, _source: PresetSource) {}

        fn request_load(&self, source: PresetSource, name: &str) {
            self.load_calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((source, name.to_owned()));
        }

        fn save_new(&self, _name: &str, _preset: &PresetV6, _extra: bool) {}

        fn overwrite(&self, _name: &str, _preset: &PresetV6, _extra: bool) {}

        fn copy(&self, _source: PresetSource, _name: &str) {}

        fn delete(&self, _name: &str) {}

        fn rename(&self, _old: &str, _new: &str) {}

        fn update_note(&self, _name: &str, _note: &str) {}

        fn reorder(&self, _source: PresetSource, _names: &[String]) {}

        fn begin_import(&self) {}

        fn begin_export(&self, _source: PresetSource, _name: &str) {}

        fn take_events(&self) -> Vec<PresetBackendEvent> {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .drain(..)
                .collect()
        }

        fn supports_browser_io(&self) -> bool {
            true
        }
    }

    /// 被取代的预览成功响应不得留下“失败丢弃令牌”而吞掉后续真实加载失败。
    #[test]
    fn cancelled_preview_success_does_not_swallow_later_load_failure() {
        let backend = DelayedBackend::default();
        let mut state = test_state("load-flight-cancel");
        let ctx = egui::Context::default();
        state.preset_source = PresetSource::User;
        state.preset_list = vec![
            entry("甲", PresetSource::User),
            entry("乙", PresetSource::User),
        ];

        select_entry(&ctx, &mut state, &backend, &entry("甲", PresetSource::User));
        assert_eq!(
            backend.load_calls(),
            vec![(PresetSource::User, "甲".to_owned())]
        );
        select_entry(&ctx, &mut state, &backend, &entry("乙", PresetSource::User));
        assert_eq!(
            backend.load_calls().len(),
            1,
            "串行化：新预览等待在途预览结束，避免在途失败归属歧义"
        );
        assert_eq!(state.selected_preset_name.as_deref(), Some("乙"));

        // 旧的甲预览成功：结果忽略（选中已是乙），不残留任何计数；乙预览随即发出。
        backend.push(PresetBackendEvent::Loaded {
            source: PresetSource::User,
            name: "甲".to_owned(),
            preset: Box::new(PresetV6::default()),
        });
        apply_preset_events(&mut state, &ctx, &backend);
        assert_eq!(
            backend.load_calls(),
            vec![
                (PresetSource::User, "甲".to_owned()),
                (PresetSource::User, "乙".to_owned()),
            ]
        );
        assert_eq!(state.selected_preset_name.as_deref(), Some("乙"));
        assert!(
            load_preview(&ctx).is_some_and(|preview| preview.name == "乙" && preview.loading),
            "新预览处于读取中，未被旧响应覆盖"
        );

        backend.push(PresetBackendEvent::Loaded {
            source: PresetSource::User,
            name: "乙".to_owned(),
            preset: Box::new(PresetV6 {
                preset_note: "乙备注".to_owned(),
                ..PresetV6::default()
            }),
        });
        apply_preset_events(&mut state, &ctx, &backend);
        let preview = load_preview(&ctx).expect("乙预览应加载完成");
        assert_eq!(preview.name, "乙");
        assert!(!preview.loading && preview.error.is_none());

        // 真正的加载失败必须可见（旧行为此处会被残留令牌吞掉并永久“加载中”）。
        request_preset_load(&ctx, &mut state, &backend, PresetSource::User, "丙");
        let before = state.notifications.len();
        backend.push(PresetBackendEvent::Failed {
            action: "load".to_owned(),
            message: "找不到预设：丙".to_owned(),
        });
        apply_preset_events(&mut state, &ctx, &backend);
        assert!(
            state.notifications.len() > before,
            "加载失败应产生通知：{:?}",
            state.notifications
        );
        assert!(
            last_notice(&state).contains("读取预设失败：找不到预设：丙"),
            "提示：{}",
            last_notice(&state)
        );
        let requests = load_requests(&ctx);
        assert!(
            requests.active.is_none() && requests.pending.is_none(),
            "失败后不应残留请求/意图"
        );
        assert!(!load_ops(&ctx).load && !load_ops(&ctx).preview);
    }

    /// 预览失败不得清掉已排队的加载意图（加载仍在预览失败后发出）。
    #[test]
    fn preview_failure_preserves_pending_load_intent() {
        let backend = DelayedBackend::default();
        let mut state = test_state("load-flight-preview-fail");
        let ctx = egui::Context::default();
        state.preset_source = PresetSource::User;
        state.preset_list = vec![
            entry("甲", PresetSource::User),
            entry("乙", PresetSource::User),
        ];

        select_entry(&ctx, &mut state, &backend, &entry("甲", PresetSource::User));
        request_preset_load(&ctx, &mut state, &backend, PresetSource::User, "乙");
        assert_eq!(
            backend.load_calls(),
            vec![(PresetSource::User, "甲".to_owned())],
            "加载乙应排队等待在途预览甲"
        );

        // 预览甲失败：静默；排队的加载乙必须照常发出，不被当作加载失败清掉。
        backend.push(PresetBackendEvent::Failed {
            action: "load".to_owned(),
            message: "找不到预设：甲".to_owned(),
        });
        apply_preset_events(&mut state, &ctx, &backend);
        assert_eq!(
            backend.load_calls(),
            vec![
                (PresetSource::User, "甲".to_owned()),
                (PresetSource::User, "乙".to_owned()),
            ],
            "预览失败后加载乙必须发出"
        );
        assert!(
            state.notifications.is_empty(),
            "被取代预览的失败不应弹加载错误：{:?}",
            state.notifications
        );
        let requests = load_requests(&ctx);
        let active = requests.active.as_ref().expect("加载乙在途");
        assert_eq!(active.purpose, LoadPurpose::Load);
        assert_eq!(active.name, "乙");

        let loaded = PresetV6 {
            preset_note: "乙备注".to_owned(),
            ..PresetV6::default()
        };
        backend.push(PresetBackendEvent::Loaded {
            source: PresetSource::User,
            name: "乙".to_owned(),
            preset: Box::new(loaded.clone()),
        });
        apply_preset_events(&mut state, &ctx, &backend);
        assert_eq!(state.preset, loaded, "加载意图保留并成功加载乙");
        assert_eq!(state.selected_preset_name.as_deref(), Some("乙"));
        assert!(!state.preset_modified);
        assert!(load_requests(&ctx).active.is_none());
        assert!(!load_ops(&ctx).load);
    }

    /// 加载失败后排队中的预览仍发出；预览结果不加载到参数面板。
    #[test]
    fn load_failure_keeps_pending_preview() {
        let backend = DelayedBackend::default();
        let mut state = test_state("load-flight-load-fail");
        let ctx = egui::Context::default();
        state.preset_source = PresetSource::User;
        state.preset_list = vec![
            entry("乙", PresetSource::User),
            entry("丙", PresetSource::User),
        ];

        request_preset_load(&ctx, &mut state, &backend, PresetSource::User, "乙");
        assert_eq!(
            backend.load_calls(),
            vec![(PresetSource::User, "乙".to_owned())]
        );
        select_entry(&ctx, &mut state, &backend, &entry("丙", PresetSource::User));
        assert_eq!(backend.load_calls().len(), 1, "预览丙排队等待加载乙");
        assert_eq!(state.selected_preset_name.as_deref(), Some("丙"));

        backend.push(PresetBackendEvent::Failed {
            action: "load".to_owned(),
            message: "找不到预设：乙".to_owned(),
        });
        apply_preset_events(&mut state, &ctx, &backend);
        assert!(
            last_notice(&state).contains("读取预设失败：找不到预设：乙"),
            "加载失败应提示：{}",
            last_notice(&state)
        );
        assert_eq!(
            backend.load_calls(),
            vec![
                (PresetSource::User, "乙".to_owned()),
                (PresetSource::User, "丙".to_owned()),
            ],
            "加载失败后排队预览丙应发出"
        );
        let preview_preset = PresetV6 {
            preset_note: "丙备注".to_owned(),
            ..PresetV6::default()
        };
        backend.push(PresetBackendEvent::Loaded {
            source: PresetSource::User,
            name: "丙".to_owned(),
            preset: Box::new(preview_preset),
        });
        apply_preset_events(&mut state, &ctx, &backend);
        let preview = load_preview(&ctx).expect("丙预览应加载");
        assert_eq!(preview.name, "丙");
        assert!(!preview.loading);
        assert_eq!(state.preset, PresetV6::default(), "预览不得加载到参数面板");
        assert_eq!(state.selected_preset_name.as_deref(), Some("丙"));
        assert!(!load_ops(&ctx).load && !load_ops(&ctx).preview);
    }

    /// 原生多文件导入连续产生多个 `Loaded` 后，后续加载/预览失败不得被吞或卡在加载中。
    #[test]
    fn multi_file_import_does_not_swallow_later_load_or_preview_failure() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-manager-multi-import-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建测试数据目录");
        let first = root.join("第一个.json");
        let second = root.join("第二个.json");
        std::fs::write(&first, r#"{"预设备注":"第一份","输出容器":".mp4"}"#)
            .expect("写第一份导入文件");
        std::fs::write(&second, r#"{"预设备注":"第二份","输出容器":".mkv"}"#)
            .expect("写第二份导入文件");
        let mut state = AppState::new(DataPaths::from_root(&root), Settings::default());
        let backend = test_backend(&state);
        let ctx = egui::Context::default();

        backend.import_paths(&[first, second]);
        apply_preset_events(&mut state, &ctx, &backend);
        assert!(state.preset_list.iter().any(|entry| entry.name == "第一个"));
        assert!(state.preset_list.iter().any(|entry| entry.name == "第二个"));
        assert_eq!(state.selected_preset_name.as_deref(), Some("第二个"));
        let preview = load_preview(&ctx).expect("导入后应生成最后一项预览");
        assert_eq!(preview.name, "第二个");
        assert!(!preview.loading, "多文件导入后预览不得停在读取中");
        assert!(preview.error.is_none(), "提示：{:?}", preview.error);
        let requests = load_requests(&ctx);
        assert!(
            requests.active.is_none() && requests.pending.is_none(),
            "多文件导入后不得残留请求/令牌"
        );

        // 之后的加载失败必须可见。
        request_preset_load(&ctx, &mut state, &backend, PresetSource::User, "不存在");
        assert!(
            last_notice(&state).contains("读取预设失败：找不到预设：不存在"),
            "提示：{}",
            last_notice(&state)
        );
        // 之后的预览失败必须写进预览错误区（不被吞）。
        select_entry(
            &ctx,
            &mut state,
            &backend,
            &entry("缺失预览", PresetSource::User),
        );
        let preview = load_preview(&ctx).expect("预览应有结果");
        assert_eq!(preview.name, "缺失预览");
        assert!(
            preview
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("读取失败：")),
            "预览失败应可见：{:?}",
            preview.error
        );
        assert!(!preview.loading, "预览失败后不得永久加载中");
        let requests = load_requests(&ctx);
        assert!(requests.active.is_none() && requests.pending.is_none());
        assert!(!load_ops(&ctx).load && !load_ops(&ctx).preview);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn preset_row_delete_requests_confirm_when_row_focused() {
        let ctx = egui::Context::default();
        let mut state = test_state("delete-focused");
        let backend = test_backend(&state);
        state.preset_source = PresetSource::User;
        state.preset_list = vec![
            entry("甲", PresetSource::User),
            entry("乙", PresetSource::User),
        ];
        state.selected_preset_name = Some("甲".to_owned());
        // 行获得焦点后 Delete 仍应可用（守卫只针对文本输入焦点）。
        render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        let pending = render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![key_event(egui::Key::Delete, egui::Modifiers::NONE)],
            false,
        );
        let pending = pending.expect("预设行聚焦时 Delete 应请求删除确认");
        assert_eq!(pending.kind, PendingKind::Delete);
        assert_eq!(pending.name, "甲");
    }

    #[test]
    fn preset_delete_ignored_while_text_edit_focused() {
        let ctx = egui::Context::default();
        let mut state = test_state("delete-guard");
        let backend = test_backend(&state);
        state.preset_source = PresetSource::User;
        state.preset_list = vec![entry("甲", PresetSource::User)];
        state.selected_preset_name = Some("甲".to_owned());
        // 文本输入框持有焦点：Delete 交给文本框，不触发删除确认。
        let pending = render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![key_event(egui::Key::Delete, egui::Modifiers::NONE)],
            true,
        );
        assert!(pending.is_none(), "文本输入聚焦时 Delete 不应删除预设");
        assert_eq!(state.selected_preset_name.as_deref(), Some("甲"));
    }

    #[test]
    fn preset_row_alt_down_writes_order_file() {
        let ctx = egui::Context::default();
        let mut state = test_state("alt-order");
        let store = PresetStore::new(state.data.preset_dir.clone());
        let backend = test_backend(&state);
        state.preset_source = PresetSource::User;
        state.preset_list = vec![
            entry("甲", PresetSource::User),
            entry("乙", PresetSource::User),
        ];
        state.selected_preset_name = Some("甲".to_owned());
        // 焦点在预设行时 Alt+↓ 仍可用，并真正写回排序文件。
        render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![key_event(egui::Key::Tab, egui::Modifiers::NONE)],
            false,
        );
        let pending = render_list_frame(
            &ctx,
            &mut state,
            &backend,
            vec![
                egui::Event::ModifiersChanged(egui::Modifiers::ALT),
                key_event(egui::Key::ArrowDown, egui::Modifiers::ALT),
            ],
            false,
        );
        assert!(pending.is_none());
        let names: Vec<&str> = state
            .preset_list
            .iter()
            .map(|item| item.name.as_str())
            .collect();
        assert_eq!(names, vec!["乙", "甲"], "Alt+↓ 应把选中预设下移一位");
        let content =
            std::fs::read_to_string(store.order_file()).expect("应写入 .preset-order.txt");
        assert_eq!(content.trim(), "乙.json\n甲.json");
    }

    fn render_manager_shell(
        theme: Theme,
        width: f32,
        height: f32,
        tag: &str,
        configure: impl FnOnce(&mut AppState),
    ) -> egui::FullOutput {
        use crate::state::{Page, ParamPage};
        let mut state = test_state(&format!("shell-{tag}-{width}-{height}"));
        state.page = Page::ParameterPanel;
        state.param_page = ParamPage::Manager;
        state.theme = theme;
        configure(&mut state);
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        theme.apply(&ctx, 1.0);
        let mut output = None;
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                ..egui::RawInput::default()
            };
            let mut frame = ctx.run_ui(input, |ui| {
                egui::Panel::top("manager-test-titlebar")
                    .exact_size(42.0)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::Panel::left("manager-test-sidebar")
                    .exact_size(200.0)
                    .resizable(false)
                    .show_separator_line(false)
                    .show(ui, |_| {});
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE.inner_margin(egui::Margin::ZERO))
                    .show(ui, |ui| {
                        crate::pages::render_page(state.page, &mut state, ui, &cmd_tx);
                    });
            });
            frame.textures_delta.clear();
            output = Some(frame);
        }
        output.expect("manager shell should render two frames")
    }

    #[derive(Default)]
    struct ManagerRightGeometry {
        content_right: f32,
        card_rects: Vec<egui::Rect>,
        scrollbar_rects: Vec<egui::Rect>,
    }

    fn manager_right_geometry(
        output: &egui::FullOutput,
        theme: &Theme,
        width: f32,
    ) -> ManagerRightGeometry {
        fn walk(shape: &egui::Shape, theme: &Theme, width: f32, out: &mut ManagerRightGeometry) {
            match shape {
                egui::Shape::Text(text) => {
                    let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                    if rect.left() >= 410.0 && rect.top() >= 42.0 {
                        out.content_right = out.content_right.max(rect.right());
                    }
                }
                egui::Shape::Rect(rect_shape) => {
                    let rect = rect_shape.rect;
                    let fill = rect_shape.fill;
                    if fill.a() == 0 {
                        return;
                    }
                    let is_scrollbar = rect.width() <= theme.scrollbar_width + 2.0
                        && rect.height() >= 20.0
                        && rect.left() >= width - 20.0 - theme.scrollbar_width - 12.0;
                    if is_scrollbar {
                        out.scrollbar_rects.push(rect);
                        return;
                    }
                    if rect.left() >= 410.0 && rect.top() >= 42.0 {
                        out.content_right = out.content_right.max(rect.right());
                    }
                    if fill == theme.list_surface
                        && rect.left() >= 420.0
                        && rect.width() > 120.0
                        && rect.height() > 150.0
                    {
                        out.card_rects.push(rect);
                    }
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, theme, width, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = ManagerRightGeometry::default();
        for clipped in &output.shapes {
            walk(&clipped.shape, theme, width, &mut out);
        }
        out
    }

    /// 回归（用户追加）：预设管理内容与滚动条之间只保留全局统一的内容间距
    /// （已移除页面本地右留白）；宽窗三栏等宽等高且不再因间距重复叠加顶出右界；
    /// 按钮/空态/预览内容都留在右安全区内；窄窗纵向堆叠。
    #[test]
    fn manager_content_keeps_right_safe_gutter_and_equal_columns() {
        for theme in [Theme::dark(), Theme::light()] {
            // 关闭滚动条入场动画，确保滚动槽出现时测量到完整的全局内容间距。
            let mut theme = theme;
            theme.animations = false;
            let reserve = theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
            for (width, height) in [(1200.0_f32, 700.0_f32), (1184.0, 661.0)] {
                let output = render_manager_shell(theme, width, height, "empty", |_| {});
                let geometry = manager_right_geometry(&output, &theme, width);
                // 无滚动条时内容可用满页内宽；出现滚动条时只让出滚动槽总宽（bar + 全局间距）。
                let limit = if geometry.scrollbar_rects.is_empty() {
                    width - 20.0
                } else {
                    width - 20.0 - reserve
                };
                assert!(
                    geometry.content_right <= limit + 0.75,
                    "预设管理内容右缘 {} 应留在上限 {limit} 内（滚动条={}，{width}×{height} light={}）",
                    geometry.content_right,
                    !geometry.scrollbar_rects.is_empty(),
                    theme.is_light()
                );
                assert_eq!(
                    geometry.card_rects.len(),
                    3,
                    "空用户来源应渲染三栏壳（{width}×{height} light={}）：{:?}",
                    theme.is_light(),
                    geometry.card_rects
                );
                let cards = &geometry.card_rects;
                for card in cards {
                    assert!((card.top() - cards[0].top()).abs() <= 1.0, "三栏应顶部对齐");
                    assert!(
                        (card.width() - cards[0].width()).abs() <= 1.0,
                        "三栏应等宽：{:?}",
                        cards
                    );
                    assert!(
                        (card.height() - cards[0].height()).abs() <= 1.0,
                        "三栏应等高：{:?}",
                        cards
                    );
                    assert!(card.right() <= limit + 0.75, "栏体超出右安全区：{card:?}");
                }
                assert!(cards[0].left() < cards[1].left() && cards[1].left() < cards[2].left());
                for button in ["保存新预设", "重置整个面板", "变更名称", "变更备注"]
                {
                    let texts = collect_text_rects(&output);
                    let (_, rect) = texts
                        .iter()
                        .find(|(text, _)| text == button)
                        .unwrap_or_else(|| panic!("缺少按钮「{button}」"));
                    assert!(
                        rect.right() <= limit + 0.75,
                        "按钮「{button}」超出右安全区：{rect:?}"
                    );
                }
            }
        }

        // 窄窗：三栏无法并排时纵向堆叠，宽度收缩且所有内容仍留在右安全区内。
        // 移除本页右留白后 1024 宽已可并排三栏（见下方不变量），此处用更窄的 1000 宽触发堆叠。
        let narrow_width = 1000.0;
        let mut narrow_theme = Theme::dark();
        narrow_theme.animations = false;
        let narrow = render_manager_shell(narrow_theme, narrow_width, 640.0, "narrow", |_| {});
        let geometry = manager_right_geometry(&narrow, &narrow_theme, narrow_width);
        let narrow_reserve = narrow_theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
        let limit = if geometry.scrollbar_rects.is_empty() {
            narrow_width - 20.0
        } else {
            narrow_width - 20.0 - narrow_reserve
        };
        assert!(
            geometry.content_right <= limit + 0.75,
            "窄窗内容右缘 {} 超出安全区上限 {limit}；栏={:?}",
            geometry.content_right,
            geometry.card_rects
        );
        assert!(
            geometry.card_rects.len() >= 2,
            "窄窗至少应渲染前两栏纵向堆叠：{:?}",
            geometry.card_rects
        );
        for pair in geometry.card_rects.windows(2) {
            assert!(
                pair[1].top() > pair[0].top(),
                "窄窗三栏应纵向堆叠：{:?}",
                geometry.card_rects
            );
            assert!((pair[1].width() - pair[0].width()).abs() <= 1.0);
        }
        // 有列表与预览内容（内置来源 + 选中首项）时，三栏内部文本/命令也守右安全区。
        let first_builtin = builtin_entries(1)
            .into_iter()
            .next()
            .expect("应有内置预设")
            .name;
        let mut populated_theme = Theme::dark();
        populated_theme.animations = false;
        let populated = render_manager_shell(populated_theme, 1200.0, 700.0, "preview", |state| {
            state.preset_source = PresetSource::Builtin;
            state.preset_list_dirty = true;
            state.selected_preset_name = Some(first_builtin);
        });
        let geometry = manager_right_geometry(&populated, &populated_theme, 1200.0);
        let populated_reserve =
            populated_theme.scrollbar_width + crate::theme::SCROLLBAR_CONTENT_MARGIN;
        let populated_limit = if geometry.scrollbar_rects.is_empty() {
            1200.0 - 20.0
        } else {
            1200.0 - 20.0 - populated_reserve
        };
        assert!(
            geometry.content_right <= populated_limit + 0.75,
            "预览内容超出右安全区上限 {populated_limit}：{}",
            geometry.content_right
        );
        assert_eq!(geometry.card_rects.len(), 3, "{:?}", geometry.card_rects);
    }

    /// 绘制文本：全文、`LayoutJob` 分段（片段文本, 颜色）与矩形。
    type RenderedTextSections = (String, Vec<(String, egui::Color32)>, egui::Rect);

    /// 收集绘制文本及其 `LayoutJob` 分段与矩形。
    fn collect_text_sections(output: &egui::FullOutput) -> Vec<RenderedTextSections> {
        fn walk(shape: &egui::Shape, out: &mut Vec<RenderedTextSections>) {
            match shape {
                egui::Shape::Text(text) => {
                    let sections = text
                        .galley
                        .job
                        .sections
                        .iter()
                        .map(|section| {
                            let range = section.byte_range.start.0..section.byte_range.end.0;
                            (
                                text.galley
                                    .job
                                    .text
                                    .get(range)
                                    .unwrap_or_default()
                                    .to_owned(),
                                section.format.color,
                            )
                        })
                        .collect::<Vec<_>>();
                    out.push((
                        text.galley.text().to_owned(),
                        sections,
                        egui::Rect::from_min_size(text.pos, text.galley.size()),
                    ));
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
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    /// 预设管理预览：左栏类别着色 + 无行号（surface=None），右栏命令行复用共享语法高亮。
    #[test]
    fn manager_preview_colors_overview_by_category_and_highlights_command() {
        use ffmpegfreeui_rs_core::preset::overview::OverviewCategory;

        let preset = PresetV6 {
            output_container: String::new(),
            video_encoder_codec: "libx264".to_owned(),
            ..PresetV6::default()
        };
        let expected_lines = preset_overview_lines(&preset);
        let expected_command = preset_command_preview(&preset);
        let video_line = expected_lines
            .iter()
            .find(|line| {
                line.category == OverviewCategory::Video && line.label_len > 0 && !line.warning
            })
            .expect("预设总览应包含视频类别的前缀行");
        let warning_line = expected_lines
            .iter()
            .find(|line| line.warning)
            .expect("空输出容器应产生警告行");
        assert!(!expected_command.is_empty(), "预设应生成命令行预览");

        for (theme_name, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let command_font = egui::FontId::monospace(theme.font_mono);
            let mut expected_job = egui::text::LayoutJob::default();
            crate::highlight::append_spans(
                &mut expected_job,
                &expected_command,
                &ffmpegfreeui_rs_core::queue::log::highlight_spans(&expected_command),
                &command_font,
                &theme,
                theme.text,
            );
            let expected_colors: Vec<_> = expected_job
                .sections
                .iter()
                .map(|section| {
                    (
                        expected_job
                            .text
                            .get(section.byte_range.start.0..section.byte_range.end.0)
                            .unwrap_or_default()
                            .to_owned(),
                        section.format.color,
                    )
                })
                .collect();
            assert!(
                expected_colors.len() > 1
                    && expected_colors
                        .iter()
                        .any(|(_, color)| *color != theme.text),
                "{theme_name} 预设命令行预览应包含可高亮的 token 片段"
            );
            let output = render_manager_shell(
                theme,
                1200.0,
                700.0,
                &format!("preview-colors-{theme_name}"),
                |state| {
                    let store = PresetStore::new(state.data.preset_dir.clone());
                    store.save("预览色", &preset).expect("保存预览测试预设");
                    state.preset_source = PresetSource::User;
                    state.preset_list_dirty = true;
                    state.selected_preset_name = Some("预览色".to_owned());
                },
            );
            let texts = collect_text_sections(&output);
            let shapes = &output.shapes;
            let card_rects = {
                fn walk(shape: &egui::Shape, theme: &Theme, cards: &mut Vec<egui::Rect>) {
                    match shape {
                        egui::Shape::Rect(rect) => {
                            if rect.fill == theme.list_surface
                                && rect.rect.left() >= 420.0
                                && rect.rect.width() > 120.0
                                && rect.rect.height() > 150.0
                            {
                                cards.push(rect.rect);
                            }
                        }
                        egui::Shape::Vec(shapes) => {
                            for shape in shapes {
                                walk(shape, theme, cards);
                            }
                        }
                        _ => {}
                    }
                }
                let mut cards = Vec::new();
                for clipped in shapes {
                    walk(&clipped.shape, &theme, &mut cards);
                }
                cards.sort_by(|left, right| left.left().total_cmp(&right.left()));
                cards
            };
            assert_eq!(
                card_rects.len(),
                3,
                "{theme_name} 预设管理应有三栏卡片：{card_rects:?}"
            );
            let overview_card = card_rects[1];
            let command_card = card_rects[2];

            let (_, video_sections, video_rect) = texts
                .iter()
                .find(|(text, _, _)| text == &video_line.text)
                .unwrap_or_else(|| panic!("{theme_name} 左栏缺少总览行「{}」", video_line.text));
            assert!(
                overview_card.contains(video_rect.center()),
                "{theme_name} 类别行应位于参数总览卡片内：{video_rect:?} vs {overview_card:?}"
            );
            let prefix = &video_line.text[..video_line.label_len];
            let rest = &video_line.text[video_line.label_len..];
            assert_eq!(
                video_sections,
                &vec![
                    (
                        prefix.to_owned(),
                        crate::components::overview::category_color(&theme, video_line.category),
                    ),
                    (rest.to_owned(), theme.text),
                ],
                "{theme_name} 管理预览左栏应按类别给名称前缀着色"
            );

            let (_, warning_sections, warning_rect) = texts
                .iter()
                .find(|(text, _, _)| text == &warning_line.text)
                .unwrap_or_else(|| panic!("{theme_name} 左栏缺少警告行「{}」", warning_line.text));
            assert!(overview_card.contains(warning_rect.center()));
            assert_eq!(
                warning_sections,
                &vec![(
                    warning_line.text.clone(),
                    crate::components::overview::warning_color(&theme)
                )],
                "{theme_name} 管理预览警告行应整行使用共享警告色"
            );

            assert!(
                !texts.iter().any(|(text, _, rect)| {
                    overview_card.contains(rect.center()) && text.parse::<usize>().is_ok()
                }),
                "{theme_name} 管理预览左栏不得显示行号"
            );

            let (_, command_sections, command_rect) = texts
                .iter()
                .find(|(text, _, _)| text == &expected_command)
                .unwrap_or_else(|| panic!("{theme_name} 右栏缺少命令行预览"));
            assert!(
                command_card.contains(command_rect.center()),
                "{theme_name} 命令行应位于命令行预览卡片内：{command_rect:?} vs {command_card:?}"
            );
            assert_eq!(
                command_sections, &expected_colors,
                "{theme_name} 管理预览右栏命令行应复用共享任务日志语法高亮（原文不变）"
            );
        }
    }

    #[test]
    fn manager_command_preview_overlong_text_falls_back_to_plain_without_truncation() {
        let long = format!("ffmpeg -i {} -c:v libx264", "a".repeat(16 * 1024 + 1));
        let preview = PresetPreview {
            name: "超长".to_owned(),
            overview: OverviewDocument::default(),
            command: long.clone(),
            error: None,
            loading: false,
        };
        let theme = Theme::dark();
        let ctx = egui::Context::default();
        theme.apply(&ctx, 1.0);
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 700.0),
                )),
                ..egui::RawInput::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    command_preview_card(ui, Some(&preview), theme, 600.0);
                });
            },
        );
        output.textures_delta.clear();
        let texts = collect_text_sections(&output);
        let (text, sections, _) = texts
            .iter()
            .find(|(text, _, _)| text == &long)
            .unwrap_or_else(|| panic!("超长命令行预览必须完整保留原文"));
        assert_eq!(text, &long, "超长命令行不得截断");
        assert_eq!(
            sections,
            &vec![(long.clone(), theme.text)],
            "超过高亮长度守卫时应退回完整纯文本，而不是丢失内容"
        );
    }
}
