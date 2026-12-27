//! 视频帧服务器(AviSynth / VapourSynth)：互斥开关 + 脚本可编辑下拉/拖放。
//!
//! 对应 3FUI `Form_v6_参数面板_视频帧服务器(.Designer).vb`：
//! - 两类帧服务器**互斥**（开启一个自动关闭另一个）；
//! - 开关是无文字 `BooleanSwitch`(Designer:121-134)，脚本非空时自动置位（`.vb:10-24,
//!   93-105`）；
//! - 脚本是一个可编辑下拉，首项「浏览 ...」触发表演文件选择（Designer:100,191；
//!   `.vb:27,90-99`），其余候选扫描 `<程序目录>/AviSynth/*.avs`、
//!   `<程序目录>/VapourSynth/*.vpy;*.py`，显示为相对程序目录路径；
//! - 标题说明「这是高阶内容，如果你是新手，不要考虑这些」与两段说明原文
//!   (Designer:148,239,281 + resx)。
//!
//! 命令生成时实际使用的脚本路径由输入文件名派生（`词干.input.avs` / `词干.input.vpy`，
//! core `command/frameserver.rs`），本页保存的是 3FUI 中记录的脚本模板路径。
//!
//! 调试：设置 `FFMPEGFREEUI_RS_DEMO_PRESET=1` 时，空预设会填入示例脚本（仅用于截图/演示）。

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::events::UiCommand;
#[cfg(target_arch = "wasm32")]
use crate::file_picker::{FilePicker, FilePickerAction, FilePickerMode};
use crate::state::AppState;
use crate::theme::Theme;
use crate::widgets;

/// AviSynth 脚本目录（相对程序目录）。
const AVS_DIR: &str = "AviSynth";
/// VapourSynth 脚本目录（相对程序目录）。
const VPY_DIR: &str = "VapourSynth";
/// 可编辑下拉的「浏览 ...」首项（3FUI `MCB_*脚本文件.Items.Add（"浏览 ..."）`）。
const BROWSE_ITEM: &str = "浏览 ...";
/// 调试演示数据开关（截图/人工演示用，不影响正常用户路径）。
const DEMO_ENV: &str = "FFMPEGFREEUI_RS_DEMO_PRESET";

/// Web：帧服务器脚本选择器的跨帧状态（egui 临时数据；不写本机文件）。
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Default)]
struct PendingFrameServerPicker {
    picker: Option<FilePicker>,
}

/// 页面顶部说明（`Form_v6_参数面板_视频帧服务器` resx `HCL_视频帧服务器说明.Text`）。
const FRAMESERVER_INTRO: [&str; 5] = [
    "又称为 视频脚本处理框架，或称为 预处理软件",
    "旨在对视频帧（或者也包含音频）进行预处理，并将处理后的帧直接传递到编码器进行编码",
    "常见于压制组用以提升画质、修复内容等",
    "本程序通过替换输入文件和脚本模板来向使用这些工具提供便利",
    "框架软件的文件请自行下载并与 ffmpeg 放在一起",
];

/// 简介首行中被单独着色的两个术语。
const INTRO_FRAMEWORK_TERM: &str = "视频脚本处理框架";
const INTRO_PREPROCESSOR_TERM: &str = "预处理软件";

/// 命名高亮色（深色为 3FUI 原值，浅色为同色相可读变体）。
const MEDIUM_PURPLE_DARK: egui::Color32 = egui::Color32::from_rgb(147, 112, 219);
const MEDIUM_PURPLE_LIGHT: egui::Color32 = egui::Color32::from_rgb(103, 64, 176);
const GRAY_DARK: egui::Color32 = egui::Color32::from_rgb(128, 128, 128);
const GRAY_LIGHT: egui::Color32 = egui::Color32::from_rgb(91, 96, 102);

fn named_medium_purple(theme: &Theme) -> egui::Color32 {
    if theme.is_light() {
        MEDIUM_PURPLE_LIGHT
    } else {
        MEDIUM_PURPLE_DARK
    }
}

fn named_gray(theme: &Theme) -> egui::Color32 {
    if theme.is_light() {
        GRAY_LIGHT
    } else {
        GRAY_DARK
    }
}

/// Silver：深色为 #C0C0C0；浅色沿用正文主色，保证可读。
fn named_silver(theme: &Theme) -> egui::Color32 {
    theme.text
}

