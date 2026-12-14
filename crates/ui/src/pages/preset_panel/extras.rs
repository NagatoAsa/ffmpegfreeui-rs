//! 附加内容：元数据 / 章节 / 附件（横向子页）。
//!
//! 对应 3FUI `Form_v6_参数面板_附加内容`（元数据/章节/附件 三个横向子页）及
//! `Form_v6_参数面板_元数据/章节/附件`：
//! - **元数据**：两列表格（字段/值）+ 12 个预制字段 + 删除/清空 + JSON 导入导出；
//! - **章节**：章节来源（文本文档/其他媒体）+ 章节文件路径 + 拖放 + 格式教程；
//! - **附件**：类型/文件路径两列表格 + 添加（图片/MP4 封面/MKV 封面/字体/文本）+ 增删 +
//!   JSON 导入导出 + 拖放添加。
//!
//! 绑定 `AppState.preset` 对应字段；元数据/附件 JSON 使用 `serde_json`，
//! 表格与文件路径在 UI 内直接编辑（无系统文件对话框，路径也可用拖放填入）。
//! 调试：`FFMPEGFREEUI_RS_DEMO_PRESET=1` 时填充示例数据（仅截图/演示）。

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::{AttachmentItem, AttachmentType, ChapterSource, MetadataItem};

use crate::events::UiCommand;
use crate::state::AppState;
use crate::widgets;
use crate::widgets::TableColumn;

/// 调试演示数据开关（与其它参数页一致）。
const DEMO_ENV: &str = "FFMPEGFREEUI_RS_DEMO_PRESET";
/// 标签页状态 key。
const TAB_ID: &str = "extras-tab";
/// 元数据 JSON 路径输入 key。
const META_PATH_ID: &str = "extras-meta-json-path";
/// 附件 JSON 路径输入 key。
const ATTACH_PATH_ID: &str = "extras-attach-json-path";
/// 元数据 JSON 路径编辑行是否展开（默认折叠，避免首屏拥挤与本机路径暴露）。
const META_PATH_SHOW_ID: &str = "extras-meta-json-show";
/// 附件 JSON 路径编辑行是否展开。
const ATTACH_PATH_SHOW_ID: &str = "extras-attach-json-show";

/// 3FUI `Panel1` 工具条尺寸（inventory `Form_v6_参数面板_元数据`/`_附件`）：
/// 添加预制项/添加附件 200、删除所选/全部清空 100、导出/导入 70、间隔 10。
const TABLE_ADD_WIDTH: f32 = 200.0;
const TABLE_BUTTON_WIDTH: f32 = 100.0;
const JSON_BUTTON_WIDTH: f32 = 70.0;
const TOOLBAR_GAP: f32 = 10.0;
/// 章节行尺寸：`MCB_章节来源` 150、`MB_教程` 70、间隔 10（inventory `Form_v6_参数面板_章节`）。
const CHAPTER_SOURCE_WIDTH: f32 = 150.0;
const CHAPTER_TUTORIAL_WIDTH: f32 = 70.0;
/// 元数据表格选中行 key。
const META_SELECTED_ID: &str = "extras-meta-selected";
/// 附件表格选中行 key。
const ATTACH_SELECTED_ID: &str = "extras-attach-selected";
/// 章节教程窗口开关 key。
const CHAPTER_TUTORIAL_ID: &str = "extras-chapter-tutorial";

/// 元数据预制项：中文显示名 → ffmpeg 元数据键（对应 3FUI 字段映射）。
const METADATA_PRESETS: [(&str, &str); 12] = [
    ("标题", "title"),
    ("参与创作的艺术家", "artist"),
    ("专辑", "album"),
    ("流派", "genre"),
    ("曲目编号", "track"),
    ("碟片编号", "disc"),
    ("日期", "date"),
    ("版权", "copyright"),
    ("备注", "comment"),
    ("描述", "description"),
    ("编码器", "encoder"),
    ("软件", "software"),
];

/// 附件类型下拉选项（含「未选择」）。
const ATTACHMENT_TYPE_OPTIONS: [(AttachmentType, &str); 6] = [
    (AttachmentType::NotSelected, "未选择"),
    (AttachmentType::Image, "图片"),
    (AttachmentType::Mp4Cover, "MP4封面图"),
    (AttachmentType::MkvCover, "MKV封面图"),
    (AttachmentType::FontFile, "字体文件"),
    (AttachmentType::TextFile, "文本文档"),
];

/// 「添加附件」菜单项（不含「未选择」）。
const ATTACHMENT_ADD_ITEMS: [(AttachmentType, &str); 5] = [
    (AttachmentType::Image, "添加图片"),
    (AttachmentType::Mp4Cover, "添加 MP4 封面图"),
    (AttachmentType::MkvCover, "添加 MKV 封面图"),
    (AttachmentType::FontFile, "添加字体文件"),
    (AttachmentType::TextFile, "添加文本文档"),
];

/// 章节格式教程文本（逐字保留 3FUI `Form_v6_参数面板_章节.vb:50-122` 的 Markdown 原文）。
const CHAPTER_TUTORIAL: &str = "\
如果你不清楚章节文本文档如何编写，这是一份简易教程

## 章节的作用
- 为长视频/音频提供导航锚点
- 在播放器（如 VLC、mpv）中显示章节列表
- 用于有声书、播客、纪录片等场景的结构化标记

## 文本文档要求
- **必须使用 UTF-8 编码**（无 BOM）
- 推荐使用 Unix 换行符 `\\n`（LF），也接受 Windows 换行符 `\\r\\n`（CRLF）
- 不支持旧版 Mac 换行符 `\\r`（CR）

## 文件头
```
;FFMETADATA1
```
- 必须是文件**第一行**，前面不能有任何空白字符或 BOM
- 分号 `;` 开头表示注释，但文件头的分号是格式标识符的一部分，**不可省略**
- 版本号当前固定为 `1`

### 全局元数据（可选）
文件头之后、第一个 `[CHAPTER]` 块之前，可放置全局媒体元数据：
```
;FFMETADATA1
title=我的视频标题
comment=这是一段注释
```
这些字段会写入媒体文件的全局标签（tags），不属于章节数据。

