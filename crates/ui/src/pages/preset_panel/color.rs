//! 视频参数 | 色彩管理：像素格式、色彩滤镜、矩阵/色域/传输/范围、色调映射与简易调色。
//!
//! 逐字对齐 3FUI 6.5.2 `Form_v6_参数面板_色彩管理`：
//! - 下拉候选表按 Designer(`Items.Add`)顺序/数量逐字一致；
//! - 7 个下拉的逐项 tooltip 按 `Form_v6_参数面板_色彩管理.vb::初始化下拉框浮动提示` 原文；
//! - 分组标题/说明、水印文本、调色滑条刻度按 Designer 原文；
//! - 「最终输出」像素格式候选跟随当前视频编码器(Designer:1065)。

use std::sync::mpsc::Sender;

use eframe::egui;

use ffmpegfreeui_rs_core::encoder::{ResolvedVideoEncoder, find_video_encoder};

use crate::events::UiCommand;
use crate::pages::preset_panel::{format_number, parse_f64};
use crate::state::AppState;
use crate::theme::Theme;
use crate::widgets;

/// 像素格式预先转换候选（3FUI `MCB_像素格式预先转换.Items`，Designer:990-997；可编辑下拉）。
const PRECONVERT_PIXEL_FORMATS: &[&str] = &[
    "",
    "yuv420p",
    "yuv420p10le",
    "yuv422p",
    "yuv422p10le",
    "yuv444p",
    "yuv444p10le",
    "p010le",
];

/// 色彩滤镜候选(Designer:912-914)。
const COLOR_FILTER_OPTIONS: &[&str] = &["", "zscale", "libplacebo"];

/// 色彩矩阵候选（3FUI `MCB_色彩管理_矩阵系数.Items`，Designer:842-855，共 14 项含空项）。
const COLOR_MATRICES: &[&str] = &[
    "",
    "auto",
    "bt709",
    "bt2020nc",
    "bt2020c",
    "rgb",
    "gbr",
    "bt470bg",
    "smpte170m",
    "smpte240m",
    "fcc",
    "ictcp",
    "ycgco",
    "xyz",
];

/// 色域（原色）候选（Designer:772-785，共 14 项含空项）。
const COLOR_PRIMARIES: &[&str] = &[
    "",
    "auto",
    "bt709",
    "bt2020",
    "smpte428",
    "smpte431",
    "smpte432",
    "film",
    "bt470m",
    "bt470bg",
    "smpte170m",
    "smpte240m",
    "jedec-p22",
    "ebu3213",
];

/// 传输特性候选（Designer:697-715，共 19 项含空项）。
const COLOR_TRANSFERS: &[&str] = &[
    "",
    "auto",
    "bt709",
    "bt2020-10",
    "bt2020-12",
    "smpte2084",
    "bt470m",
    "bt470bg",
    "log",
    "log_sqrt",
    "linear",
    "bt1361e",
    "iec61966-2-1",
    "iec61966-2-4",
    "smpte170m",
    "smpte240m",
    "gamma22",
    "gamma28",
    "arib-std-b67",
];

/// 色彩范围候选（Designer:638-640，共 3 项含空项）。
///
/// 3FUI 预设保存的是下拉显示文本，命令生成时由 core 归一化为 `tv`/`pc`。
const COLOR_RANGES: &[&str] = &["", "tv 有限 16~235", "pc 全范围 0~255"];

/// 色调映射算法候选（逐字对齐 3FUI `MCB_色彩管理_色调映射算法` 选项顺序）。
const TONEMAP_ALGORITHMS: &[&str] = &[
    "",
    "auto",
    "clip",
    "st2094-40",
    "st2094-10",
    "bt.2390",
    "bt.2446a",
    "spline",
    "reinhard",
    "mobius",
    "hable",
    "gamma",
    "linear",
];

/// 色彩空间操作方式候选(Designer:509-512)。
const PROCESS_MODES: &[&str] = &["", "写入元数据并转换", "仅写入元数据", "仅转换"];

/// 像素格式分组说明(Designer:1065)。
const NOTE_PIXEL_FORMAT: &str = "指定像素如何存储，下拉选项跟随选择的具体编码器";
/// 色彩空间分组说明(Designer:941)。
const NOTE_COLOR_SPACE: &str = "在此处转换色彩空间，如果不转换色彩就不要设置";
/// 简易调色分组说明(Designer:464)。
const NOTE_COLOR_ADJUST: &str = "高级调色去用达芬奇，勾选才会使用";

///  不可用原因提示（上游没有提示，本实现补充）。
const TOOLTIP_COLOR_GATE: &str = "选择色彩滤镜后即可编辑对应参数；色调映射只能配合 libplacebo 使用。为避免旧预设数据丢失，禁用不会清空已保存或已加载的值。";
///  未选择滤镜时的常驻原因。
const REASON_NO_FILTER: &str = "未选择色彩滤镜：色彩参数暂不可编辑（已保存的值会保留）";
///  zscale 下色调映射不可用的常驻原因。
const REASON_ZSCALE_TONEMAP: &str =
    "色调映射仅限 libplacebo：当前 zscale 滤镜下不可编辑（已保存的值会保留）";

/// 最终输出 / 预先转换标签（Designer:1021、:970）。
const LABEL_FINAL_OUTPUT: &str = "最终输出";
const LABEL_PRECONVERT: &str = "预先转换";

/// 3FUI 色彩页控件宽度（96 DPI 逻辑像素）。
///
/// 依据 inventory-3fui.json `Form_v6_参数面板_色彩管理`：
/// 像素格式/色彩空间下拉均 175 宽；简易调色四列各 150 宽、列间隔 5（`Panel10-13` +
/// `JustEmptyControl2/3/5`）。
const COLOR_COMBO_WIDTH: f32 = 175.0;
/// 简易调色列宽(3FUI `Panel10-13.Size.Width`)。
const ADJUST_COLUMN_WIDTH: f32 = 150.0;
/// 简易调色列间隔（3FUI `JustEmptyControl*` 宽 5）。
const ADJUST_COLUMN_GAP: f32 = 5.0;
/// 「最终输出」标签在像素格式行中的占位宽（3FUI `HCL_最终输出.Size.Width = 150`）。
const FINAL_OUTPUT_LABEL_WIDTH: f32 = 150.0;

/// 上游 `PrefixText` 语义的常驻行标签（色彩空间区）。
const LABEL_COLOR_FILTER: &str = "色彩滤镜";
const LABEL_PROCESS_MODE: &str = "操作方式";

/// 下拉框水印(Designer `WaterText`)。
const WATER_PIXEL_FORMAT: &str = "-pix_fmt";
const WATER_PRECONVERT: &str = "format";
const WATER_COLOR_FILTER: &str = "选择滤镜";
const WATER_MATRIX: &str = "colorspace";
const WATER_PRIMARIES: &str = "color_primaries";
const WATER_TRANSFER: &str = "color_trc";
const WATER_RANGE: &str = "color_range";
const WATER_TONEMAP: &str = "tonemapping";
const WATER_PROCESS_MODE: &str = "选择操作方式";