/// 构造支持 CJK 自动换行的多色 `LayoutJob`（不依赖 UI 上下文，便于测试实际 runs）。
fn rich_text_job(
    spans: &[(&str, egui::Color32)],
    font_size: f32,
    wrap_width: f32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let font = egui::FontId::proportional(font_size);
    for (text, color) in spans {
        if text.is_empty() {
            continue;
        }
        job.append(text, 0.0, egui::TextFormat::simple(font.clone(), *color));
    }
    job.wrap.max_width = wrap_width.max(1.0);
    job.wrap.break_anywhere = false;
    job.wrap.max_rows = usize::MAX;
    job
}

fn show_wrapped_job(ui: &mut egui::Ui, job: egui::text::LayoutJob) -> egui::Response {
    ui.add(egui::Label::new(job).wrap())
}

/// 简介第 `index` 行：首行仅两个术语 MediumPurple，其余为正文灰；其余行整行正文灰。
fn intro_line_job(theme: &Theme, index: usize, wrap_width: f32) -> egui::text::LayoutJob {
    let gray = theme.text_secondary;
    let Some(line) = FRAMESERVER_INTRO.get(index).copied() else {
        return rich_text_job(&[], theme.font_small, wrap_width);
    };
    if index == 0
        && let Some((before_first, rest)) = line.split_once(INTRO_FRAMEWORK_TERM)
        && let Some((between, after_second)) = rest.split_once(INTRO_PREPROCESSOR_TERM)
    {
        let accent = named_medium_purple(theme);
        let mut spans = vec![
            (before_first, gray),
            (INTRO_FRAMEWORK_TERM, accent),
            (between, gray),
            (INTRO_PREPROCESSOR_TERM, accent),
        ];
        if !after_second.is_empty() {
            spans.push((after_second, gray));
        }
        return rich_text_job(&spans, theme.font_small, wrap_width);
    }
    rich_text_job(&[(line, gray)], theme.font_small, wrap_width)
}

/// AviSynth / VapourSynth 标题：Silver 13pt（96dpi 约 17.33px）。
fn script_heading_job(title: &str, theme: &Theme) -> egui::text::LayoutJob {
    let size = theme.font_section.max(widgets::PARAM_GROUP_TITLE_SIZE);
    egui::text::LayoutJob::simple_singleline(
        title.to_owned(),
        egui::FontId::proportional(size),
        named_silver(theme),
    )
}

/// AviSynth / VapourSynth 两行说明：Gray，支持 CJK 自动换行。
fn script_description_job(theme: &Theme, line: &str, wrap_width: f32) -> egui::text::LayoutJob {
    rich_text_job(&[(line, named_gray(theme))], theme.font_small, wrap_width)
}

/// 帧服务器类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScriptKind {
    /// AviSynth(`.avs`)。
    AviSynth,
    /// VapourSynth(`.vpy` / `.py`)。
    VapourSynth,
}

impl ScriptKind {
    /// 全部类型（渲染顺序）。
    const ALL: [Self; 2] = [Self::AviSynth, Self::VapourSynth];