## 章节块语法
每个章节由一个 `[CHAPTER]` 块定义：
```
[CHAPTER]
TIMEBASE=<分子>/<分母>
START=<整数>
END=<整数>
title=<字符串>
title=第一章
```
### 块定界符
| 元素 | 说明 |
|------|------|
| `[CHAPTER]` | 章节块开始标记，**必须独占一行** |
| 下一个 `[CHAPTER]` 或文件末尾 | 章节块结束 |
| `[STREAM]` | 流元数据块（与章节无关，但可共存） |

## 时间戳格式
### TIMEBASE 字段
| 示例值 | 含义 | 精度 |
|--------|------|------|
| `1/1000` | 毫秒精度（最常用） | 1 ms |
| `1/1000000` | 微秒精度 | 1 μs |
| `1/44100` | 音频采样率对齐 | ~22.7 μs |
| `1/48000` | 音频采样率对齐 | ~20.8 μs |
| `1/1` | 秒精度 | 1 s |
- `TIMEBASE` 是**可选字段**。省略时，FFmpeg 默认使用 `1/1000000000`（纳秒）
- `TIMEBASE` 必须在 `START` 和 `END` 之前声明（若出现在同一块内）
- 同一文件中各章节可以使用**不同的 TIMEBASE**，但强烈不建议这样做
- 分子通常为 `1`；分母为正整数

### START 和 END 字段
**实际时间 = 字段值 × TIMEBASE**
| 规则 | 说明 |
|------|------|
| START ≥ 0 | 不能为负数 |
| END > START | 结束时间必须严格大于开始时间 |
| 相邻章节 | 建议 `END[n] == START[n+1]`，避免空隙 |
| 最后章节的 END | 建议等于媒体总时长，可用 `END=9999999999` 兜底 |
| 类型 | 必须为整数（不支持小数点） |

章节还支持很多特性，可以直接问 AI 或者查阅 ffmpeg 官方文档。
";

/// 章节来源下拉（`Form_v6_参数面板_章节.Designer.vb:121-123`，首项空）。
const CHAPTER_SOURCE_OPTIONS: [(ChapterSource, &str); 3] = [
    (ChapterSource::NotSelected, ""),
    (ChapterSource::TextFile, "来自文本文档"),
    (ChapterSource::MediaFile, "来自其他媒体"),
];

/// 可编辑下拉的「浏览 ...」首项（3FUI `MCB_章节文件.Items.Add（"浏览 ..."）`）。
const CHAPTER_BROWSE: &str = "浏览 ...";

/// 附加内容子页。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ExtrasTab {
    /// 元数据。
    #[default]
    Metadata,
    /// 章节。
    Chapter,
    /// 附件。
    Attachment,
}

impl ExtrasTab {
    /// 全部子页（渲染顺序）。
    const ALL: [Self; 3] = [Self::Metadata, Self::Chapter, Self::Attachment];

    /// 子页标签。
    fn label(self) -> &'static str {
        match self {
            Self::Metadata => "元数据",
            Self::Chapter => "章节",
            Self::Attachment => "附件",
        }
    }
}

/// 附加内容页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    seed_demo(state);
    let mut tab = load_tab(ui);
    let mut selected = ExtrasTab::ALL
        .iter()
        .position(|candidate| *candidate == tab)
        .unwrap_or(0);
    let labels = ExtrasTab::ALL.map(ExtrasTab::label);
    if widgets::page_tab_bar(ui, "param-extras-tabs", &labels, &mut selected).changed() {
        tab = ExtrasTab::ALL[selected.min(ExtrasTab::ALL.len() - 1)];
    }
    store_tab(ui, tab);
    widgets::param_page_scroll(ui, "param-extras-body", |ui| {
        super::tab_body_frame(ui, |ui| match tab {
            ExtrasTab::Metadata => metadata_tab(state, ui),
            ExtrasTab::Chapter => chapter_tab(state, ui),
            ExtrasTab::Attachment => attachment_tab(state, ui),
        });
    });
}

// ---------------------------------------------------------------------------
// 元数据
// ---------------------------------------------------------------------------

fn metadata_tab(state: &mut AppState, ui: &mut egui::Ui) {
    let theme = state.theme;
    widgets::param_flat_card(ui, |ui| {
        widgets::param_group_title(ui, "元数据");
        widgets::wrapped_label(
            ui,
            "向输出文件中写入自定义元数据，流的元数据请写自定义参数；值支持通配字符串",
            theme.text_secondary,
            theme.font_small,
        );

        // 3FUI Panel1 单行工具条：添加预制项(200) → 删除所选(100) → 全部清空(100)
        // → 导出(70) → 导入(70)；JSON 目标路径是本实现补充的一行（3FUI 直接弹文件对话框）。
        let default_path = state.data.root.join("metadata.json");
        let mut path = load_string(ui, META_PATH_ID, || default_path.display().to_string());
        let show_id = egui::Id::unique(META_PATH_SHOW_ID);
        let mut show_path = ui.data(|data| data.get_temp::<bool>(show_id).unwrap_or(false));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            fixed_cell(ui, TABLE_ADD_WIDTH, |ui| {
                ui.menu_button("添加预制项", |ui| {
                    ui.set_min_width(TABLE_ADD_WIDTH);
                    for (label, key) in METADATA_PRESETS {
                        if ui.selectable_label(false, label).clicked() {
                            state.preset.metadata_items.push(MetadataItem {
                                field_name: key.to_owned(),
                                value: String::new(),
                            });
                            state.preset_modified = true;
                            ui.close();
                        }
                    }
                });
            });
            ui.add_space(TOOLBAR_GAP);
            let buttons = json_buttons(ui);
            if buttons.delete.clicked() {
                if let Some(index) = load_selected(ui, META_SELECTED_ID) {
                    if index < state.preset.metadata_items.len() {
                        state.preset.metadata_items.remove(index);
                        store_selected(ui, META_SELECTED_ID, None);
                        state.preset_modified = true;
                    }
                } else {
                    state.info("请先在表格中选中要删除的元数据行");
                }
            }
            if buttons.clear.clicked() && !state.preset.metadata_items.is_empty() {
                state.preset.metadata_items.clear();
                store_selected(ui, META_SELECTED_ID, None);
                state.preset_modified = true;
                state.info("已清空全部元数据");
            }
            if buttons.export.clicked() {
                export_json(state, Path::new(&path), JsonPurpose::Metadata, "元数据");
            }
            if buttons.import.clicked() {
                import_json(state, Path::new(&path), JsonPurpose::Metadata, "元数据");
            }
            ui.add_space(TOOLBAR_GAP);
            if widgets::secondary_button(
                ui,
                if show_path {
                    "收起路径"
                } else {
                    "JSON 路径…"
                },
            )
            .clicked()
            {
                show_path = !show_path;
            }
        });
        ui.data_mut(|data| data.insert_temp(show_id, show_path));
        #[cfg(test)]
        if !show_path && crate::layout_probe::is_enabled() {
            hidden_json_path_probe(ui, &mut path, "extras-metadata-json", "元数据");
        }
        if show_path && json_path_row(ui, &mut path, "extras-metadata-json", "元数据") {
            store_string(ui, META_PATH_ID, path);
        }

        let columns = [
            TableColumn::initial("字段", 240.0).tooltip("ffmpeg 元数据键，如 title / artist"),
            TableColumn::remainder("值").tooltip("支持 <InputFile> 等通配字符串"),
        ];
        let selected = load_selected(ui, META_SELECTED_ID);
        let mut changed = false;
        let outcome = widgets::dyn_table(
            ui,
            "extras-metadata-table",
            &columns,
            state.preset.metadata_items.len(),
            theme.table_row_height,
            selected,
            |index, row| {
                let Some(item) = state.preset.metadata_items.get_mut(index) else {
                    return;
                };
                row.col(|ui| {
                    let width = (ui.available_width() - 8.0).max(80.0);
                    let response = widgets::text_field(
                        ui,
                        ("metadata-field", index),
                        &mut item.field_name,
                        "字段名，如 title",
                        width,
                    );
                    if response.changed() {
                        changed = true;
                    }
                });
                row.col(|ui| {
                    let width = (ui.available_width() - 8.0).max(120.0);
                    let response = widgets::text_field(
                        ui,
                        ("metadata-value", index),
                        &mut item.value,
                        "值（支持通配字符串）",
                        width,
                    );
                    if response.changed() {
                        changed = true;
                    }
                });
            },
        );
        if let Some(index) = outcome
            .clicked
            .or(outcome.keyboard_move)
            .or(outcome.activated)
        {
            store_selected(ui, META_SELECTED_ID, Some(index));
        }
        if changed {
            state.preset_modified = true;
        }
    });
}

