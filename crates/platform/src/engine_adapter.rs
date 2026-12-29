//! 队列引擎的生产适配器（计划 接线）。
//!
//! `ffmpegfreeui_rs_core::queue` 的调度引擎只定义**端口 trait**（`ProcessRunner`/`ChildHandle`/
//! `PlanProvider`），不依赖 platform。本模块把 platform 的生产实现接上：
//!
//! 1. [`SystemProcessRunner`] 实现 `ffmpegfreeui_rs_core::queue::ProcessRunner`：把 core 端口的
//!    `SpawnSpec` 映射为 `platform::process::SpawnSpec`，把 `platform::process::LineEvent`
//!    转发/转换为 core 的 `LineEvent`，控制操作（暂停/恢复/终止/收尸）直接委托 platform；
//! 2. [`CorePlanProvider`] 实现 `ffmpegfreeui_rs_core::queue::PlanProvider`：`plan` 调
//!    `core::command::generate_plan`，`probe_duration` 调
//!    `core::command::probe_duration_command`，并把 `command::GeneratedStage` 映射为
//!    引擎端口 `queue::GeneratedStage`（按任务功能补上 ffmpeg/ffprobe 路径）。
//!
//! app 组装示例：
//! ```no_run
//! # use std::sync::Arc;
//! # use ffmpegfreeui_rs_core::settings::DataPaths;
//! # use ffmpegfreeui_rs_core::queue::EngineConfig;
//! # use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;
//! # use ffmpegfreeui_rs_platform::engine_adapter::{platform_feature_planner, platform_runner};
//! # let paths = FfmpegPaths { ffmpeg: "/usr/bin/ffmpeg".into(), ffprobe: "/usr/bin/ffprobe".into(), ffplay: None };
//! # let data = DataPaths::resolve(None);
//! let programs = ffmpegfreeui_rs_core::ffmpeg::FeatureProgramsTable::all_same(paths.ffmpeg.clone(), paths.ffprobe.clone());
//! let config = EngineConfig::new(platform_runner(), platform_feature_planner(programs.clone()), data)
//!     .with_feature_programs(programs);
//! // let (commands, events) = ffmpegfreeui_rs_core::queue::QueueEngine::start(config);
//! ```

use std::path::Path;
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_core::command::{
    GeneratedStage as CommandGeneratedStage, ProcessProgram, generate_plan, probe_duration_command,
};
use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::queue::{
    ChildHandle as QueueChildHandle, CommandPlan as QueueCommandPlan, ExitInfo as QueueExitInfo,
    GeneratedStage as QueueGeneratedStage, LineEvent as QueueLineEvent, PlanProvider,
    ProcessAffinityError as QueueProcessAffinityError, ProcessError as QueueProcessError,
    ProcessRunner as QueueProcessRunner, SpawnSpec as QueueSpawnSpec,
};

use crate::ffmpeg::FfmpegPaths;
use crate::process::{
    ChildHandle as PlatformChildHandle, LineEvent as PlatformLineEvent,
    ProcessError as PlatformProcessError, ProcessRunner as PlatformProcessRunner,
    SpawnSpec as PlatformSpawnSpec, SystemProcessRunner,
};

/// 默认帧服务器脚本后缀（与 3FUI 生成脚本文件名的后缀语义一致）。
pub const DEFAULT_SCRIPT_SUFFIX: &str = "3fui-v6";

/// 子进程已退出后等待 stdout/stderr 转发线程排空的宽限。
///
/// 引擎以 `try_wait` 判定阶段结束，随后只用 `try_recv` 排空输出；必须等转发线程把
/// 最后几行送完再报告退出。宽限避免后代进程仍持有管道时永远等不到 EOF 而挂死。
const EXIT_DRAIN_GRACE: Duration = Duration::from_secs(1);

/// 启动队列引擎线程所需的进程端口（生产实现）。
pub fn platform_runner() -> Arc<dyn QueueProcessRunner> {
    Arc::new(SystemProcessRunner)
}

/// 启动队列引擎线程所需的计划端口（生产实现，使用给定 ffmpeg/ffprobe 路径）。
pub fn platform_planner(paths: &FfmpegPaths) -> Arc<dyn PlanProvider> {
    Arc::new(CorePlanProvider::new(paths))
}

/// 按功能表启动的计划端口（生产实现；队列/自检使用 resolver 产出的 8 功能表）。
pub fn platform_feature_planner(programs: FeatureProgramsTable) -> Arc<dyn PlanProvider> {
    Arc::new(CorePlanProvider::from_feature_table(programs))
}

// ---------------------------------------------------------------------------
// 进程端口适配
// ---------------------------------------------------------------------------

/// 把 core 引擎端口的 `SpawnSpec` 适配到 platform 进程运行器。
///
/// 直接为 [`SystemProcessRunner`] 实现 `ffmpegfreeui_rs_core::queue::ProcessRunner`，
/// app 侧可用 `Arc::new(SystemProcessRunner)` 或 [`platform_runner`]。
impl QueueProcessRunner for SystemProcessRunner {
    fn spawn(&self, spec: QueueSpawnSpec) -> Result<Box<dyn QueueChildHandle>, QueueProcessError> {
        let platform_spec = PlatformSpawnSpec {
            program: spec.program,
            argv: spec.argv,
            cwd: spec.cwd,
            // 引擎进度解析只看 stderr；`-progress pipe:1` 的 stdout 进度由队列后续扩展。
            extra_redirect_progress: false,
        };
        let child = <SystemProcessRunner as PlatformProcessRunner>::spawn(self, platform_spec)
            .map_err(map_process_error)?;
        Ok(Box::new(AdapterChildHandle::new(child)))
    }
}