/// 分组/标签 tooltip（Designer:1066、:1023、:972、:942）。
const TOOLTIP_PIXEL_FORMAT: &str = "以前没见过这个？那恭喜你发现了真正的位深是怎么控制的。";
const TOOLTIP_FINAL_OUTPUT: &str = "此功能需要 CPU 参与，如果你正在使用 NV cuda 全链路，则不能设置此参数，否则会报错，改用滤镜：scale_cuda=format=p010le 或该驱动支持的其他像素格式";
const TOOLTIP_PRECONVERT: &str = "一般没有必要设置预先转换，除非你正在进行对滤镜效果有严格要求的编码任务，此滤镜默认会放在最前的位置";
const TOOLTIP_COLOR_SPACE: &str = "选择滤镜、色彩配置（空的条目会自动沿用）、操作方式，必须同时配置才会生效。答应我xd，不转色彩就不要设置好吗，多浪费电啊。";

/// 色彩滤镜逐项 tooltip(3FUI `.vb`:9-12)。
const COLOR_FILTER_TOOLTIPS: &[(&str, &str)] = &[
    (
        "zscale",
        "基于 zimg 的 CPU 滤镜，可做矩阵、原色、传输特性和范围转换。适合稳定的标准色彩转换。",
    ),
    (
        "libplacebo",
        "基于 libplacebo 的 GPU 渲染滤镜。支持输出色彩配置、HDR 峰值检测和色调映射，HDR 转 SDR 或复杂映射更适合它。",
    ),
];

/// 矩阵系数逐项 tooltip(3FUI `.vb`:14-28)。
const MATRIX_TOOLTIPS: &[(&str, &str)] = &[
    ("auto", "自动或沿用输入；当前生成命令时会视作不显式指定。"),
    ("bt709", "BT.709 亮度/色度矩阵，HD SDR 视频最常见。"),
    (
        "bt2020nc",
        "BT.2020 非恒定亮度矩阵，HDR10/PQ 和 HLG 最常用。zscale 中对应 2020_ncl。",
    ),
    (
        "bt2020c",
        "BT.2020 恒定亮度矩阵，兼容性和实际使用少于 bt2020nc，只有明确需要时再选。",
    ),
    (
        "rgb",
        "RGB 色彩空间，不使用常规 YUV 亮度/色度矩阵。适合 RGB 流程，普通 YUV 视频不要误选。",
    ),
    (
        "gbr",
        "GBR 平面 RGB 格式常用标记，适合 RGB/GBR 流程，普通 YUV 视频不要误选。",
    ),
    (
        "bt470bg",
        "BT.470BG / BT.601 625 行矩阵，PAL/SECAM SD 内容常见。",
    ),
    (
        "smpte170m",
        "SMPTE 170M / BT.601 525 行矩阵，NTSC SD 内容常见。",
    ),
    (
        "smpte240m",
        "SMPTE 240M 矩阵，早期 HDTV 标准，现代内容较少使用。",
    ),
    ("fcc", "FCC 历史矩阵，旧素材或兼容性场景才可能需要。"),
    (
        "ictcp",
        "ICtCp 色彩表示，BT.2100 HDR/WCG 相关。需要滤镜、编码器和播放器链路明确支持。",
    ),
    (
        "ycgco",
        "YCgCo 颜色变换，部分编码或无损/中间流程可能使用，普通视频输出较少使用。",
    ),
    (
        "xyz",
        "CIE XYZ / 数字影院相关颜色表示，通常只用于特殊或影院中间流程。",
    ),
];

/// 色域逐项 tooltip(3FUI `.vb`:30-44)。
const PRIMARIES_TOOLTIPS: &[(&str, &str)] = &[
    ("auto", "自动或沿用输入；当前生成命令时会视作不显式指定。"),
    (
        "bt709",
        "BT.709 原色，HD SDR 视频最常见，也常用于网络 SDR 输出。",
    ),
    (
        "bt2020",
        "BT.2020 宽色域，HDR10/PQ 和 HLG 的常用原色。通常搭配 bt2020nc、smpte2084 或 arib-std-b67。",
    ),
    (
        "smpte428",
        "SMPTE 428 / D-Cinema 相关原色，常与影院或 XYZ 流程相关。",
    ),
    (
        "smpte431",
        "SMPTE 431 / DCI-P3 影院原色，白点不同于常见显示器 P3-D65。",
    ),
    (
        "smpte432",
        "SMPTE 432 / Display P3 原色，常见于 P3-D65 显示和部分 Apple 生态内容。",
    ),
    ("film", "胶片相关原色，主要用于历史或特殊素材。"),
    ("bt470m", "BT.470M 原色，旧 NTSC 1953 相关标准。"),
    ("bt470bg", "BT.470BG 原色，旧 PAL/SECAM 625 行内容常见。"),
    (
        "smpte170m",
        "SMPTE 170M 原色，NTSC/BT.601 525 行 SD 视频常见。",
    ),
    (
        "smpte240m",
        "SMPTE 240M 原色，早期 HDTV 标准，现代内容较少使用。",
    ),
    ("jedec-p22", "JEDEC P22 荧光粉原色，旧 CRT/显示标准相关。"),
    ("ebu3213", "EBU Tech 3213 原色，欧洲广播旧标准相关。"),
];

/// 传输特性逐项 tooltip(3FUI `.vb`:46-65)。
const TRANSFER_TOOLTIPS: &[(&str, &str)] = &[
    ("auto", "自动或沿用输入；当前生成命令时会视作不显式指定。"),
    ("bt709", "BT.709 SDR 传输特性，HD SDR 视频最常见。"),
    (
        "bt2020-10",
        "BT.2020 10-bit 传输特性，不等同于 HDR PQ/HLG；通常用于 BT.2020 SDR 或兼容流程。",
    ),
    (
        "bt2020-12",
        "BT.2020 12-bit 传输特性，不等同于 HDR PQ/HLG；用于 12-bit BT.2020 流程。",
    ),
    (
        "smpte2084",
        "SMPTE ST 2084 PQ，HDR10、HDR10+、Dolby Vision 基础层常用。通常搭配 bt2020、bt2020nc、tv 和 10-bit 像素格式。",
    ),
    ("bt470m", "BT.470M 传输特性，旧 NTSC 相关标准。"),
    ("bt470bg", "BT.470BG 传输特性，旧 PAL/SECAM 相关标准。"),
    (
        "log",
        "对数传输曲线，主要用于特殊中间流程或旧素材；普通成片很少直接使用。",
    ),
    (
        "log_sqrt",
        "平方根对数传输曲线，特殊或旧式流程使用，普通成片很少直接使用。",
    ),
    (
        "linear",
        "线性光传输。常作为色调映射或合成的中间状态，直接输出给普通播放器通常不合适。",
    ),
    (
        "bt1361e",
        "BT.1361 扩展色域传输特性，历史和兼容性用途为主。",
    ),
    (
        "iec61966-2-1",
        "sRGB 传输特性，常见于图片、网页、桌面图形和部分全范围 RGB 流程。",
    ),
    (
        "iec61966-2-4",
        "IEC 61966-2-4 / xvYCC 相关传输特性，普通视频输出较少使用。",
    ),
    (
        "smpte170m",
        "SMPTE 170M 传输特性，NTSC/BT.601 SD 视频常见。",
    ),
    (
        "smpte240m",
        "SMPTE 240M 传输特性，早期 HDTV 标准，现代内容较少使用。",
    ),
    (
        "gamma22",
        "固定 2.2 gamma，常见于显示和旧素材假设，但不是标准 HDR 曲线。",
    ),
    ("gamma28", "固定 2.8 gamma，常见于旧 PAL/SECAM 相关假设。"),
    (
        "arib-std-b67",
        "ARIB STD-B67 HLG，广播 HDR 常用。通常搭配 bt2020、bt2020nc、tv 和 10-bit 像素格式。",
    ),
];

