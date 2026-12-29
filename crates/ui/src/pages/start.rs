//! 起始页面：跨平台重实现项目的顶栏 + 三栏（文档与资源 / 版本与数据 / 最近更新）。
//!
//! 顶栏保留应用图标、产品名、副标题、版本管理提示与「清理内存」；
//! 不展示全局 ffmpeg 就绪状态/单一版本/路径（FFmpeg 版本与功能分配由「设置 → FFmpeg 版本管理」
//! 按功能配置与展示）。
//! 三栏只包含本项目的通用内容：
//! - 左：FFmpeg 官方文档、FFmpeg 滤镜文档、egui 项目主页（第三方通用链接）；
//! - 中：产品/版本（含 FFmpeg 版本管理入口提示）、数据目录；
//! - 右：最近更新（只显示最近一次更新，历史版本保留在常量里便于追溯）。

use std::sync::mpsc::Sender;

use eframe::egui;

use crate::events::{ConfirmAction, ConfirmDialog, UiCommand};
use crate::state::AppState;
use crate::theme;
use crate::widgets;

const FFMPEG_DOCS_URL: &str = "https://ffmpeg.org/documentation.html";
const FFMPEG_FILTERS_URL: &str = "https://ffmpeg.org/ffmpeg-filters.html";
const EGUI_PROJECT_URL: &str = "https://www.egui.rs/";