/// core 端口 `ChildHandle` 的 platform 实现：行事件转换为 core 类型后转发。
pub struct AdapterChildHandle {
    child: PlatformChildHandle,
    stdout_events: crossbeam_channel::Receiver<QueueLineEvent>,
    stderr_events: crossbeam_channel::Receiver<QueueLineEvent>,
    /// stdout 转发线程（detach 时等待其退出）。
    stdout_thread: Option<JoinHandle<()>>,
    /// stderr 转发线程（detach 时等待其退出）。
    stderr_thread: Option<JoinHandle<()>>,
    pid: u32,
    /// 已 detach：不再终止/收尸子进程，不再转发事件。
    detached: bool,
    /// 观察到平台子进程退出、但转发线程尚未排空时的等待截止时间。
    exit_drain_deadline: Option<Instant>,
}

impl AdapterChildHandle {
    fn new(child: PlatformChildHandle) -> Self {
        Self::new_with_forward_delay(child, Duration::ZERO)
    }

    /// 构造适配器句柄；`forward_delay` 为测试注入的转发线程启动延迟（生产恒为 0）。
    fn new_with_forward_delay(mut child: PlatformChildHandle, forward_delay: Duration) -> Self {
        let pid = child.pid();
        let (stdout_events, stdout_thread) =
            forward_events(child.take_stdout_events(), "stdout", forward_delay);
        let (stderr_events, stderr_thread) =
            forward_events(child.take_stderr_events(), "stderr", forward_delay);
        Self {
            child,
            stdout_events,
            stderr_events,
            stdout_thread,
            stderr_thread,
            pid,
            detached: false,
            exit_drain_deadline: None,
        }
    }

    /// 两条转发线程是否都已结束（此后通道不会再出现新行）。
    fn forwarders_finished(&self) -> bool {
        self.stdout_thread
            .as_ref()
            .is_none_or(|thread| thread.is_finished())
            && self
                .stderr_thread
                .as_ref()
                .is_none_or(|thread| thread.is_finished())
    }

    /// detach 后不再终止进程；供测试/调试查询。
    pub fn is_detached(&self) -> bool {
        self.detached
    }
}

impl QueueChildHandle for AdapterChildHandle {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn stdout_lines(&self) -> &crossbeam_channel::Receiver<QueueLineEvent> {
        &self.stdout_events
    }

    fn stderr_lines(&self) -> &crossbeam_channel::Receiver<QueueLineEvent> {
        &self.stderr_events
    }

    fn try_wait(&mut self) -> Result<Option<QueueExitInfo>, QueueProcessError> {
        let Some(status) = self.child.try_wait().map_err(map_process_error)? else {
            return Ok(None);
        };
        if !self.forwarders_finished() {
            // 平台子进程退出不等于行已送达：读取线程/转发线程可能还在送最后几行。
            // 等转发线程结束再报告退出；超过宽限则保留旧的“进程退出即可判定”语义。
            let deadline = *self
                .exit_drain_deadline
                .get_or_insert_with(|| Instant::now() + EXIT_DRAIN_GRACE);
            if Instant::now() < deadline {
                return Ok(None);
            }
        }
        Ok(Some(QueueExitInfo::from_code(status.code())))
    }

    fn wait(&mut self) -> Result<QueueExitInfo, QueueProcessError> {
        self.child
            .wait()
            .map(|status| QueueExitInfo::from_code(status.code()))
            .map_err(map_process_error)
    }

    fn suspend(&mut self) -> Result<(), QueueProcessError> {
        self.child.suspend().map_err(map_process_error)
    }

    fn resume(&mut self) -> Result<(), QueueProcessError> {
        self.child.resume().map_err(map_process_error)
    }

    fn terminate_tree(&mut self, grace: std::time::Duration) -> Result<(), QueueProcessError> {
        self.child.terminate_tree(grace).map_err(map_process_error)
    }

    /// 整棵进程树绑定处理器核心：平台层负责 Job 亲和 / 逐进程
    /// 设置 + `GetProcessAffinityMask` 回读校验，失败信息由引擎写任务日志 + stderr。
    fn set_affinity(&mut self, cores: &[u32]) -> Result<u64, QueueProcessAffinityError> {
        self.child.set_affinity(cores)
    }

    /// 放弃控制（引擎 `ShutdownMode::Detach`）：
    ///
    /// 1. 平台句柄 `detach`：请求 stdout/stderr 读取线程停止并 join，标记不再收尸/终止；
    /// 2. 平台读线程退出后，本适配器的转发线程会因源通道断开而退出，这里 join 等待；
    /// 3. 清空 detach 前已缓冲的行，之后不再产生新事件（通道保持有效但断开）；
    /// 4. 不 `killpg`、不 `wait`，子进程（组）继续运行；返回 `true` 表示引擎可直接释放句柄。
    fn detach(&mut self) -> bool {
        if self.detached {
            return true;
        }
        self.detached = true;
        // 平台层先停读线程（有界 join），标记 detached（其 Drop 不再 terminate_tree）。
        self.child.detach();
        for thread in [self.stdout_thread.take(), self.stderr_thread.take()]
            .into_iter()
            .flatten()
        {
            join_forward_thread(thread);
        }
        // 丢弃 detach 之前已缓冲的事件：引擎退出路径不再消费这些行。
        while self.stdout_events.try_recv().is_ok() {}
        while self.stderr_events.try_recv().is_ok() {}
        true
    }
}