/// 色彩范围逐项 tooltip(3FUI `.vb`:67-70)。
const RANGE_TOOLTIPS: &[(&str, &str)] = &[
    (
        "tv 有限 16~235",
        "有限范围，也称 TV/MPEG/studio range。大多数 SDR、HDR10、HLG 视频都使用此范围。",
    ),
    (
        "pc 全范围 0~255",
        "全范围，也称 PC/JPEG/full range。常见于 RGB、截图、部分相机或中间文件；误用会导致黑位和白位错误。",
    ),
];

/// 色调映射算法逐项 tooltip(3FUI `.vb`:72-85)。
const TONEMAP_TOOLTIPS: &[(&str, &str)] = &[
    (
        "auto",
        "由 libplacebo 根据内部启发式自动选择算法，适合不知道该选哪一个时使用。",
    ),
    (
        "clip",
        "不做真正的色调映射，只裁剪超出目标范围的亮度和颜色。速度快，但高光信息会直接丢失。",
    ),
    (
        "st2094-40",
        "SMPTE ST 2094-40 EETF，面向 HDR10+ 动态元数据的曲线。需要源信息准确才有意义。",
    ),
    (
        "st2094-10",
        "SMPTE ST 2094-10 EETF，会考虑平均亮度和最大最小亮度，适合有相关元数据的 HDR 内容。",
    ),
    (
        "bt.2390",
        "ITU-R BT.2390 推荐的高光 roll-off 曲线，常用于 HDR 映射到较低峰值显示或 SDR。",
    ),
    (
        "bt.2446a",
        "ITU-R BT.2446 方法 A，面向制作良好的 HDR 源，可用于正向和反向色调映射。",
    ),
    (
        "spline",
        "简单样条曲线，在 PQ 空间使用一个枢轴点压缩亮度；可用于正向和反向色调映射。",
    ),
    (
        "reinhard",
        "经典全局非线性色调映射，结果稳定但可能压低整体对比度。",
    ),
    (
        "mobius",
        "Reinhard 的改进形式，暗部附近保留线性段，默认设置在色彩准确性和高光保留之间较均衡。",
    ),
    (
        "hable",
        "电影感曲线，暗部和高光细节保留较好，但会明显改变平均亮度和观感。",
    ),
    (
        "gamma",
        "用幂函数拟合源和目标范围，细节保留较稳，但画面可能显得偏灰或不够鲜亮。",
    ),
    (
        "linear",
        "在 PQ 空间线性拉伸输入到输出范围，细节保留直接，但平均亮度变化可能很明显。",
    ),
];

/// 操作方式逐项 tooltip(3FUI `.vb`:87-91)。
const PROCESS_MODE_TOOLTIPS: &[(&str, &str)] = &[
    (
        "写入元数据并转换",
        "同时生成转换滤镜和输出流色彩元数据。标准转色彩空间时推荐此项，播放器更容易按目标标准识别。",
    ),
    (
        "仅写入元数据",
        "只写 -colorspace、-color_primaries、-color_trc、-color_range，不改变画面数值。适合修正缺失或错误标签。",
    ),
    (
        "仅转换",
        "只生成转换滤镜，不写输出流色彩元数据。适合后续参数或封装流程另行处理标签的情况。",
    ),
];

/// 调色滑条范围/默认值（Designer:394-429、:315-350、:236-271、:155-192）。
const BRIGHTNESS_MIN: f64 = -1.0;
const BRIGHTNESS_MAX: f64 = 1.0;
const BRIGHTNESS_DEFAULT: f64 = 0.0;
const CONTRAST_MIN: f64 = 0.0;
const CONTRAST_MAX: f64 = 2.0;
const CONTRAST_DEFAULT: f64 = 1.0;
const SATURATION_MIN: f64 = 0.0;
const SATURATION_MAX: f64 = 3.0;
const SATURATION_DEFAULT: f64 = 1.0;
const GAMMA_MIN: f64 = 0.1;
const GAMMA_MAX: f64 = 10.0;
const GAMMA_DEFAULT: f64 = 1.0;

/// 滑条刻度文字（Designer `TrackLabel*.Text`，按滑条从上到下排列）。
const BRIGHTNESS_TICKS: &[&str] = &["最亮", "原点", "最暗"];
const CONTRAST_TICKS: &[&str] = &["最高", "原点", "最低"];
const SATURATION_TICKS: &[&str] = &["最高", "原点", "最低"];
const GAMMA_TICKS: &[&str] = &["最亮", "原点", "最暗"];

/// 色彩参数可用性（按“选择滤镜”文本计算；只有非空滤镜才允许编辑色彩参数）。
///
/// 与上游的差异：上游在未选滤镜/zscale 时会**清空**受控值
/// 本实现只禁用、不清空，保证已保存/已加载的旧预设不丢数据；禁用原因用 tooltip 补充。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColorGate {
    /// 未选择滤镜：矩阵/色域/传输/范围/色调映射/操作方式全部禁用。
    NoFilter,
    /// zscale：色调映射禁用，其余启用。
    Zscale,
    /// 其他非空滤镜（libplacebo 等）：全部启用。
    Other,
}

impl ColorGate {
    /// 由“选择滤镜”文本判定可用性（`zscale` 大小写不敏感；空文本 = 未选择）。
    fn from_filter(filter: &str) -> Self {
        let filter = filter.trim();
        if filter.is_empty() {
            Self::NoFilter
        } else if filter.eq_ignore_ascii_case("zscale") {
            Self::Zscale
        } else {
            Self::Other
        }
    }

    /// 矩阵/色域/传输/范围/操作方式是否可编辑。
    fn color_params_enabled(self) -> bool {
        !matches!(self, Self::NoFilter)
    }

    /// 色调映射算法是否可编辑（只有 libplacebo 真正生效，zscale 下禁用）。
    fn tonemap_enabled(self) -> bool {
        matches!(self, Self::Other)
    }

    /// 页面上的常驻禁用原因提示（无禁用项时为 `None`）。
    fn hint(self) -> Option<&'static str> {
        match self {
            Self::NoFilter => Some(REASON_NO_FILTER),
            Self::Zscale => Some(REASON_ZSCALE_TONEMAP),
            Self::Other => None,
        }
    }

    /// 禁用控件的悬停原因提示。
    fn disabled_reason(self) -> Option<&'static str> {
        self.hint()
    }
}

/// 取某个候选项的逐项 tooltip（没有配置时返回 `None`）。
fn item_tooltip(tooltips: &[(&'static str, &'static str)], value: &str) -> Option<&'static str> {
    tooltips
        .iter()
        .find(|(item, _)| *item == value)
        .map(|(_, tooltip)| *tooltip)
}

