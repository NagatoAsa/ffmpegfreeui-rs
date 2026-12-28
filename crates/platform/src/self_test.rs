//! ffmpegfreeui-rs 无窗口端到端自检。
//!
//! 用法（两种入口共用本模块）：
//! ```bash
//! ffmpegfreeui-rs --self-test artifacts/self-test   # app 子命令（推荐）
//! scripts/cargo.sh run -p ffmpegfreeui-rs-platform --bin ffmpegfreeui-rs-self-test -- artifacts/self-test
//! ```
//!
//! 流程（与 `scripts/e2e.sh` 对应）：
//! 1. 探测真实 ffmpeg/ffprobe 与能力，选择可用视频编码器（libsvtav1 优先）+ aac；
//! 2. 用 lavfi 生成 3 个 2 秒测试素材（含中文/空格路径）；
//! 3. 经 `core::command::generate_plan`（经 platform 的 `CorePlanProvider`）生成命令，
//!    跑编码队列：3 任务、并发 2、暂停第 2 个任务约 1 秒再恢复；
//! 4. 断言输出文件存在、ffprobe 可读、进度事件、暂停期间进度冻结；
//! 5. 质量评测（PSNR/SSIM）、比特率分析、混流、抽流均真实执行；
//! 6. 输出 `<工作目录>/self-test-report.json` + 中文摘要；全通过 exit 0，否则 exit 1。
//!
//! 这是产品内可保留的诊断模式：缺少 ffmpeg/编码器/滤镜时**明确失败**（自检就是要验证真实环境）。

use std::collections::{BTreeMap, HashSet};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::engine_adapter::{platform_feature_planner, platform_runner};
use crate::ffmpeg::{self, FfmpegCapabilities, FfmpegPaths};
use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::preset::{PresetV6, QualityControlMode, VideoEncoderType};
use ffmpegfreeui_rs_core::probe::{MediaInfo, parse_media_info_json};
use ffmpegfreeui_rs_core::queue::{
    EngineConfig, QueueCommand, QueueEngine, QueueEvent, TaskId, TaskState, TaskSummary,
};
use ffmpegfreeui_rs_core::settings::{DataPaths, FfmpegVersionSettings};
use ffmpegfreeui_rs_core::tools::bitrate::{self, BitratePrecision, BitrateView};
use ffmpegfreeui_rs_core::tools::extract::{self, ExtractTarget};
use ffmpegfreeui_rs_core::tools::mux::{self, MuxDefaults, MuxInput};
use ffmpegfreeui_rs_core::tools::quality::{
    self, QualityCandidate, QualityJob, QualityMetric, VmafPool,
};
use ffmpegfreeui_rs_core::tools::{ToolCommand, ToolProgram};
use serde_json::{Map, Value, json};

/// 报告文件名（写入工作目录根）。
const REPORT_FILE: &str = "self-test-report.json";

/// 自检队列数据目录的固定后缀（`<dir>/self-test/data`，与用户数据目录不同名）。
const SELF_TEST_DATA_SUBDIR: &str = "self-test/data";

/// 自检数据目录的归属标记文件名（首次创建时写入，后续运行据此确认可安全清理）。
const SELF_TEST_OWNER_MARKER: &str = "self-test-owned";

/// 校验自检数据目录的归属（只读，不创建/清理任何文件）。
///
/// 安全约束：只允许清理**自检自己创建**的目录，绝不碰用户数据目录。判定顺序：
/// 1. 目录不存在 → 允许（稍后由 [`prepare_self_test_data_root`] 创建并写归属标记）；
/// 2. 目录存在且带归属标记 → 允许（自检可复用并清理自己的残留队列）；
/// 3. 目录存在、无标记且非空 → 返回中文错误提示换目录。
///
/// 必须在自检写入任何文件（含工作目录与报告）之前调用；`read_dir` 失败按 IO/权限错误
/// 单独上报，不再伪装成「缺少归属标记且非空」。
fn check_self_test_data_root(work_dir: &Path) -> Result<(), String> {
    let root = work_dir.join(SELF_TEST_DATA_SUBDIR);
    if !root.exists() {
        return Ok(());
    }
    if root.join(SELF_TEST_OWNER_MARKER).is_file() {
        return Ok(());
    }
    let mut entries = std::fs::read_dir(&root)
        .map_err(|error| format!("无法读取自检数据目录 {}：{error}", root.display()))?;
    if entries.next().is_some() {
        return Err(format!(
            "自检数据目录 {} 不是自检创建的（缺少归属标记）且非空；为免误删用户队列，\
             请改用空目录或删除该目录后重试：--self-test <新目录>",
            root.display()
        ));
    }
    Ok(())
}

/// 准备自检队列数据目录，返回 [`DataPaths`]；必要时清掉上次自检残留的队列。
///
/// 调用前必须先通过 [`check_self_test_data_root`]（`SelfTest::run` 在写任何文件之前
/// 已执行该守卫；这里再校验一次，保证单独调用也不会误删）。
fn prepare_self_test_data_root(work_dir: &Path) -> Result<DataPaths, String> {
    check_self_test_data_root(work_dir)?;
    let data = DataPaths::from_root(work_dir.join(SELF_TEST_DATA_SUBDIR));
    let root = data.root.clone();
    let marker = root.join(SELF_TEST_OWNER_MARKER);
    std::fs::create_dir_all(&root)
        .map_err(|error| format!("无法创建自检数据目录 {}：{error}", root.display()))?;
    std::fs::write(&marker, b"ffmpegfreeui-rs self-test data\n")
        .map_err(|error| format!("无法写入自检归属标记 {}：{error}", marker.display()))?;
    // 自检独占该目录：清掉上次残留的队列（主文件 + `.bak`，缺失时恢复会回退到 `.bak`）。
    let queue_file = ffmpegfreeui_rs_core::queue::queue_file_path(&data);
    let queue_backup = ffmpegfreeui_rs_core::queue::persistence::queue_backup_path(&queue_file);
    for path in [&queue_file, &queue_backup] {
        if let Err(error) = std::fs::remove_file(path)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            return Err(format!(
                "无法清理上次自检残留的队列文件 {}：{error}",
                path.display()
            ));
        }
    }
    Ok(data)
}

/// 自检报告（app `--self-test` 与 platform bin 共用；`summary_lines` 为中文摘要文本）。
#[derive(Debug, Clone, Default)]
pub struct SelfTestReport {
    /// 是否全部通过（含报告写入成功）。
    pub ok: bool,
    /// 自检工作目录。
    pub work_dir: PathBuf,
    /// JSON 报告路径（`<工作目录>/self-test-report.json`）。
    pub report_path: PathBuf,
    /// 总耗时（毫秒）。
    pub duration_ms: u64,
    /// 失败项说明（空表示通过）。
    pub failures: Vec<String>,
    /// 中文摘要（逐行；app/bin 直接打印）。
    pub summary_lines: Vec<String>,
}

/// 运行无窗口端到端自检并返回报告（不打印；由调用方输出 `summary_lines`）。
///
/// 缺少 ffmpeg/编码器/滤镜时按自检语义**明确失败**（`ok=false`，失败原因在 `failures`）。
pub fn run_self_test(work_dir: &Path) -> SelfTestReport {
    let mut self_test = SelfTest::new(work_dir.to_path_buf());
    let ok = self_test.run();
    SelfTestReport {
        ok,
        work_dir: self_test.work_dir.clone(),
        report_path: self_test.work_dir.join(REPORT_FILE),
        duration_ms: self_test.duration_ms,
        failures: self_test.failures.clone(),
        summary_lines: self_test.summary_lines.clone(),
    }
}

/// 测试素材：2 秒 testsrc2 + sine；文件名覆盖中文与空格路径。
const MEDIA_NAMES: [&str; 3] = ["素材 一.mkv", "sample two.mkv", "第三 素材.mkv"];
/// 素材视频分辨率（保证 libsvtav1 编码耗时足以观察暂停冻结）。
const MEDIA_WIDTH: u32 = 960;
const MEDIA_HEIGHT: u32 = 540;
const MEDIA_FPS: u32 = 30;
const MEDIA_SECONDS: f64 = 2.0;

/// 分段自检源素材：1 fps、61 秒（> 1 分钟，产生两个分段），带音频。
const SEGMENT_SOURCE_FRAMES: u64 = 61;
const SEGMENT_SOURCE_SECONDS: f64 = 61.0;
const SEGMENT_SOURCE_FPS: u32 = 1;
const SEGMENT_SOURCE_NAME: &str = "分段 源片.mp4";
const SEGMENT_OUTPUT_NAME: &str = "分段 输出.mkv";

/// 自检报告段标题（顺序与 `run`/摘要输出一致；e2e required 依赖 `segmented`）。
const SELF_TEST_SECTION_TITLES: [(&str, &str); 10] = [
    ("data-root", "数据目录归属"),
    ("workdir", "工作目录"),
    ("environment", "环境探测"),
    ("prepare", "测试素材"),
    ("queue", "编码队列（3 任务 / 并发 2 / 暂停恢复）"),
    ("quality", "质量评测（PSNR/SSIM）"),
    ("bitrate", "比特率分析"),
    ("mux", "混流"),
    ("extract", "抽流"),
    ("segmented", "分段编码（真实 ffmpeg，临时目录）"),
];