/// 有界 join 转发线程（平台读线程已停，源通道断开后转发线程应很快退出）。
fn join_forward_thread(thread: JoinHandle<()>) {
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    while !thread.is_finished() {
        if std::time::Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let _ = thread.join();
}

impl std::fmt::Debug for AdapterChildHandle {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AdapterChildHandle")
            .field("pid", &self.pid)
            .finish_non_exhaustive()
    }
}

/// platform 进程错误 → 引擎端口错误（保留中文消息）。
fn map_process_error(error: PlatformProcessError) -> QueueProcessError {
    let message = error.to_string();
    match &error {
        PlatformProcessError::Spawn { .. } => QueueProcessError::Spawn(message),
        PlatformProcessError::Wait { .. } => QueueProcessError::Wait(message),
        PlatformProcessError::NotRunning { .. }
        | PlatformProcessError::Signal { .. }
        | PlatformProcessError::KillTimeout { .. } => QueueProcessError::Operation(message),
    }
}

/// 把 platform 行事件转发为引擎端口行事件（额外线程保证 trait 的对象安全）。
fn forward_events(
    source: Option<std::sync::mpsc::Receiver<PlatformLineEvent>>,
    stream: &'static str,
    start_delay: Duration,
) -> (
    crossbeam_channel::Receiver<QueueLineEvent>,
    Option<JoinHandle<()>>,
) {
    let (sender, receiver) = crossbeam_channel::unbounded();
    let Some(source) = source else {
        return (receiver, None);
    };
    let spawned = std::thread::Builder::new()
        .name(format!("ffmpegfreeui-rs-adapter-{stream}"))
        .spawn(move || {
            if !start_delay.is_zero() {
                std::thread::sleep(start_delay);
            }
            while let Ok(event) = source.recv() {
                let converted = match event {
                    PlatformLineEvent::Line(text) => QueueLineEvent::Line(text),
                    PlatformLineEvent::Truncated {
                        text,
                        dropped_bytes,
                    } => QueueLineEvent::Truncated {
                        text,
                        dropped_bytes,
                    },
                    PlatformLineEvent::Error(message) => QueueLineEvent::Error(message),
                };
                if sender.send(converted).is_err() {
                    break;
                }
            }
        });
    match spawned {
        Ok(thread) => (receiver, Some(thread)),
        Err(error) => {
            eprintln!("[ffmpegfreeui-rs] 警告：无法创建队列引擎 {stream} 行事件转发线程：{error}");
            (receiver, None)
        }
    }
}

// ---------------------------------------------------------------------------
// 命令计划端口适配
// ---------------------------------------------------------------------------

/// 命令计划的生产实现：调用 `core::command::generate_plan` 并映射为引擎端口类型。
///
/// 8 功能路径表放在 [`RwLock`] 中，支持设置页运行中修改分配后由引擎
/// [`PlanProvider::update_feature_programs`] 热更新；否则后续任务仍会启动旧二进制。
#[derive(Debug, Clone)]
pub struct CorePlanProvider {
    programs: Arc<RwLock<FeatureProgramsTable>>,
    /// 帧服务器脚本后缀（3FUI `生成脚本文件名` 语义）。
    pub script_suffix: String,
}

impl CorePlanProvider {
    /// 由 ffmpeg/ffprobe 路径构造（脚本后缀用默认值）。
    pub fn new(paths: &FfmpegPaths) -> Self {
        Self::from_programs(paths.ffmpeg.clone(), paths.ffprobe.clone())
    }

    /// 由两个程序路径构造。
    pub fn from_programs(
        ffmpeg: impl Into<std::path::PathBuf>,
        ffprobe: impl Into<std::path::PathBuf>,
    ) -> Self {
        Self::from_feature_table(FeatureProgramsTable::all_same(ffmpeg, ffprobe))
    }

    /// 由 8 功能路径表构造。
    pub fn from_feature_table(programs: FeatureProgramsTable) -> Self {
        Self {
            programs: Arc::new(RwLock::new(programs)),
            script_suffix: DEFAULT_SCRIPT_SUFFIX.to_string(),
        }
    }

    /// 指定帧服务器脚本后缀。
    pub fn with_script_suffix(mut self, suffix: impl Into<String>) -> Self {
        self.script_suffix = suffix.into();
        self
    }

    /// 当前脚本后缀。
    pub fn script_suffix(&self) -> &str {
        &self.script_suffix
    }

    /// 当前 ffmpeg 路径（热重载最新值）。
    pub fn ffmpeg(&self) -> std::path::PathBuf {
        self.programs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(FfmpegFeature::PrimaryEncode)
            .ffmpeg
            .clone()
    }