/// 非可编辑下拉框：首项空字符串显示为空白行，未选择时显示水印；候选项支持逐项 tooltip。
fn item_combo(
    ui: &mut egui::Ui,
    id_salt: &'static str,
    value: &mut String,
    options: &[&str],
    tooltips: &[(&'static str, &'static str)],
    water: &str,
    width: f32,
) -> bool {
    let theme = crate::theme::current(ui.ctx());
    let mut changed = false;
    ui.push_id(id_salt, |ui| {
        ui.scope(|ui| {
            ui.spacing_mut().interact_size.y = theme.control_height;
            let width = width.min(ui.available_width()).max(120.0);
            let selected_text = if value.trim().is_empty() {
                egui::RichText::new(water).color(theme.text_weak)
            } else {
                egui::RichText::new(value.clone()).color(theme.text)
            };
            egui::ComboBox::from_id_salt("item-combo")
                .width(width)
                .selected_text(selected_text)
                .show_ui(ui, |ui| {
                    widgets::apply_popup_item_visuals(ui, &crate::theme::current(ui.ctx()));
                    ui.set_min_width(width);
                    for option in options {
                        if option.is_empty() {
                            // 3FUI 首项为空字符串：保留空白行（点击即清除选择）。
                            let clicked = ui
                                .add_sized(
                                    egui::vec2(ui.available_width().max(120.0), 20.0),
                                    egui::Button::selectable(value.is_empty(), ""),
                                )
                                .clicked();
                            if clicked && !value.is_empty() {
                                value.clear();
                                changed = true;
                            }
                        } else {
                            let text = (*option).to_owned();
                            let response = ui.selectable_value(value, text, *option);
                            let response = match item_tooltip(tooltips, option) {
                                Some(tooltip) => response.on_hover_text(tooltip),
                                None => response,
                            };
                            if response.changed() {
                                changed = true;
                            }
                        }
                    }
                });
        });
    });
    changed
}

/// 一行「下拉框 + 说明」（3FUI 的 `MCB_* + HCL_*` 横向布局）。
fn combo_row(
    ui: &mut egui::Ui,
    id_salt: &'static str,
    value: &mut String,
    options: &[&str],
    tooltips: &[(&'static str, &'static str)],
    water: &str,
    note: &str,
) -> bool {
    let theme = crate::theme::current(ui.ctx());
    let mut changed = false;
    let row_height = theme.row_height;
    // 3FUI 每个 `MCB_* + HCL_*` 是独立 42 高 ModernPanel 行。
    ui.allocate_ui_with_layout(
        egui::vec2(ui.available_width(), row_height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            changed = item_combo(
                ui,
                id_salt,
                value,
                options,
                tooltips,
                water,
                COLOR_COMBO_WIDTH,
            );
            ui.add_space(widgets::FORM_LABEL_GAP);
            widgets::wrapped_label(ui, note, theme.text_secondary, theme.font_small);
        },
    );
    changed
}

/// 按可用性渲染一行色彩下拉；禁用时附“不可用原因”提示（只禁用、不清空值）。
fn gated_combo_row(
    ui: &mut egui::Ui,
    enabled: bool,
    reason: Option<&'static str>,
    add_contents: impl FnOnce(&mut egui::Ui) -> bool,
) -> bool {
    let response = ui.add_enabled_ui(enabled, add_contents);
    if !enabled && let Some(reason) = reason {
        response.response.on_disabled_hover_text(reason);
    }
    response.inner
}

/// 最终输出像素格式候选：跟随当前视频编码器(3FUI Designer:1065)。
fn encoder_pixel_formats(encoder: &str) -> Vec<String> {
    let mut options = vec![String::new()];
    let encoder = encoder.trim();
    if encoder.is_empty() {
        return options;
    }
    let resolved = find_video_encoder(encoder);
    let data = match &resolved {
        ResolvedVideoEncoder::Builtin(data) => *data,
        ResolvedVideoEncoder::Custom(data) => data.as_ref(),
    };
    options.extend(data.pixel_formats.values.iter().cloned());
    options
}