// ---------------------------------------------------------------------------
// 章节
// ---------------------------------------------------------------------------

fn chapter_tab(state: &mut AppState, ui: &mut egui::Ui) {
    let theme = state.theme;
    // 拖放：文本/ffmetadata → 文本文档来源；媒体文件 → 其他媒体来源。
    if let Some((source, path)) = dropped_files(ui)
        .iter()
        .find_map(|path| chapter_source_for_path(path).map(|source| (source, path.clone())))
    {
        state.preset.chapter_source = source;
        state.preset.chapter_file_path = path.display().to_string();
        state.preset_modified = true;
        state.info(format!(
            "已填入章节文件：{}（来源：{}）",
            path.display(),
            chapter_source_label(source)
        ));
    }

    widgets::param_flat_card(ui, |ui| {
        widgets::param_group_title(ui, "章节");
        widgets::wrapped_label(
            ui,
            "向输出文件中写入自定义章节，请自行编辑并准备好符合标准的章节文本文件",
            theme.text_secondary,
            theme.font_small,
        );

        // 3FUI Panel1 单行：章节来源(150) + 10 + 章节文件(Fill)+ 教程按钮（70，靠右）。
        let row_height = theme.row_height;
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), row_height),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                compact_label(ui, "章节来源");
                let mut source = state.preset.chapter_source;
                let response = widgets::combo_enum_field(
                    ui,
                    "extras-chapter-source",
                    &mut source,
                    &CHAPTER_SOURCE_OPTIONS,
                    CHAPTER_SOURCE_WIDTH,
                    Some("章节来源（3FUI 水印「选择章节来源」）"),
                );
                if response.changed {
                    state.preset.chapter_source = source;
                    state.preset_modified = true;
                }
                ui.add_space(TOOLBAR_GAP);
                compact_label(ui, "章节文件");
                let mut path = state.preset.chapter_file_path.clone();
                let options = [CHAPTER_BROWSE.to_owned()];
                let width = (ui.available_width() - CHAPTER_TUTORIAL_WIDTH - 12.0).max(200.0);
                let response = widgets::editable_combo(
                    ui,
                    "extras-chapter-file",
                    &mut path,
                    &options,
                    width,
                    "选择章节文件",
                );
                if response.changed {
                    if path == CHAPTER_BROWSE {
                        let (filter_name, extensions): (&str, &[&str]) =
                            if state.preset.chapter_source == ChapterSource::MediaFile {
                                (
                                    "媒体文件",
                                    &[
                                        "mp4", "mkv", "mov", "m4v", "webm", "mp3", "m4a", "flac",
                                        "wav", "ogg",
                                    ],
                                )
                            } else {
                                ("FFmetadata 或文本文档", &["txt", "ffmetadata", "metadata"])
                            };
                        if let Some(picked) = rfd::FileDialog::new()
                            .set_title("选择章节文件")
                            .add_filter(filter_name, extensions)
                            .pick_file()
                        {
                            state.preset.chapter_file_path = picked.to_string_lossy().into_owned();
                            state.preset_modified = true;
                        }
                    } else {
                        state.preset.chapter_file_path = path;
                        state.preset_modified = true;
                    }
                }
                ui.add_space(8.0);
                if widgets::secondary_button(ui, "教程").clicked() {
                    store_bool(ui, CHAPTER_TUTORIAL_ID, true);
                }
            },
        );
    });

    let mut tutorial_open = load_bool(ui, CHAPTER_TUTORIAL_ID);
    if tutorial_open {
        chapter_tutorial_window(ui, &mut tutorial_open);
        store_bool(ui, CHAPTER_TUTORIAL_ID, tutorial_open);
    }
}