    /// 当前 ffprobe 路径（热重载最新值）。
    pub fn ffprobe(&self) -> std::path::PathBuf {
        self.programs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(FfmpegFeature::PrimaryEncode)
            .ffprobe
            .clone()
    }

    /// 把 `command::GeneratedStage` 映射为引擎端口 `GeneratedStage`。
    pub fn map_stage(&self, stage: &CommandGeneratedStage) -> QueueGeneratedStage {
        self.map_stage_for(FfmpegFeature::PrimaryEncode, stage)
    }

    /// 把某功能的 `command::GeneratedStage` 映射为引擎端口 `GeneratedStage`。
    pub fn map_stage_for(
        &self,
        feature: FfmpegFeature,
        stage: &CommandGeneratedStage,
    ) -> QueueGeneratedStage {
        let programs = self
            .programs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let programs = programs.get(feature);
        map_command_stage(stage, &programs.ffmpeg, &programs.ffprobe)
    }
}

impl PlanProvider for CorePlanProvider {
    fn plan(
        &self,
        preset: &PresetV6,
        input: &Path,
        output: &Path,
        media_duration_seconds: Option<f64>,
    ) -> QueueCommandPlan {
        let plan = generate_plan(
            preset,
            input,
            output,
            media_duration_seconds,
            &self.script_suffix,
        );
        QueueCommandPlan {
            stages: plan
                .stages
                .iter()
                .map(|stage| self.map_stage(stage))
                .collect(),
        }
    }

    fn plan_with_scripts(
        &self,
        preset: &PresetV6,
        input: &Path,
        output: &Path,
        media_duration_seconds: Option<f64>,
        script_suffix: &str,
    ) -> QueueCommandPlan {
        self.plan_with_scripts_for(
            FfmpegFeature::PrimaryEncode,
            preset,
            input,
            output,
            media_duration_seconds,
            script_suffix,
        )
    }

    fn plan_with_scripts_for(
        &self,
        feature: FfmpegFeature,
        preset: &PresetV6,
        input: &Path,
        output: &Path,
        media_duration_seconds: Option<f64>,
        script_suffix: &str,
    ) -> QueueCommandPlan {
        let plan = generate_plan(preset, input, output, media_duration_seconds, script_suffix);
        let scripts = ffmpegfreeui_rs_core::command::frameserver::frameserver_script_paths(
            preset,
            input,
            script_suffix,
        );
        let mut stages: Vec<QueueGeneratedStage> = plan
            .stages
            .iter()
            .map(|stage| self.map_stage_for(feature, stage))
            .collect();
        // 帧服务器脚本是任务级临时产物（3FUI `编码任务_v6.vb:541,922-928` 在任务结束时删除）：
        // 挂到实际引用脚本的阶段，由引擎 `register_plan_temp` 登记到任务级 `TempCleanup`。
        if !scripts.is_empty() {
            for stage in &mut stages {
                if stage.argv.iter().any(|argument| {
                    scripts
                        .iter()
                        .any(|path| path.as_os_str() == argument.as_str())
                }) {
                    stage.temp_files = scripts.clone();
                }
            }
        }
        QueueCommandPlan { stages }
    }

    fn probe_duration(&self, input: &Path) -> QueueGeneratedStage {
        self.map_stage(&probe_duration_command(input))
    }

    fn probe_duration_for(&self, feature: FfmpegFeature, input: &Path) -> QueueGeneratedStage {
        self.map_stage_for(feature, &probe_duration_command(input))
    }

    fn update_programs(&self, ffmpeg: &Path, ffprobe: &Path) {
        *self
            .programs
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            FeatureProgramsTable::all_same(ffmpeg.to_path_buf(), ffprobe.to_path_buf());
    }

    fn update_feature_programs(&self, programs: &FeatureProgramsTable) {
        *self
            .programs
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = programs.clone();
    }
}