// ---------------------------------------------------------------------------
// 环境
// ---------------------------------------------------------------------------

/// 可用的视频编码器选择。
#[derive(Debug, Clone, Copy)]
struct VideoEncoderChoice {
    display_name: &'static str,
    preset: &'static str,
    supports_crf: bool,
}

/// 候选视频编码器（按优先级；与编码器数据库 display name 一致）。
const VIDEO_ENCODER_CANDIDATES: [VideoEncoderChoice; 4] = [
    VideoEncoderChoice {
        display_name: "libsvtav1",
        preset: "4",
        supports_crf: true,
    },
    VideoEncoderChoice {
        display_name: "libx264",
        preset: "veryfast",
        supports_crf: true,
    },
    VideoEncoderChoice {
        display_name: "libopenh264",
        preset: "",
        supports_crf: false,
    },
    VideoEncoderChoice {
        display_name: "mpeg4",
        preset: "",
        supports_crf: false,
    },
];

/// 自检环境（真实 ffmpeg/ffprobe + 已选编码器）。
#[derive(Debug, Clone)]
struct Environment {
    paths: FfmpegPaths,
    caps: FfmpegCapabilities,
    video: VideoEncoderChoice,
    audio_encoder_id: &'static str,
    audio_encoder_name: &'static str,
}

/// 自检使用的路径解析：始终按「主要编码任务」功能解析（使用默认设置，不读用户设置）。
fn resolve_self_test_paths(settings: &FfmpegVersionSettings, exe_dir: &Path) -> FfmpegPaths {
    ffmpeg::resolve_feature(settings, exe_dir, FfmpegFeature::PrimaryEncode)
}

fn detect_environment(work_dir: &Path) -> Result<Environment, String> {
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| work_dir.to_path_buf());
    let paths = resolve_self_test_paths(&FfmpegVersionSettings::default(), &exe_dir);
    if !ffmpeg::is_executable_file(&paths.ffmpeg) || !ffmpeg::is_executable_file(&paths.ffprobe) {
        return Err(format!(
            "未找到可用的 ffmpeg/ffprobe（自检要求真实环境，不静默跳过）：ffmpeg={}；ffprobe={}",
            paths.ffmpeg.display(),
            paths.ffprobe.display()
        ));
    }
    let caps = ffmpeg::probe(&paths).map_err(|error| format!("ffmpeg 能力探测失败：{error}"))?;
    for filter in ["psnr", "ssim"] {
        if !caps.filters.contains(filter) {
            return Err(format!(
                "当前 ffmpeg 缺少 {filter} 滤镜，无法完成质量评测（{}）",
                paths.ffmpeg.display()
            ));
        }
    }
    let video = VIDEO_ENCODER_CANDIDATES
        .into_iter()
        .find(|candidate| caps.encoders.contains(candidate.display_name))
        .ok_or_else(|| {
            "当前 ffmpeg 没有可用的视频编码器（候选：libsvtav1 / libx264 / libopenh264 / mpeg4）"
                .to_owned()
        })?;
    if !caps.encoders.contains("aac") {
        return Err("当前 ffmpeg 缺少 aac 编码器，无法完成自检音频编码".to_owned());
    }
    Ok(Environment {
        paths,
        caps,
        video,
        audio_encoder_id: "aac.native",
        audio_encoder_name: "aac",
    })
}

fn environment_json(environment: &Environment) -> Value {
    let version = &environment.caps.version;
    json!({
        "ffmpeg": environment.paths.ffmpeg.display().to_string(),
        "ffprobe": environment.paths.ffprobe.display().to_string(),
        "ffmpegVersion": version.to_string(),
        "legacy": environment.caps.is_legacy(),
        "videoEncoder": environment.video.display_name,
        "videoPreset": environment.video.preset,
        "audioEncoder": environment.audio_encoder_name,
        "encoderCount": environment.caps.encoders.len(),
        "filterCount": environment.caps.filters.len(),
        "rawVersion": environment.caps.raw_version.lines().next().unwrap_or_default().trim(),
    })
}

// ---------------------------------------------------------------------------
// 自检主体
// ---------------------------------------------------------------------------

/// 暂停验证状态。
struct PauseProbe {
    sent: bool,
    resumed: bool,
    task_id: Option<TaskId>,
    percent_at_pause: f64,
    sent_at: Instant,
    paused_since: Option<Instant>,
    paused_percent: Option<f64>,
    paused_ms: Option<u64>,
    frozen: Option<bool>,
    candidate_since: Option<Instant>,
    samples: Vec<f64>,
    concurrent_activity: usize,
}

struct SelfTest {
    work_dir: PathBuf,
    started: Instant,
    started_unix: u64,
    sections: BTreeMap<String, Value>,
    failures: Vec<String>,
    environment: Option<Environment>,
    media: Vec<PathBuf>,
    outputs: Vec<PathBuf>,
    duration_ms: u64,
    summary_lines: Vec<String>,
}