/// 色彩管理页。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    widgets::page_scroll(ui, "param-color", |ui| {
        // ---- 像素格式（3FUI HCL_像素格式 + Panel2）----
        widgets::param_flat_card(ui, |ui| {
            let heading = widgets::inline_title_description(ui, "像素格式", NOTE_PIXEL_FORMAT);
            heading.on_hover_text(TOOLTIP_PIXEL_FORMAT);
            ui.add_space(2.0);
            let pixel_options = encoder_pixel_formats(&state.preset.video_encoder_codec);
            let preconvert_options: Vec<String> = PRECONVERT_PIXEL_FORMATS
                .iter()
                .map(|value| (*value).to_owned())
                .collect();
            // 3FUI Panel2 单行两列：`MCB_像素格式`(175) + `HCL_最终输出`(150) +
            // `MCB_像素格式预先转换`(175) + `HCL_预先转换`(Fill)。标签按 Designer 的
            // 150 宽占位，保证第二个下拉落在 x=325（与上游一致）。
            let row_height = theme.row_height;
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), row_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    if widgets::editable_combo(
                        ui,
                        "color-pixel-format",
                        &mut state.preset.color_pixel_format,
                        &pixel_options,
                        COLOR_COMBO_WIDTH,
                        WATER_PIXEL_FORMAT,
                    )
                    .changed()
                    {
                        state.preset_modified = true;
                    }
                    // `allocate_ui_with_layout` 只按内容收缩，这里用 `set_min_width`
                    // 强制占位 150，保证第二个下拉落在 3FUI 的 x=325。
                    ui.allocate_ui_with_layout(
                        egui::vec2(FINAL_OUTPUT_LABEL_WIDTH, row_height),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_min_width(FINAL_OUTPUT_LABEL_WIDTH);
                            ui.add_space(widgets::FORM_LABEL_GAP);
                            ui.label(LABEL_FINAL_OUTPUT)
                                .on_hover_text(TOOLTIP_FINAL_OUTPUT);
                        },
                    );
                    if widgets::editable_combo(
                        ui,
                        "color-pixel-format-preconvert",
                        &mut state.preset.color_pixel_format_preconvert,
                        &preconvert_options,
                        COLOR_COMBO_WIDTH,
                        WATER_PRECONVERT,
                    )
                    .changed()
                    {
                        state.preset_modified = true;
                    }
                    ui.add_space(8.0);
                    ui.label(LABEL_PRECONVERT).on_hover_text(TOOLTIP_PRECONVERT);
                },
            );
        });
        ui.add_space(10.0);

        // ---- 色彩空间（3FUI HCL_色彩空间 + Panel1/3/4/5/6/7/8）----
        widgets::param_flat_card(ui, |ui| {
            let heading = widgets::inline_title_description(ui, "色彩空间", NOTE_COLOR_SPACE);
            heading.on_hover_text(TOOLTIP_COLOR_SPACE);
            ui.add_space(2.0);

            let mut filter_row_changed = false;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.label(LABEL_COLOR_FILTER).on_hover_text(
                    "选择滤镜；zscale 使用 CPU 兼容性好，libplacebo 使用 GPU 速度更快",
                );
                ui.add_space(widgets::FORM_LABEL_GAP);
                filter_row_changed |= item_combo(
                    ui,
                    "color-filter-choice",
                    &mut state.preset.color_filter_choice,
                    COLOR_FILTER_OPTIONS,
                    COLOR_FILTER_TOOLTIPS,
                    WATER_COLOR_FILTER,
                    230.0,
                );
                ui.add_space(10.0);
                ui.label(LABEL_PROCESS_MODE)
                    .on_hover_text("对于标准的转换操作应该选择 写入元数据并转换");
                ui.add_space(widgets::FORM_LABEL_GAP);
                let gate_for_mode = ColorGate::from_filter(&state.preset.color_filter_choice);
                ui.add_enabled_ui(gate_for_mode.color_params_enabled(), |ui| {
                    filter_row_changed |= item_combo(
                        ui,
                        "color-process-mode",
                        &mut state.preset.color_process_mode,
                        PROCESS_MODES,
                        PROCESS_MODE_TOOLTIPS,
                        WATER_PROCESS_MODE,
                        230.0,
                    );
                });
            });
            if filter_row_changed {
                state.preset_modified = true;
            }

            // 色彩参数可用性 gating（只禁用、不清空已保存值；禁用原因常驻 + tooltip）。
            let gate = ColorGate::from_filter(&state.preset.color_filter_choice);
            let color_reason = gate.disabled_reason();
            if gated_combo_row(ui, gate.color_params_enabled(), color_reason, |ui| {
                combo_row(
                    ui,
                    "color-matrix",
                    &mut state.preset.color_matrix,
                    COLOR_MATRICES,
                    MATRIX_TOOLTIPS,
                    WATER_MATRIX,
                    "矩阵系数 / 颜色格式   决定了 亮度和色度 的分配方式",
                )
            }) {
                state.preset_modified = true;
            }
            if gated_combo_row(ui, gate.color_params_enabled(), color_reason, |ui| {
                combo_row(
                    ui,
                    "color-primaries",
                    &mut state.preset.color_primaries,
                    COLOR_PRIMARIES,
                    PRIMARIES_TOOLTIPS,
                    WATER_PRIMARIES,
                    "色域   指定采用哪一套色彩标准",
                )
            }) {
                state.preset_modified = true;
            }
            if gated_combo_row(ui, gate.color_params_enabled(), color_reason, |ui| {
                combo_row(
                    ui,
                    "color-transfer",
                    &mut state.preset.color_transfer,
                    COLOR_TRANSFERS,
                    TRANSFER_TOOLTIPS,
                    WATER_TRANSFER,
                    "传输特性   描述数值与实际光亮度之间的非线性关系",
                )
            }) {
                state.preset_modified = true;
            }
            if gated_combo_row(ui, gate.color_params_enabled(), color_reason, |ui| {
                combo_row(
                    ui,
                    "color-range",
                    &mut state.preset.color_range,
                    COLOR_RANGES,
                    RANGE_TOOLTIPS,
                    WATER_RANGE,
                    "色彩范围   实际上大多数视频是有限范围而不是完全范围",
                )
            }) {
                state.preset_modified = true;
            }
            if gated_combo_row(ui, gate.tonemap_enabled(), gate.disabled_reason(), |ui| {
                combo_row(
                    ui,
                    "color-tonemap",
                    &mut state.preset.color_tonemap_algorithm,
                    TONEMAP_ALGORITHMS,
                    TONEMAP_TOOLTIPS,
                    WATER_TONEMAP,
                    "色调映射算法   可选   仅限 libplacebo 使用",
                )
            }) {
                state.preset_modified = true;
            }
        });
        ui.add_space(10.0);

        // ---- 简易调色（3FUI HCL_简易调色 + Panel9）----
        widgets::param_flat_card(ui, |ui| {
            let heading = widgets::inline_title_description(ui, "简易调色", NOTE_COLOR_ADJUST);
            heading.on_hover_text(TOOLTIP_COLOR_GATE);
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = ADJUST_COLUMN_GAP;
                color_adjust_column(
                    ui,
                    theme,
                    "亮度",
                    &mut state.preset.color_adjust_brightness_enabled,
                    &mut state.preset.color_brightness,
                    BRIGHTNESS_MIN..=BRIGHTNESS_MAX,
                    BRIGHTNESS_DEFAULT,
                    BRIGHTNESS_TICKS,
                    widgets::SliderTone::IndianRed,
                );
                color_adjust_column(
                    ui,
                    theme,
                    "对比度",
                    &mut state.preset.color_adjust_contrast_enabled,
                    &mut state.preset.color_contrast,
                    CONTRAST_MIN..=CONTRAST_MAX,
                    CONTRAST_DEFAULT,
                    CONTRAST_TICKS,
                    widgets::SliderTone::OliveDrab,
                );
                color_adjust_column(
                    ui,
                    theme,
                    "饱和度",
                    &mut state.preset.color_adjust_saturation_enabled,
                    &mut state.preset.color_saturation,
                    SATURATION_MIN..=SATURATION_MAX,
                    SATURATION_DEFAULT,
                    SATURATION_TICKS,
                    widgets::SliderTone::CornflowerBlue,
                );
                color_adjust_column(
                    ui,
                    theme,
                    "伽马",
                    &mut state.preset.color_adjust_gamma_enabled,
                    &mut state.preset.color_gamma,
                    GAMMA_MIN..=GAMMA_MAX,
                    GAMMA_DEFAULT,
                    GAMMA_TICKS,
                    widgets::SliderTone::MediumPurple,
                );
            });
        });
    });
}

/// 一列「竖排滑条 + 刻度标签 + 数值 + 底部启用勾选」的调色参数。
///
/// 3FUI `Panel10-13`：`ExcellentTrackBar` Dock=Fill 在上、`ModernCheckBox` Dock=Bottom
/// 在滑条下方；四列各 150 宽、列间隔 5（Panel9 内容宽 615，802 内容宽下不换行）。
#[allow(clippy::too_many_arguments)]
fn color_adjust_column(
    ui: &mut egui::Ui,
    theme: Theme,
    label: &str,
    enabled: &mut bool,
    value_text: &mut String,
    range: std::ops::RangeInclusive<f64>,
    default: f64,
    ticks: &[&str],
    tone: widgets::SliderTone,
) {
    const BODY_HEIGHT: f32 = 150.0;
    const FOOTER_HEIGHT: f32 = 38.0;
    const SLIDER_HEIGHT: f32 = BODY_HEIGHT - 20.0;
    let body_fill = if theme.is_light() {
        theme.card_elevated
    } else {
        egui::Color32::from_rgb(39, 39, 39)
    };
    ui.allocate_ui_with_layout(
        egui::vec2(ADJUST_COLUMN_WIDTH, BODY_HEIGHT + FOOTER_HEIGHT),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut value = parse_f64(value_text, default).clamp(*range.start(), *range.end());
            egui::Frame::NONE
                .fill(body_fill)
                .corner_radius(egui::CornerRadius::same(6))
                .show(ui, |ui| {
                    ui.set_min_width(ADJUST_COLUMN_WIDTH);
                    ui.allocate_ui_with_layout(
                        egui::vec2(ADJUST_COLUMN_WIDTH, BODY_HEIGHT),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.add_space(10.0);
                            ui.horizontal_top(|ui| {
                                ui.spacing_mut().item_spacing.x = 0.0;
                                ui.add_space(6.0);
                                let options = widgets::ParamSliderOptions::vertical(
                                    tone,
                                    38.0,
                                    SLIDER_HEIGHT,
                                )
                                .with_decimals(2)
                                .with_step(0.01);
                                let response = widgets::param_slider(
                                    ui,
                                    ("color-adjust", label),
                                    &mut value,
                                    range.clone(),
                                    options,
                                );
                                if response.changed() {
                                    *value_text = format_number(value, 2);
                                }
                                ui.add_space(4.0);
                                tick_labels(ui, &theme, ticks, SLIDER_HEIGHT);
                            });
                        },
                    );
                });
            egui::Frame::NONE
                .fill(theme.list_surface)
                .corner_radius(egui::CornerRadius::same(6))
                .show(ui, |ui| {
                    ui.set_min_width(ADJUST_COLUMN_WIDTH);
                    ui.allocate_ui_with_layout(
                        egui::vec2(ADJUST_COLUMN_WIDTH, FOOTER_HEIGHT),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.add_space(10.0);
                            // 3FUI：启用勾选在滑条下方，勾选色跟随该列滑块的语义色。
                            super::tone_checkbox(ui, label, enabled, tone.color(&theme));
                        },
                    );
                });
            if *enabled && value_text.trim().is_empty() {
                *value_text = format_number(default, 2);
            }
        },
    );
}