/// 把 `command::GeneratedStage` 映射为引擎端口 `queue::GeneratedStage`。
///
/// - `program`：`ffmpeg`/`ffprobe` 相对名替换为配置的绝对路径（引擎配置也持有路径，
///   这里显式写入避免两处配置不一致）；
/// - `display/argv/filter_graph/map_args/output_filter_args/needs_duration/note` 原样保留；
/// - `temp_*` 默认为空；帧服务器脚本这类**任务级**临时产物由
///   [`PlanProvider::plan_with_scripts`]（本文件 [`CorePlanProvider`]）在映射后补充，
///   引擎侧 `register_plan_temp` 会登记到任务级清理器。
pub fn map_command_stage(
    stage: &CommandGeneratedStage,
    ffmpeg: &Path,
    ffprobe: &Path,
) -> QueueGeneratedStage {
    QueueGeneratedStage {
        stage: stage.stage,
        program: match &stage.program {
            ProcessProgram::Ffmpeg => ffmpeg.to_path_buf(),
            ProcessProgram::Ffprobe => ffprobe.to_path_buf(),
        },
        display: stage.display.clone(),
        argv: stage.argv.clone(),
        filter_graph: stage.filter_graph.clone(),
        map_args: stage.map_args.clone(),
        output_filter_args: stage.output_filter_args.clone(),
        needs_duration: stage.needs_duration,
        note: stage.note.clone(),
        temp_files: Vec::new(),
        temp_prefixes: Vec::new(),
        temp_dirs: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// 测试：真实 sh 子进程 + 真实 generate_plan
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::ffmpeg::{FeaturePrograms, FfmpegFeature};
    use ffmpegfreeui_rs_core::preset::{CommandStage, EditMethod, PresetV6};
    use std::path::PathBuf;
    // 仅 Unix 测试（真实 `sh` 子进程 + /proc 状态）使用。
    #[cfg(unix)]
    use std::time::{Duration, Instant};

    #[cfg(unix)]
    fn proc_state(pid: u32) -> Option<char> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let index = text.rfind(')')?;
        text[index + 1..].trim_start().chars().next()
    }

    #[cfg(unix)]
    fn wait_for_state(pid: u32, expected: &[char], timeout: Duration) -> Option<char> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(state) = proc_state(pid)
                && expected.contains(&state)
            {
                return Some(state);
            }
            if Instant::now() >= deadline {
                return proc_state(pid);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    fn recv_lines(
        receiver: &crossbeam_channel::Receiver<QueueLineEvent>,
        timeout: Duration,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match receiver.recv_timeout(remaining) {
                Ok(event) => lines.push(event.text().to_string()),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => break,
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
            }
        }
        lines
    }

    #[cfg(unix)]
    #[test]
    fn adapter_waits_for_forwarded_output_before_reporting_exit() {
        let runner = SystemProcessRunner;
        let spec = PlatformSpawnSpec {
            program: "sh".into(),
            argv: vec![
                "-c".to_owned(),
                "printf 'out1\\nout2\\n'; printf 'err1\\n' 1>&2".to_owned(),
            ],
            cwd: None,
            extra_redirect_progress: false,
        };
        let child = <SystemProcessRunner as PlatformProcessRunner>::spawn(&runner, spec)
            .expect("应能启动 sh");
        // 转发线程延迟 500ms 启动（< 1s 收尾宽限）：子进程先退出，旧 try_wait 会立即报告退出。
        let mut adapter =
            AdapterChildHandle::new_with_forward_delay(child, Duration::from_millis(500));
        let deadline = Instant::now() + Duration::from_secs(5);
        let exit = loop {
            match adapter.try_wait().expect("try_wait 失败") {
                Some(exit) => break exit,
                None => {
                    assert!(Instant::now() < deadline, "应在宽限内报告退出");
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        };
        assert!(exit.success, "sh 应成功退出");
        let mut stdout = Vec::new();
        while let Ok(event) = adapter.stdout_lines().try_recv() {
            stdout.push(event.text().to_owned());
        }
        assert_eq!(
            stdout,
            ["out1", "out2"],
            "try_wait 报告退出时 stdout 必须已送完"
        );
        let mut stderr = Vec::new();
        while let Ok(event) = adapter.stderr_lines().try_recv() {
            stderr.push(event.text().to_owned());
        }
        assert_eq!(stderr, ["err1"], "try_wait 报告退出时 stderr 必须已送完");
    }

    #[cfg(unix)]
    #[test]
    fn runner_streams_lines_and_exit_code() {
        let runner = SystemProcessRunner;
        let spec = QueueSpawnSpec::new("sh").args([
            "-c",
            "printf 'out1\\rout2\\n'; printf 'err1\\n' 1>&2; exit 3",
        ]);
        let mut child = QueueProcessRunner::spawn(&runner, spec).expect("应能启动 sh");
        assert!(child.pid() > 0);
        let stdout_lines = recv_lines(child.stdout_lines(), Duration::from_secs(5));
        let stderr_lines = recv_lines(child.stderr_lines(), Duration::from_secs(5));
        let exit = child.wait().expect("等待进程失败");
        assert_eq!(stdout_lines, vec!["out1", "out2"]);
        assert_eq!(stderr_lines, vec!["err1"]);
        assert_eq!(exit.code, Some(3));
        assert!(!exit.success);
    }

    #[cfg(unix)]
    #[test]
    fn runner_pause_resume_and_terminate_tree() {
        let runner = SystemProcessRunner;
        let mut child =
            QueueProcessRunner::spawn(&runner, QueueSpawnSpec::new("sh").args(["-c", "sleep 30"]))
                .expect("应能启动 sh");
        let pid = child.pid();
        std::thread::sleep(Duration::from_millis(150));

        child.suspend().expect("暂停失败");
        assert_eq!(
            wait_for_state(pid, &['T'], Duration::from_secs(2)),
            Some('T')
        );
        child.resume().expect("恢复失败");
        let resumed = wait_for_state(pid, &['S', 'R'], Duration::from_secs(2));
        assert!(matches!(resumed, Some('S') | Some('R')), "{resumed:?}");

        child
            .terminate_tree(Duration::from_secs(2))
            .expect("终止失败");
        // SIGTERM 杀死的进程：无退出码（被信号结束）。
        let exit = child.try_wait().expect("try_wait 失败").expect("应已退出");
        assert_eq!(exit.code, None);
        assert!(!exit.success);
        assert!(proc_state(pid).is_none(), "应已收尸");
    }

    #[cfg(unix)]
    #[test]
    fn runner_spawn_error_is_readable() {
        let runner = SystemProcessRunner;
        let error =
            match QueueProcessRunner::spawn(&runner, QueueSpawnSpec::new("/不存在的目录/ffmpeg"))
            {
                Ok(_) => panic!("不存在的程序应报错"),
                Err(error) => error,
            };
        let message = error.to_string();
        assert!(message.contains("启动"), "{message}");
        assert!(message.contains("/不存在的目录/ffmpeg"), "{message}");
    }

    #[test]
    fn adapter_types_are_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SystemProcessRunner>();
        assert_send_sync::<CorePlanProvider>();
        // trait 对象可跨线程用于 EngineConfig。
        assert_send_sync::<Arc<dyn QueueProcessRunner>>();
        assert_send_sync::<Arc<dyn PlanProvider>>();
    }

    #[test]
    fn planner_maps_real_generate_plan() {
        let provider = CorePlanProvider::from_programs("/usr/bin/ffmpeg", "/usr/bin/ffprobe");
        let preset = PresetV6::default();
        let input = Path::new("/videos/输入.mkv");
        let output = Path::new("/outputs/输出 测试.mkv");
        let mapped = provider.plan(&preset, input, output, Some(3.5));
        let direct = generate_plan(&preset, input, output, Some(3.5), provider.script_suffix());
        assert!(!mapped.is_empty(), "默认预设应生成至少一个阶段");
        assert_eq!(mapped.stages.len(), direct.stages.len());
        for (mapped_stage, source_stage) in mapped.stages.iter().zip(direct.stages.iter()) {
            assert_eq!(mapped_stage.stage, source_stage.stage);
            assert_eq!(mapped_stage.display, source_stage.display);
            assert_eq!(mapped_stage.argv, source_stage.argv);
            assert_eq!(mapped_stage.filter_graph, source_stage.filter_graph);
            assert_eq!(mapped_stage.map_args, source_stage.map_args);
            assert_eq!(
                mapped_stage.output_filter_args,
                source_stage.output_filter_args
            );
            assert_eq!(mapped_stage.needs_duration, source_stage.needs_duration);
            assert_eq!(mapped_stage.note, source_stage.note);
            let expected_program = match &source_stage.program {
                ProcessProgram::Ffmpeg => PathBuf::from("/usr/bin/ffmpeg"),
                ProcessProgram::Ffprobe => PathBuf::from("/usr/bin/ffprobe"),
            };
            assert_eq!(mapped_stage.program, expected_program);
            assert!(mapped_stage.temp_files.is_empty());
            assert!(mapped_stage.temp_prefixes.is_empty());
        }
    }

    /// 生产计划端口必须把帧服务器脚本声明为任务级临时产物（`TempCleanup` 接线）：
    /// 引擎按任务 ID 生成 `.avs/.vpy` 后由计划 `temp_files` 与启动登记共同覆盖清理。
    #[test]
    fn planner_with_scripts_declares_frameserver_script_temp_files() {
        let provider = CorePlanProvider::from_programs("/usr/bin/ffmpeg", "/usr/bin/ffprobe");
        let preset = PresetV6 {
            frameserver_use_avisynth: true,
            frameserver_avs_script: "/templates/a.avs".to_owned(),
            ..PresetV6::default()
        };
        let input = Path::new("/videos/in.mkv");
        let output = Path::new("/videos/out.mkv");
        let plan = provider.plan_with_scripts(&preset, input, output, Some(3.5), "task-id");
        let expected = PathBuf::from("/videos/in.task-id.avs");
        assert!(
            plan.stages
                .iter()
                .any(|stage| stage.temp_files.contains(&expected)),
            "帧服务器脚本必须声明在引用它的阶段 temp_files 中"
        );
        // 引用脚本的阶段 argv 确实包含该路径（脚本即主输入）。
        let input_stage = plan
            .stages
            .iter()
            .find(|stage| stage.temp_files.contains(&expected))
            .expect("存在引用脚本的阶段");
        assert!(input_stage.argv.iter().any(|arg| arg == "-i"));
        assert!(
            input_stage
                .argv
                .iter()
                .any(|arg| arg == "/videos/in.task-id.avs")
        );
        // 未启用帧服务器时不声明任何临时脚本。
        let plain =
            provider.plan_with_scripts(&PresetV6::default(), input, output, Some(3.5), "task-id");
        assert!(plain.stages.iter().all(|stage| stage.temp_files.is_empty()));
    }

    #[test]
    fn planner_hot_reloads_program_paths() {
        // 设置页运行中修改 ffmpeg/ffprobe 路径后，计划端口必须使用新路径；
        // 否则新任务显示新路径却启动旧二进制（见 core 引擎回归测试）。
        let provider =
            CorePlanProvider::from_programs("/usr/bin/old-ffmpeg", "/usr/bin/old-ffprobe");
        assert_eq!(provider.ffmpeg(), PathBuf::from("/usr/bin/old-ffmpeg"));
        assert_eq!(provider.ffprobe(), PathBuf::from("/usr/bin/old-ffprobe"));
        let preset = PresetV6::default();
        let input = Path::new("/videos/in.mkv");
        let output = Path::new("/out.mkv");
        let plan = provider.plan(&preset, input, output, Some(1.0));
        assert_eq!(plan.stages[0].program, PathBuf::from("/usr/bin/old-ffmpeg"));

        provider.update_programs(Path::new("/opt/new/ffmpeg"), Path::new("/opt/new/ffprobe"));
        assert_eq!(provider.ffmpeg(), PathBuf::from("/opt/new/ffmpeg"));
        assert_eq!(provider.ffprobe(), PathBuf::from("/opt/new/ffprobe"));
        let plan = provider.plan(&preset, input, output, Some(1.0));
        assert_eq!(plan.stages[0].program, PathBuf::from("/opt/new/ffmpeg"));
        assert_eq!(
            provider.probe_duration(input).program,
            PathBuf::from("/opt/new/ffprobe")
        );
    }

    #[test]
    fn planner_uses_feature_programs_for_plan_and_probe() {
        let mut table =
            FeatureProgramsTable::all_same("/usr/bin/primary-ffmpeg", "/usr/bin/primary-ffprobe");
        table.set(
            FfmpegFeature::Mux,
            FeaturePrograms {
                ffmpeg: PathBuf::from("/opt/mux/ffmpeg"),
                ffprobe: PathBuf::from("/opt/mux/ffprobe"),
            },
        );
        table.set(
            FfmpegFeature::Quality,
            FeaturePrograms {
                ffmpeg: PathBuf::from("/opt/quality/ffmpeg"),
                ffprobe: PathBuf::from("/opt/quality/ffprobe"),
            },
        );
        let provider = CorePlanProvider::from_feature_table(table.clone());
        let preset = PresetV6::default();
        let input = Path::new("/videos/in.mkv");
        let output = Path::new("/out.mkv");

        let mux = provider.plan_with_scripts_for(
            FfmpegFeature::Mux,
            &preset,
            input,
            output,
            Some(1.0),
            "task-id",
        );
        assert_eq!(
            mux.stages[0].program,
            PathBuf::from("/opt/mux/ffmpeg"),
            "合并功能任务应使用合并功能的 ffmpeg"
        );
        let primary = provider.plan_with_scripts_for(
            FfmpegFeature::PrimaryEncode,
            &preset,
            input,
            output,
            Some(1.0),
            "task-id",
        );
        assert_eq!(
            primary.stages[0].program,
            PathBuf::from("/usr/bin/primary-ffmpeg"),
            "主要编码任务应使用 Primary 的 ffmpeg"
        );
        assert_eq!(
            provider
                .probe_duration_for(FfmpegFeature::Quality, input)
                .program,
            PathBuf::from("/opt/quality/ffprobe"),
            "质量评测任务的 ffprobe 阶段应使用质量评测功能的 ffprobe"
        );
        assert_eq!(
            provider
                .probe_duration_for(FfmpegFeature::PrimaryEncode, input)
                .program,
            PathBuf::from("/usr/bin/primary-ffprobe")
        );

        let mut updated = table;
        updated.set(
            FfmpegFeature::Mux,
            FeaturePrograms {
                ffmpeg: PathBuf::from("/opt/new-mux/ffmpeg"),
                ffprobe: PathBuf::from("/opt/new-mux/ffprobe"),
            },
        );
        provider.update_feature_programs(&updated);
        let mux = provider.plan_with_scripts_for(
            FfmpegFeature::Mux,
            &preset,
            input,
            output,
            Some(1.0),
            "task-id",
        );
        assert_eq!(mux.stages[0].program, PathBuf::from("/opt/new-mux/ffmpeg"));
        assert_eq!(
            provider.ffmpeg(),
            PathBuf::from("/usr/bin/primary-ffmpeg"),
            "仅非 Primary 功能变化不改变 Primary 兼容访问器"
        );
    }

    #[test]
    fn planner_inserts_probe_duration_stage() {
        let provider = CorePlanProvider::from_programs("/usr/bin/ffmpeg", "/usr/bin/ffprobe");
        // 掐头去尾需要媒体总时长；未提供时长 → 计划应插入 ffprobe 阶段。
        let preset = PresetV6 {
            clip_method: EditMethod::CutBothEnds,
            clip_start: "1".to_owned(),
            clip_end: "2".to_owned(),
            ..PresetV6::default()
        };
        let plan = provider.plan(
            &preset,
            Path::new("/videos/输入.mkv"),
            Path::new("/outputs/输出.mkv"),
            None,
        );
        let probe = plan
            .stages
            .iter()
            .find(|stage| stage.stage == CommandStage::ProbeDuration)
            .expect("应包含 ffprobe 获取时长阶段");
        assert_eq!(probe.program, PathBuf::from("/usr/bin/ffprobe"));
        assert!(probe.argv.iter().any(|arg| arg == "-show_entries"));
        assert!(probe.display.contains("format=duration"));

        // 已知时长时不再需要 ffprobe 阶段。
        let plan_with_duration = provider.plan(
            &preset,
            Path::new("/videos/输入.mkv"),
            Path::new("/outputs/输出.mkv"),
            Some(3.0),
        );
        assert!(
            !plan_with_duration
                .stages
                .iter()
                .any(|stage| stage.stage == CommandStage::ProbeDuration)
        );
    }

    #[test]
    fn planner_probe_duration_command_maps_ffprobe() {
        let provider =
            CorePlanProvider::from_programs("/opt/ffmpeg/bin/ffmpeg", "/opt/ffmpeg/bin/ffprobe");
        let stage = provider.probe_duration(Path::new("/videos/输入.mkv"));
        assert_eq!(stage.stage, CommandStage::ProbeDuration);
        assert_eq!(stage.program, PathBuf::from("/opt/ffmpeg/bin/ffprobe"));
        // probe 阶段本身即“获取时长”，needs_duration 必须为 false。
        assert!(!stage.needs_duration);
        assert!(stage.display.contains("format=duration"));
        assert!(!stage.argv.is_empty());
    }

    #[test]
    fn engine_config_accepts_adapter_ports() {
        // 真实 EngineConfig 组装：端口对象可直接放入配置（不启动引擎线程）。
        let provider = CorePlanProvider::from_programs("/usr/bin/ffmpeg", "/usr/bin/ffprobe");
        let config = ffmpegfreeui_rs_core::queue::EngineConfig::new(
            platform_runner(),
            Arc::new(provider),
            ffmpegfreeui_rs_core::settings::DataPaths::resolve(None),
        );
        assert_eq!(
            config
                .feature_programs
                .get(FfmpegFeature::PrimaryEncode)
                .ffmpeg,
            PathBuf::from("ffmpeg")
        );
        // 端口 trait 对象可放入 Arc（EngineConfig 字段类型）。
        let _runner: Arc<dyn QueueProcessRunner> = config.runner;
        let _planner: Arc<dyn PlanProvider> = config.planner;
    }

    /// 向进程组发送 SIGKILL（detach 测试尾部显式清理，避免留给测试进程）。
    #[cfg(unix)]
    fn kill_process_group(pid: u32) {
        // SAFETY: kill(2) 是异步信号安全系统调用；负 pid 表示进程组，SIGKILL 恒有效。
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }

    /// 等待进程消失或变为僵尸（detach 后无句柄收尸，killpg 后通常是僵尸）。
    #[cfg(unix)]
    fn wait_proc_dead(pid: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            match proc_state(pid) {
                None => return true,
                Some('Z') => return true,
                Some(_) => {}
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[test]
    fn adapter_detach_stops_readers_keeps_child_alive_and_drop_is_safe() {
        // Detach 退出语义——停读管道/转发线程，不 killpg、不收尸、Drop 不杀子进程。
        let runner = SystemProcessRunner;
        let mut child =
            QueueProcessRunner::spawn(&runner, QueueSpawnSpec::new("sh").args(["-c", "sleep 5"]))
                .expect("应能启动 sh");
        let pid = child.pid();
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            child.try_wait().expect("try_wait 失败").is_none(),
            "detach 前子进程应仍在运行"
        );

        assert!(
            child.detach(),
            "adapter detach 应返回 true（已接管不再终止/收尸）"
        );

        // 读/转发线程停止：安静子进程(sleep)也应在 detach 后让通道断开（无事件）。
        assert!(
            matches!(
                child
                    .stdout_lines()
                    .recv_timeout(Duration::from_millis(300)),
                Err(crossbeam_channel::RecvTimeoutError::Disconnected)
            ),
            "detach 后 stdout 通道应无新事件并断开"
        );
        assert!(
            matches!(
                child
                    .stderr_lines()
                    .recv_timeout(Duration::from_millis(300)),
                Err(crossbeam_channel::RecvTimeoutError::Disconnected)
            ),
            "detach 后 stderr 通道应无新事件并断开"
        );

        // 子进程仍存活：未被 SIGTERM/SIGKILL 杀掉（sleep 收到 TERM/KILL 会立即退出）。
        assert!(
            matches!(proc_state(pid), Some('S') | Some('R')),
            "detach 后子进程应仍存活且未被暂停，实际 {:?}",
            proc_state(pid)
        );

        // Drop（未经过 terminate/wait）不得终止进程。
        drop(child);
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            proc_state(pid).is_some(),
            "detach 后 Drop 不应终止进程（无 TERM/KILL）"
        );

        // 重复 detach 语义（幂等）不适用于已释放句柄；测试尾部显式清理进程组。
        kill_process_group(pid);
        assert!(
            wait_proc_dead(pid, Duration::from_secs(2)),
            "测试清理：killpg 后进程应退出"
        );
    }

    #[cfg(unix)]
    #[test]
    fn adapter_without_detach_drop_still_terminates_tree() {
        // 未 detach 时常规 Drop 行为不变：SIGTERM→SIGKILL 终止进程组并收尸。
        let runner = SystemProcessRunner;
        let child =
            QueueProcessRunner::spawn(&runner, QueueSpawnSpec::new("sh").args(["-c", "sleep 30"]))
                .expect("应能启动 sh");
        let pid = child.pid();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(proc_state(pid), Some('S'), "启动后应为睡眠态");
        drop(child);
        assert!(
            wait_proc_dead(pid, Duration::from_secs(3)),
            "未 detach 的 Drop 应终止并收尸子进程"
        );
    }

    #[cfg(unix)]
    #[test]
    fn adapter_detach_is_idempotent() {
        let runner = SystemProcessRunner;
        let mut child =
            QueueProcessRunner::spawn(&runner, QueueSpawnSpec::new("sh").args(["-c", "sleep 5"]))
                .expect("应能启动 sh");
        let pid = child.pid();
        assert!(child.detach());
        assert!(child.detach(), "重复 detach 应继续返回 true 且不 panic");
        assert!(proc_state(pid).is_some(), "子进程仍应存活");
        kill_process_group(pid);
        assert!(wait_proc_dead(pid, Duration::from_secs(2)));
    }
}