impl SelfTest {
    fn new(work_dir: PathBuf) -> Self {
        Self {
            work_dir,
            started: Instant::now(),
            started_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0),
            sections: BTreeMap::new(),
            failures: Vec::new(),
            environment: None,
            media: Vec::new(),
            outputs: Vec::new(),
            duration_ms: 0,
            summary_lines: Vec::new(),
        }
    }

    fn run(&mut self) -> bool {
        // 0) 数据目录归属守卫：必须在任何写文件（工作目录、素材、输出、报告）之前执行。
        //    外来非空目录直接拒绝，且不创建/不删除该目录里的任何文件（含归属标记与用户队列）。
        let started = Instant::now();
        let guard = check_self_test_data_root(&self.work_dir);
        let guard_result = guard.map(
            |()| json!({"path": self.work_dir.join(SELF_TEST_DATA_SUBDIR).display().to_string()}),
        );
        self.record("data-root", started, guard_result);
        if !self.failures.is_empty() {
            self.duration_ms = 0;
            self.summary_lines = self.guard_failure_summary();
            return false;
        }

        // 1) 工作目录。
        let started = Instant::now();
        let result = std::fs::create_dir_all(&self.work_dir)
            .map(|()| json!({"path": self.work_dir.display().to_string()}))
            .map_err(|error| format!("无法创建自检工作目录 {}：{error}", self.work_dir.display()));
        self.record("workdir", started, result);
        if !self.failures.is_empty() {
            return self.finish();
        }

        // 1) 环境。
        let started = Instant::now();
        let environment_result = detect_environment(&self.work_dir);
        match environment_result {
            Ok(environment) => {
                let details = environment_json(&environment);
                self.environment = Some(environment);
                self.record("environment", started, Ok(details));
            }
            Err(error) => {
                self.record("environment", started, Err(error));
                self.skip_remaining("环境探测失败");
                return self.finish();
            }
        }

        // 2) 测试素材。
        let started = Instant::now();
        let prepared = self.prepare_media();
        self.record("prepare", started, prepared);
        if !self.failures.is_empty() {
            self.skip_remaining("测试素材准备失败");
            return self.finish();
        }

        // 3) 编码队列（核心链路）。
        let started = Instant::now();
        let queue_result = self.run_queue();
        self.record("queue", started, queue_result);
        if !self.failures.is_empty() {
            self.skip_remaining("编码队列未通过，跳过依赖输出的工具链");
            return self.finish();
        }

        // 4) 质量评测 / 5) 比特率 / 6) 混流 / 7) 抽流（相互独立，失败不阻断其它段）。
        let started = Instant::now();
        let result = self.run_quality();
        self.record("quality", started, result);
        let started = Instant::now();
        let result = self.run_bitrate();
        self.record("bitrate", started, result);
        let started = Instant::now();
        let result = self.run_mux();
        self.record("mux", started, result);
        let started = Instant::now();
        let result = self.run_extract();
        self.record("extract", started, result);
        // 8) 分段编码（真实 ffmpeg：分段/校验/复用/合并与清理；独立临时目录）。
        let started = Instant::now();
        let result = self.run_segmented();
        self.record("segmented", started, result);

        self.finish()
    }

    fn finish(&mut self) -> bool {
        let duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let ok = self.failures.is_empty();
        let report = json!({
            "version": 1,
            "tool": "ffmpegfreeui-rs-self-test",
            "startedAtUnix": self.started_unix,
            "durationMs": duration_ms,
            "ok": ok,
            "workDir": self.work_dir.display().to_string(),
            "failures": self.failures,
            "sections": self.sections,
        });
        let report_path = self.work_dir.join(REPORT_FILE);
        let write_error = match serde_json::to_vec_pretty(&report) {
            Ok(json_bytes) => std::fs::write(&report_path, json_bytes).err(),
            Err(error) => Some(std::io::Error::other(error.to_string())),
        };
        self.duration_ms = duration_ms;
        self.summary_lines = self.build_summary(ok, duration_ms, write_error.as_ref());
        ok && write_error.is_none()
    }

    /// 数据目录归属守卫失败时的摘要（不写报告，避免改动被拒绝的目录）。
    fn guard_failure_summary(&self) -> Vec<String> {
        let mut lines: Vec<String> = vec![
            "ffmpegfreeui-rs 自检（无窗口端到端）".to_owned(),
            format!("工作目录：{}", self.work_dir.display()),
            String::new(),
        ];
        if let Some(section) = self.sections.get("data-root") {
            let duration = section
                .get("durationMs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            lines.push(format!("  [✗] 数据目录归属（{duration}ms）"));
            if let Some(error) = section.get("error").and_then(Value::as_str) {
                lines.push(format!("      原因：{error}"));
            }
        }
        lines.push(String::new());
        lines.push("结果：存在失败".to_owned());
        lines.push(String::new());
        for failure in &self.failures {
            lines.push(format!("  失败：{failure}"));
        }
        lines.push("未写入自检报告（数据目录未通过归属校验，拒绝改动该目录）".to_owned());
        lines
    }

    /// 生成中文摘要（不直接打印；由 app/bin 输出，便于测试断言）。
    fn build_summary(
        &self,
        ok: bool,
        duration_ms: u64,
        write_error: Option<&std::io::Error>,
    ) -> Vec<String> {
        let mut lines: Vec<String> = Vec::new();
        lines.push("ffmpegfreeui-rs 自检（无窗口端到端）".to_owned());
        lines.push(format!("工作目录：{}", self.work_dir.display()));
        lines.push(String::new());
        for (key, title) in SELF_TEST_SECTION_TITLES {
            let Some(section) = self.sections.get(key) else {
                continue;
            };
            let passed = section.get("ok").and_then(Value::as_bool).unwrap_or(false);
            let duration = section
                .get("durationMs")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let mark = if passed { "[✓]" } else { "[✗]" };
            lines.push(format!("  {mark} {title}（{duration}ms）"));
            if let Some(error) = section.get("error").and_then(Value::as_str) {
                lines.push(format!("      原因：{error}"));
            }
            if let Some(details) = section.get("details")
                && let Some(line) = summarize_section(key, details)
            {
                lines.push(format!("      {line}"));
            }
        }
        lines.push(String::new());
        lines.push(format!(
            "结果：{}（总耗时 {:.1}s）",
            if ok { "全部通过" } else { "存在失败" },
            duration_ms as f64 / 1000.0
        ));
        if let Some(error) = write_error {
            lines.push(format!("报告写入失败：{error}"));
        } else {
            lines.push(format!(
                "报告：{}",
                self.work_dir.join(REPORT_FILE).display()
            ));
        }
        if !ok {
            lines.push(String::new());
            for failure in &self.failures {
                lines.push(format!("  失败：{failure}"));
            }
        }
        lines
    }

    fn record(&mut self, name: &str, started: Instant, result: Result<Value, String>) {
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        match result {
            Ok(details) => {
                self.sections.insert(
                    name.to_owned(),
                    json!({"ok": true, "durationMs": duration_ms, "details": details}),
                );
            }
            Err(error) => {
                self.failures.push(format!("{name}: {error}"));
                self.sections.insert(
                    name.to_owned(),
                    json!({"ok": false, "durationMs": duration_ms, "error": error}),
                );
            }
        }
    }

    fn skip_remaining(&mut self, reason: &str) {
        for name in ["quality", "bitrate", "mux", "extract", "segmented"] {
            if self.sections.contains_key(name) {
                continue;
            }
            let message = format!("跳过（{reason}）");
            self.failures.push(format!("{name}: {message}"));
            self.sections.insert(
                name.to_owned(),
                json!({"ok": false, "skipped": true, "error": message}),
            );
        }
    }

    fn environment(&self) -> Result<&Environment, String> {
        self.environment
            .as_ref()
            .ok_or_else(|| "环境未就绪".to_owned())
    }

    // ---- 2) 测试素材 ----

    fn prepare_media(&mut self) -> Result<Value, String> {
        let environment = self.environment()?.clone();
        let media_dir = self.work_dir.join("media");
        std::fs::create_dir_all(&media_dir)
            .map_err(|error| format!("无法创建素材目录 {}：{error}", media_dir.display()))?;
        let mut files = Vec::new();
        for (index, name) in MEDIA_NAMES.iter().enumerate() {
            let path = media_dir.join(name);
            let frequency = 440 + index as u32 * 110;
            let args = vec![
                "-hide_banner".to_owned(),
                "-nostdin".to_owned(),
                "-y".to_owned(),
                "-f".to_owned(),
                "lavfi".to_owned(),
                "-i".to_owned(),
                format!(
                    "testsrc2=size={MEDIA_WIDTH}x{MEDIA_HEIGHT}:rate={MEDIA_FPS}:duration={MEDIA_SECONDS}"
                ),
                "-f".to_owned(),
                "lavfi".to_owned(),
                "-i".to_owned(),
                format!("sine=frequency={frequency}:duration={MEDIA_SECONDS}"),
                "-c:v".to_owned(),
                "mpeg4".to_owned(),
                "-q:v".to_owned(),
                "3".to_owned(),
                "-c:a".to_owned(),
                "aac".to_owned(),
                "-shortest".to_owned(),
                path.to_string_lossy().into_owned(),
            ];
            run_checked(
                &environment.paths.ffmpeg,
                &args,
                &format!("生成测试素材 {name}"),
            )?;
            let media = probe_media(&environment, &path)?;
            let duration = media
                .duration_seconds()
                .ok_or_else(|| format!("测试素材 {name} 缺少时长信息"))?;
            if (duration - MEDIA_SECONDS).abs() > 0.5 {
                return Err(format!(
                    "测试素材 {name} 时长异常：{duration:.3}s（期望 {MEDIA_SECONDS}s）"
                ));
            }
            let size_bytes = std::fs::metadata(&path)
                .map_err(|error| format!("读取测试素材大小失败（{}）：{error}", path.display()))?
                .len();
            files.push(json!({
                "path": path.display().to_string(),
                "sizeBytes": size_bytes,
                "durationSecs": duration,
                "hasVideo": media.primary_video().is_some(),
                "hasAudio": media.audio_streams().next().is_some(),
            }));
            self.media.push(path);
        }
        Ok(json!({"files": files, "count": self.media.len()}))
    }

    // ---- 3) 编码队列 ----

    fn run_queue(&mut self) -> Result<Value, String> {
        let environment = self.environment()?.clone();
        let outputs_dir = self.work_dir.join("outputs");
        std::fs::create_dir_all(&outputs_dir)
            .map_err(|error| format!("无法创建输出目录 {}：{error}", outputs_dir.display()))?;
        // 队列数据固定放 `<dir>/self-test/data`（与用户数据目录不同名）；
        // 目录归属校验 + 上次残留队列清理见 `prepare_self_test_data_root`。
        let data = prepare_self_test_data_root(&self.work_dir)?;
        let programs = FeatureProgramsTable::all_same(
            environment.paths.ffmpeg.clone(),
            environment.paths.ffprobe.clone(),
        );
        let config = EngineConfig::new(
            platform_runner(),
            platform_feature_planner(programs.clone()),
            data,
        )
        .with_feature_programs(programs)
        // concurrency_setting=1 → 并发上限 clamp(1+1,1,10)=2（3FUI 公式）。
        .with_concurrency_setting(1)
        .with_tick(Duration::from_millis(20));
        let (commands, events) = QueueEngine::start(config);

        let preset = build_preset(&environment);
        for (index, media_path) in self.media.iter().enumerate() {
            let output = outputs_dir.join(format!("output-{index}.mkv"));
            commands
                .send(QueueCommand::AddPreset {
                    name: format!("自检任务 {}", index + 1),
                    input: media_path.clone(),
                    output: output.clone(),
                    output_auto_named: false,
                    preset: Box::new(preset.clone()),
                    allow_auto_start: true,
                })
                .map_err(|error| format!("发送 AddPreset 失败：{error}"))?;
            self.outputs.push(output);
        }

        let deadline = Instant::now() + Duration::from_secs(180);
        let mut latest: Vec<TaskSummary> = Vec::new();
        let mut pause = PauseProbe {
            sent: false,
            resumed: false,
            task_id: None,
            percent_at_pause: 0.0,
            sent_at: Instant::now(),
            paused_since: None,
            paused_percent: None,
            paused_ms: None,
            frozen: None,
            candidate_since: None,
            samples: Vec::new(),
            concurrent_activity: 0,
        };
        let mut progress_events: usize = 0;
        let mut max_running: usize = 0;
        let mut progress_by_id: std::collections::HashMap<TaskId, f64> =
            std::collections::HashMap::new();

        loop {
            if Instant::now() >= deadline {
                let _ = commands.send(QueueCommand::Shutdown { stop_running: true });
                return Err(format!(
                    "编码队列超时；最后快照：{}",
                    summarize_snapshot(&latest)
                ));
            }
            while let Ok(event) = events.try_recv() {
                match event {
                    QueueEvent::Snapshot(summaries) => {
                        let running = summaries
                            .iter()
                            .filter(|task| {
                                matches!(task.state, TaskState::Running | TaskState::Paused)
                            })
                            .count();
                        max_running = max_running.max(running);
                        latest = summaries;
                    }
                    QueueEvent::TaskProgress { id, progress } => {
                        progress_events += 1;
                        progress_by_id.insert(id.clone(), progress.percent);
                        if pause.sent && !pause.resumed && pause.paused_since.is_some() {
                            if pause.task_id.as_ref() == Some(&id) {
                                pause.samples.push(progress.percent);
                            } else {
                                pause.concurrent_activity += 1;
                            }
                        }
                    }
                    QueueEvent::Finished { .. } => {}
                    _ => {}
                }
            }

            // 暂停第 2 个任务（队列顺序第二）：等它产生一点可观测进度后再暂停。
            // 等待窗口不能太长：快速机器或新版本编码器可能在 1.2s 内就完成 2s 素材编码，
            // 导致暂停指令还没发出任务已完成。250ms 足以让任务进入可暂停的 Running 状态，
            // 同时保留「有进度再暂停」的观测机会。
            let target_wait = Duration::from_millis(250);
            if !pause.sent {
                let running: Vec<&TaskSummary> = latest
                    .iter()
                    .filter(|task| task.state == TaskState::Running)
                    .collect();
                if running.len() >= 2 {
                    let target_id = match &pause.task_id {
                        Some(id) => id.clone(),
                        None => {
                            let id = running[1].id.clone();
                            pause.task_id = Some(id.clone());
                            pause.candidate_since = Some(Instant::now());
                            pause.percent_at_pause = running[1].progress.percent;
                            id
                        }
                    };
                    if let Some(target) = latest.iter().find(|task| task.id == target_id) {
                        let waited_long_enough = pause
                            .candidate_since
                            .is_some_and(|since| since.elapsed() >= target_wait);
                        let target_percent = progress_by_id.get(&target_id).copied().unwrap_or(0.0);
                        let has_progress = target_percent > 0.05;
                        match target.state {
                            TaskState::Running if has_progress || waited_long_enough => {
                                pause.sent = true;
                                pause.percent_at_pause = target_percent;
                                pause.sent_at = Instant::now();
                                commands
                                    .send(QueueCommand::Pause(vec![target.id.clone()]))
                                    .map_err(|error| format!("发送 Pause 失败：{error}"))?;
                            }
                            TaskState::Completed | TaskState::Error | TaskState::Stopped => {
                                return Err(
                                    "第 2 个任务在暂停验证完成前已结束（素材过短或编码过快）"
                                        .to_owned(),
                                );
                            }
                            _ => {}
                        }
                    }
                }
            } else if !pause.resumed
                && let Some(task_id) = pause.task_id.clone()
            {
                let paused_task = latest.iter().find(|task| task.id == task_id);
                match paused_task.map(|task| task.state) {
                    Some(TaskState::Paused) => {
                        // 以「首次观测到 Paused」时的进度为基线（之前快照到 SIGSTOP 生效之间
                        // 进度可能合法前进，不计入冻结判定）。
                        if pause.paused_since.is_none() {
                            pause.paused_since = Some(Instant::now());
                            pause.percent_at_pause = progress_by_id
                                .get(&task_id)
                                .copied()
                                .or_else(|| paused_task.map(|task| task.progress.percent))
                                .unwrap_or(0.0);
                            pause.samples.clear();
                            continue;
                        }
                        let paused_since = pause.paused_since.unwrap_or_else(Instant::now);
                        if paused_since.elapsed() >= Duration::from_millis(1000) {
                            let paused_percent = progress_by_id
                                .get(&task_id)
                                .copied()
                                .or_else(|| paused_task.map(|task| task.progress.percent))
                                .unwrap_or(0.0);
                            let tolerance = 1e-6;
                            let frozen = paused_percent <= pause.percent_at_pause + tolerance
                                && pause
                                    .samples
                                    .iter()
                                    .all(|sample| *sample <= pause.percent_at_pause + tolerance);
                            pause.paused_percent = Some(paused_percent);
                            pause.paused_ms = Some(
                                u64::try_from(paused_since.elapsed().as_millis())
                                    .unwrap_or(u64::MAX),
                            );
                            pause.frozen = Some(frozen);
                            pause.resumed = true;
                            commands
                                .send(QueueCommand::Resume(vec![task_id]))
                                .map_err(|error| format!("发送 Resume 失败：{error}"))?;
                        }
                    }
                    Some(TaskState::Completed | TaskState::Error | TaskState::Stopped) => {
                        return Err(
                            "第 2 个任务在暂停验证完成前已结束（素材过短或编码过快）".to_owned()
                        );
                    }
                    _ => {}
                }
            }

            if !latest.is_empty() && latest.iter().all(|task| task.state == TaskState::Completed) {
                break;
            }
            if let Some(failed) = latest.iter().find(|task| task.state == TaskState::Error) {
                return Err(format!(
                    "编码任务失败：{}（{}）",
                    failed.name, failed.step_display
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        let pause_frozen = pause.frozen.ok_or_else(|| {
            let _ = commands.send(QueueCommand::Shutdown { stop_running: true });
            "未完成暂停验证（可能任务过快结束）".to_owned()
        })?;
        let pause_percent_at_pause = pause.percent_at_pause;
        let pause_percent_at_resume = pause.paused_percent.unwrap_or(0.0);
        let paused_ms = pause.paused_ms.unwrap_or(0);
        let pause_task = pause
            .task_id
            .as_ref()
            .map(|id| id.as_str().to_owned())
            .unwrap_or_default();

        // 收尾：关闭引擎并等待 Finished。
        commands
            .send(QueueCommand::Shutdown { stop_running: true })
            .map_err(|error| format!("发送 Shutdown 失败：{error}"))?;
        let shutdown_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < shutdown_deadline {
            if let Ok(QueueEvent::Finished { .. }) = events.recv_timeout(Duration::from_millis(50))
            {
                break;
            }
        }

        if !pause_frozen {
            return Err(format!(
                "暂停期间进度未冻结（暂停时 {:.1}%，恢复前 {:.1}%）",
                pause_percent_at_pause * 100.0,
                pause_percent_at_resume * 100.0
            ));
        }
        if pause.concurrent_activity == 0 {
            return Err(
                "暂停窗口内没有观测到其它任务的进度活动，冻结判定缺少对照（可加长素材/降低编码速度）"
                    .to_owned(),
            );
        }
        if progress_events == 0 {
            return Err("未收到任何进度事件".to_owned());
        }
        if max_running > 2 {
            return Err(format!(
                "并发超出上限 2（观测到同时运行 {max_running} 个任务）"
            ));
        }
        if max_running < 2 {
            return Err(format!(
                "未观测到并发 2（最大同时运行 {max_running} 个任务）"
            ));
        }

        // 最终状态与输出校验。
        let mut output_reports = Vec::new();
        for output in &self.outputs {
            if !output.is_file() {
                return Err(format!("输出文件不存在：{}", output.display()));
            }
            let size_bytes = std::fs::metadata(output)
                .map_err(|error| format!("读取输出大小失败（{}）：{error}", output.display()))?
                .len();
            if size_bytes == 0 {
                return Err(format!("输出文件为空：{}", output.display()));
            }
            let media = probe_media(&environment, output)?;
            let duration = media
                .duration_seconds()
                .ok_or_else(|| format!("输出 {} 缺少时长信息", output.display()))?;
            if !(1.4..=2.6).contains(&duration) {
                return Err(format!(
                    "输出 {} 时长异常：{duration:.3}s",
                    output.display()
                ));
            }
            let video = media
                .primary_video()
                .ok_or_else(|| format!("输出 {} 没有视频流", output.display()))?;
            let audio = media
                .audio_streams()
                .next()
                .ok_or_else(|| format!("输出 {} 没有音频流", output.display()))?;
            output_reports.push(json!({
                "path": output.display().to_string(),
                "sizeBytes": size_bytes,
                "durationSecs": duration,
                "videoCodec": video.codec_name.clone().unwrap_or_default(),
                "audioCodec": audio.codec_name.clone().unwrap_or_default(),
            }));
        }
        let final_percents: Vec<f64> = latest.iter().map(|task| task.progress.percent).collect();
        if !final_percents
            .iter()
            .all(|percent| (*percent - 1.0).abs() < 1e-9)
        {
            return Err(format!("完成任务进度不是 100%：{final_percents:?}"));
        }

        Ok(json!({
            "tasks": latest.len(),
            "maxConcurrent": max_running,
            "concurrencyLimit": 2,
            "progressEvents": progress_events,
            "finalPercents": final_percents,
            "pause": {
                "taskId": pause_task,
                "pausedMs": paused_ms,
                "percentAtPause": pause_percent_at_pause * 100.0,
                "percentAtResume": pause_percent_at_resume * 100.0,
                "progressSamplesWhilePaused": pause.samples.len(),
                "concurrentActivityEvents": pause.concurrent_activity,
                "progressFrozen": pause_frozen,
                "note": "libsvtav1 在 flush 前不报告 out_time（time=N/A），冻结验证以「暂停任务无进度事件 + 其它任务活动作为对照」为依据",
            },
            "pauseProgressFrozen": pause_frozen,
            "outputs": output_reports,
        }))
    }

    // ---- 4) 质量评测 ----

    fn run_quality(&mut self) -> Result<Value, String> {
        let environment = self.environment()?.clone();
        let reference = self
            .media
            .first()
            .cloned()
            .ok_or_else(|| "缺少参考素材".to_owned())?;
        let candidate = self
            .outputs
            .first()
            .cloned()
            .ok_or_else(|| "缺少编码输出".to_owned())?;
        let reference_media = probe_media(&environment, &reference)?;
        let candidate_media = probe_media(&environment, &candidate)?;
        let stats_dir = self.work_dir.join("quality");
        std::fs::create_dir_all(&stats_dir)
            .map_err(|error| format!("无法创建质量评测临时目录：{error}"))?;
        let job = QualityJob {
            reference,
            reference_media: Some(reference_media),
            candidates: vec![QualityCandidate::new(candidate, Some(candidate_media))],
            metrics: vec![QualityMetric::Psnr, QualityMetric::Ssim],
            model: None,
            subsample: 1,
            pool: VmafPool::Mean,
            start: 0.0,
            duration: None,
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let planned =
            quality::plan_jobs(&job).map_err(|error| format!("生成质量评测命令失败：{error}"))?;
        if planned.is_empty() {
            return Err("没有生成任何质量评测命令".to_owned());
        }
        let mut metrics = Map::new();
        for command in &planned {
            let output = run_tool(&environment, &command.command)?;
            let stats_text = match &command.stats_path {
                Some(path) => std::fs::read_to_string(path).unwrap_or_default(),
                None => String::new(),
            };
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            let result = quality::parse_stats(command.metric, &stats_text, &stderr, job.pool);
            let summary = result
                .summary
                .ok_or_else(|| format!("{} 未得到有效汇总值", command.metric.label()))?;
            if !summary.is_finite() {
                return Err(format!(
                    "{} 汇总值非有限：{summary}",
                    command.metric.label()
                ));
            }
            match command.metric {
                QualityMetric::Psnr if !(0.0..=100.0).contains(&summary) => {
                    return Err(format!("PSNR 汇总值异常：{summary}"));
                }
                QualityMetric::Ssim if !(-1.0..=1.0).contains(&summary) => {
                    return Err(format!("SSIM 汇总值异常：{summary}"));
                }
                _ => {}
            }
            if result.frames.is_empty() {
                return Err(format!("{} 没有逐帧数据", command.metric.label()));
            }
            metrics.insert(
                command.metric.as_str().to_owned(),
                json!({
                    "summary": summary,
                    "frames": result.frames.len(),
                }),
            );
        }
        Ok(json!({"reference": job.reference.display().to_string(), "metrics": metrics}))
    }

    // ---- 5) 比特率分析 ----

    fn run_bitrate(&mut self) -> Result<Value, String> {
        let environment = self.environment()?.clone();
        let target = self
            .outputs
            .first()
            .cloned()
            .ok_or_else(|| "缺少编码输出".to_owned())?;
        let media = probe_media(&environment, &target)?;
        let command = bitrate::sample_packets_command(&target);
        let output = run_tool(&environment, &command)?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let analysis = bitrate::analyze(
            Cursor::new(stdout.into_bytes()),
            &media,
            BitratePrecision::PerSecond,
            BitrateView::Both,
            0,
        )
        .map_err(|error| format!("比特率分析失败：{error}"))?;
        if analysis.is_empty() {
            return Err("比特率分析没有采样点".to_owned());
        }
        if !analysis.avg_kbps.is_finite() || analysis.avg_kbps <= 0.0 {
            return Err(format!("平均码率异常：{}", analysis.avg_kbps));
        }
        Ok(json!({
            "precision": BitratePrecision::PerSecond.label(),
            "view": BitrateView::Both.label(),
            "points": analysis.points.len(),
            "avgKbps": round_to(analysis.avg_kbps, 2),
            "minKbps": round_to(analysis.min_kbps, 2),
            "maxKbps": round_to(analysis.max_kbps, 2),
            "durationSecs": round_to(analysis.duration, 3),
            "hasVideo": analysis.has_video,
            "hasAudio": analysis.has_audio,
        }))
    }

    // ---- 6) 混流 ----

    fn run_mux(&mut self) -> Result<Value, String> {
        let environment = self.environment()?.clone();
        let source = self
            .outputs
            .first()
            .cloned()
            .ok_or_else(|| "缺少编码输出".to_owned())?;
        let source_media = probe_media(&environment, &source)?;
        let input = MuxInput::with_all_streams(source.clone(), source_media);
        let output = self.work_dir.join("muxed.mkv");
        let command =
            mux::build_mux_command(&[input], &output, None, None, &MuxDefaults::default())
                .map_err(|error| format!("生成混流命令失败：{error}"))?;
        run_tool(&environment, &command)?;
        if !output.is_file() {
            return Err(format!("混流输出不存在：{}", output.display()));
        }
        let media = probe_media(&environment, &output)?;
        let video_streams = media.video_streams().count();
        let audio_streams = media.audio_streams().count();
        if video_streams == 0 || audio_streams == 0 {
            return Err(format!(
                "混流输出流不完整（视频 {video_streams} / 音频 {audio_streams}）"
            ));
        }
        Ok(json!({
            "source": source.display().to_string(),
            "output": output.display().to_string(),
            "sizeBytes": std::fs::metadata(&output).map(|meta| meta.len()).unwrap_or(0),
            "videoStreams": video_streams,
            "audioStreams": audio_streams,
            "command": command.display(),
        }))
    }

    // ---- 7) 抽流 ----

    fn run_extract(&mut self) -> Result<Value, String> {
        let environment = self.environment()?.clone();
        let source = self
            .outputs
            .first()
            .cloned()
            .ok_or_else(|| "缺少编码输出".to_owned())?;
        let media = probe_media(&environment, &source)?;
        let audio_stream = media
            .audio_streams()
            .next()
            .ok_or_else(|| "编码输出没有音频流，无法抽流".to_owned())?;
        let target = ExtractTarget::from_media(&media, audio_stream.index.max(0) as usize)
            .ok_or_else(|| "无法定位音频流索引".to_owned())?;
        let extension = extract::suggest_extension(&target.stream);
        let output = self.work_dir.join(format!("extracted.{extension}"));
        let command = extract::build_extract_command(&source, &target, &output)
            .map_err(|error| format!("生成抽流命令失败：{error}"))?;
        run_tool(&environment, &command)?;
        if !output.is_file() {
            return Err(format!("抽流输出不存在：{}", output.display()));
        }
        let extracted = probe_media(&environment, &output)?;
        let codec = extracted
            .audio_streams()
            .next()
            .and_then(|stream| stream.codec_name.clone())
            .unwrap_or_default();
        Ok(json!({
            "source": source.display().to_string(),
            "output": output.display().to_string(),
            "extension": extension,
            "codec": codec,
            "sizeBytes": std::fs::metadata(&output).map(|meta| meta.len()).unwrap_or(0),
            "command": command.display(),
        }))
    }

    // ---- 8) 分段编码（真实 ffmpeg，临时目录，不静默跳过）----

    fn run_segmented(&mut self) -> Result<Value, String> {
        let environment = self.environment()?.clone();
        let dir = segment_work_dir(&self.work_dir);
        std::fs::create_dir_all(&dir)
            .map_err(|error| format!("无法创建分段自检目录 {}：{error}", dir.display()))?;
        // 只清理本自检子目录内上次运行可能留下的检查点残留（工作目录为自检专用临时目录）。
        clean_segment_residues(&dir);
        let source = dir.join(SEGMENT_SOURCE_NAME);
        let output = dir.join(SEGMENT_OUTPUT_NAME);
        // 1 fps / 61 秒 / 带音频的源素材：>1 分钟才能产生两个真实分段。
        let source_args = vec![
            "-hide_banner".to_owned(),
            "-nostdin".to_owned(),
            "-y".to_owned(),
            "-f".to_owned(),
            "lavfi".to_owned(),
            "-i".to_owned(),
            format!(
                "testsrc2=size=64x64:rate={SEGMENT_SOURCE_FPS}:duration={SEGMENT_SOURCE_SECONDS}"
            ),
            "-f".to_owned(),
            "lavfi".to_owned(),
            "-i".to_owned(),
            "sine=frequency=440:duration=62".to_owned(),
            "-c:v".to_owned(),
            "mpeg4".to_owned(),
            "-q:v".to_owned(),
            "3".to_owned(),
            "-c:a".to_owned(),
            "aac".to_owned(),
            "-shortest".to_owned(),
            source.to_string_lossy().into_owned(),
        ];
        run_checked(
            &environment.paths.ffmpeg,
            &source_args,
            "生成分段自检源素材",
        )?;
        let source_media = probe_media(&environment, &source)?;
        let source_duration = source_media
            .duration_seconds()
            .ok_or_else(|| format!("分段自检源素材 {} 缺少时长", source.display()))?;
        if (source_duration - SEGMENT_SOURCE_SECONDS).abs() > 0.5 {
            return Err(format!(
                "分段自检源素材时长异常：{source_duration:.3}s（期望 {SEGMENT_SOURCE_SECONDS}s）"
            ));
        }
        let source_frames = count_video_frames(&environment, &source)?;
        if source_frames != SEGMENT_SOURCE_FRAMES {
            return Err(format!(
                "分段自检源素材帧数异常：{source_frames}（期望 {SEGMENT_SOURCE_FRAMES}）"
            ));
        }

        // 独立数据目录（不使用 self-test/data，更不碰用户数据目录）。
        let data = DataPaths::from_root(dir.join("data"));
        data.ensure_dirs()
            .map_err(|error| format!("无法创建分段自检数据目录：{error}"))?;
        // 分段自检独占该子目录：清掉上次运行可能残留的队列文件（否则旧任务会被恢复）。
        let queue_file = ffmpegfreeui_rs_core::queue::queue_file_path(&data);
        let queue_backup = ffmpegfreeui_rs_core::queue::persistence::queue_backup_path(&queue_file);
        for path in [&queue_file, &queue_backup] {
            if let Err(error) = std::fs::remove_file(path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(format!(
                    "无法清理分段自检残留队列 {}：{error}",
                    path.display()
                ));
            }
        }
        let programs = FeatureProgramsTable::all_same(
            environment.paths.ffmpeg.clone(),
            environment.paths.ffprobe.clone(),
        );
        let config = EngineConfig::new(
            platform_runner(),
            platform_feature_planner(programs.clone()),
            data,
        )
        .with_feature_programs(programs)
        .with_tick(Duration::from_millis(20));
        let (commands, events) = QueueEngine::start(config);
        let preset = build_segment_preset(&environment);
        let video_encoder = preset.video_encoder_codec.clone();
        let audio_encoder = preset.audio_encoder_id.clone();
        commands
            .send(QueueCommand::AddPreset {
                name: "分段自检".to_owned(),
                input: source.clone(),
                output: output.clone(),
                output_auto_named: false,
                preset: Box::new(preset),
                allow_auto_start: true,
            })
            .map_err(|error| format!("发送分段自检 AddPreset 失败：{error}"))?;

        let deadline = Instant::now() + Duration::from_secs(180);
        let mut latest: Vec<TaskSummary> = Vec::new();
        let mut log_text = String::new();
        loop {
            if Instant::now() >= deadline {
                let _ = commands.send(QueueCommand::Shutdown { stop_running: true });
                return Err(format!(
                    "分段自检超时；最后快照：{}；日志尾部：{}",
                    summarize_snapshot(&latest),
                    log_text_tail(&log_text)
                ));
            }
            while let Ok(event) = events.try_recv() {
                match event {
                    QueueEvent::Snapshot(summaries) => latest = summaries,
                    QueueEvent::TaskLog { entries, reset, .. } => {
                        if reset {
                            log_text.clear();
                        }
                        for entry in entries {
                            log_text.push_str(&entry.text);
                            log_text.push('\n');
                        }
                    }
                    _ => {}
                }
            }
            if let Some(failed) = latest.iter().find(|task| task.state == TaskState::Error) {
                let _ = commands.send(QueueCommand::Shutdown { stop_running: true });
                return Err(format!(
                    "分段自检任务失败：{}（{}）；日志尾部：{}",
                    failed.name,
                    failed.step_display,
                    log_text_tail(&log_text)
                ));
            }
            if let Some(stopped) = latest.iter().find(|task| task.state == TaskState::Stopped) {
                let _ = commands.send(QueueCommand::Shutdown { stop_running: true });
                return Err(format!(
                    "分段自检任务被意外停止：{}（{}）",
                    stopped.name, stopped.step_display
                ));
            }
            if !latest.is_empty()
                && latest.iter().all(|task| task.state == TaskState::Completed)
                && log_text.contains("任务完成")
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        // 收尾：关闭引擎并等待 Finished。
        commands
            .send(QueueCommand::Shutdown {
                stop_running: false,
            })
            .map_err(|error| format!("发送分段自检 Shutdown 失败：{error}"))?;
        let shutdown_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < shutdown_deadline {
            if let Ok(QueueEvent::Finished { .. }) = events.recv_timeout(Duration::from_millis(50))
            {
                break;
            }
        }

        // 输出/帧数/音频/时长断言。
        if !output.is_file() {
            return Err(format!("分段输出不存在：{}", output.display()));
        }
        let size_bytes = std::fs::metadata(&output)
            .map_err(|error| format!("读取分段输出大小失败（{}）：{error}", output.display()))?
            .len();
        if size_bytes == 0 {
            return Err(format!("分段输出为空：{}", output.display()));
        }
        let output_media = probe_media(&environment, &output)?;
        let output_duration = output_media
            .duration_seconds()
            .ok_or_else(|| format!("分段输出 {} 缺少时长", output.display()))?;
        if (output_duration - source_duration).abs() > 1.0 {
            return Err(format!(
                "分段输出时长异常：{output_duration:.3}s（源 {source_duration:.3}s）"
            ));
        }
        let output_frames = count_video_frames(&environment, &output)?;
        if output_frames != source_frames {
            return Err(format!(
                "分段输出帧数异常：{output_frames}（源 {source_frames} 帧）"
            ));
        }
        let has_video = output_media.primary_video().is_some();
        let has_audio = output_media.audio_streams().next().is_some();
        if !has_video {
            return Err(format!("分段输出 {} 没有视频流", output.display()));
        }
        if !has_audio {
            return Err(format!("分段输出 {} 没有音频流", output.display()));
        }
        if !log_text.contains("任务完成") {
            return Err(format!(
                "分段任务日志缺少正常完成信息：{}",
                log_text_tail(&log_text)
            ));
        }
        // 成功输出后不得残留 `.3fui-*` 检查点或 `writing.mp4`。
        let residual = collect_segment_residues(&dir);
        let checkpoint_clean = !residual.iter().any(|path| {
            Path::new(path)
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".3fui-"))
        });
        let writing_clean = !residual.iter().any(|path| {
            Path::new(path).file_name().and_then(|name| name.to_str()) == Some("writing.mp4")
        });
        if !residual.is_empty() {
            return Err(format!("分段成功输出后存在残留：{residual:?}"));
        }

        Ok(json!({
            "source": source.display().to_string(),
            "output": output.display().to_string(),
            "outputSizeBytes": size_bytes,
            "videoEncoder": video_encoder,
            "audioEncoder": audio_encoder,
            "ffmpegVersion": environment.caps.version.to_string(),
            "sourceDurationSecs": round_to(source_duration, 3),
            "outputDurationSecs": round_to(output_duration, 3),
            "expectedFrames": SEGMENT_SOURCE_FRAMES,
            "sourceFrames": source_frames,
            "frames": output_frames,
            "hasVideo": has_video,
            "hasAudio": has_audio,
            "logHasCompletion": true,
            "checkpointClean": checkpoint_clean,
            "writingMp4Clean": writing_clean,
            "residualEntries": residual,
        }))
    }
}

// ---------------------------------------------------------------------------
// 工具函数
// ---------------------------------------------------------------------------

/// 构造自检用预设（指定视频编码器）：输出容器/编码器/质量控制方式。
fn build_preset_with_video(environment: &Environment, video: VideoEncoderChoice) -> PresetV6 {
    let mut preset = PresetV6::default();
    preset.output_container = "mkv".to_owned();
    preset.video_encoder_type = VideoEncoderType::Video;
    preset.video_encoder_codec = video.display_name.to_owned();
    preset.video_encoder_preset = video.preset.to_owned();
    if video.supports_crf {
        preset.video_quality_control_mode = QualityControlMode::Crf;
        preset.video_quality_param_name = "-crf".to_owned();
        // CRF 40：自检用高速/低质量档，PSNR/SSIM 仍应有有效数值。
        preset.video_quality_value = "40".to_owned();
    } else {
        preset.video_quality_control_mode = QualityControlMode::NotSelected;
    }
    preset.audio_encoder_id = environment.audio_encoder_id.to_owned();
    preset
}

/// 构造自检用预设：使用环境选择的视频编码器。
fn build_preset(environment: &Environment) -> PresetV6 {
    build_preset_with_video(environment, environment.video)
}

/// 分段自检视频编码器选择：libx264 可用时优先，否则沿用环境选择的编码器。
///
/// 不静默跳过：若最终编码器/容器组合不支持分段，`run_segmented` 会失败并报告。
fn segment_video_encoder(
    encoders: &HashSet<String>,
    fallback: VideoEncoderChoice,
) -> VideoEncoderChoice {
    if encoders.contains("libx264")
        && let Some(choice) = VIDEO_ENCODER_CANDIDATES
            .into_iter()
            .find(|candidate| candidate.display_name == "libx264")
    {
        return choice;
    }
    fallback
}

/// 分段自检预设：正常输出 + 分段 1 分钟 + 输入要求「任何长度」+ 选定音视频编码器。
fn build_segment_preset(environment: &Environment) -> PresetV6 {
    let video = segment_video_encoder(&environment.caps.encoders, environment.video);
    let mut preset = build_preset_with_video(environment, video);
    preset.output_container = "mkv".to_owned();
    preset.video_segment_minutes = 1;
    preset.video_segment_min_minutes = 0;
    preset
}

/// 分段自检工作子目录（`<work_dir>/segmented`）。
fn segment_work_dir(work_dir: &Path) -> PathBuf {
    work_dir.join("segmented")
}

/// 递归收集分段残留：检查点目录 `.3fui-*` 与临时段 `writing.mp4`。
fn collect_segment_residues(dir: &Path) -> Vec<String> {
    fn walk(dir: &Path, depth: usize, output: &mut Vec<String>) {
        if depth > 8 {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_residue = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".3fui-") || name == "writing.mp4");
            if is_residue {
                output.push(path.to_string_lossy().into_owned());
            }
            if path.is_dir() {
                walk(&path, depth + 1, output);
            }
        }
    }
    let mut residues = Vec::new();
    walk(dir, 0, &mut residues);
    residues.sort();
    residues
}

/// 清理分段自检子目录内上次运行留下的检查点/临时段（仅本自检专用子目录）。
fn clean_segment_residues(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_residue = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with(".3fui-") || name == "writing.mp4");
        if !is_residue {
            continue;
        }
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        } else {
            let _ = std::fs::remove_file(&path);
        }
    }
}