/// 本项目变更日志（仅本项目版本记录），按从新到旧排列。
///
/// 主界面只渲染首条（最近一次更新），完整历史保留在这里，方便后续追加与追溯。
const CHANGELOG: &[(&str, &str)] = &[
    (
        "v0.11.3",
        "浏览器 WebUI 比特率可视化显示逐文件分析结果；取消分析后尽快回到终态、停止当前文件并保留已完成结果，结果过大时按页读取、超过上限时明确报错；\
         质量评测页配置与逐帧结果在 Web 端保存到服务端数据目录，刷新或重启后可恢复；编码队列运行指标按服务端实时进度显示，阶段进度可真实归零、已用时间不回退；\
         质量评测页布局与参数对齐：2SE 上限独立行、片头/片尾时间戳，VMAF 行移除重复的掐头去尾选项，质量页配置/结果格式升为 v4（旧版自动迁移）；\
         多候选评测共享参考解码并按内存/显存预算分批运行，抽样与上游对齐（显式随机种子结果可能变化）；\
         FFmpeg 目录未识别到组件时提示 chmod +x；不再兼容旧版服务端响应；更新 compose 镜像与文档。",
    ),
    (
        "v0.11.2",
        "浏览器 WebUI 移除调试播放器，FFmpeg 功能表调整为 7 项；准备页加入编码队列后可自动开始；\
         修复编码队列运行指标闪断与比特率图表轴标签重叠；WebUI 移除失败输出「删除到回收站」选项；\
         FFmpeg 权限不足时提示 chmod +x，并修正 FFmpeg 版本管理版本表的行内对齐；\
         性能监控支持在核心格上选择 CPU 核心，并与设置中的处理器亲和性统一；\
         质量评测升级为共享解码、默认自适应抽样（SSIM/VMAF/XPSNR 抽样；PSNR 默认关闭，可手动开启/全量；可关闭回全量）、±2SE 统计、长片去极值/共同区间/掐头去尾（可选）、\
         结果时间轴与更高精度显示；更新 compose（默认发布镜像版，源码构建使用 compose.build.yaml）与文档结构。",
    ),
    (
        "v0.11.1",
        "新增浏览器 WebUI 与容器镜像：浏览器中可使用与桌面版相同的界面，覆盖队列、准备文件、预设、参数面板与预览、六工具、监控、基准、播放器、探针原始输出、设置与关于；\
         支持单用户密码登录、会话与 CSRF/Origin 防护，文件仅限媒体根内浏览/下载；\
         VMAF「检查其他 VMAF 模型」由服务端 FFmpeg 执行；\
         容器镜像不包含 FFmpeg，需挂载宿主 FFmpeg 与数据/媒体目录；\
         桌面版数据格式保持不变，无需迁移；修复共享按钮纵向布局文字对齐。",
    ),
    (
        "v0.11.0",
        "本版为破坏性更新：升级前请完成或清空队列并备份队列、设置与预设。\
         队列改用新格式，不读旧队列；移除工作目录、手动 FFmpeg 路径与旧命令行路径覆盖，\
         改在「设置 → FFmpeg 版本管理」按功能配置；\
         时间输入改为秒/mm:ss/hh:mm:ss，旧预设请核对。\
         另有队列自恢复、分段编码、错误诊断与 UI 缩放/滚轮改进；\
         统一了界面内容与滚动条之间的间距。",
    ),
    (
        "v0.10.10",
        "编码队列任务底行在默认或关闭「进度日志保留」时仍显示完整原始 FFmpeg 进度，\
         后续 handler_name 等普通输出不再覆盖；\
         队列工具栏任务管理菜单与右侧 7 个按钮增加一致的悬停/按下反馈；\
         共享表格点击选中项高亮框与表边缘之间的窄空白也会取消选中；\
         其余内容与上一版本相同。",
    ),
    (
        "v0.10.9",
        "修复 Linux 等 Unix 系统上本地时间被按 UTC 显示的问题：输出文件名中的时间戳、\
         质量评测导出时间、队列日志挂钟时间与任务名中的时间等，现按系统本地时区（含夏令时）生成；\
         本版为本地时区修复补丁，其余内容与上一版本相同。",
    ),
    (
        "v0.10.8",
        "Windows 主程序文件属性嵌入标准版本信息，版本随应用自动更新；\
         质量评测对齐标题说明与 SubSample/Pooling 等控件，优化选中行和首列留白，\
         结果保存升级并兼容旧配置，保留成绩、错误、逐帧数据与模型说明；\
         运行中可打开图表窗口，PSNR/SSIM/XPSNR 逐帧实时显示，VMAF 在完成后立即入图并明确提示；\
         修复 VMAF 模型和运行库扫描遗漏、补齐同档回退，支持识别 Scoop 启动器指向的真实 FFmpeg；\
         Windows 导出时间与文件名使用系统时区和夏令时；编码队列在运行中和已暂停任务的卡片下方整行显示完整原始 FFmpeg 进度，\
         普通日志不覆盖，窄窗尾部省略并可悬停查看全文；共享表格仅在表体空白左键清选，\
         保留框选、多选与排序并提高选中行可辨度；输出目录下拉限制在安全范围，\
         长值截断并可悬停查看；准备页 Wayland 提示两列基线对齐。",
    ),
    (
        "v0.10.7",
        "编码队列及准备文件、元数据、附件、滤镜排序、合并、混流、质量评测、比特率等表格的\
         鼠标拖动表头列宽在重启后保留，松开时保存，布局损坏时保留原文件并在本次会话回退；\
         输出设置后缀下拉悬停高亮增加文字左内边距，应用通知首条与标题栏留出 8px 间距，\
         低高度下不重叠、不越界；输出设置、视频编码器与合并页右侧留白统一为 32px，\
         视频编码器、输出、色彩等页的彩色前缀与控件内嵌对齐；\
         准备页 Wayland 提示、画面帧/质量/流控制标题说明对齐，流控制说明清理多余空格；\
         参数面板加入命名色高光与深浅主题可读的彩色文字，自定义参数说明和章节教程支持\
         Markdown 行内代码、围栏代码块、粗体与表格，输出和自写参数警告使用醒目颜色；\
         参数总览标题与复制按钮移出背景壳，仅文本区保留圆角灰面，行号槽贴左固定整高、\
         随外轮廓圆角裁切，正文与续行统一约 20px 行距；鼠标点击不再显示蓝色辅助框，\
         保留键盘导航环、文本选区、拖拽线与裁切选区；\
         质量页内容与滚动条约 16px 间距，预设管理三栏等宽等高、含外层共 36px 右侧留白，\
         窄窗自动纵排；同步更新 serde 依赖锁文件。",
    ),
    (
        "v0.10.6",
        "项目升级到 Rust 2024，继续提供跨平台、简体中文的 FFmpeg 图形界面；\
         编码队列与准备文件页改进点击选择和列宽拖动：仅从表头内部列边界调整相邻列宽，\
         不再显示拖动辅助线；末列贴齐内容右缘并预留滚动条，不再出现空白尾列；\
         统一灰圆角控件、导航、复选框、开关、滑块、页内 Tab 与列表外观；\
         参数面板改善高级质量参数换行、音频/画面帧首屏、预设管理三栏与 JSON 路径折叠；\
         集成工具六页统一表格、语义按钮与空态，保留合并的可选一致性校验与路径编辑。",
    ),
    (
        "v0.10.5",
        "软件改为便携式文件管理：运行时的临时文件、缓存、日志等全部放在软件目录的 data 下，\
         不再写系统 TEMP 或用户目录，并清理旧版本留在系统临时目录的残留；\
         编码队列支持直接拖入文件开始任务，管理员运行时也可拖放添加文件；\
         队列表头拖动参考线与列分隔线对齐，最左、最右边界不可拖动；\
         窗口大小与位置、任务队列列宽在退出后保留；准备文件页继续对齐原版界面。",
    ),
    (
        "v0.10.4",
        "任务队列与准备文件页对齐原版界面布局：表头连续底色与列分隔线、列宽可左右拖动、\
         单元格内容留出内边距；任务队列支持在空白处拖动框选多个任务、选中行整行高亮；\
         准备文件页工具条与表头重排，并新增按后缀名升序/降序排序；\
         表单提示文字与输入框、复选框之间的间距统一为 8px；\
         修复任务暂停时「剩余/已用」列不显示剩余时间的问题。",
    ),
    (
        "v0.10.3",
        "Windows 失败输出进回收站的成功判定更严格：必须在回收站中查到该文件的 $I 元数据证据\
         （原路径，或文件名、大小与删除时间匹配）才记为成功；仅整卷回收站条目数/字节数增量\
         不再算成功，避免并发的其它删除造成误报；\
         读取令牌用户与完整性 SID 时增加缓冲区边界校验，损坏或截断的数据只会显示「未知」，\
         不会越界读取；回收站清理线程异常退出（panic）与真正超时在诊断信息中分开记录，\
         不再把线程崩溃写成超时。回收站相关的 Windows 运行时行为待 Windows 实机复核。",
    ),
    (
        "v0.10.2",
        "公开仓集成工具页源码补齐（合并/混流/抽流/质量评测/比特率/Whisper 六页维护到最新实现）并清理内部引用；\
         Windows 稳定性修复：队列暂停/恢复挂起整棵进程树失败时会写任务日志与标准错误，不再静默；\
         处理器亲和回读不到掩码或掩码不一致时如实报错，不再显示成功；\
         非法的 --ffmpeg/--ffprobe/--ffplay 路径会在交互终端提示错误，不再静默失败；\
         以上 Windows 运行时改动待 Windows 实机复核。",
    ),
    (
        "v0.10.1",
        "Windows 实机验证修复：队列暂停改为按线程挂起整棵进程树（修复 Windows 暂停不冻结）；\
         处理器亲和性改为 Job 级亲和 + 逐进程兜底并回读实际掩码；失败输出删除到回收站前校验条目，\
         回收站不可用时如实回退永久删除；Job 分配失败补树终止兜底；资源管理器定位会选中目标文件；\
         启动预设未指定输出容器时按默认 .mp4 自动命名；修复 --self-test 目录归属守卫、\
         Windows clippy 平台门控与后端日志/帮助文案。",
    ),
    (
        "v0.10.0",
        "媒体流选择器支持多选：单击/Ctrl/Shift 范围、拖动框选与 Ctrl+A 全选，列表内 Tab 切换选中行勾选\
         （与原版列表语义一致）、Shift+Tab 离开列表；全应用键盘无障碍：焦点环、列表/表格方向键与\
         Home/End/PageUp/PageDown、Enter/Space 主操作、Shift+F10 菜单、拖拽排序可用 Alt+↑/↓ 替代；\
         参数面板 15 页、13 个滤镜弹窗与设置/工具页完成逐控件顺序/宽度对齐；画面区域支持真实视频/\
         图片预览、鼠标框选与预览时间戳/裁剪比例/居中；质量值输入框支持鼠标滚轮 ±1 微调；\
         --ffmpeg/--ffprobe/--ffplay 仅对本次运行生效并优先于设置；帧服务器生成的 avs/vpy 脚本随\
         任务结束/失败/停止清理（退出并保留运行中任务时保留）；Windows 单实例默认端口按用户身份派生、\
         同机多用户互不干扰（Windows/macOS 运行时未实机验证）。",
    ),
    (
        "v0.9.1",
        "修复调试播放器页面横向未填满、右侧留白的问题：工具行与视频区改为随窗口宽度自适应。",
    ),
    (
        "v0.9.0",
        "调试播放器改为窗口内嵌画面：视频在页面内播放、音频由后台 ffplay 输出，支持进度拖动与点击跳转，离开页面或退出自动停止；任务日志新增「导出日志」\
         （按当前任务与显示模式写入 UTF-8 文件）；媒体流选择器支持键盘导航与勾选\
         （↑↓/Home/End/PageUp/PageDown、空格/Enter、+/-、Delete、Esc，Tab 在列表与按钮间移动，\
         当前行高亮并自动滚动）；「有任务时系统保持状态」设置真正生效，编码期间按选择阻止系统\
         休眠或显示器关闭，任务结束自动释放（工具不可用时降级并提示一次）；Windows 支持单实例\
         转发，断开态任务恢复时校验进程身份，退出后后台任务也可恢复（Windows 运行时行为尚未\
         实机验证，见功能矩阵）；另修复保存设置擅自清空 FFmpeg 路径、「恢复自动探测」误清工作\
         目录、部分容器默认映射与解码参数判空偏差、fullscreen/-test 启动参数等问题。",
    ),
    (
        "v0.8.0",
        "品牌统一为 ffmpegfreeui-rs：窗口、关于页、版本输出、日志前缀、可执行文件名与发布资产\
         全部使用新名称；README 重写为面向用户与贡献者的简洁说明。",
    ),
    (
        "v0.7.2",
        "修复「查看任务参数」窗口双栏重复间距把固定 742 宽窗口撑宽、标题栏右侧露出一条\
         窗口底色的问题；移除多余的列间距并新增窗口宽度回归断言，标题栏恢复完整覆盖。",
    ),
    (
        "v0.7.1",
        "任务日志窗口新增「选择文本」与默认虚拟化视图：默认只渲染可见行、长行横向滚动；\
         选择模式可跨行选择并按 Ctrl+C 复制（超大日志首次进入有一次性的整块布局成本）；\
         任务日志、查看参数、滤镜弹窗、教程、质量评测图表等二级窗口统一圆角/阴影与\
         淡入滑入入场动效；新增布局越界自动回归探针，提前拦截窄窗下控件被挤出；\
         修复选择模式日志追加时选区失效与整块重排；依赖升级 serde_json 1.0.157、regex 1.13.2。",
    ),
    (
        "v0.7.0",
        "对齐上游 6.6.8 行为与界面：新增视频编码器基准测试（testsrc2 合成源、10 秒窗口、\
         FPS 八档评价、CPU/RAM/GPU 资源采样，Windows 用逐进程 PDH 统计 GPU）；预设管理拆分\
         「保存新预设/覆盖当前」（重名自动避让、绝不覆盖），默认来源改为用户自定义，用户预设\
         支持拖拽排序；音频比特率与质量参数互斥（加载预设不静默清值）；色彩参数按滤镜可用性\
         禁用并说明原因（不清空已保存值）；GIF 新增 -loop 图片质量参数、libaom 描述更新；\
         质量/音频/输出/画面帧页增加常驻标签与中性 tooltip；媒体信息页改为单滚动区域。",
    ),
    (
        "v0.6.12",
        "修复设置页运行中修改 ffmpeg 路径后任务仍启动旧二进制（界面/日志显示新路径）；\
         错误提示区分缺少解码器与硬件初始化失败，并补充启动/失败日志；\
         性能监控修正 Intel Linux 引擎口径：VCS 解码+编码共用、VEBOX 为视频增强，\
         不再把「视频编码」误显示为 0%。",
    ),
    (
        "v0.6.11",
        "修复错误提示浮层持续闪烁（入场动画不再每帧重置）；参数总览左右两栏改为全高、各自滚动，\
         不再只显示一小块；硬件编码/解码失败时错误提示补充驱动/设备权限与软件编码器建议；\
         关于页补充开发者与项目主页，作者信息更新。",
    ),
    (
        "v0.6.10",
        "Linux 原生 GPU 遥测：NVML .so / amdgpu sysfs / i915+xe fdinfo，性能监控不再调用 nvidia-smi；\
         与 Windows 共用 GpuSampler/GpuReading 数据模型与监控页。",
    ),
    (
        "v0.6.9",
        "Windows 性能监控改为原生 DXGI + PDH（三厂适配器/逐引擎占用）+ NVML（N 卡温度/功耗），\
         不再每秒启动 nvidia-smi；监控页参考原项目版式重做为 40/60 两栏、4 张表盘与 3 列引擎状态卡；\
         进程树终止、打开文件/目录、完成提示音改用原生 API（移除 taskkill/explorer），质量评测命令补隐藏控制台。",
    ),
    (
        "v0.6.8",
        "队列持久化升级为检查点+增量 journal（降低写放大）；任务日志窗口支持多任务 Tab（单窗多任务）；\
         质量评测硬解优先并在失败时自动回退软件解码，修正 CUDA VMAF 像素格式；补控件过渡/浮层入场/\
         等待指示器重绘节流等 UI 打磨。",
    ),
    (
        "v0.6.7",
        "新增 Windows 平台编译与运行支持（Job Object 进程树终止、ntdll 暂停/恢复、后台子进程隐藏控制台）；\
         发布工作流新增 Linux ARM64 / Windows ARM64 构建，并补跨平台编译检查。",
    ),
    (
        "v0.6.6",
        "质量评测（VMAF）对齐改为等比缩放+补黑、失败隔离（非 HDR 显示「非HDR」）、精准取段、Auto 4K 阈值；\
         编码器库与内置预设同步上游；队列日志进度独立上限与「进度日志」模式；错误引导与今日/本月免打扰。",
    ),
    (
        "v0.6.5",
        "队列持久化加固（主文件+备份双写、损坏文件归档、NUL 容错、重复任务 ID 校验）；新增「不再提示」；\
         队列多任务定位与复制命令行格式改进；调度语义对齐上游 6.6.0。",
    ),
    (
        "v0.6.4",
        "删除「转译辅助」设置页与覆盖参数传递（本项目自身解决多平台兼容，该功能已无用处）；修复删除按钮/提示文字中部分符号字形缺失导致不可见。",
    ),
    (
        "v0.6.3",
        "项目定位说明修正（跨平台重实现：非官方、非原作者）；通知浮层排版修正（图标可见、文字对齐）。",
    ),
    (
        "v0.6.2",
        "VMAF AUTO 模型显示修正；设置「关于」去重；新增 Intel GPU 监控。",
    ),
    (
        "v0.6.1",
        "移除集成工具占位项；深色模式改为纯色背景；VMAF 模型刷新按钮与模型选择控件对齐。",
    ),
    (
        "v0.6.0",
        "界面条目与文案整理；集成工具/软件设置二级导航贴边布局；关于页重写为项目信息。",
    ),
    (
        "v0.5.0",
        "新增可视化媒体流选择器（视频/音频/字幕勾选、流映射写回、超时/取消）；截图矩阵 42 页。",
    ),
    (
        "v0.4.x",
        concat!(
            "主题深色/浅色/跟随系统三模式；参数面板 15 页统一骨架；",
            "队列持久化/恢复/断开态与公平调度；窗口、导航、通知与模态外壳完善。"
        ),
    ),
    (
        "v0.3.x",
        "队列、集成工具与设置页功能补强；命令生成、预设与编码器数据完善。",
    ),
    ("v0.2.0", "聚焦本地转码工作流，移除远程调用。"),
    (
        "v0.1.x",
        "首个可运行版本：文件选择器、队列实时信息、原生对话框与质量参数下拉等迭代。",
    ),
];