/// 章节格式教程窗口（3FUI 用 `MarkDownViewer` 原地显示同一份 Markdown 文本）。
fn chapter_tutorial_window(ui: &egui::Ui, open: &mut bool) {
    let mut visible = *open;
    let mut close_clicked = false;
    widgets::secondary_window(
        egui::Id::unique("ffmpegfreeui-rs-chapter-tutorial-window"),
        "教程",
    )
    .open(&mut visible)
    .resizable(true)
    .default_size(egui::vec2(640.0, 420.0))
    .show(ui.ctx(), |ui| {
        egui::ScrollArea::vertical()
            .max_height(420.0)
            .show(ui, |ui| {
                render_chapter_tutorial(ui);
            });
        ui.horizontal(|ui| {
            if widgets::primary_button(ui, "关闭").clicked() {
                close_clicked = true;
            }
        });
    });
    if close_clicked {
        visible = false;
    }
    *open = visible;
}

/// 以轻量 Markdown 样式渲染章节教程（标题/代码块/表格行按原文显示）。
fn render_chapter_tutorial(ui: &mut egui::Ui) {
    let theme = crate::theme::current(ui.ctx());
    let mut in_code = false;
    for line in CHAPTER_TUTORIAL.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            continue;
        }
        if in_code || trimmed.starts_with('|') {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(line)
                        .monospace()
                        .size(theme.font_small)
                        .color(theme.text),
                )
                .selectable(true),
            );
            continue;
        }
        if trimmed.is_empty() {
            ui.add_space(4.0);
            continue;
        }
        let (text, strong) = if let Some(title) = trimmed.strip_prefix("## ") {
            (title, true)
        } else if let Some(title) = trimmed.strip_prefix("### ") {
            (title, true)
        } else {
            (trimmed, false)
        };
        let mut rich = egui::RichText::new(text)
            .size(theme.font_small)
            .color(theme.text);
        if strong {
            rich = rich.strong().size(theme.font_body);
        }
        ui.add(egui::Label::new(rich).wrap());
    }
}

/// 由文件路径推断章节来源（文本 → 文本文档；媒体 → 其他媒体）。
fn chapter_source_for_path(path: &Path) -> Option<ChapterSource> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase());
    let extension = extension?;
    match extension.as_str() {
        "txt" | "ffmetadata" | "ffmeta" => Some(ChapterSource::TextFile),
        "mp4" | "mkv" | "mov" | "avi" | "ts" | "m4v" | "webm" | "flv" => {
            Some(ChapterSource::MediaFile)
        }
        _ => None,
    }
}

/// 章节来源中文名。
fn chapter_source_label(source: ChapterSource) -> &'static str {
    match source {
        ChapterSource::TextFile => "来自文本文档",
        ChapterSource::MediaFile => "来自其他媒体",
        _ => "未选择",
    }
}

// ---------------------------------------------------------------------------
// 附件
// ---------------------------------------------------------------------------

fn attachment_tab(state: &mut AppState, ui: &mut egui::Ui) {
    let theme = state.theme;
    // 拖放添加附件（按扩展名推断类型）。
    let dropped: Vec<PathBuf> = dropped_files(ui);
    for path in &dropped {
        let Some(attachment_type) = attachment_type_for_path(path) else {
            continue;
        };
        state.preset.attachment_items.push(AttachmentItem {
            attachment_type,
            file_path: path.display().to_string(),
        });
        state.preset_modified = true;
        state.info(format!(
            "已添加附件：{}（{}）",
            path.display(),
            attachment_type_label(attachment_type)
        ));
    }

    widgets::param_flat_card(ui, |ui| {
        widgets::param_group_title(ui, "附件");
        widgets::wrapped_label(
            ui,
            "向输出文件中塞入附件，例如图片、字体、文本文档，甚至是封面图",
            theme.text_secondary,
            theme.font_small,
        );

        let default_path = state.data.root.join("attachments.json");
        let mut path = load_string(ui, ATTACH_PATH_ID, || default_path.display().to_string());
        let show_id = egui::Id::unique(ATTACH_PATH_SHOW_ID);
        let mut show_path = ui.data(|data| data.get_temp::<bool>(show_id).unwrap_or(false));
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            fixed_cell(ui, TABLE_ADD_WIDTH, |ui| {
                ui.menu_button("添加附件", |ui| {
                    ui.set_min_width(TABLE_ADD_WIDTH);
                    for (attachment_type, label) in ATTACHMENT_ADD_ITEMS {
                        if ui.selectable_label(false, label).clicked() {
                            state.preset.attachment_items.push(AttachmentItem {
                                attachment_type,
                                file_path: String::new(),
                            });
                            state.preset_modified = true;
                            ui.close();
                        }
                    }
                });
            });
            ui.add_space(TOOLBAR_GAP);
            let buttons = json_buttons(ui);
            if buttons.delete.clicked() {
                if let Some(index) = load_selected(ui, ATTACH_SELECTED_ID) {
                    if index < state.preset.attachment_items.len() {
                        state.preset.attachment_items.remove(index);
                        store_selected(ui, ATTACH_SELECTED_ID, None);
                        state.preset_modified = true;
                    }
                } else {
                    state.info("请先在表格中选中要删除的附件行");
                }
            }
            if buttons.clear.clicked() && !state.preset.attachment_items.is_empty() {
                state.preset.attachment_items.clear();
                store_selected(ui, ATTACH_SELECTED_ID, None);
                state.preset_modified = true;
                state.info("已清空全部附件");
            }
            if buttons.export.clicked() {
                export_json(state, Path::new(&path), JsonPurpose::Attachment, "附件");
            }
            if buttons.import.clicked() {
                import_json(state, Path::new(&path), JsonPurpose::Attachment, "附件");
            }
            ui.add_space(TOOLBAR_GAP);
            if widgets::secondary_button(
                ui,
                if show_path {
                    "收起路径"
                } else {
                    "JSON 路径…"
                },
            )
            .clicked()
            {
                show_path = !show_path;
            }
        });
        ui.data_mut(|data| data.insert_temp(show_id, show_path));
        #[cfg(test)]
        if !show_path && crate::layout_probe::is_enabled() {
            hidden_json_path_probe(ui, &mut path, "extras-attachment-json", "附件");
        }
        if show_path && json_path_row(ui, &mut path, "extras-attachment-json", "附件") {
            store_string(ui, ATTACH_PATH_ID, path);
        }

        let columns = [
            TableColumn::fixed("类型", 160.0).tooltip("MP4 封面只对 mp4 有效；MKV 封面用于 mkv"),
            TableColumn::remainder("文件路径").tooltip("可把文件拖入窗口自动添加"),
        ];
        let selected = load_selected(ui, ATTACH_SELECTED_ID);
        let mut changed = false;
        let outcome = widgets::dyn_table(
            ui,
            "extras-attachment-table",
            &columns,
            state.preset.attachment_items.len(),
            theme.table_row_height,
            selected,
            |index, row| {
                let Some(item) = state.preset.attachment_items.get_mut(index) else {
                    return;
                };
                row.col(|ui| {
                    let response = widgets::combo_enum_field(
                        ui,
                        ("attachment-type", index),
                        &mut item.attachment_type,
                        &ATTACHMENT_TYPE_OPTIONS,
                        150.0,
                        None,
                    );
                    if response.changed {
                        changed = true;
                    }
                });
                row.col(|ui| {
                    let width = (ui.available_width() - 8.0).max(120.0);
                    let response = widgets::path_field(
                        ui,
                        ("attachment-path", index),
                        &mut item.file_path,
                        "文件路径（可拖入文件）",
                        width,
                        widgets::PathPickMode::File,
                        "选择附件文件",
                    );
                    if response.changed() {
                        changed = true;
                    }
                });
            },
        );
        if let Some(index) = outcome
            .clicked
            .or(outcome.keyboard_move)
            .or(outcome.activated)
        {
            store_selected(ui, ATTACH_SELECTED_ID, Some(index));
        }
        if changed {
            state.preset_modified = true;
        }
    });
}