    /// 中文名称。
    fn label(self) -> &'static str {
        match self {
            Self::AviSynth => "AviSynth",
            Self::VapourSynth => "VapourSynth",
        }
    }

    /// 脚本子目录名。
    fn subdir(self) -> &'static str {
        match self {
            Self::AviSynth => AVS_DIR,
            Self::VapourSynth => VPY_DIR,
        }
    }

    /// 可识别的脚本扩展名（小写、无点）。
    fn extensions(self) -> &'static [&'static str] {
        match self {
            Self::AviSynth => &["avs"],
            Self::VapourSynth => &["vpy", "py"],
        }
    }

    /// 两行说明原文(Designer:148/239)。
    fn description_lines(self) -> [&'static str; 2] {
        match self {
            Self::AviSynth => [
                "在 .avs 脚本文件中使用 <FilePath> 来表示输入文件路径",
                "创建 AviSynth 文件夹并放置 .avs 文件就可以在下拉框快速选择",
            ],
            Self::VapourSynth => [
                "在 .vpy/.py 脚本文件中使用 <FilePath> 来表示输入文件路径",
                "创建 VapourSynth 文件夹并放置 .vpy/.py 文件就可以在下拉框快速选择",
            ],
        }
    }

    /// 文件选择器过滤器(`.vb:82,90`)。
    fn dialog_filter(self) -> (&'static str, &'static [&'static str]) {
        match self {
            Self::AviSynth => ("AviSynth 脚本", &["avs"]),
            Self::VapourSynth => ("VapourSynth 脚本", &["vpy", "py"]),
        }
    }

    /// 读取预设中的开关。
    fn enabled(self, preset: &PresetV6) -> bool {
        match self {
            Self::AviSynth => preset.frameserver_use_avisynth,
            Self::VapourSynth => preset.frameserver_use_vapoursynth,
        }
    }

    /// 写入预设中的开关。
    fn set_enabled(self, preset: &mut PresetV6, enabled: bool) {
        match self {
            Self::AviSynth => preset.frameserver_use_avisynth = enabled,
            Self::VapourSynth => preset.frameserver_use_vapoursynth = enabled,
        }
    }

    /// 读取预设中的脚本路径文本。
    fn script(self, preset: &PresetV6) -> &str {
        match self {
            Self::AviSynth => preset.frameserver_avs_script.as_str(),
            Self::VapourSynth => preset.frameserver_vpy_script.as_str(),
        }
    }

    /// 写入预设中的脚本路径文本。
    fn set_script(self, preset: &mut PresetV6, script: &str) {
        match self {
            Self::AviSynth => preset.frameserver_avs_script = script.to_owned(),
            Self::VapourSynth => preset.frameserver_vpy_script = script.to_owned(),
        }
    }
}

/// 视频帧服务器页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    let app_dir = app_directory();
    // 拖放：一帧内有效，直接在本页消费(.avs/.vpy/.py)；3FUI 同样支持拖入脚本。
    let dropped: Vec<(ScriptKind, String)> = dropped_files(ui)
        .into_iter()
        .filter_map(|path| {
            script_kind_for_path(&path).map(|kind| (kind, relative_to_app(&path, &app_dir)))
        })
        .collect();

    widgets::page_scroll(ui, "param-frame-server", |ui| {
        seed_demo(state, &app_dir);
        if !dropped.is_empty() {
            for (kind, script) in &dropped {
                apply_script_to_preset(&mut state.preset, *kind, script);
            }
            if let Some((kind, script)) = dropped.last() {
                state.info(format!(
                    "已填入 {} 脚本：{}（如未启用已自动开启）",
                    kind.label(),
                    script
                ));
            }
            state.preset_modified = true;
        }

        widgets::inline_title_description(
            ui,
            "视频帧服务器",
            "这是高阶内容，如果你是新手，不要考虑这些",
        );
        ui.add_space(2.0);
        widgets::param_flat_card(ui, |ui| {
            for index in 0..FRAMESERVER_INTRO.len() {
                let width = ui.available_width().max(1.0);
                let job = intro_line_job(&theme, index, width);
                show_wrapped_job(ui, job);
            }
        });
        ui.add_space(6.0);

        for kind in ScriptKind::ALL {
            widgets::param_flat_card(ui, |ui| render_script_card(state, ui, kind, &app_dir));
            ui.add_space(6.0);
        }
    });
}