/// ffprobe 统计视频帧数（`-count_frames`；输出与源帧数比对用）。
fn count_video_frames(environment: &Environment, path: &Path) -> Result<u64, String> {
    let argv = vec![
        "-v".to_owned(),
        "error".to_owned(),
        "-select_streams".to_owned(),
        "v:0".to_owned(),
        "-count_frames".to_owned(),
        "-show_entries".to_owned(),
        "stream=nb_read_frames".to_owned(),
        "-of".to_owned(),
        "default=noprint_wrappers=1:nokey=1".to_owned(),
        path.to_string_lossy().into_owned(),
    ];
    let output = run_checked(
        &environment.paths.ffprobe,
        &argv,
        &format!("ffprobe 统计帧数 {}", path.display()),
    )?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(|line| line.trim().parse::<u64>().ok())
        .ok_or_else(|| {
            format!(
                "ffprobe 帧数输出无法解析（{}）：{}",
                path.display(),
                text.trim()
            )
        })
}

/// 日志尾部若干行（错误诊断用）。
fn log_text_tail(text: &str) -> String {
    let tail: Vec<&str> = text.lines().rev().take(12).collect();
    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// 执行命令并检查退出码；失败时给出 stderr 尾部。
fn run_checked(program: &Path, args: &[String], what: &str) -> Result<Output, String> {
    let output = crate::command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{what} 启动失败（{}）：{error}", program.display()))?;
    if !output.status.success() {
        return Err(format!(
            "{what} 失败（退出码 {:?}）：\n{}",
            output.status.code(),
            stderr_tail(&output)
        ));
    }
    Ok(output)
}

/// 执行 core 生成的工具命令（ffmpeg/ffprobe 用环境里的绝对路径）。
fn run_tool(environment: &Environment, command: &ToolCommand) -> Result<Output, String> {
    let program = match command.program {
        ToolProgram::Ffmpeg => &environment.paths.ffmpeg,
        ToolProgram::Ffprobe => &environment.paths.ffprobe,
    };
    let output = crate::command::new(program)
        .args(&command.argv)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("执行工具命令失败（{}）：{error}", command.description()))?;
    if !output.status.success() {
        return Err(format!(
            "工具命令失败（退出码 {:?}）：{}\n命令：{}",
            output.status.code(),
            stderr_tail(&output),
            command.display()
        ));
    }
    Ok(output)
}