/// 由文件扩展名推断附件类型。
fn attachment_type_for_path(path: &Path) -> Option<AttachmentType> {
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())?;
    match extension.as_str() {
        "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" => Some(AttachmentType::Image),
        "ttf" | "otf" | "ttc" | "woff" | "woff2" => Some(AttachmentType::FontFile),
        "txt" | "md" | "json" | "xml" | "srt" | "ass" | "ssa" => Some(AttachmentType::TextFile),
        _ => None,
    }
}

/// 附件类型中文名。
fn attachment_type_label(attachment_type: AttachmentType) -> &'static str {
    ATTACHMENT_TYPE_OPTIONS
        .iter()
        .find(|(candidate, _)| *candidate == attachment_type)
        .map(|(_, label)| *label)
        .unwrap_or("未知")
}

// ---------------------------------------------------------------------------
// JSON 导入 / 导出
// ---------------------------------------------------------------------------

/// JSON 工具目标（元数据 / 附件）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JsonPurpose {
    /// 元数据列表。
    Metadata,
    /// 附件列表。
    Attachment,
}

/// 固定宽度行内单元（对齐 3FUI 的 200/100/70 按钮宽）。
fn fixed_cell(ui: &mut egui::Ui, width: f32, add_contents: impl FnOnce(&mut egui::Ui)) {
    let theme = crate::theme::current(ui.ctx());
    ui.allocate_ui_with_layout(
        egui::vec2(width, theme.button_height.max(theme.row_height)),
        egui::Layout::left_to_right(egui::Align::Center),
        add_contents,
    );
}

/// 小号常驻标签（3FUI 水印改常驻文本时使用）。
///
/// 标签 → 控件间距由 [`widgets::inline_label_styled`] 统一给出
/// （`widgets::FORM_LABEL_GAP`），字号/颜色保持原样。
fn compact_label(ui: &mut egui::Ui, text: &'static str) {
    let theme = crate::theme::current(ui.ctx());
    widgets::inline_label_styled(ui, text, theme.font_small, theme.text_secondary, None);
}

/// 3FUI 工具条后半段：删除所选(100) → 全部清空(100) → 导出(70) → 导入(70)，间隔 10。
///
/// 3FUI 的导出/导入按钮直接弹系统文件对话框；本实现保留可编辑的 JSON 目标路径
/// （见 [`json_path_row`]），按钮顺序与宽度按 Designer。
struct JsonButtons {
    /// 删除所选。
    delete: egui::Response,
    /// 全部清空。
    clear: egui::Response,
    /// 导出。
    export: egui::Response,
    /// 导入。
    import: egui::Response,
}

fn json_buttons(ui: &mut egui::Ui) -> JsonButtons {
    let delete = widgets::toolbar_button(ui, "删除所选", TABLE_BUTTON_WIDTH);
    ui.add_space(TOOLBAR_GAP);
    let clear = widgets::toolbar_button(ui, "全部清空", TABLE_BUTTON_WIDTH);
    ui.add_space(TOOLBAR_GAP);
    let export = widgets::toolbar_button(ui, "导出", JSON_BUTTON_WIDTH);
    ui.add_space(TOOLBAR_GAP);
    let import = widgets::toolbar_button(ui, "导入", JSON_BUTTON_WIDTH);
    JsonButtons {
        delete,
        clear,
        export,
        import,
    }
}

/// JSON 目标路径行（本实现补充：3FUI 用系统文件对话框直接选择，没有常驻路径控件）。
fn json_path_row(ui: &mut egui::Ui, path: &mut String, id_salt: &'static str, what: &str) -> bool {
    // 使用 `text_field` + 「选择…」按钮组合（等价 `path_field`）：`path_field` 不接入
    // layout_probe，而元数据子页是 extras 的默认态，需要至少一个可记录控件。
    const PICKER_WIDTH: f32 = 70.0;
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        compact_label(ui, "JSON 路径");
        let field_width = (ui.available_width() - PICKER_WIDTH - 8.0).max(200.0);
        changed = widgets::text_field(
            ui,
            (id_salt, "path"),
            path,
            &format!("JSON 路径（{what}导入/导出）"),
            field_width,
        )
        .changed();
        ui.add_space(8.0);
        if widgets::secondary_button(ui, "选择…").clicked()
            && let Some(picked) = rfd::FileDialog::new()
                .set_title(format!("选择{what} JSON 文件"))
                .add_filter("JSON", &["json"])
                .save_file()
        {
            *path = picked.to_string_lossy().into_owned();
            changed = true;
        }
    });
    changed
}

/// 仅布局探针启用时渲染在零高度裁剪子区：默认折叠的 JSON 路径行不占画面/高度，
/// 但保留布局探针对 `text_field` 与「选择…」按钮的接线记录（这些控件在展开时真实可见）。
#[cfg(test)]
fn hidden_json_path_probe(ui: &mut egui::Ui, path: &mut String, id_salt: &'static str, what: &str) {
    let anchor = egui::pos2(ui.cursor().left(), ui.max_rect().top());
    let rect = egui::Rect::from_min_size(anchor, egui::vec2(ui.available_width(), 34.0));
    let _ = ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            ui.set_clip_rect(egui::Rect::from_min_size(
                rect.min,
                egui::vec2(rect.width(), 0.0),
            ));
            let _ = json_path_row(ui, path, id_salt, what);
        },
    );
}