/// 沿滑条高度均匀排布的刻度文字（对应 3FUI `ExcellentTrackBar.Labels`）。
fn tick_labels(ui: &mut egui::Ui, theme: &Theme, ticks: &[&str], height: f32) {
    let item_height = theme.font_small + 4.0;
    let gaps = (ticks.len().saturating_sub(1)).max(1) as f32;
    let gap = ((height - item_height * ticks.len() as f32) / gaps).max(1.0);
    ui.allocate_ui_with_layout(
        egui::vec2(88.0, height),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for (index, tick) in ticks.iter().enumerate() {
                if index > 0 {
                    ui.add_space(gap);
                }
                ui.label(
                    egui::RichText::new(*tick)
                        .size(theme.font_small)
                        .color(theme.text_secondary),
                );
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn assert_option_list(options: &[&str], expected: &[&str]) {
        assert_eq!(options, expected);
    }

    #[test]
    fn tonemap_options_match_3fui_designer_order() {
        assert_eq!(
            TONEMAP_ALGORITHMS,
            [
                "",
                "auto",
                "clip",
                "st2094-40",
                "st2094-10",
                "bt.2390",
                "bt.2446a",
                "spline",
                "reinhard",
                "mobius",
                "hable",
                "gamma",
                "linear",
            ]
        );
    }

    #[test]
    fn metadata_option_lists_match_3fui_designer() {
        // Designer:842-855 / :772-785 / :697-715 / :638-640。
        assert_option_list(
            COLOR_MATRICES,
            &[
                "",
                "auto",
                "bt709",
                "bt2020nc",
                "bt2020c",
                "rgb",
                "gbr",
                "bt470bg",
                "smpte170m",
                "smpte240m",
                "fcc",
                "ictcp",
                "ycgco",
                "xyz",
            ],
        );
        assert_option_list(
            COLOR_PRIMARIES,
            &[
                "",
                "auto",
                "bt709",
                "bt2020",
                "smpte428",
                "smpte431",
                "smpte432",
                "film",
                "bt470m",
                "bt470bg",
                "smpte170m",
                "smpte240m",
                "jedec-p22",
                "ebu3213",
            ],
        );
        assert_option_list(
            COLOR_TRANSFERS,
            &[
                "",
                "auto",
                "bt709",
                "bt2020-10",
                "bt2020-12",
                "smpte2084",
                "bt470m",
                "bt470bg",
                "log",
                "log_sqrt",
                "linear",
                "bt1361e",
                "iec61966-2-1",
                "iec61966-2-4",
                "smpte170m",
                "smpte240m",
                "gamma22",
                "gamma28",
                "arib-std-b67",
            ],
        );
        // 3FUI 保存的是下拉显示文本（含范围说明），命令生成时由 core 归一化为 tv/pc。
        assert_option_list(COLOR_RANGES, &["", "tv 有限 16~235", "pc 全范围 0~255"]);
    }

    #[test]
    fn other_option_lists_match_3fui_designer() {
        assert_option_list(
            PRECONVERT_PIXEL_FORMATS,
            &[
                "",
                "yuv420p",
                "yuv420p10le",
                "yuv422p",
                "yuv422p10le",
                "yuv444p",
                "yuv444p10le",
                "p010le",
            ],
        );
        assert_option_list(COLOR_FILTER_OPTIONS, &["", "zscale", "libplacebo"]);
        assert_option_list(
            PROCESS_MODES,
            &["", "写入元数据并转换", "仅写入元数据", "仅转换"],
        );
    }

    #[test]
    fn every_option_has_3fui_item_tooltip() {
        for (options, tooltips) in [
            (COLOR_FILTER_OPTIONS, COLOR_FILTER_TOOLTIPS),
            (COLOR_MATRICES, MATRIX_TOOLTIPS),
            (COLOR_PRIMARIES, PRIMARIES_TOOLTIPS),
            (COLOR_TRANSFERS, TRANSFER_TOOLTIPS),
            (COLOR_RANGES, RANGE_TOOLTIPS),
            (TONEMAP_ALGORITHMS, TONEMAP_TOOLTIPS),
            (PROCESS_MODES, PROCESS_MODE_TOOLTIPS),
        ] {
            let non_empty = options.iter().filter(|option| !option.is_empty()).count();
            assert_eq!(
                tooltips.len(),
                non_empty,
                "逐项 tooltip 数量应与非空候选项一致"
            );
            for option in options.iter().filter(|option| !option.is_empty()) {
                let tooltip = item_tooltip(tooltips, option);
                assert!(
                    tooltip.is_some_and(|text| !text.is_empty()),
                    "候选项 {option} 缺少逐项 tooltip"
                );
            }
            let mut keys: Vec<&str> = tooltips.iter().map(|(key, _)| *key).collect();
            keys.sort_unstable();
            keys.dedup();
            assert_eq!(keys.len(), tooltips.len(), "逐项 tooltip 键不应重复");
        }
        assert_eq!(
            TONEMAP_TOOLTIPS.len(),
            TONEMAP_ALGORITHMS.len() - 1,
            "色调映射逐项 tooltip 数量应与非空候选项一致"
        );
    }

    #[test]
    fn group_texts_and_watermarks_match_3fui_designer() {
        assert_eq!(
            NOTE_PIXEL_FORMAT,
            "指定像素如何存储，下拉选项跟随选择的具体编码器"
        );
        assert_eq!(
            NOTE_COLOR_SPACE,
            "在此处转换色彩空间，如果不转换色彩就不要设置"
        );
        assert_eq!(NOTE_COLOR_ADJUST, "高级调色去用达芬奇，勾选才会使用");
        assert_eq!(LABEL_FINAL_OUTPUT, "最终输出");
        assert_eq!(LABEL_PRECONVERT, "预先转换");
        assert_eq!(WATER_PIXEL_FORMAT, "-pix_fmt");
        assert_eq!(WATER_PRECONVERT, "format");
        assert_eq!(WATER_COLOR_FILTER, "选择滤镜");
        assert_eq!(WATER_MATRIX, "colorspace");
        assert_eq!(WATER_PRIMARIES, "color_primaries");
        assert_eq!(WATER_TRANSFER, "color_trc");
        assert_eq!(WATER_RANGE, "color_range");
        assert_eq!(WATER_TONEMAP, "tonemapping");
        assert_eq!(WATER_PROCESS_MODE, "选择操作方式");
    }

    #[test]
    fn adjust_ranges_ticks_and_markers_match_3fui_designer() {
        assert_eq!(
            (
                BRIGHTNESS_MIN,
                BRIGHTNESS_MAX,
                BRIGHTNESS_DEFAULT,
                BRIGHTNESS_TICKS,
            ),
            (-1.0, 1.0, 0.0, &["最亮", "原点", "最暗"][..])
        );
        assert_eq!(
            (CONTRAST_MIN, CONTRAST_MAX, CONTRAST_DEFAULT, CONTRAST_TICKS,),
            (0.0, 2.0, 1.0, &["最高", "原点", "最低"][..])
        );
        assert_eq!(
            (
                SATURATION_MIN,
                SATURATION_MAX,
                SATURATION_DEFAULT,
                SATURATION_TICKS,
            ),
            (0.0, 3.0, 1.0, &["最高", "原点", "最低"][..])
        );
        assert_eq!(
            (GAMMA_MIN, GAMMA_MAX, GAMMA_DEFAULT, GAMMA_TICKS),
            (0.1, 10.0, 1.0, &["最亮", "原点", "最暗"][..])
        );
    }

    #[test]
    fn encoder_pixel_formats_follow_selected_encoder() {
        assert_eq!(encoder_pixel_formats(""), vec![String::new()]);
        let data = ffmpegfreeui_rs_core::encoder::video_encoders()
            .iter()
            .find(|data| !data.pixel_formats.values.is_empty())
            .expect("视频编码器数据库应至少有一个带像素格式候选的编码器");
        let mut expected = vec![String::new()];
        expected.extend(data.pixel_formats.values.iter().cloned());
        assert_eq!(encoder_pixel_formats(&data.name), expected);
        // 未知/自定义编码器没有候选表，只保留空项（仍可手输）。
        assert_eq!(
            encoder_pixel_formats("definitely-not-a-builtin-encoder"),
            vec![String::new()]
        );
    }

    /// 可用性规则与上游一致（未选滤镜全禁用；zscale 仅色调映射禁用；libplacebo 全启用）。
    #[test]
    fn color_gate_matches_upstream_availability_rules() {
        assert_eq!(ColorGate::from_filter(""), ColorGate::NoFilter);
        assert!(!ColorGate::NoFilter.color_params_enabled());
        assert!(!ColorGate::NoFilter.tonemap_enabled());
        assert_eq!(ColorGate::NoFilter.hint(), Some(REASON_NO_FILTER));

        assert_eq!(ColorGate::from_filter("  zscale "), ColorGate::Zscale);
        assert_eq!(ColorGate::from_filter("ZSCALE"), ColorGate::Zscale);
        assert!(ColorGate::Zscale.color_params_enabled());
        assert!(!ColorGate::Zscale.tonemap_enabled());
        assert_eq!(ColorGate::Zscale.hint(), Some(REASON_ZSCALE_TONEMAP));

        assert_eq!(ColorGate::from_filter("libplacebo"), ColorGate::Other);
        assert!(ColorGate::Other.color_params_enabled());
        assert!(ColorGate::Other.tonemap_enabled());
        assert_eq!(ColorGate::Other.hint(), None);
        assert_eq!(ColorGate::Other.disabled_reason(), None);
    }

    /// gating 只禁用控件，不清空已保存/已加载的值（含 zscale 下的色调映射）。
    #[test]
    fn renders_color_page_preserves_values_when_gated() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-color-gate-test")),
            Settings::default(),
        );
        state.preset.color_filter_choice.clear();
        state.preset.color_matrix = "bt709".to_owned();
        state.preset.color_primaries = "bt2020".to_owned();
        state.preset.color_transfer = "smpte2084".to_owned();
        state.preset.color_range = "tv 有限 16~235".to_owned();
        state.preset.color_tonemap_algorithm = "bt.2390".to_owned();
        state.preset.color_process_mode = "写入元数据并转换".to_owned();

        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let raw = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1000.0),
            )),
            ..egui::RawInput::default()
        };
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw(), |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            output.textures_delta.clear();
        }
        assert_eq!(state.preset.color_matrix, "bt709");
        assert_eq!(state.preset.color_primaries, "bt2020");
        assert_eq!(state.preset.color_transfer, "smpte2084");
        assert_eq!(state.preset.color_range, "tv 有限 16~235");
        assert_eq!(state.preset.color_tonemap_algorithm, "bt.2390");
        assert_eq!(state.preset.color_process_mode, "写入元数据并转换");

        // zscale：色调映射控件禁用，但已保存值保留。
        state.preset.color_filter_choice = "zscale".to_owned();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw(), |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            output.textures_delta.clear();
        }
        assert_eq!(state.preset.color_tonemap_algorithm, "bt.2390");
        assert_eq!(state.preset.color_matrix, "bt709");
    }

    #[test]
    fn renders_color_page_without_panic() {
        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-color-ui-test")),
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

    /// 收集一帧中所有文本形状的文本（结构断言用）。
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
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    /// `选择滤镜` / `操作方式` 两行有常驻行标签（不靠水印），水印保持不变。
    #[test]
    fn color_filter_and_process_mode_have_persistent_labels() {
        assert_eq!(LABEL_COLOR_FILTER, "色彩滤镜");
        assert_eq!(LABEL_PROCESS_MODE, "操作方式");
        // 水印保持不变（仍作为空值输入提示）。
        assert_eq!(WATER_COLOR_FILTER, "选择滤镜");
        assert_eq!(WATER_PROCESS_MODE, "选择操作方式");

        let mut state = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-color-labels-test")),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1000.0),
            )),
            ..egui::RawInput::default()
        };
        let mut texts = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        for label in [LABEL_COLOR_FILTER, LABEL_PROCESS_MODE] {
            assert!(
                texts.iter().any(|text| text == label),
                "色彩页缺少常驻行标签「{label}」：{texts:#?}"
            );
        }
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
        let mut rects = Vec::new();
        for shape in &output.shapes {
            walk(&shape.shape, &mut rects);
        }
        rects
    }

    /// 在给定内容宽度下渲染色彩页，返回最后一帧的文本几何。
    fn render_color_texts(content_width: f32) -> Vec<(String, egui::Rect)> {
        let mut state = AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join(format!("ffmpegfreeui-rs-color-layout-{content_width}")),
            ),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(content_width, 1400.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(content_width, 1400.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            texts = collect_text_rects(&output);
            output.textures_delta.clear();
        }
        texts
    }

    /// 渲染色彩页并在最后一帧收集文本矩形与 layout_probe 控件记录。
    fn render_color_geometry(
        content_width: f32,
    ) -> (
        Vec<(String, egui::Rect)>,
        Vec<crate::layout_probe::ControlRecord>,
    ) {
        let _probe = crate::layout_probe::enable();
        let mut state = AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join(format!("ffmpegfreeui-rs-color-inset-{content_width}")),
            ),
            Settings::default(),
        );
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        let mut texts = Vec::new();
        let mut records = Vec::new();
        for _ in 0..2 {
            crate::layout_probe::reset();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(content_width, 1400.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(content_width, 1400.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(&mut state, ui, &cmd_tx),
                );
            });
            texts = collect_text_rects(&output);
            records = crate::layout_probe::take();
            output.textures_delta.clear();
        }
        (texts, records)
    }

    fn find_rect(texts: &[(String, egui::Rect)], needle: &str) -> egui::Rect {
        texts
            .iter()
            .find(|(text, _)| text == needle)
            .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
            .1
    }

    /// 3FUI Panel2 单行：像素格式下拉(175) + 最终输出标签(150) + 预先转换下拉(175)
    /// + 预先转换标签；两列同一行、x 顺序与 Designer 一致。
    #[test]
    fn pixel_format_row_follows_3fui_two_column_layout() {
        let texts = render_color_texts(734.0);
        let pixel = find_rect(&texts, WATER_PIXEL_FORMAT);
        let preconvert = find_rect(&texts, WATER_PRECONVERT);
        assert!(
            (pixel.center().y - preconvert.center().y).abs() <= 2.0,
            "像素格式两列应在同一行：{pixel:?} vs {preconvert:?}"
        );
        // 第二个下拉位于 175 + 150 = 325（标签占位 150），与 3FUI 坐标一致。
        // 像素格式下拉的响应矩形含 2px 边框，故文本起点偏移 = 175 + 150 + 2。
        let offset = preconvert.left() - pixel.left();
        assert!(
            (offset - (COLOR_COMBO_WIDTH + FINAL_OUTPUT_LABEL_WIDTH + 2.0)).abs() <= 3.0,
            "预先转换下拉应位于像素格式下拉 + 325px（实际偏移 {offset}）"
        );
        assert!(preconvert.right() <= 734.0 + 0.5, "预先转换下拉被裁切");
        assert_eq!(COLOR_COMBO_WIDTH, 175.0);
        assert_eq!(FINAL_OUTPUT_LABEL_WIDTH, 150.0);
    }

    /// “最终输出”标签与前一可编辑下拉外框至少留 FORM_LABEL_GAP，且保持 150px 标签单元、
    /// 第二个下拉的原列偏移不变。
    #[test]
    fn pixel_format_final_output_label_keeps_form_label_gap_and_alignment() {
        let (texts, records) = render_color_geometry(734.0);
        let find_combo = |needle: &str| -> &crate::layout_probe::ControlRecord {
            records
                .iter()
                .find(|record| {
                    record.kind == crate::layout_probe::KIND_EDITABLE_COMBO
                        && record.label.contains(needle)
                })
                .unwrap_or_else(|| panic!("缺少可编辑下拉 {needle}：{records:#?}"))
        };
        let first = find_combo("id=\"color-pixel-format\"");
        let second = find_combo("id=\"color-pixel-format-preconvert\"");
        let label = find_rect(&texts, LABEL_FINAL_OUTPUT);
        let gap = label.left() - first.rect.right();
        assert!(
            gap >= widgets::FORM_LABEL_GAP - 0.5,
            "“最终输出”标签距前一可编辑下拉外框仅 {gap}px，应至少 {}px（标签 {:?}，下拉 {:?}）",
            widgets::FORM_LABEL_GAP,
            label,
            first.rect
        );
        let column_offset = second.rect.left() - first.rect.left();
        // 3FUI 第二列起点期望精确 325px（175 下拉 + 150 标签占位）；
        // 当前 editable_combo 外框紧贴控件宽度，不再额外加 2px 文本内缩。
        let expected = COLOR_COMBO_WIDTH + FINAL_OUTPUT_LABEL_WIDTH;
        assert!(
            (column_offset - expected).abs() <= 1.5,
            "第二个像素格式下拉应保持原列偏移 {expected}px，实际 {column_offset}px"
        );
    }

    /// 色彩空间 7 行顺序与 3FUI Designer 的 y 坐标一致（标签与下拉同行）。
    #[test]
    fn color_space_rows_keep_designer_top_down_order() {
        let texts = render_color_texts(734.0);
        let rows = [
            WATER_COLOR_FILTER,
            WATER_MATRIX,
            WATER_PRIMARIES,
            WATER_TRANSFER,
            WATER_RANGE,
            WATER_TONEMAP,
        ];
        let rects: Vec<egui::Rect> = rows.iter().map(|water| find_rect(&texts, water)).collect();
        for pair in rects.windows(2) {
            assert!(
                pair[1].center().y > pair[0].center().y + 4.0,
                "色彩空间行顺序错误：{pair:?}"
            );
        }
        // 矩阵/色域/传输/范围/色调映射 5 行共享同一列结构（下拉都在行首）。
        for pair in rects[1..6].windows(2) {
            assert!(
                (pair[1].left() - pair[0].left()).abs() <= 1.5,
                "色彩空间下拉列起点应一致：{pair:?}"
            );
        }
        // 3FUI 首行：选择滤镜与操作方式两个下拉同排，操作方式在右侧。
        let process = find_rect(&texts, WATER_PROCESS_MODE);
        assert!(
            (process.center().y - rects[0].center().y).abs() <= 2.0,
            "选择滤镜与操作方式应在同一行：{:?} / {process:?}",
            rects[0]
        );
        assert!(
            process.left() > rects[0].right() + 8.0,
            "操作方式应在选择滤镜右侧：{:?} / {process:?}",
            rects[0]
        );
        assert!(
            find_rect(&texts, LABEL_COLOR_FILTER).left() < rects[0].left(),
            "选择滤镜常驻标签应位于下拉左侧"
        );
        assert!(
            find_rect(&texts, LABEL_PROCESS_MODE).left() < process.left(),
            "操作方式常驻标签应位于下拉左侧"
        );
    }

    /// 简易调色四列：150 宽、间隔 5，同一行且顺序 亮度→对比度→饱和度→伽马。
    #[test]
    fn adjust_columns_follow_3fui_four_column_row() {
        let texts = render_color_texts(734.0);
        let labels = ["亮度", "对比度", "饱和度", "伽马"];
        let rects: Vec<egui::Rect> = labels
            .iter()
            .map(|label| find_rect(&texts, label))
            .collect();
        for pair in rects.windows(2) {
            assert!(
                (pair[1].center().y - pair[0].center().y).abs() <= 2.0,
                "四列调色应同行：{pair:?}"
            );
            assert!(pair[1].left() > pair[0].left(), "列顺序错误：{pair:?}");
        }
        assert!(
            rects.last().expect("四列").right() <= 734.0 + 0.5,
            "最小窗口下伽马列被裁切"
        );
        assert_eq!(ADJUST_COLUMN_WIDTH, 150.0);
        assert_eq!(ADJUST_COLUMN_GAP, 5.0);
    }
}