/// ffprobe 媒体信息（JSON）。
fn probe_media(environment: &Environment, path: &Path) -> Result<MediaInfo, String> {
    let argv = ffmpegfreeui_rs_core::probe::commands::media_info_args(path);
    let output = run_checked(
        &environment.paths.ffprobe,
        &argv,
        &format!("ffprobe 探测 {}", path.display()),
    )?;
    let text = String::from_utf8_lossy(&output.stdout);
    parse_media_info_json(&text)
        .map_err(|error| format!("解析 ffprobe 输出失败（{}）：{error}", path.display()))
}

/// stderr 末尾若干行（错误诊断用）。
fn stderr_tail(output: &Output) -> String {
    let text = String::from_utf8_lossy(&output.stderr);
    let tail: Vec<&str> = text.lines().rev().take(8).collect();
    tail.into_iter().rev().collect::<Vec<_>>().join("\n")
}

fn round_to(value: f64, digits: u32) -> f64 {
    if !value.is_finite() {
        return 0.0;
    }
    let factor = 10f64.powi(i32::try_from(digits).unwrap_or(0));
    (value * factor).round() / factor
}

fn summarize_snapshot(tasks: &[TaskSummary]) -> String {
    tasks
        .iter()
        .map(|task| {
            format!(
                "{}={}/{:.0}%",
                task.name,
                task.state.label_zh(),
                task.progress.percent * 100.0
            )
        })
        .collect::<Vec<_>>()
        .join("，")
}