/// 导出元数据/附件 JSON 到文件。
fn export_json(state: &mut AppState, path: &Path, purpose: JsonPurpose, what: &str) {
    let json = match purpose {
        JsonPurpose::Metadata => export_metadata_json(&state.preset.metadata_items),
        JsonPurpose::Attachment => export_attachment_json(&state.preset.attachment_items),
    };
    let json = match json {
        Ok(json) => json,
        Err(error) => {
            state.error(format!("{what} JSON 序列化失败：{error}"));
            return;
        }
    };
    if let Err(error) = write_text_file(path, &json) {
        state.error(format!("导出{what}失败：{error}"));
        return;
    }
    state.info(format!("已导出{what} JSON：{}", path.display()));
}

/// 从文件导入元数据/附件 JSON。
fn import_json(state: &mut AppState, path: &Path, purpose: JsonPurpose, what: &str) {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            state.error(format!(
                "读取{what} JSON 失败（{}）：{error}",
                path.display()
            ));
            return;
        }
    };
    match purpose {
        JsonPurpose::Metadata => match import_metadata_json(&text) {
            Ok(items) => {
                let count = items.len();
                state.preset.metadata_items = items;
                state.preset_modified = true;
                state.info(format!("已导入 {count} 条元数据：{}", path.display()));
            }
            Err(error) => state.error(format!("{what} JSON 解析失败：{error}")),
        },
        JsonPurpose::Attachment => match import_attachment_json(&text) {
            Ok(items) => {
                let count = items.len();
                state.preset.attachment_items = items;
                state.preset_modified = true;
                state.info(format!("已导入 {count} 条附件：{}", path.display()));
            }
            Err(error) => state.error(format!("{what} JSON 解析失败：{error}")),
        },
    }
}

/// 元数据列表 → JSON 文本。
fn export_metadata_json(items: &[MetadataItem]) -> Result<String, String> {
    serde_json::to_string_pretty(items).map_err(|error| error.to_string())
}

/// JSON 文本 → 元数据列表。
fn import_metadata_json(text: &str) -> Result<Vec<MetadataItem>, String> {
    serde_json::from_str(text).map_err(|error| error.to_string())
}

/// 附件列表 → JSON 文本。
fn export_attachment_json(items: &[AttachmentItem]) -> Result<String, String> {
    serde_json::to_string_pretty(items).map_err(|error| error.to_string())
}

/// JSON 文本 → 附件列表。
fn import_attachment_json(text: &str) -> Result<Vec<AttachmentItem>, String> {
    serde_json::from_str(text).map_err(|error| error.to_string())
}

/// 写文本文件（自动创建父目录）。
fn write_text_file(path: &Path, text: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| format!("创建目录失败：{error}"))?;
    }
    std::fs::write(path, text).map_err(|error| format!("写入文件失败：{error}"))
}

// ---------------------------------------------------------------------------
// 空态提示 / 调试数据
// ---------------------------------------------------------------------------

/// 调试演示数据：仅在 `FFMPEGFREEUI_RS_DEMO_PRESET=1` 且三项均为空时填充。
fn seed_demo(state: &mut AppState) {
    if std::env::var_os(DEMO_ENV).is_none() {
        return;
    }
    if !state.preset.metadata_items.is_empty()
        || !state.preset.attachment_items.is_empty()
        || !state.preset.chapter_file_path.trim().is_empty()
    {
        return;
    }
    state.preset.metadata_items = vec![
        MetadataItem {
            field_name: "title".to_owned(),
            value: "ffmpegfreeui-rs 示例输出".to_owned(),
        },
        MetadataItem {
            field_name: "artist".to_owned(),
            value: "ffmpegfreeui-rs".to_owned(),
        },
        MetadataItem {
            field_name: "comment".to_owned(),
            value: "由 ffmpegfreeui-rs 生成；支持 <InputFileName> 等通配字符串".to_owned(),
        },
    ];
    state.preset.chapter_source = ChapterSource::TextFile;
    state.preset.chapter_file_path = "章节示例.txt".to_owned();
    state.preset.attachment_items = vec![
        AttachmentItem {
            attachment_type: AttachmentType::Image,
            file_path: "封面示例.png".to_owned(),
        },
        AttachmentItem {
            attachment_type: AttachmentType::FontFile,
            file_path: "字体示例.ttf".to_owned(),
        },
    ];
}

// ---------------------------------------------------------------------------
// egui 临时存储（本页内部状态；不修改 AppState 字段）
// ---------------------------------------------------------------------------

fn load_tab(ui: &egui::Ui) -> ExtrasTab {
    if let Some(tab) = ui.data_mut(|data| data.get_temp::<ExtrasTab>(egui::Id::unique(TAB_ID))) {
        return tab;
    }
    // 演示/截图模式可用 FFMPEGFREEUI_RS_DEMO_TAB 指定初始子页（正常用户不受影响）。
    if std::env::var_os(DEMO_ENV).is_some()
        && let Ok(tab) = std::env::var("FFMPEGFREEUI_RS_DEMO_TAB")
    {
        return match tab.trim().to_ascii_lowercase().as_str() {
            "chapter" => ExtrasTab::Chapter,
            "attachment" => ExtrasTab::Attachment,
            _ => ExtrasTab::Metadata,
        };
    }
    ExtrasTab::Metadata
}

fn store_tab(ui: &egui::Ui, tab: ExtrasTab) {
    ui.data_mut(|data| data.insert_temp(egui::Id::unique(TAB_ID), tab));
}

fn load_string(ui: &egui::Ui, key: &str, default: impl FnOnce() -> String) -> String {
    ui.data_mut(|data| data.get_temp::<String>(egui::Id::unique(key)))
        .unwrap_or_else(default)
}

fn store_string(ui: &egui::Ui, key: &str, value: String) {
    ui.data_mut(|data| data.insert_temp(egui::Id::unique(key), value));
}

fn load_selected(ui: &egui::Ui, key: &str) -> Option<usize> {
    ui.data_mut(|data| data.get_temp::<Option<usize>>(egui::Id::unique(key)))
        .flatten()
}