/// 变更日志只显示最近一次更新：取数据源首条（新版本记录要加在数组最前面）。
///
/// 数据源为空时返回 [`None`]，渲染侧跳过条目而不是 panic。
fn latest_changelog_entry<'a>(changelog: &'a [(&'a str, &'a str)]) -> Option<(&'a str, &'a str)> {
    changelog.first().copied()
}

fn cornflower_blue() -> egui::Color32 {
    egui::Color32::from_rgb(100, 149, 237)
}

/// 外部链接：走 egui 平台集成（eframe 在桌面端用系统默认浏览器打开）。
fn open_link(ui: &egui::Ui, url: &str) {
    ui.ctx().open_url(egui::OpenUrl::new_tab(url));
}

/// 通用链接按钮：主文案 + 可选副文案(SubText)，左对齐，悬停高亮。
fn link_button(
    ui: &mut egui::Ui,
    text: &str,
    subtext: Option<&str>,
    color: egui::Color32,
    tooltip: &str,
) -> egui::Response {
    let theme = theme::current(ui.ctx());
    let width = ui.available_width();
    let height = if subtext.is_some() { 50.0 } else { 30.0 };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let bg = if response.is_pointer_button_down_on() {
            theme.pressed
        } else if response.hovered() {
            theme.hover
        } else {
            egui::Color32::TRANSPARENT
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::same(10), bg);
        let painter = ui.painter();
        match subtext {
            Some(subtext) => {
                painter.text(
                    egui::pos2(rect.left() + 10.0, rect.top() + 9.0),
                    egui::Align2::LEFT_TOP,
                    text,
                    egui::FontId::proportional(theme.font_body),
                    color,
                );
                painter.text(
                    egui::pos2(rect.left() + 10.0, rect.top() + 29.0),
                    egui::Align2::LEFT_TOP,
                    subtext,
                    egui::FontId::proportional(theme.font_small),
                    theme.text_weak,
                );
            }
            None => {
                painter.text(
                    egui::pos2(rect.left() + 10.0, rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    text,
                    egui::FontId::proportional(theme.font_body),
                    color,
                );
            }
        }
    }
    response.on_hover_text(tooltip)
}