/// 单个帧服务器的卡片：无文字开关 + 两行说明 + 可编辑脚本下拉。
fn render_script_card(state: &mut AppState, ui: &mut egui::Ui, kind: ScriptKind, app_dir: &Path) {
    let theme = state.theme;
    ui.add_space(6.0);
    ui.add(egui::Label::new(script_heading_job(kind.label(), &theme)));
    ui.add_space(4.0);
    for line in kind.description_lines() {
        let width = ui.available_width().max(1.0);
        let job = script_description_job(&theme, line, width);
        show_wrapped_job(ui, job);
    }
    ui.add_space(4.0);

    ui.horizontal(|ui| {
        // 3FUI 无文字 `BooleanSwitch`：开关本身不显示标签。
        let mut enabled = kind.enabled(&state.preset);
        if widgets::switch_field(ui, ("frameserver-enabled", kind.label()), &mut enabled, "")
            .changed()
        {
            apply_enabled_to_preset(&mut state.preset, kind, enabled);
            state.preset_modified = true;
        }
        // 3FUI `Panel7` / `Panel1`：开关 55 + 间距 10 + 脚本下拉 Fill。
        ui.add_space(10.0);

        let scripts = list_scripts(app_dir, kind);
        let mut options: Vec<String> = Vec::with_capacity(scripts.len() + 1);
        options.push(BROWSE_ITEM.to_owned());
        options.extend(scripts.into_iter().map(|script| script.display));
        let mut script = kind.script(&state.preset).to_owned();
        // 脚本下拉 Fill：按滚动视口裁剪的剩余可见宽度，避免撑宽滚动内容。
        let width = (ui.clip_rect().right() - ui.cursor().left() - 2.0).max(200.0);
        let response = widgets::editable_combo(
            ui,
            ("frameserver-script", kind.label()),
            &mut script,
            &options,
            width,
            "",
        );
        let (filter_name, extensions) = kind.dialog_filter();
        let browse_script = response.changed && script == BROWSE_ITEM;
        #[cfg(target_arch = "wasm32")]
        let mut picked_remote: Option<String> = None;
        #[cfg(target_arch = "wasm32")]
        {
            let picker_id = ui.make_persistent_id(("frameserver-script-picker", kind.label()));
            let pending = ui
                .ctx()
                .data_mut(|data| data.remove_temp::<PendingFrameServerPicker>(picker_id));
            if let Some(mut pending) = pending {
                let Some(mut picker) = pending.picker.take() else {
                    return;
                };
                let active_theme = crate::theme::current(ui.ctx());
                match picker.show(ui.ctx(), &active_theme) {
                    FilePickerAction::Open => {
                        pending.picker = Some(picker);
                        ui.ctx()
                            .data_mut(|data| data.insert_temp(picker_id, pending));
                    }
                    FilePickerAction::Cancelled => {}
                    FilePickerAction::Confirmed(outcome) => {
                        if let Some(path) = outcome.paths.into_iter().next() {
                            picked_remote = Some(path.to_string_lossy().into_owned());
                        }
                    }
                }
            }
            if browse_script {
                let picker =
                    FilePicker::new(FilePickerMode::OpenFiles, FilePicker::default_start_dir());
                ui.ctx().data_mut(|data| {
                    data.insert_temp(
                        picker_id,
                        PendingFrameServerPicker {
                            picker: Some(picker),
                        },
                    );
                });
                ui.ctx().request_repaint();
            }
        }
        if let Some(paths) = crate::native_picker::pick_paths(
            ui.ctx(),
            egui::Id::unique(("frameserver-script", kind.label())),
            crate::native_picker::FallbackPickKind::File,
            "选择帧服务器脚本文件",
            &[(filter_name, extensions)],
            None,
            None,
            browse_script,
        ) && let Some(path) = paths.into_iter().next()
        {
            apply_script_to_preset(&mut state.preset, kind, &relative_to_app(&path, app_dir));
            state.preset_modified = true;
        }
        #[cfg(target_arch = "wasm32")]
        if let Some(picked) = picked_remote {
            apply_script_to_preset(
                &mut state.preset,
                kind,
                &relative_to_app(&PathBuf::from(picked), app_dir),
            );
            state.preset_modified = true;
        }
        if response.changed {
            if script == BROWSE_ITEM {
                // 浏览由统一选择器入口处理。
            } else {
                apply_script_to_preset(&mut state.preset, kind, &script);
                state.preset_modified = true;
            }
        }
    });
}

/// 下拉框里的一个脚本项。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ScriptItem {
    /// 展示路径（相对程序目录或绝对路径）。
    display: String,
}

/// 扫描脚本目录并返回按名称排序的列表；目录不存在时返回空列表。
///
/// 浏览器端没有程序目录/本机脚本文件：恒返回空列表（桌面专属脚本发现）。
fn list_scripts(app_dir: &Path, kind: ScriptKind) -> Vec<ScriptItem> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app_dir, kind);
        Vec::new()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let dir = app_dir.join(kind.subdir());
        let Ok(entries) = std::fs::read_dir(&dir) else {
            return Vec::new();
        };
        let mut scripts: Vec<ScriptItem> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|file_type| file_type.is_file()))
            .filter_map(|entry| {
                let path = entry.path();
                if !matches_extensions(&path, kind.extensions()) {
                    return None;
                }
                Some(ScriptItem {
                    display: relative_to_app(&path, app_dir),
                })
            })
            .collect();
        scripts.sort_by(|left, right| left.display.cmp(&right.display));
        scripts
    }
}

/// 扩展名是否在候选集合内（不区分大小写）。
fn matches_extensions(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extensions
                .iter()
                .any(|candidate| extension.eq_ignore_ascii_case(candidate))
        })
}