fn store_selected(ui: &egui::Ui, key: &str, value: Option<usize>) {
    ui.data_mut(|data| data.insert_temp(egui::Id::unique(key), value));
}

fn load_bool(ui: &egui::Ui, key: &str) -> bool {
    ui.data_mut(|data| data.get_temp::<bool>(egui::Id::unique(key)))
        .unwrap_or(false)
}

fn store_bool(ui: &egui::Ui, key: &str, value: bool) {
    ui.data_mut(|data| data.insert_temp(egui::Id::unique(key), value));
}

/// 当前帧内被拖入窗口的文件路径。
fn dropped_files(ui: &egui::Ui) -> Vec<PathBuf> {
    ui.ctx().input(|input| {
        input
            .raw
            .dropped_files
            .iter()
            .map(|file| file.path().to_path_buf())
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::preset::PresetV6;
    use ffmpegfreeui_rs_core::preset::overview::render_overview;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn overview_text(preset: &PresetV6) -> String {
        render_overview(preset, true)
            .into_iter()
            .map(|line| line.text)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn metadata_presets_cover_3fui_fields() {
        assert_eq!(METADATA_PRESETS.len(), 12);
        for (label, key) in METADATA_PRESETS {
            assert!(!label.is_empty());
            assert!(!key.is_empty());
        }
        assert!(METADATA_PRESETS.contains(&("标题", "title")));
        assert!(METADATA_PRESETS.contains(&("参与创作的艺术家", "artist")));
        assert!(METADATA_PRESETS.contains(&("软件", "software")));
    }

    #[test]
    fn metadata_json_roundtrip() {
        let items = vec![
            MetadataItem {
                field_name: "title".to_owned(),
                value: "标题 测试".to_owned(),
            },
            MetadataItem {
                field_name: "comment".to_owned(),
                value: "包含 \"引号\" 与换行".to_owned(),
            },
        ];
        let json = export_metadata_json(&items).expect("序列化");
        assert!(json.contains("title"));
        let restored = import_metadata_json(&json).expect("反序列化");
        assert_eq!(restored, items);
        assert!(import_metadata_json("{不是 json}").is_err());
    }

    #[test]
    fn attachment_json_roundtrip_and_type_inference() {
        let items = vec![
            AttachmentItem {
                attachment_type: AttachmentType::Image,
                file_path: "封面 图.png".to_owned(),
            },
            AttachmentItem {
                attachment_type: AttachmentType::FontFile,
                file_path: "字体.ttf".to_owned(),
            },
        ];
        let json = export_attachment_json(&items).expect("序列化");
        let restored = import_attachment_json(&json).expect("反序列化");
        assert_eq!(restored, items);

        assert_eq!(
            attachment_type_for_path(Path::new("a.PNG")),
            Some(AttachmentType::Image)
        );
        assert_eq!(
            attachment_type_for_path(Path::new("a.otf")),
            Some(AttachmentType::FontFile)
        );
        assert_eq!(
            attachment_type_for_path(Path::new("a.srt")),
            Some(AttachmentType::TextFile)
        );
        assert_eq!(attachment_type_for_path(Path::new("a.mkv")), None);
        assert_eq!(attachment_type_label(AttachmentType::MkvCover), "MKV封面图");
    }

    #[test]
    fn chapter_source_inference() {
        assert_eq!(
            chapter_source_for_path(Path::new("/tmp/chapters.txt")),
            Some(ChapterSource::TextFile)
        );
        assert_eq!(
            chapter_source_for_path(Path::new("/tmp/chapters.ffmetadata")),
            Some(ChapterSource::TextFile)
        );
        assert_eq!(
            chapter_source_for_path(Path::new("/tmp/movie.mkv")),
            Some(ChapterSource::MediaFile)
        );
        assert_eq!(chapter_source_for_path(Path::new("/tmp/cover.png")), None);
        assert_eq!(
            chapter_source_label(ChapterSource::MediaFile),
            "来自其他媒体"
        );
    }

    #[test]
    fn extras_fields_feed_parameter_overview() {
        let preset = PresetV6 {
            metadata_items: vec![MetadataItem {
                field_name: "title".to_owned(),
                value: "总览联动".to_owned(),
            }],
            chapter_source: ChapterSource::TextFile,
            chapter_file_path: "/tmp/chapters.txt".to_owned(),
            attachment_items: vec![AttachmentItem {
                attachment_type: AttachmentType::Image,
                file_path: "/tmp/cover.png".to_owned(),
            }],
            ..PresetV6::default()
        };
        let text = overview_text(&preset);
        assert!(text.contains("写入元数据：title=总览联动"), "{text}");
        assert!(text.contains("章节来源：文本文档"), "{text}");
        assert!(text.contains("章节文件：/tmp/chapters.txt"), "{text}");
        assert!(text.contains("写入附件：图片：/tmp/cover.png"), "{text}");

        let preset = PresetV6::default();
        let text = overview_text(&preset);
        assert!(!text.contains("写入元数据"), "{text}");
        assert!(!text.contains("写入附件"), "{text}");
    }

    #[test]
    fn chapter_source_options_start_empty_and_match_3fui() {
        assert_eq!(CHAPTER_SOURCE_OPTIONS[0].1, "");
        assert_eq!(CHAPTER_SOURCE_OPTIONS[1].1, "来自文本文档");
        assert_eq!(CHAPTER_SOURCE_OPTIONS[2].1, "来自其他媒体");
        assert_eq!(CHAPTER_BROWSE, "浏览 ...");
    }

    #[test]
    fn chapter_tutorial_uses_3fui_markdown_original() {
        assert!(CHAPTER_TUTORIAL.contains("## 章节的作用"));
        assert!(CHAPTER_TUTORIAL.contains(";FFMETADATA1"));
        assert!(CHAPTER_TUTORIAL.contains("## 时间戳格式"));
        assert!(CHAPTER_TUTORIAL.contains("可以直接问 AI 或者查阅 ffmpeg 官方文档"));
    }

    #[test]
    fn renders_extras_page_without_panic() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-extras-ui-test")),
            Settings::default(),
        );
        state.preset.metadata_items = vec![MetadataItem {
            field_name: "title".to_owned(),
            value: "示例".to_owned(),
        }];
        state.preset.chapter_source = ChapterSource::TextFile;
        state.preset.chapter_file_path = "/tmp/chapters.txt".to_owned();
        state.preset.attachment_items = vec![AttachmentItem {
            attachment_type: AttachmentType::Image,
            file_path: "/tmp/cover.png".to_owned(),
        }];
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            output.textures_delta.clear();
        }
    }

    #[test]
    fn chapter_tutorial_window_renders_headless_with_secondary_style() {
        let ctx = egui::Context::default();
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let mut open = true;
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                chapter_tutorial_window(ui, &mut open);
            });
            output.textures_delta.clear();
        }
        assert!(open, "无输入时教程窗口应保持打开");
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

    /// 在指定子页/内容宽度下渲染附加内容页，返回最后一帧文本几何。
    fn render_extras_texts(tab: ExtrasTab, content_width: f32) -> Vec<(String, egui::Rect)> {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-extras-layout-{content_width}-{tab:?}"
            ))),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        ctx.data_mut(|data| data.insert_temp(egui::Id::unique(TAB_ID), tab));
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(content_width, 1600.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(content_width, 1600.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            texts = collect_text_rects(&output);
            output.textures_delta.clear();
        }
        texts
    }

    fn find_rect(texts: &[(String, egui::Rect)], needle: &str) -> egui::Rect {
        texts
            .iter()
            .find(|(text, _)| text == needle)
            .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
            .1
    }

    /// 子页顺序与 3FUI `ModernTabControl1`（元数据 | 章节 | 附件）一致。
    #[test]
    fn extras_tab_order_matches_3fui() {
        assert_eq!(
            ExtrasTab::ALL.map(ExtrasTab::label),
            ["元数据", "章节", "附件"]
        );
    }

    /// 3FUI Panel1 单行：添加预制项(200) → 删除所选(100) → 全部清空(100) → 导出(70)
    /// → 导入(70)；项目扩展的 JSON 路径编辑默认折叠为末尾紧凑按钮，不占首屏。
    #[test]
    fn metadata_toolbar_follows_3fui_button_order() {
        let texts = render_extras_texts(ExtrasTab::Metadata, 734.0);
        let labels = ["添加预制项", "删除所选", "全部清空", "导出", "导入"];
        let rects: Vec<egui::Rect> = labels
            .iter()
            .map(|label| find_rect(&texts, label))
            .collect();
        for pair in rects.windows(2) {
            assert!(
                (pair[1].center().y - pair[0].center().y).abs() <= 2.0,
                "元数据工具条按钮应同行：{pair:?}"
            );
            assert!(
                pair[1].left() > pair[0].right(),
                "元数据工具条按钮顺序错误：{pair:?}"
            );
        }
        let toggle = find_rect(&texts, "JSON 路径…");
        assert!(
            (toggle.center().y - rects[4].center().y).abs() <= 2.0,
            "路径编辑入口应与工具条同行：{toggle:?} vs {:?}",
            rects[4]
        );
        assert!(
            toggle.left() > rects[4].right(),
            "路径编辑入口应在导入按钮右侧"
        );
        assert!(
            !texts.iter().any(|(text, _)| text == "JSON 路径"),
            "默认不应展示常驻 JSON 路径行"
        );
        assert!(
            !texts.iter().any(|(text, _)| {
                text.contains("metadata.json")
                    || text.contains("extras-layout")
                    || text.contains("Users\\")
            }),
            "默认截图文本不应暴露本机 JSON 路径：{texts:#?}"
        );
        assert_eq!(TABLE_ADD_WIDTH, 200.0);
        assert_eq!(TABLE_BUTTON_WIDTH, 100.0);
        assert_eq!(JSON_BUTTON_WIDTH, 70.0);
    }

    /// 3FUI Panel1：章节来源下拉(150) + 章节文件(Fill)+ 教程(70) 同一行。
    #[test]
    fn chapter_source_and_file_share_one_row() {
        let texts = render_extras_texts(ExtrasTab::Chapter, 734.0);
        let source = find_rect(&texts, "章节来源");
        let file = find_rect(&texts, "章节文件");
        let tutorial = find_rect(&texts, "教程");
        let watermark = find_rect(&texts, "选择章节文件");
        for (left, right) in [(source, file), (file, tutorial), (source, watermark)] {
            assert!(
                (right.center().y - left.center().y).abs() <= 2.0,
                "章节行控件应同行：{left:?} vs {right:?}"
            );
        }
        assert!(
            source.left() < file.left() && file.left() < tutorial.left(),
            "章节行顺序应为 来源 → 文件 → 教程"
        );
        assert!(
            tutorial.right() <= 734.0 + 0.5,
            "最小窗口下教程按钮被裁切：{tutorial:?}"
        );
        assert_eq!(CHAPTER_SOURCE_WIDTH, 150.0);
        assert_eq!(CHAPTER_TUTORIAL_WIDTH, 70.0);
    }

    /// JSON 工具条按钮宽度/顺序（3FUI 删除 100/清空 100/导出 70/导入 70）。
    #[test]
    fn json_buttons_match_designer_widths_and_order() {
        let ctx = egui::Context::default();
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 200.0),
            )),
            ..egui::RawInput::default()
        };
        let mut buttons = None;
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(800.0, 200.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            buttons = Some(json_buttons(ui));
                        });
                    },
                );
            });
            output.textures_delta.clear();
        }
        let buttons = buttons.expect("JSON 工具条应渲染");
        for (label, response, width) in [
            ("删除所选", &buttons.delete, TABLE_BUTTON_WIDTH),
            ("全部清空", &buttons.clear, TABLE_BUTTON_WIDTH),
            ("导出", &buttons.export, JSON_BUTTON_WIDTH),
            ("导入", &buttons.import, JSON_BUTTON_WIDTH),
        ] {
            assert!(
                (response.rect.width() - width).abs() <= 1.5,
                "{label} 宽度应为 {width}，实际 {}",
                response.rect.width()
            );
        }
        let row = [
            &buttons.delete,
            &buttons.clear,
            &buttons.export,
            &buttons.import,
        ];
        for pair in row.windows(2) {
            assert!(
                (pair[1].rect.center().y - pair[0].rect.center().y).abs() <= 2.0,
                "JSON 工具条按钮应同行"
            );
            assert!(
                pair[1].rect.left() > pair[0].rect.right(),
                "JSON 工具条按钮顺序错误"
            );
        }
    }
}