/// 三栏标题。
fn column_title(ui: &mut egui::Ui, text: &str) -> egui::Response {
    let theme = theme::current(ui.ctx());
    ui.vertical_centered(|ui| {
        ui.add_space(4.0);
        let response = ui.label(
            egui::RichText::new(text)
                .size(16.0)
                .color(theme.text_strong),
        );
        ui.add_space(4.0);
        response
    })
    .inner
}

/// 中间栏的信息行（标签 + 可换行值）。
fn info_row(ui: &mut egui::Ui, label: &str, value: &str, color: egui::Color32) {
    let theme = theme::current(ui.ctx());
    widgets::labeled_row(ui, widgets::RowLabel::new(label), |ui| {
        widgets::wrapped_label(ui, value.to_owned(), color, theme.font_small);
    });
}

/// 起始页面。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    widgets::page_scroll(ui, "start-page", |ui| {
        let frame = widgets::card_frame(&theme);
        frame.show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let (icon_rect, _) =
                    ui.allocate_exact_size(egui::vec2(60.0, 60.0), egui::Sense::hover());
                widgets::paint_app_icon(ui.painter(), icon_rect);
                ui.add_space(14.0);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(format!(
                            "{} {}",
                            ffmpegfreeui_rs_core::PRODUCT_NAME,
                            ffmpegfreeui_rs_core::VERSION
                        ))
                        .size(20.0)
                        .strong()
                        .color(theme.text_strong),
                    );
                    ui.label(
                        egui::RichText::new(crate::PRODUCT_SUBTITLE)
                            .size(theme.font_body)
                            .color(cornflower_blue()),
                    );
                    ui.label(
                        egui::RichText::new(
                            "FFmpeg 版本与功能分配请在「设置 → FFmpeg 版本管理」中配置",
                        )
                        .size(theme.font_small)
                        .color(theme.text_weak),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.horizontal(|ui| {
                        if widgets::secondary_button(ui, "清理内存").clicked() {
                            state.confirm(ConfirmDialog {
                                title: "清理内存".to_owned(),
                                message:
                                    "将释放图像/纹理缓存并请求重新布局，界面会短暂重绘。确定继续吗？"
                                        .to_owned(),
                                confirm_text: "清理".to_owned(),
                                cancel_text: "取消".to_owned(),
                                danger: false,
                                action: ConfirmAction::FreeMemory,
                            });
                        }
                    });
                });
            });
        });
        ui.add_space(12.0);

        // ---- 三栏 ----
        let columns_width = (ui.available_width() - 16.0).max(600.0);
        ui.allocate_ui_with_layout(
            egui::vec2(columns_width, 0.0),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.columns(3, |columns| {
                    // 左栏：第三方通用文档与项目主页。
                    let ui = &mut columns[0];
                    widgets::card(ui, |ui| {
                        column_title(ui, "文档与资源");
                        if link_button(
                            ui,
                            "FFmpeg 官方文档",
                            Some("命令行、组件与开发文档"),
                            cornflower_blue(),
                            "FFmpeg 官方文档（第三方链接）",
                        )
                        .clicked()
                        {
                            open_link(ui, FFMPEG_DOCS_URL);
                        }
                        if link_button(
                            ui,
                            "FFmpeg 滤镜文档",
                            Some("视频/音频滤镜与参数索引"),
                            cornflower_blue(),
                            "FFmpeg 滤镜文档（第三方链接）",
                        )
                        .clicked()
                        {
                            open_link(ui, FFMPEG_FILTERS_URL);
                        }
                        if link_button(
                            ui,
                            "egui 项目主页",
                            Some("Rust 即时模式 GUI 框架"),
                            theme.text_secondary,
                            "egui 官方主页（第三方链接）",
                        )
                        .clicked()
                        {
                            open_link(ui, EGUI_PROJECT_URL);
                        }
                        ui.add_space(8.0);
                        widgets::wrapped_label(
                            ui,
                            "以上均为第三方通用文档，与本项目无从属关系。",
                            theme.text_weak,
                            theme.font_small,
                        );
                    });

                    // 中栏：产品/版本（指向 FFmpeg 版本管理）与数据目录。
                    let ui = &mut columns[1];
                    widgets::card(ui, |ui| {
                        column_title(ui, "版本与数据");
                        info_row(
                            ui,
                            "产品",
                            ffmpegfreeui_rs_core::PRODUCT_NAME,
                            theme.text_strong,
                        );
                        info_row(ui, "版本", ffmpegfreeui_rs_core::VERSION, theme.text);
                        info_row(
                            ui,
                            "FFmpeg 版本管理",
                            "请在「设置 → FFmpeg 版本管理」中按功能配置",
                            theme.text_secondary,
                        );
                        let data_dir = state.data.root.display().to_string();
                        info_row(ui, "数据目录", &data_dir, theme.text_secondary);
                    });

                    // 右栏：最近更新（只显示最近一次更新，历史保留在 CHANGELOG 常量里）。
                    let ui = &mut columns[2];
                    widgets::card(ui, |ui| {
                        column_title(ui, "最近更新");
                        if let Some((version, text)) = latest_changelog_entry(CHANGELOG) {
                            ui.label(
                                egui::RichText::new(version)
                                    .size(theme.font_small)
                                    .strong()
                                    .color(theme.accent),
                            );
                            widgets::wrapped_label(
                                ui,
                                text.to_owned(),
                                theme.text_secondary,
                                theme.font_small,
                            );
                            ui.add_space(6.0);
                        }
                    });
                });
            },
        );
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    /// 版本 token 匹配：`v0.10.1` 不应匹配 `v0.10.10`（版本后不能紧跟 ASCII 数字或 `.`）。
    fn text_contains_version_token(text: &str, version: &str) -> bool {
        text.match_indices(version).any(|(start, _)| {
            !matches!(
                text[start + version.len()..].chars().next(),
                Some(c) if c.is_ascii_digit() || c == '.'
            )
        })
    }

    fn texts_with_pos(output: &egui::FullOutput) -> Vec<(String, egui::Pos2)> {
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
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    fn start_state(tag: &str) -> (egui::Context, AppState, Sender<UiCommand>) {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-start-{}-{tag}",
            std::process::id()
        ));
        let state = AppState::new(DataPaths::from_root(root), Settings::default());
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        (ctx, state, cmd_tx)
    }

    fn run_start_frame(
        ctx: &egui::Context,
        state: &mut AppState,
        cmd_tx: &Sender<UiCommand>,
        events: Vec<egui::Event>,
        time: f64,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1000.0),
            )),
            time: Some(time),
            events,
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            render(state, ui, cmd_tx);
        });
        output.textures_delta.clear();
        output
    }

    fn text_pos(output: &egui::FullOutput, label: &str) -> egui::Pos2 {
        texts_with_pos(output)
            .into_iter()
            .find(|(text, _)| text == label)
            .map(|(_, pos)| pos)
            .unwrap_or_else(|| panic!("起始页缺少可点击文案「{label}」"))
    }

    fn click_text(
        ctx: &egui::Context,
        state: &mut AppState,
        cmd_tx: &Sender<UiCommand>,
        output: &egui::FullOutput,
        label: &str,
        time: f64,
    ) -> egui::FullOutput {
        let pos = text_pos(output, label) + egui::vec2(6.0, 6.0);
        let _ = run_start_frame(
            ctx,
            state,
            cmd_tx,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            time,
        );
        run_start_frame(
            ctx,
            state,
            cmd_tx,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            time + 0.05,
        )
    }

    fn opened_url(output: &egui::FullOutput) -> Option<&str> {
        output
            .platform_output
            .commands
            .iter()
            .find_map(|command| match command {
                egui::OutputCommand::OpenUrl(url) => Some(url.url.as_str()),
                _ => None,
            })
    }

    fn render_start_texts_with(state: &mut AppState) -> Vec<(String, f32)> {
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 1000.0),
                )),
                ..egui::RawInput::default()
            };
            let output = ctx.run_ui(input, |ui| {
                render(state, ui, &cmd_tx);
            });
            texts = texts_with_pos(&output)
                .into_iter()
                .map(|(text, pos)| (text, pos.x))
                .collect();
            output.drop_without_applying_deltas();
        }
        texts
    }

    fn render_start_texts() -> Vec<(String, f32)> {
        let root =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-start-test-{}", std::process::id()));
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        render_start_texts_with(&mut state)
    }

    #[test]
    fn three_columns_keep_project_sections_in_order() {
        let texts = render_start_texts();
        let x_of = |title: &str| {
            texts
                .iter()
                .find(|(text, _)| text == title)
                .map(|(_, x)| *x)
                .unwrap_or_else(|| panic!("起始页缺少卡片「{title}」，实际：{texts:#?}"))
        };
        let docs = x_of("文档与资源");
        let version = x_of("版本与数据");
        let latest_update = x_of("最近更新");
        assert!(
            docs < version && version < latest_update,
            "三列顺序错误：{docs}/{version}/{latest_update}"
        );
        assert!(version - docs > 100.0, "左/中列重叠：{docs}/{version}");
        assert!(
            latest_update - version > 100.0,
            "中/右列重叠：{version}/{latest_update}"
        );
    }

    #[test]
    fn renders_generic_docs_version_and_own_changelog() {
        let texts = render_start_texts();
        let has = |needle: &str| texts.iter().any(|(text, _)| text.contains(needle));
        // 版本号跟随当前发布版本，升版时不必改测试。
        let latest_version = format!("v{}", ffmpegfreeui_rs_core::VERSION);
        for needle in [
            "FFmpeg 官方文档",
            "FFmpeg 滤镜文档",
            "egui 项目主页",
            "版本与数据",
            "FFmpeg 版本管理",
            "数据目录",
            "最近更新",
            latest_version.as_str(),
            "清理内存",
        ] {
            assert!(has(needle), "起始页缺少「{needle}」：{texts:#?}");
        }
        assert!(
            has("FFmpeg 版本与功能分配请在「设置 → FFmpeg 版本管理」中配置"),
            "起始页应提示到「设置 → FFmpeg 版本管理」配置版本与功能分配：{texts:#?}"
        );
        // 变更日志常量仍保留完整历史条目，只是主界面不再全部列出。
        assert!(
            CHANGELOG.iter().any(|(version, _)| *version == "v0.1.x"),
            "变更日志常量缺少最早的 v0.1.x 条目"
        );
        for legacy in [
            "3FUI",
            "LakeUI",
            "FFmpegFreeUI",
            "复刻",
            "支持者",
            "湖边的稻草",
            "1059 Studio",
            "软件更新",
            "3F 系列产品",
        ] {
            assert!(
                !has(legacy),
                "起始页不应再出现原项目内容「{legacy}」：{texts:#?}"
            );
        }
    }

    #[test]
    fn start_page_hides_global_ffmpeg_ready_single_version_and_path() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-start-no-global-{}",
            std::process::id()
        ));
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        state.capabilities = Some(ffmpegfreeui_rs_platform::ffmpeg::FfmpegCapabilities {
            version: ffmpegfreeui_rs_platform::ffmpeg::FfmpegVersion::new(9, 9, 9),
            raw_version: "ffmpeg version 9.9.9".to_owned(),
            encoders: Default::default(),
            filters: Default::default(),
            hwaccels: Default::default(),
            formats: Default::default(),
            probed_at: 1,
            executable: std::path::PathBuf::from("/global/ffmpeg"),
        });
        state.ffmpeg_paths = Some(ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: std::path::PathBuf::from("/global/ffmpeg"),
            ffprobe: std::path::PathBuf::from("/global/ffprobe"),
            ffplay: None,
        });
        state.capabilities_error = Some("全局探测错误".to_owned());
        state.capabilities_probing = true;
        let texts = render_start_texts_with(&mut state);
        let has = |needle: &str| texts.iter().any(|(text, _)| text.contains(needle));
        for forbidden in [
            "ffmpeg 已就绪",
            "ffmpeg 未就绪",
            "ffmpeg 状态",
            "ffmpeg 路径",
            "重新探测 ffmpeg",
            "正在探测 ffmpeg",
            "低于 8.0",
            "9.9.9",
            "/global/ffmpeg",
            "全局探测错误",
        ] {
            assert!(
                !has(forbidden),
                "起始页不应出现全局 ffmpeg 状态/单一版本/路径「{forbidden}」：{texts:#?}"
            );
        }
    }

    #[test]
    fn latest_changelog_entry_follows_source_order() {
        assert_eq!(
            latest_changelog_entry(&[]),
            None,
            "空变更日志不应 panic，也不应有条目"
        );
        assert_eq!(
            latest_changelog_entry(&[("v9.9.9", "最新"), ("v9.9.8", "更早")]),
            Some(("v9.9.9", "最新")),
            "应只取数组首条"
        );
        let latest = latest_changelog_entry(CHANGELOG).expect("变更日志数据源不应为空");
        assert_eq!(
            latest.0,
            format!("v{}", ffmpegfreeui_rs_core::VERSION),
            "变更日志首条应与当前发布版本一致"
        );
        assert!(
            CHANGELOG.len() > 1,
            "变更日志数据源应保留历史条目，便于后续追加"
        );
    }

    #[test]
    fn latest_update_panel_renders_only_latest_release() {
        let latest = latest_changelog_entry(CHANGELOG).expect("变更日志数据源不应为空");
        let texts = render_start_texts();
        let panel_start = texts
            .iter()
            .position(|(text, _)| text == "最近更新")
            .unwrap_or_else(|| panic!("起始页右栏缺少「最近更新」标题：{texts:#?}"));
        // 右栏是最后绘制的卡片；只检查该栏文本。数据目录等其它区域可能合法包含
        // 形如版本号的路径片段（例如检出目录名带 v0.10.3），不能把整页文本当更新栏。
        let panel_texts = &texts[panel_start + 1..];
        let has = |needle: &str| panel_texts.iter().any(|(text, _)| text.contains(needle));
        let has_version = |version: &str| {
            panel_texts
                .iter()
                .any(|(text, _)| text_contains_version_token(text, version))
        };
        // 标题按整节点（精确相等）判定：正文里偶然出现「变更日志」不算旧标题回归。
        let has_title = |title: &str| texts.iter().any(|(text, _)| text.as_str() == title);
        assert!(
            has_title("最近更新"),
            "起始页右栏标题应为「最近更新」：{texts:#?}"
        );
        assert!(
            !has_title("变更日志"),
            "起始页不应再出现旧标题「变更日志」：{texts:#?}"
        );
        assert!(
            has_version(latest.0),
            "起始页最近更新栏缺少最新版本「{}」：{texts:#?}",
            latest.0
        );
        assert!(
            has(latest.1),
            "起始页最近更新栏缺少最新版本的说明文字：{texts:#?}"
        );
        for (version, text) in CHANGELOG.iter().skip(1) {
            assert!(
                !has_version(version),
                "起始页最近更新栏不应再显示更早版本「{version}」：{texts:#?}"
            );
            assert!(
                !has(text),
                "起始页最近更新栏不应再显示更早版本「{version}」的正文：{texts:#?}"
            );
        }
    }

    #[test]
    fn version_token_matching_avoids_prefix_false_positives() {
        assert!(!text_contains_version_token("v0.10.10", "v0.10.1"));
        assert!(text_contains_version_token("v0.10.1", "v0.10.1"));
        assert!(text_contains_version_token("v0.10.1（最新）", "v0.10.1"));
        assert!(!text_contains_version_token("v0.10.1.2", "v0.10.1"));
        assert!(!text_contains_version_token("v0.10.110", "v0.10.1"));
    }

    #[test]
    fn generic_doc_links_open_expected_urls() {
        let (ctx, mut state, cmd_tx) = start_state("urls");
        let mut output = run_start_frame(&ctx, &mut state, &cmd_tx, Vec::new(), 0.0);
        for (index, (label, expected)) in [
            ("FFmpeg 官方文档", FFMPEG_DOCS_URL),
            ("FFmpeg 滤镜文档", FFMPEG_FILTERS_URL),
            ("egui 项目主页", EGUI_PROJECT_URL),
        ]
        .into_iter()
        .enumerate()
        {
            output = click_text(
                &ctx,
                &mut state,
                &cmd_tx,
                &output,
                label,
                1.0 + index as f64,
            );
            assert_eq!(
                opened_url(&output),
                Some(expected),
                "点击「{label}」应打开对应第三方文档"
            );
        }
    }

    #[test]
    fn topbar_reserved_actions_still_present() {
        let (ctx, mut state, cmd_tx) = start_state("actions");
        let output = run_start_frame(&ctx, &mut state, &cmd_tx, Vec::new(), 0.0);
        let _ = click_text(&ctx, &mut state, &cmd_tx, &output, "清理内存", 1.0);
        assert!(state.confirm.is_some(), "点击清理内存应打开确认框");
        assert_eq!(
            state.confirm.as_ref().map(|dialog| dialog.action),
            Some(ConfirmAction::FreeMemory)
        );
    }
}