/// 各段摘要行（中文摘要输出用）。
fn summarize_section(key: &str, details: &Value) -> Option<String> {
    match key {
        "workdir" => details
            .get("path")
            .and_then(Value::as_str)
            .map(str::to_owned),
        "environment" => Some(format!(
            "ffmpeg {}，视频编码器 {}，音频编码器 {}",
            details
                .get("ffmpegVersion")
                .and_then(Value::as_str)
                .unwrap_or("?"),
            details
                .get("videoEncoder")
                .and_then(Value::as_str)
                .unwrap_or("?"),
            details
                .get("audioEncoder")
                .and_then(Value::as_str)
                .unwrap_or("?")
        )),
        "prepare" => details
            .get("count")
            .and_then(Value::as_u64)
            .map(|count| format!("生成 {count} 个测试素材（含中文/空格路径）")),
        "queue" => Some(format!(
            "{} 个任务完成，最大并发 {}，进度事件 {}，暂停 {}ms 内进度冻结={}（对照活动 {} 次）",
            details.get("tasks").and_then(Value::as_u64).unwrap_or(0),
            details
                .get("maxConcurrent")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            details
                .get("progressEvents")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            details
                .get("pause")
                .and_then(|pause| pause.get("pausedMs"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
            details
                .get("pauseProgressFrozen")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            details
                .get("pause")
                .and_then(|pause| pause.get("concurrentActivityEvents"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
        )),
        "quality" => {
            let metrics = details.get("metrics")?.as_object()?;
            let mut parts = Vec::new();
            for (name, value) in metrics {
                if let Some(summary) = value.get("summary").and_then(Value::as_f64) {
                    parts.push(format!("{name}={summary:.4}"));
                }
            }
            Some(parts.join("，"))
        }
        "bitrate" => Some(format!(
            "平均 {:.2} kbps，采样点 {}，时长 {:.2}s",
            details
                .get("avgKbps")
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            details.get("points").and_then(Value::as_u64).unwrap_or(0),
            details
                .get("durationSecs")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        )),
        "mux" => Some(format!(
            "输出存在（{} 字节），视频 {} 流 / 音频 {} 流",
            details
                .get("sizeBytes")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            details
                .get("videoStreams")
                .and_then(Value::as_u64)
                .unwrap_or(0),
            details
                .get("audioStreams")
                .and_then(Value::as_u64)
                .unwrap_or(0)
        )),
        "extract" => Some(format!(
            "抽取音频（codec={}，{} 字节）",
            details.get("codec").and_then(Value::as_str).unwrap_or("?"),
            details
                .get("sizeBytes")
                .and_then(Value::as_u64)
                .unwrap_or(0)
        )),
        "segmented" => Some(format!(
            "{} 帧/音频={}（{} + {}，FFmpeg {}），检查点/临时段残留=0",
            details.get("frames").and_then(Value::as_u64).unwrap_or(0),
            details
                .get("hasAudio")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            details
                .get("videoEncoder")
                .and_then(Value::as_str)
                .unwrap_or("?"),
            details
                .get("audioEncoder")
                .and_then(Value::as_str)
                .unwrap_or("?"),
            details
                .get("ffmpegVersion")
                .and_then(Value::as_str)
                .unwrap_or("?")
        )),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 自检数据目录归属校验：只清理自检自己创建的目录，绝不误删用户队列
// ---------------------------------------------------------------------------

#[cfg(test)]
mod self_test_data_root_tests {
    use super::REPORT_FILE;
    use super::{
        SELF_TEST_DATA_SUBDIR, SELF_TEST_OWNER_MARKER, prepare_self_test_data_root, run_self_test,
    };
    use ffmpegfreeui_rs_core::queue::{persistence::queue_backup_path, queue_file_path};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::SystemTime::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-selftest-{tag}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    #[cfg(unix)]
    #[test]
    fn self_test_uses_feature_table() {
        use super::resolve_self_test_paths;
        use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
        use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;
        use std::os::unix::fs::PermissionsExt;

        let root = temp_dir("feature-table");
        let primary = root.join("primary");
        let other = root.join("other");
        for dir in [&primary, &other] {
            std::fs::create_dir_all(dir).expect("创建目录");
            for name in ["ffmpeg", "ffprobe"] {
                let path = dir.join(name);
                std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("写假可执行文件");
                let mut permissions = std::fs::metadata(&path).expect("元数据").permissions();
                permissions.set_mode(0o755);
                std::fs::set_permissions(&path, permissions).expect("设置权限");
            }
        }
        let primary_text = primary.to_string_lossy().into_owned();
        let other_text = other.to_string_lossy().into_owned();
        let mut settings = FfmpegVersionSettings::default();
        settings.set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&primary_text));
        settings.set_feature_dir(FfmpegFeature::MediaInfo, Some(&other_text));
        let paths = resolve_self_test_paths(&settings, &root);
        assert_eq!(paths.ffmpeg, primary.join("ffmpeg"));
        assert_eq!(paths.ffprobe, primary.join("ffprobe"));
        let source = include_str!("self_test.rs");
        assert!(
            source.contains("resolve_feature"),
            "自检必须走按功能解析（Primary）"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fresh_dir_is_created_with_owner_marker() {
        let work = temp_dir("fresh");
        let data = prepare_self_test_data_root(&work).expect("空目录应可初始化");
        assert!(data.root.is_dir(), "应创建 <dir>/self-test/data");
        assert!(
            data.root.ends_with("self-test/data") || data.root.ends_with("self-test\\data"),
            "自检数据目录必须是 <dir>/self-test/data，实际 {}",
            data.root.display()
        );
        assert!(
            data.root.join(SELF_TEST_OWNER_MARKER).is_file(),
            "应写入归属标记"
        );
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn owned_dir_clears_stale_queue_but_keeps_marker() {
        let work = temp_dir("owned");
        let data = prepare_self_test_data_root(&work).expect("首次初始化");
        let queue = queue_file_path(&data);
        let backup = queue_backup_path(&queue);
        std::fs::write(&queue, b"{}").expect("写残留队列");
        std::fs::write(&backup, b"{}").expect("写残留备份");

        let data_again = prepare_self_test_data_root(&work).expect("带归属标记的目录应可复用");
        assert!(
            !queue_file_path(&data_again).exists(),
            "残留 QueueTasks.json 应被清理"
        );
        assert!(
            !queue_backup_path(&queue_file_path(&data_again)).exists(),
            "残留 .bak 应被清理"
        );
        assert!(
            data_again.root.join(SELF_TEST_OWNER_MARKER).is_file(),
            "归属标记应保留"
        );
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn foreign_non_empty_dir_is_rejected_with_chinese_hint() {
        let work = temp_dir("foreign");
        let foreign = work.join(SELF_TEST_DATA_SUBDIR);
        std::fs::create_dir_all(&foreign).expect("创建外来目录");
        std::fs::write(foreign.join("QueueTasks.json"), b"{\"tasks\":[]}").expect("写用户队列");

        let error = prepare_self_test_data_root(&work).expect_err("无标记的非空目录必须拒绝");
        assert!(error.contains("自检数据目录"), "{error}");
        assert!(error.contains("不是自检创建"), "{error}");
        assert!(
            foreign.join("QueueTasks.json").is_file(),
            "拒绝时不得删除用户队列"
        );
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn empty_foreign_dir_is_allowed_and_adopted() {
        let work = temp_dir("empty");
        std::fs::create_dir_all(work.join("self-test").join("data")).expect("创建空目录");
        let data = prepare_self_test_data_root(&work).expect("空目录可直接采用");
        assert!(data.root.join(SELF_TEST_OWNER_MARKER).is_file());
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn run_refuses_foreign_non_empty_data_root_before_writing_anything() {
        let work = temp_dir("guard-run");
        let foreign = work.join(SELF_TEST_DATA_SUBDIR);
        std::fs::create_dir_all(&foreign).expect("创建外来目录");
        std::fs::write(foreign.join("QueueTasks.json"), b"{\"tasks\":[]}").expect("写用户队列");
        let sentinel = foreign.join("用户哨兵.txt");
        std::fs::write(&sentinel, b"keep").expect("写哨兵文件");

        let report = run_self_test(&work);

        assert!(!report.ok, "外来非空数据目录必须拒绝运行自检");
        assert!(
            report
                .failures
                .iter()
                .any(|failure| failure.contains("数据目录")),
            "失败原因应指明数据目录归属：{:?}",
            report.failures
        );
        assert!(
            !work.join(REPORT_FILE).exists(),
            "拒绝时不得写入自检报告（不污染被拒绝的目录）"
        );
        assert!(
            !work.join("outputs").exists(),
            "拒绝时不得创建 outputs 目录"
        );
        assert!(!work.join("media").exists(), "拒绝时不得创建 media 目录");
        assert!(
            foreign.join("QueueTasks.json").is_file(),
            "拒绝时不得删除用户队列"
        );
        assert!(sentinel.is_file(), "拒绝时不得删除用户哨兵文件");
        assert!(
            !foreign.join(SELF_TEST_OWNER_MARKER).exists(),
            "拒绝时不得给外来目录写归属标记"
        );
        let _ = std::fs::remove_dir_all(&work);
    }

    /// 自检 `segmented` 段的结构与纯逻辑（e2e 运行真实 ffmpeg 验证整段）。
    #[test]
    fn self_test_segmented_section() {
        use super::{
            Environment, SEGMENT_SOURCE_FRAMES, SEGMENT_SOURCE_SECONDS, SELF_TEST_SECTION_TITLES,
            VideoEncoderChoice, build_segment_preset, collect_segment_residues,
            segment_video_encoder, segment_work_dir,
        };
        use crate::ffmpeg::{FfmpegCapabilities, FfmpegPaths, FfmpegVersion};
        use ffmpegfreeui_rs_core::preset::{EditMethod, OutputFileParamUsage};
        use std::collections::HashSet;

        // 报告标题必须包含 segmented（e2e required 与摘要输出依赖它）。
        assert!(
            SELF_TEST_SECTION_TITLES
                .iter()
                .any(|(key, _)| *key == "segmented"),
            "自检段标题必须包含 segmented：{SELF_TEST_SECTION_TITLES:?}"
        );
        // 源素材必须长于 1 分钟，才能触发真实分段（>60s）。
        assert_eq!(SEGMENT_SOURCE_FRAMES, 61);
        assert_eq!(SEGMENT_SOURCE_SECONDS, 61.0);

        let fallback = VideoEncoderChoice {
            display_name: "libsvtav1",
            preset: "4",
            supports_crf: true,
        };
        let encoders = |names: &[&str]| -> HashSet<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        // libx264 可用时优先；否则回退环境选择的编码器（不静默更换/跳过）。
        assert_eq!(
            segment_video_encoder(&encoders(&["libx264"]), fallback).display_name,
            "libx264",
            "libx264 可用时应优先用于分段自检"
        );
        assert_eq!(
            segment_video_encoder(&encoders(&["libsvtav1"]), fallback).display_name,
            "libsvtav1",
            "libx264 不可用时必须沿用环境选择的编码器"
        );

        let environment = Environment {
            paths: FfmpegPaths {
                ffmpeg: std::path::PathBuf::from("/tools/ffmpeg"),
                ffprobe: std::path::PathBuf::from("/tools/ffprobe"),
                ffplay: None,
            },
            caps: FfmpegCapabilities {
                version: FfmpegVersion::new(9, 0, 0),
                raw_version: String::new(),
                encoders: encoders(&["libx264", "aac"]),
                filters: HashSet::new(),
                hwaccels: HashSet::new(),
                formats: HashSet::new(),
                probed_at: 0,
                executable: std::path::PathBuf::from("/tools/ffmpeg"),
            },
            video: fallback,
            audio_encoder_id: "aac.native",
            audio_encoder_name: "aac",
        };
        let preset = build_segment_preset(&environment);
        assert_eq!(preset.video_segment_minutes, 1, "自检分段时长 = 1 分钟");
        assert_eq!(
            preset.video_segment_min_minutes, 0,
            "自检输入要求 = 任何长度"
        );
        assert_eq!(
            preset.output_file_param_usage,
            OutputFileParamUsage::Normal,
            "自检必须是正常输出（单次标准编码）"
        );
        assert_eq!(preset.output_container, "mkv");
        assert_eq!(preset.video_encoder_codec, "libx264");
        assert_eq!(preset.audio_encoder_id, "aac.native");
        assert_eq!(preset.clip_method, EditMethod::UnknownMethod);
        assert!(
            ffmpegfreeui_rs_core::segment::conflict(&preset).is_none(),
            "自检分段预设不得存在冲突"
        );

        // 残留检测：以 `.3fui-*` 与 `writing.mp4` 为准，成功任务不应有任何残留。
        let root = temp_dir("segmented-residue");
        let work = segment_work_dir(&root);
        std::fs::create_dir_all(&work).expect("创建分段自检目录");
        assert!(
            collect_segment_residues(&work).is_empty(),
            "干净目录不应报告残留"
        );
        let checkpoint = work.join(".3fui-0123456789ABCDEF0123456789ABCDEF");
        std::fs::create_dir_all(&checkpoint).expect("创建检查点目录");
        std::fs::write(checkpoint.join("writing.mp4"), b"partial").expect("写临时段");
        let residues = collect_segment_residues(&work);
        assert!(
            residues
                .iter()
                .any(|path| path.contains(".3fui-0123456789ABCDEF")),
            "必须识别 .3fui-* 残留：{residues:?}"
        );
        assert!(
            residues.iter().any(|path| path.ends_with("writing.mp4")),
            "必须识别 writing.mp4 残留：{residues:?}"
        );
        std::fs::remove_dir_all(&checkpoint).expect("删除检查点目录");
        assert!(
            collect_segment_residues(&work).is_empty(),
            "清理后不应报告残留"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