/// 由拖放路径判断脚本类型（.avs → AviSynth；.vpy/.py → VapourSynth）。
fn script_kind_for_path(path: &Path) -> Option<ScriptKind> {
    if matches_extensions(path, ScriptKind::AviSynth.extensions()) {
        return Some(ScriptKind::AviSynth);
    }
    if matches_extensions(path, ScriptKind::VapourSynth.extensions()) {
        return Some(ScriptKind::VapourSynth);
    }
    None
}

/// 程序目录（可执行文件所在目录）；取不到时退回当前目录。
fn app_directory() -> PathBuf {
    #[cfg(target_arch = "wasm32")]
    {
        // 浏览器没有程序目录（脚本目录扫描为空，路径仅作展示相对基准）。
        PathBuf::from(".")
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

/// 把路径转换为「相对程序目录」的展示文本（在程序目录外则保留绝对路径）。
fn relative_to_app(path: &Path, app_dir: &Path) -> String {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        app_dir.join(path)
    };
    #[cfg(target_arch = "wasm32")]
    let (app_root, full) = (app_dir.to_path_buf(), absolute);
    #[cfg(not(target_arch = "wasm32"))]
    let (app_root, full) = {
        let app_root = app_dir
            .canonicalize()
            .unwrap_or_else(|_| app_dir.to_path_buf());
        let full = absolute.canonicalize().unwrap_or(absolute);
        (app_root, full)
    };
    match full.strip_prefix(&app_root) {
        Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
        Err(_) => full.to_string_lossy().into_owned(),
    }
}

/// 开启/关闭某一帧服务器（开启时互斥关闭另一个）。
fn apply_enabled_to_preset(preset: &mut PresetV6, kind: ScriptKind, enabled: bool) {
    kind.set_enabled(preset, enabled);
    if enabled {
        for other in ScriptKind::ALL {
            if other != kind {
                other.set_enabled(preset, false);
            }
        }
    }
}

/// 选择脚本：写入路径并按「脚本非空」自动置位开关(3FUI `.vb:83,91,107`)。
fn apply_script_to_preset(preset: &mut PresetV6, kind: ScriptKind, script: &str) {
    kind.set_script(preset, script);
    apply_enabled_to_preset(preset, kind, !script.trim().is_empty());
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

/// 调试演示：`FFMPEGFREEUI_RS_DEMO_PRESET=1` 且脚本为空时，在程序目录写入示例脚本并填入
/// （仅桌面；浏览器没有程序目录/环境变量）。
fn seed_demo(state: &mut AppState, app_dir: &Path) {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (state, app_dir);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if std::env::var_os(DEMO_ENV).is_none() {
            return;
        }
        if !state.preset.frameserver_avs_script.trim().is_empty()
            || !state.preset.frameserver_vpy_script.trim().is_empty()
        {
            return;
        }
        let avs = write_demo_script(
            app_dir,
            ScriptKind::AviSynth,
            "示例.avs",
            "// ffmpegfreeui-rs 演示用 AviSynth 脚本（不会真正执行）\n\
         # 在真实脚本中用 <FilePath> 表示输入文件路径\n\
         video = FFVideoSource(\"<FilePath>\")\n\
         return video\n",
        );
        if let Some(script) = avs {
            apply_script_to_preset(&mut state.preset, ScriptKind::AviSynth, &script);
        }
        let _ = write_demo_script(
            app_dir,
            ScriptKind::VapourSynth,
            "示例.vpy",
            "# ffmpegfreeui-rs 演示用 VapourSynth 脚本（不会真正执行）\n\
         # 在真实脚本中用 <FilePath> 表示输入文件路径\n\
         import vapoursynth as vs\n\
         core = vs.core\n\
         clip = core.ffms2.Source(\"<FilePath>\")\n\
         clip.set_output()\n",
        );
    }
}

/// 写入一个演示脚本（幂等）；返回相对程序目录的展示路径。
fn write_demo_script(
    app_dir: &Path,
    kind: ScriptKind,
    file_name: &str,
    contents: &str,
) -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (app_dir, kind, file_name, contents);
        None
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let dir = app_dir.join(kind.subdir());
        std::fs::create_dir_all(&dir).ok()?;
        let path = dir.join(file_name);
        if !path.is_file() {
            std::fs::write(&path, contents).ok()?;
        }
        Some(relative_to_app(&path, app_dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn script_kind_inference_and_relative_paths() {
        assert_eq!(
            script_kind_for_path(Path::new("/scripts/a.avs")),
            Some(ScriptKind::AviSynth)
        );
        assert_eq!(
            script_kind_for_path(Path::new("/scripts/a.VPY")),
            Some(ScriptKind::VapourSynth)
        );
        assert_eq!(
            script_kind_for_path(Path::new("/scripts/a.py")),
            Some(ScriptKind::VapourSynth)
        );
        assert_eq!(script_kind_for_path(Path::new("/scripts/a.txt")), None);

        let app_dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-frameserver-test-{}",
            std::process::id()
        ));
        let inside = app_dir.join("AviSynth").join("示例.avs");
        std::fs::create_dir_all(inside.parent().expect("有父目录")).expect("创建测试目录");
        std::fs::write(&inside, "// demo").expect("写测试脚本");
        assert_eq!(
            relative_to_app(&inside, &app_dir),
            "AviSynth/示例.avs".to_owned()
        );
        let outside = std::env::temp_dir().join("ffmpegfreeui-rs-outside.avs");
        assert!(!relative_to_app(&outside, &app_dir).is_empty());
        std::fs::remove_dir_all(&app_dir).ok();
    }

    #[test]
    fn frameservers_are_mutually_exclusive_and_auto_enabled() {
        let mut preset = PresetV6::default();
        apply_script_to_preset(&mut preset, ScriptKind::AviSynth, "AviSynth/a.avs");
        assert!(preset.frameserver_use_avisynth);
        assert!(!preset.frameserver_use_vapoursynth);
        assert_eq!(preset.frameserver_avs_script, "AviSynth/a.avs");

        apply_script_to_preset(&mut preset, ScriptKind::VapourSynth, "VapourSynth/b.vpy");
        assert!(!preset.frameserver_use_avisynth);
        assert!(preset.frameserver_use_vapoursynth);
        assert_eq!(preset.frameserver_vpy_script, "VapourSynth/b.vpy");

        apply_enabled_to_preset(&mut preset, ScriptKind::AviSynth, true);
        assert!(preset.frameserver_use_avisynth);
        assert!(!preset.frameserver_use_vapoursynth);

        // 清空脚本 → 自动取消勾选（3FUI 浏览取消时 `.Checked = Text <> ""`）。
        apply_script_to_preset(&mut preset, ScriptKind::AviSynth, "");
        assert!(!preset.frameserver_use_avisynth);
    }

    #[test]
    fn frameserver_texts_match_3fui() {
        assert_eq!(BROWSE_ITEM, "浏览 ...");
        assert_eq!(
            ScriptKind::AviSynth.description_lines(),
            [
                "在 .avs 脚本文件中使用 <FilePath> 来表示输入文件路径",
                "创建 AviSynth 文件夹并放置 .avs 文件就可以在下拉框快速选择",
            ]
        );
        assert_eq!(
            ScriptKind::VapourSynth.description_lines()[1],
            "创建 VapourSynth 文件夹并放置 .vpy/.py 文件就可以在下拉框快速选择"
        );
        assert_eq!(FRAMESERVER_INTRO.len(), 5);
        assert!(FRAMESERVER_INTRO[0].contains("视频脚本处理框架"));
        assert!(FRAMESERVER_INTRO[4].contains("与 ffmpeg 放在一起"));
    }

    fn section_texts(job: &egui::text::LayoutJob) -> Vec<&str> {
        job.sections
            .iter()
            .map(|section| &job.text[section.byte_range.start.0..section.byte_range.end.0])
            .collect()
    }

    fn contrast_ratio(foreground: egui::Color32, background: egui::Color32) -> f32 {
        fn channel(value: u8) -> f32 {
            let c = f32::from(value) / 255.0;
            if c <= 0.03928 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        }
        fn luminance(color: egui::Color32) -> f32 {
            0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
        }
        let a = luminance(foreground);
        let b = luminance(background);
        let (lighter, darker) = if a >= b { (a, b) } else { (b, a) };
        (lighter + 0.05) / (darker + 0.05)
    }

    #[test]
    fn intro_first_line_highlights_only_two_terms() {
        for (theme, purple) in [
            (Theme::dark(), egui::Color32::from_rgb(147, 112, 219)),
            (Theme::light(), egui::Color32::from_rgb(103, 64, 176)),
        ] {
            let job = intro_line_job(&theme, 0, 360.0);
            assert_eq!(job.text, FRAMESERVER_INTRO[0]);
            assert_eq!(
                section_texts(&job),
                vec!["又称为 ", "视频脚本处理框架", "，或称为 ", "预处理软件"]
            );
            let colors: Vec<_> = job.sections.iter().map(|s| s.format.color).collect();
            assert_eq!(
                colors,
                vec![theme.text_secondary, purple, theme.text_secondary, purple]
            );
            for section in &job.sections {
                assert_eq!(
                    section.format.font_id,
                    egui::FontId::proportional(theme.font_small)
                );
                assert_eq!(section.leading_space, 0.0);
            }
            assert_eq!(job.wrap.max_width, 360.0);
            assert!(!job.wrap.break_anywhere);
            assert_eq!(job.wrap.max_rows, usize::MAX);
        }
        assert_eq!(
            named_medium_purple(&Theme::dark()),
            egui::Color32::from_rgb(147, 112, 219)
        );
        assert_ne!(
            named_medium_purple(&Theme::dark()),
            Theme::dark().text_secondary
        );
    }

    #[test]
    fn intro_other_lines_stay_single_body_gray() {
        for theme in [Theme::dark(), Theme::light()] {
            for (index, line) in FRAMESERVER_INTRO.iter().enumerate().skip(1) {
                let job = intro_line_job(&theme, index, 240.0);
                assert_eq!(job.text, *line);
                assert_eq!(section_texts(&job), vec![*line]);
                assert_eq!(job.sections.len(), 1);
                assert_eq!(job.sections[0].format.color, theme.text_secondary);
                assert_eq!(
                    job.sections[0].format.font_id,
                    egui::FontId::proportional(theme.font_small)
                );
                assert_eq!(job.wrap.max_width, 240.0);
                assert!(!job.wrap.break_anywhere);
                assert_eq!(job.wrap.max_rows, usize::MAX);
            }
        }
    }

    #[test]
    fn script_headings_are_silver_13pt() {
        for theme in [Theme::dark(), Theme::light()] {
            for kind in ScriptKind::ALL {
                let job = script_heading_job(kind.label(), &theme);
                assert_eq!(job.text, kind.label());
                assert_eq!(job.sections.len(), 1);
                let format = &job.sections[0].format;
                assert_eq!(format.color, named_silver(&theme));
                assert_eq!(format.color, theme.text);
                assert_eq!(
                    format.font_id,
                    egui::FontId::proportional(
                        theme.font_section.max(widgets::PARAM_GROUP_TITLE_SIZE)
                    )
                );
                let pt_96dpi = 13.0 * 96.0 / 72.0;
                assert!(
                    (format.font_id.size - pt_96dpi).abs() <= 0.05,
                    "{} 标题字号应为 13pt≈{pt_96dpi:.2}px，实际 {}px",
                    kind.label(),
                    format.font_id.size
                );
            }
        }
        assert_eq!(
            named_silver(&Theme::dark()),
            egui::Color32::from_rgb(192, 192, 192)
        );
    }

    #[test]
    fn script_descriptions_use_gray_role_in_both_themes() {
        assert_eq!(
            named_gray(&Theme::dark()),
            egui::Color32::from_rgb(128, 128, 128)
        );
        assert_eq!(
            named_gray(&Theme::light()),
            egui::Color32::from_rgb(91, 96, 102)
        );
        for theme in [Theme::dark(), Theme::light()] {
            assert_ne!(named_gray(&theme), theme.text_secondary);
            for kind in ScriptKind::ALL {
                for line in kind.description_lines() {
                    assert!(!line.is_empty());
                    let job = script_description_job(&theme, line, 260.0);
                    assert_eq!(job.text, line);
                    assert_eq!(section_texts(&job), vec![line]);
                    assert_eq!(job.sections.len(), 1);
                    assert_eq!(job.sections[0].format.color, named_gray(&theme));
                    assert_eq!(
                        job.sections[0].format.font_id,
                        egui::FontId::proportional(theme.font_small)
                    );
                    assert_eq!(job.wrap.max_width, 260.0);
                    assert!(!job.wrap.break_anywhere);
                    assert_eq!(job.wrap.max_rows, usize::MAX);
                }
            }
        }
    }

    #[test]
    fn light_named_highlights_keep_readable_contrast() {
        let theme = Theme::light();
        for (name, color) in [
            ("MediumPurple", named_medium_purple(&theme)),
            ("Gray", named_gray(&theme)),
            ("Silver", named_silver(&theme)),
        ] {
            for (surface, background) in [
                ("bg", theme.bg),
                ("panel", theme.panel),
                ("card", theme.card),
            ] {
                let ratio = contrast_ratio(color, background);
                assert!(
                    ratio >= 4.5,
                    "{name} on {surface} 对比度 {ratio:.2} 低于 4.5"
                );
            }
        }
    }

    #[test]
    fn frameserver_fields_feed_parameter_overview() {
        let mut preset = PresetV6::default();
        apply_script_to_preset(&mut preset, ScriptKind::AviSynth, "AviSynth/示例.avs");
        let text = overview_text(&preset);
        assert!(text.contains("正在使用 AviSynth"), "{text}");
        assert!(
            text.contains("AviSynth 指定模板：AviSynth/示例.avs"),
            "{text}"
        );

        let missing = PresetV6 {
            frameserver_use_avisynth: true,
            ..PresetV6::default()
        };
        let text = overview_text(&missing);
        assert!(text.contains("正在使用 AviSynth"), "{text}");
        assert!(text.contains("没有指定 AviSynth 模板"), "{text}");
    }

    /// 收集一帧中文本及其矩形（结构断言用）。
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
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn frameserver_rows_match_3fui_668() {
        // 3FUI 6.6.8 `Panel7`/`Panel1`：开关(55)+ 间距 10 + 脚本下拉(Fill)。
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-frameserver-layout")),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1200.0),
            )),
            ..egui::RawInput::default()
        };
        let _probe = crate::layout_probe::enable();
        let mut records = Vec::new();
        let mut rects = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| render(&mut state, ui, &cmd_tx));
            records = crate::layout_probe::take();
            rects = collect_text_rects(&output);
            output.textures_delta.clear();
        }
        let combo = |needle: &str| -> egui::Rect {
            records
                .iter()
                .find(|record| {
                    record.kind == crate::layout_probe::KIND_EDITABLE_COMBO
                        && record.label.contains(needle)
                })
                .map(|record| record.rect)
                .unwrap_or_else(|| {
                    panic!(
                        "缺少脚本下拉「{needle}」：{:?}",
                        records.iter().map(|r| &r.label).collect::<Vec<_>>()
                    )
                })
        };
        let avs = combo("AviSynth");
        let vpy = combo("VapourSynth");
        assert!(
            avs.width() > 400.0,
            "脚本下拉应填满剩余宽度（3FUI Fill），实际 {}",
            avs.width()
        );
        assert!(
            (avs.width() - vpy.width()).abs() < 4.0,
            "两个脚本下拉应等宽：avs={avs:?} vpy={vpy:?}"
        );
        assert!((avs.left() - vpy.left()).abs() < 1.0, "两个脚本下拉应对齐");
        assert!(vpy.top() > avs.top(), "两个帧服务器应各占一行");

        let texts: Vec<&str> = rects.iter().map(|(text, _)| text.as_str()).collect();
        let pos = |needle: &str| -> usize {
            texts
                .iter()
                .position(|text| *text == needle)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
        };
        for (left, right) in [("视频帧服务器", "AviSynth"), ("AviSynth", "VapourSynth")] {
            assert!(
                pos(left) < pos(right),
                "顺序应为「{left}」在「{right}」之前"
            );
        }
    }

    #[test]
    fn frame_server_page_fits_min_window() {
        // 跨页布局探针矩阵在「extras」页中断，帧服务器在其后未被覆盖；
        // 这里单独按最小窗口 + 1.25 缩放跑本页的越界断言。
        for scale in [1.0_f32, 1.25] {
            let session = crate::layout_probe::ProbeSession::new(scale);
            let mut state = AppState::new(
                DataPaths::from_root(
                    std::env::temp_dir().join(format!("ffmpegfreeui-rs-frameserver-probe-{scale}")),
                ),
                Settings::default(),
            );
            state.page = crate::state::Page::ParameterPanel;
            state.param_page = crate::state::ParamPage::FrameServer;
            let records = session.render(&mut state, 1184.0, 661.0);
            crate::layout_probe::assert_no_horizontal_overflow(
                "frame-server",
                (1184.0, 661.0),
                scale,
                &records,
            );
        }
    }

    #[test]
    fn renders_frame_server_page_without_panic() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-frameserver-ui-test")),
            Settings::default(),
        );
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
}
