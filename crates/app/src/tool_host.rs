//! 集成工具页宿主适配器（`ToolsHost` 的 app 侧薄适配；核心在 service `ToolService`）。
//!
//! 本模块只做三件事（不复制任何工具核心逻辑）：
//! - 把 UI `ToolRunRequest` 映射为 service `ToolQueueRequest`、把 UI 抽流/比特率/质量/VMAF
//!   检查/媒体流探测请求转发给 `ToolService`；
//! - 把 service 的任务状态事件（`ExtractSink`/`BitrateSink`/`QualitySink`/`VmafCheckSink`/
//!   `StreamProbeSink`）镜像到 UI 每帧轮询的共享状态对象（`ExtractRunState` 等）；
//! - `ToolsHost::notify` 与宿主销毁清理（经 `AppBus` 通知/取消后台检查）。
//!
//! 能力/VMAF/HDR/CUDA 全部由 service `ToolService` 委托共享 `FfmpegService`（单一 owner；
//! 本模块不建探测/缓存）。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_core::tools::ToolCommand;
use ffmpegfreeui_rs_core::tools::bitrate::{BitratePrecision, BitrateView};
use ffmpegfreeui_rs_core::tools::quality::{
    QualityCommand, QualityJob, QualityMetric, QualityResult,
};
use ffmpegfreeui_rs_platform::ffmpeg::FfmpegCapabilities;
use ffmpegfreeui_rs_service::api::tools::ToolKind;
use ffmpegfreeui_rs_service::tools::{
    BitrateErrorKind, BitrateSink, ExtractSink, QualityBegin, QualitySink, StreamProbeSink,
    ToolExtraFile, ToolQueueRequest, ToolService, VmafCheckSink,
};
use ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeState;
use ffmpegfreeui_rs_ui::pages::tools::bitrate::{
    BitrateFileStatus, BitrateRequestFile, BitrateRunState,
};
use ffmpegfreeui_rs_ui::pages::tools::extract::ExtractRunState;
use ffmpegfreeui_rs_ui::pages::tools::quality::{QualityRunState, VmafModelCheckState};
use ffmpegfreeui_rs_ui::pages::tools::{ExtraFile, ToolNotifyLevel, ToolRunRequest, ToolsHost};

use crate::bus::{AppBus, NoticeLevel};

/// 桌面抽流运行状态镜像（service 抽流线程 → UI `ExtractRunState`）。
struct UiExtractSink(Arc<ExtractRunState>);

impl ExtractSink for UiExtractSink {
    fn extract_begin(&self, total: usize) {
        self.0.begin(total);
    }
    fn extract_begin_stream(&self, index: usize, current: String, percent: f64) {
        self.0.begin_stream(index, current, percent);
    }
    fn extract_set_percent(&self, percent: f64) {
        self.0.set_percent(percent);
    }
    fn extract_finish_stream(&self, completed: usize) {
        self.0.finish_stream(completed);
    }
    fn extract_fail(&self, error: String) {
        self.0.fail(error);
    }
    fn extract_finish(&self, cancelled: bool) {
        self.0.finish(cancelled);
    }
}

/// 桌面比特率运行状态镜像（service 比特率线程 → UI `BitrateRunState`）。
struct UiBitrateSink(Arc<BitrateRunState>);

impl BitrateSink for UiBitrateSink {
    fn bitrate_begin(
        &self,
        files: Vec<(String, String)>,
        precision: BitratePrecision,
        view: BitrateView,
    ) {
        let requests: Vec<BitrateRequestFile> = files
            .into_iter()
            .map(|(path, selection)| BitrateRequestFile {
                path: PathBuf::from(path),
                selection,
            })
            .collect();
        self.0.begin(&requests, precision, view);
    }
    fn bitrate_begin_file(&self, index: usize) {
        self.0.begin_file(index);
    }
    fn bitrate_set_streams(
        &self,
        index: usize,
        selected: String,
        available: String,
        duration: f64,
    ) {
        self.0.set_streams(index, selected, available, duration);
    }
    fn bitrate_set_result(
        &self,
        index: usize,
        analysis: ffmpegfreeui_rs_core::tools::bitrate::BitrateAnalysis,
    ) {
        self.0.set_result(index, analysis);
    }
    fn bitrate_set_error(&self, index: usize, status: BitrateErrorKind, error: String) {
        let status = match status {
            BitrateErrorKind::Failed => BitrateFileStatus::Failed,
            BitrateErrorKind::Stopped => BitrateFileStatus::Stopped,
        };
        self.0.set_error(index, status, error);
    }
    fn bitrate_finish(&self, cancelled: bool) {
        self.0.finish(cancelled);
    }
    fn bitrate_fail_all(&self, message: &str) {
        self.0.fail_all(message);
    }
}

/// 桌面质量评测运行状态镜像（service 质量线程 → UI `QualityRunState`）。
struct UiQualitySink(Arc<QualityRunState>);

impl QualitySink for UiQualitySink {
    fn quality_begin(&self, begin: QualityBegin) {
        self.0.begin_with_timing(
            &begin.reference,
            &begin.candidates,
            &begin.candidate_fps,
            begin.start_seconds,
            &begin.metrics,
            &begin.note,
            begin.preserve_existing,
        );
    }
    fn quality_begin_file(&self, path: &str) {
        self.0.begin_file(path);
    }
    fn quality_begin_metric(&self, path: &str, metric: QualityMetric) {
        self.0.begin_metric(path, metric);
    }
    fn quality_reset_live_metric(&self, path: &str, metric: QualityMetric) {
        self.0.reset_live_metric(path, metric);
    }
    fn quality_log(&self, line: &str) {
        self.0.log(line);
    }
    fn quality_finish_metric(&self, path: &str, metric: QualityMetric, result: &QualityResult) {
        self.0.finish_metric(path, metric, result);
    }
    fn quality_fail_metric(&self, path: &str, metric: QualityMetric, error: &str) {
        self.0.fail_metric(path, metric, error);
    }
    fn quality_cancel_metric(&self, path: &str, metric: QualityMetric) {
        self.0.cancel_metric(path, metric);
    }
    fn quality_finish_file(&self, path: &str) {
        self.0.finish_file(path);
    }
    fn quality_set_processed_frames(&self, path: &str, metric: QualityMetric, frames: u32) {
        self.0.set_processed_frames(path, metric, frames);
    }
    fn quality_append_live_frames(&self, path: &str, metric: QualityMetric, frames: &[(u32, f64)]) {
        self.0.append_live_frames(path, metric, frames);
    }
    fn quality_replace_live_frames(
        &self,
        path: &str,
        metric: QualityMetric,
        frames: &[(u32, f64)],
    ) {
        self.0.replace_live_frames(path, metric, frames);
    }
    fn quality_finish(&self, cancelled: bool, error: Option<&str>) {
        self.0.finish(cancelled, error);
    }
    fn quality_cancel_requested(&self) -> bool {
        self.0.cancel_requested()
    }
}

/// 桌面「检查其他 VMAF 模型」状态镜像（service 检查线程 → UI `VmafModelCheckState`）。
struct UiVmafCheckSink(Arc<VmafModelCheckState>);

impl VmafCheckSink for UiVmafCheckSink {
    fn vmaf_check_begin(&self, total: usize, cuda_available: bool) {
        self.0.begin(total, cuda_available);
    }
    fn vmaf_check_progress(&self, checked: usize, model: &str, valid: bool) {
        self.0.progress(checked, model, valid);
    }
    fn vmaf_check_finish(&self, error: Option<&str>) {
        self.0.finish(error.map(str::to_owned));
    }
    fn vmaf_check_cancel_requested(&self) -> bool {
        self.0.cancel_requested()
    }
    fn vmaf_check_cancel(&self) {
        self.0.request_cancel();
    }
}

/// 桌面媒体流选择器探测状态镜像（service 探测线程 → UI `StreamProbeState`）。
struct UiStreamProbeSink(Arc<StreamProbeState>);

impl StreamProbeSink for UiStreamProbeSink {
    fn stream_probe_begin(&self) {
        self.0.begin();
    }
    fn stream_probe_ready(&self, data: ffmpegfreeui_rs_core::probe::streams::StreamSelectorData) {
        self.0.ready(data);
    }
    fn stream_probe_empty_output(&self) {
        self.0.empty_output();
    }
    fn stream_probe_error(&self, message: &str) {
        self.0.error(message);
    }
    fn stream_probe_cancel(&self) {
        self.0.cancel();
    }
    fn stream_probe_set_child_pid(&self, pid: u32) {
        self.0.set_child_pid(pid);
    }
    fn stream_probe_clear_child_pid(&self) {
        self.0.clear_child_pid();
    }
    fn stream_probe_cancel_requested(&self) -> bool {
        self.0.cancel_requested()
    }
}

/// 工具页宿主适配器（app 实现；核心在 service `ToolService`）。
pub struct AppToolsHost {
    /// 共享工具服务（持有队列接线、共享 FfmpegService、事件总线与运行注册表）。
    service: Arc<ToolService>,
    app_bus: AppBus,
    /// UI 每帧轮询的共享状态对象（service 线程经 sink 更新）。
    extract_run: Arc<ExtractRunState>,
    /// UI 每帧轮询的共享状态对象。
    bitrate_run: Arc<BitrateRunState>,
    /// UI 每帧轮询的共享状态对象。
    quality_run: Arc<QualityRunState>,
    /// 「检查其他 VMAF 模型」UI 状态槽。
    vmaf_check: Arc<Mutex<Option<Arc<VmafModelCheckState>>>>,
    /// 媒体流选择器探测 UI 状态槽。
    stream_probe: Arc<Mutex<Option<Arc<StreamProbeState>>>>,
}

impl AppToolsHost {
    /// 以共享 service 与 app 事件总线创建宿主适配器。
    #[must_use]
    pub fn new(service: Arc<ToolService>, app_bus: AppBus) -> Self {
        Self {
            service,
            app_bus,
            extract_run: ExtractRunState::new(),
            bitrate_run: BitrateRunState::new(),
            quality_run: QualityRunState::new(),
            vmaf_check: Arc::new(Mutex::new(None)),
            stream_probe: Arc::new(Mutex::new(None)),
        }
    }
}

impl ToolsHost for AppToolsHost {
    fn apply_feature_paths(&self, table: FeatureProgramsTable) {
        let old_quality = self.service.ffmpeg_display(FfmpegFeature::Quality);
        self.service.apply_feature_paths(table);
        let new_quality = self.service.ffmpeg_display(FfmpegFeature::Quality);
        if old_quality != new_quality
            && let Some(state) = self.vmaf_model_check_state()
        {
            state.request_cancel();
        }
    }

    fn ffmpeg_display(&self, feature: FfmpegFeature) -> String {
        self.service.ffmpeg_display(feature)
    }

    fn ffprobe_display(&self, feature: FfmpegFeature) -> String {
        self.service.ffprobe_display(feature)
    }

    fn capabilities(&self) -> Option<FfmpegCapabilities> {
        self.service.capabilities()
    }

    fn vmaf_cuda_available(&self) -> bool {
        self.service.vmaf_cuda_available()
    }

    fn vmaf_model_names(&self) -> Vec<String> {
        self.service.vmaf_model_names()
    }

    fn vmaf_hdr_available(&self) -> bool {
        self.service.vmaf_hdr_available()
    }

    fn refresh_vmaf_models(&self) {
        self.service.refresh_vmaf_models();
    }

    fn start_vmaf_model_check(&self) -> Option<Arc<VmafModelCheckState>> {
        let state = Arc::new(VmafModelCheckState::new());
        if let Ok(mut slot) = self.vmaf_check.lock() {
            *slot = Some(Arc::clone(&state));
        }
        self.service
            .start_vmaf_model_check_with_sink(Arc::new(UiVmafCheckSink(Arc::clone(&state))));
        Some(state)
    }

    fn vmaf_model_check_state(&self) -> Option<Arc<VmafModelCheckState>> {
        self.vmaf_check.lock().ok().and_then(|slot| slot.clone())
    }

    fn cancel_vmaf_model_check(&self) {
        self.service.cancel_vmaf_model_check();
        if let Some(state) = self.vmaf_model_check_state() {
            state.request_cancel();
        }
    }

    fn vmaf_model_scan_error(&self) -> Option<String> {
        self.service.vmaf_model_scan_error()
    }

    fn vmaf_filter_help(&self) -> Option<String> {
        self.service.vmaf_filter_help()
    }

    fn quality_run_state(&self) -> Option<Arc<QualityRunState>> {
        Some(Arc::clone(&self.quality_run))
    }

    fn probe_media(
        &self,
        feature: FfmpegFeature,
        path: &std::path::Path,
    ) -> Result<MediaInfo, String> {
        self.service.probe_media(feature, path)
    }

    fn start_stream_probe(
        &self,
        feature: FfmpegFeature,
        path: PathBuf,
    ) -> Option<Arc<StreamProbeState>> {
        let state = StreamProbeState::new();
        if let Ok(mut slot) = self.stream_probe.lock() {
            *slot = Some(Arc::clone(&state));
        }
        self.service.start_stream_probe_with_sink(
            feature,
            path,
            Arc::new(UiStreamProbeSink(Arc::clone(&state))),
        );
        Some(state)
    }

    fn cancel_stream_probe(&self) {
        self.service.cancel_stream_probe();
        if let Some(state) = self.stream_probe.lock().ok().and_then(|slot| slot.clone()) {
            state.cancel();
        }
    }

    fn submit_queue(&self, request: ToolRunRequest) {
        let queue_request = ToolQueueRequest {
            feature: request.feature,
            task_name: request.task_name,
            input: request.input,
            commands: request.commands,
            extra_files: request
                .extra_files
                .into_iter()
                .map(|ExtraFile { path, contents }| ToolExtraFile { path, contents })
                .collect(),
            allow_auto_start: request.allow_auto_start,
            schedule_after_completion: None,
        };
        // 错误/成功通知由 service 经共享事件总线发布（桌面队列适配线程 → AppBus → UI sink）。
        let _ = self.service.submit_queue(queue_request);
    }

    fn notify(&self, level: ToolNotifyLevel, text: String) {
        let level = match level {
            ToolNotifyLevel::Info | ToolNotifyLevel::Success => NoticeLevel::Info,
            ToolNotifyLevel::Warning => NoticeLevel::Warning,
            ToolNotifyLevel::Error => NoticeLevel::Error,
        };
        self.app_bus.notice(level, text);
    }

    fn extract_run_state(&self) -> Option<Arc<ExtractRunState>> {
        Some(Arc::clone(&self.extract_run))
    }

    fn start_extract(
        &self,
        source: PathBuf,
        commands: Vec<ToolCommand>,
        duration: f64,
    ) -> Result<(), String> {
        self.service
            .start_extract(
                source,
                commands,
                duration,
                Some(Arc::new(UiExtractSink(Arc::clone(&self.extract_run)))),
            )
            .map(|_| ())
    }

    fn cancel_extract(&self) -> bool {
        let cancelled = self.service.cancel_active_run(ToolKind::Extract);
        if cancelled {
            self.extract_run.request_cancel();
        }
        cancelled
    }

    fn bitrate_run_state(&self) -> Option<Arc<BitrateRunState>> {
        Some(Arc::clone(&self.bitrate_run))
    }

    fn start_bitrate_run(
        &self,
        requests: Vec<BitrateRequestFile>,
        precision: BitratePrecision,
        view: BitrateView,
    ) -> Result<(), String> {
        let inputs = requests
            .into_iter()
            .map(
                |request| ffmpegfreeui_rs_service::tools::bitrate::BitrateInput {
                    path: request.path,
                    selection: request.selection,
                },
            )
            .collect();
        self.service
            .start_bitrate(
                inputs,
                precision,
                view,
                Some(Arc::new(UiBitrateSink(Arc::clone(&self.bitrate_run)))),
            )
            .map(|_| ())
    }

    fn cancel_bitrate_run(&self) -> bool {
        let cancelled = self.service.cancel_active_run(ToolKind::Bitrate);
        if cancelled {
            self.bitrate_run.request_cancel();
        }
        cancelled
    }

    fn submit_quality_run(
        &self,
        job: QualityJob,
        commands: Vec<QualityCommand>,
        note: String,
        preserve_existing: bool,
    ) -> Result<(), String> {
        self.service
            .start_quality(
                job,
                commands,
                note,
                preserve_existing,
                Some(Arc::new(UiQualitySink(Arc::clone(&self.quality_run)))),
            )
            .map(|_| ())
    }

    fn cancel_quality_run(&self) -> bool {
        if !self.quality_run.snapshot().running {
            return false;
        }
        self.quality_run.request_cancel();
        let _ = self.service.cancel_active_run(ToolKind::Quality);
        true
    }
}

impl Drop for AppToolsHost {
    fn drop(&mut self) {
        // 应用退出/宿主销毁：中止仍在跑的其他模型验证与媒体流选择器探测。
        self.cancel_vmaf_model_check();
        self.cancel_stream_probe();
    }
}
#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;
    use ffmpegfreeui_rs_core::tools::quality::{
        self, QualityCandidate, QualityJob, QualityMetric, VmafPool,
    };
    use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;
    use ffmpegfreeui_rs_platform::ffmpeg::FfmpegVersion;
    use ffmpegfreeui_rs_service::events::ServiceEventBus;
    use ffmpegfreeui_rs_service::ffmpeg::FfmpegService;
    use ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeSnapshot;
    use ffmpegfreeui_rs_ui::pages::tools::quality::QualityCellState;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-app-toolhost-{tag}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建测试目录");
        dir
    }

    fn write_executable(path: &std::path::Path, contents: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("创建测试目录");
        }
        std::fs::write(path, contents).expect("写测试可执行文件");
        let mut permissions = std::fs::metadata(path).expect("元数据").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(path, permissions).expect("设置执行权限");
        // 并行测试中其他 spawn 的 fork 可能继承刚写入脚本的 fd，等待其 exec（既有 flake 防护）。
        std::thread::sleep(Duration::from_millis(20));
    }

    fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if predicate() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 构造真实共享 `ToolService` + 适配宿主（`FfmpegService` 为唯一能力/VMAF owner）。
    fn host_with_paths(paths: FfmpegPaths) -> AppToolsHost {
        let table = FeatureProgramsTable::all_same(paths.ffmpeg.clone(), paths.ffprobe.clone());
        let ffmpeg = FfmpegService::new(
            &FfmpegVersionSettings::default(),
            std::path::Path::new("/nonexistent-exe-dir"),
        );
        let service = ToolService::new(
            None,
            Arc::new(Mutex::new(ffmpeg)),
            table,
            Arc::new(ServiceEventBus::default()),
            test_dir("tmp"),
            ffmpegfreeui_rs_service::tools::ToolProcess::platform(),
        );
        AppToolsHost::new(service, AppBus::new())
    }

    fn probe_skip_prelude() -> &'static str {
        r#"case " $* " in *" -filters "*|*" -version "*|*" -encoders "*|*" -hwaccels "*|*" -formats "*|*" -h "*) exit 0 ;; esac
"#
    }

    #[test]
    fn tools_host_adapter_delegates_and_maps_states() {
        // 1) 能力/VMAF 委托共享 FfmpegService（同一缓存；宿主不另建探测/缓存）。
        let dir = test_dir("adapter");
        let tool_dir = dir.join("tool");
        let counter = dir.join("calls.log");
        let script = format!(
            r#"#!/bin/sh
echo "$*" >> '{}'
# vmaf_v0.6.1 vmaf_v1.0.16_3d0h
case "$*" in
  *-version*) echo "ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers" ;;
  *-encoders*) printf 'Encoders:\n V..... libx264 H.264\n' ;;
  *-filters*) printf 'Filters:\n ... libvmaf VV->V VMAF\n ... libvmaf_cuda VV->V CUDA VMAF\n' ;;
  *-hwaccels*) printf 'Hardware acceleration methods:\nvaapi\n' ;;
  *-formats*) printf 'Formats:\n DE matroska\n' ;;
  *) exit 0 ;;
esac
"#,
            counter.display()
        );
        write_executable(&tool_dir.join("ffmpeg"), script.as_bytes());
        write_executable(&tool_dir.join("ffprobe"), b"#!/bin/sh\nexit 0\n");
        let table =
            FeatureProgramsTable::all_same(tool_dir.join("ffmpeg"), tool_dir.join("ffprobe"));
        let shared = Arc::new(Mutex::new(FfmpegService::new(
            &FfmpegVersionSettings::default(),
            std::path::Path::new("/nonexistent-exe-dir"),
        )));
        let service = ToolService::new(
            None,
            Arc::clone(&shared),
            table,
            Arc::new(ServiceEventBus::default()),
            dir.join("tmp"),
            ffmpegfreeui_rs_service::tools::ToolProcess::platform(),
        );
        let host = AppToolsHost::new(service, AppBus::new());
        assert!(
            wait_until(
                || !host.vmaf_model_names().is_empty(),
                Duration::from_secs(3)
            ),
            "后台 VMAF 扫描应完成"
        );
        assert_eq!(
            host.ffmpeg_display(FfmpegFeature::PrimaryEncode),
            tool_dir.join("ffmpeg").to_string_lossy()
        );
        assert_eq!(
            host.ffprobe_display(FfmpegFeature::Mux),
            tool_dir.join("ffprobe").to_string_lossy()
        );
        let caps = host.capabilities().expect("能力探测应成功");
        assert_eq!(caps.version, FfmpegVersion::new(9, 0, 0));
        let calls = || {
            std::fs::read_to_string(&counter)
                .map(|text| text.lines().count())
                .unwrap_or(0)
        };
        let after_caps = calls();
        {
            let mut guard = shared.lock().unwrap();
            assert!(guard.raw_capabilities(FfmpegFeature::PrimaryEncode).is_ok());
        }
        assert_eq!(
            calls(),
            after_caps,
            "AppToolsHost::capabilities 应复用共享 FfmpegService 缓存（不重复探测）"
        );
        assert!(host.vmaf_cuda_available());
        assert!(host.vmaf_hdr_available());

        // 2) VMAF 模型检查：service 线程经 sink 更新 UI 每帧轮询的 VmafModelCheckState。
        let state = host.start_vmaf_model_check().expect("应启动模型检查");
        assert!(
            host.vmaf_model_check_state()
                .is_some_and(|current| Arc::ptr_eq(&current, &state)),
            "应返回刚创建的 VMAF 模型检查 UI 状态"
        );
        let finished = wait_until(|| state.snapshot().finished, Duration::from_secs(5));
        let snapshot = state.snapshot();
        assert!(finished, "模型检查应在超时前完成：{snapshot:?}");
        assert_eq!(snapshot.error, None, "{snapshot:?}");
        assert!(
            snapshot
                .other_models
                .iter()
                .any(|model| model == "vmaf_v0.6.1"),
            "应通过 UI 状态镜像报告其他模型：{snapshot:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // 3) 抽流/媒体流探测：service 线程经 sink 更新 UI ExtractRunState/StreamProbeState。
        let dir = test_dir("adapter-states");
        let extract_ffmpeg = dir.join("extract-ffmpeg");
        write_executable(
            &extract_ffmpeg,
            b"#!/bin/sh\nfor arg in \"$@\"; do out=\"$arg\"; done\ncase \"$out\" in -*) exit 0 ;; esac\n: > \"$out\"\nexit 0\n",
        );
        let probe_ffprobe = dir.join("probe-ffprobe");
        write_executable(
            &probe_ffprobe,
            b"#!/bin/sh\nprintf 'Stream #0:0: Video: h264, yuv420p, 1280x720, 30 fps\\n' >&2\nexit 0\n",
        );
        let host = host_with_paths(FfmpegPaths {
            ffmpeg: extract_ffmpeg,
            ffprobe: probe_ffprobe,
            ffplay: None,
        });
        let output = dir.join("out.aac");
        let command = ToolCommand::new(
            ffmpegfreeui_rs_core::tools::ToolProgram::Ffmpeg,
            vec![output.to_string_lossy().into_owned()],
            "测试抽流",
            Some(output.clone()),
        );
        host.start_extract(dir.join("source.mkv"), vec![command], 1.0)
            .expect("应启动抽流");
        let extract_state = host.extract_run_state().expect("应提供抽流 UI 状态");
        let finished = wait_until(|| extract_state.snapshot().finished, Duration::from_secs(5));
        let snapshot = extract_state.snapshot();
        assert!(finished, "抽流应在超时前结束：{snapshot:?}");
        assert!(!snapshot.running);
        assert!(!snapshot.cancelled);
        assert!(snapshot.error.is_empty(), "{snapshot:?}");
        assert_eq!(snapshot.completed, 1);
        assert_eq!(snapshot.total, 1);
        assert_eq!(snapshot.percent, 100.0);
        assert!(output.is_file());
        assert!(!host.cancel_extract(), "已完成抽流再次取消应返回 false");

        let probe_state = host
            .start_stream_probe(FfmpegFeature::PrimaryEncode, dir.join("media.mkv"))
            .expect("应启动媒体流探测");
        let finished = wait_until(
            || matches!(probe_state.snapshot(), StreamProbeSnapshot::Ready(_)),
            Duration::from_secs(5),
        );
        let StreamProbeSnapshot::Ready(data) = probe_state.snapshot() else {
            panic!("媒体流探测应成功：{:?}", probe_state.snapshot());
        };
        assert!(finished);
        assert_eq!(data.video.len(), 1);
        assert_eq!(data.video[0].resolution, "1280x720");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tools_host_adapter_maps_failed_states() {
        let dir = test_dir("adapter-failed");
        let ffmpeg = dir.join("ffmpeg");
        write_executable(
            &ffmpeg,
            b"#!/bin/sh\nfor arg in \"$@\"; do out=\"$arg\"; done\ncase \"$out\" in -*) exit 0 ;; esac\necho 'extract boom' >&2\nexit 1\n",
        );
        let ffprobe = dir.join("ffprobe");
        write_executable(&ffprobe, b"#!/bin/sh\nexit 1\n");
        let host = host_with_paths(FfmpegPaths {
            ffmpeg,
            ffprobe,
            ffplay: None,
        });
        // 抽流失败：UI ExtractRunState 应 finished + error 文案（service 运行器经 sink 映射）。
        let output = dir.join("out.aac");
        let command = ToolCommand::new(
            ffmpegfreeui_rs_core::tools::ToolProgram::Ffmpeg,
            vec![output.to_string_lossy().into_owned()],
            "测试抽流",
            Some(output),
        );
        host.start_extract(dir.join("source.mkv"), vec![command], 1.0)
            .expect("应启动抽流");
        let state = host.extract_run_state().expect("抽流状态");
        let finished = wait_until(|| state.snapshot().finished, Duration::from_secs(5));
        let snapshot = state.snapshot();
        assert!(finished, "抽流应在超时前结束：{snapshot:?}");
        assert!(!snapshot.running);
        assert!(!snapshot.cancelled);
        assert!(
            snapshot.error.contains("extract boom"),
            "失败错误应映射到 UI 状态：{snapshot:?}"
        );
        assert_eq!(snapshot.completed, 0);
        assert!(!host.cancel_extract(), "已失败抽流取消应返回 false");

        // 比特率单文件失败：UI BitrateRunState 文件状态 Failed + 中文错误。
        host.start_bitrate_run(
            vec![BitrateRequestFile {
                path: PathBuf::from("/videos/missing.mkv"),
                selection: String::new(),
            }],
            BitratePrecision::PerSecond,
            BitrateView::Both,
        )
        .expect("应启动比特率分析");
        let bitrate_state = host.bitrate_run_state().expect("比特率状态");
        let finished = wait_until(|| bitrate_state.snapshot().finished, Duration::from_secs(5));
        let snapshot = bitrate_state.snapshot();
        assert!(finished, "比特率分析应在超时前结束：{snapshot:?}");
        assert!(!snapshot.running);
        assert!(!snapshot.cancelled);
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(
            snapshot.files[0].status,
            BitrateFileStatus::Failed,
            "文件失败应映射为 Failed：{snapshot:?}"
        );
        assert!(
            !snapshot.files[0].error.is_empty(),
            "失败应带错误文案：{snapshot:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // 质量评测：UI 状态对象语义（service 运行器经 UiQualitySink 镜像）
    // ------------------------------------------------------------------

    #[test]
    fn live_metric_reader_appends_complete_stats_lines_and_waits_for_partial_line() {
        let dir = test_dir("live-stats");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = format!(
            "#!/bin/sh\n{}file=\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *stats_file=*) file=\"${{arg#*stats_file=}}\"; file=\"${{file%%:*}}\" ;;\n  esac\ndone\nprintf 'n:1 psnr_avg:40.0\\nn:2 psnr_avg:41.' > \"$file\"\nsleep 1.2\nprintf '25\\nn:3 psnr_avg:42.0\\n' >> \"$file\"\nsleep 1.2\nprintf 'n:4 psnr_avg:inf\\n' >> \"$file\"\nsleep 1.2\nprintf 'average:41.5\\n' >&2\nexit 0\n",
            probe_skip_prelude()
        );
        write_executable(&fake_ffmpeg, script.as_bytes());
        let fake_ffprobe = dir.join("ffprobe");
        write_executable(&fake_ffprobe, b"#!/bin/sh\nexit 1\n");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let host = host_with_paths(FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        });
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut saw_partial_ignored = false;
        let mut saw_two_lines = false;
        let mut snapshot;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            snapshot = state.snapshot();
            if let Some(cell) = snapshot.files.first().and_then(|file| file.cells.first())
                && snapshot.running
            {
                if cell.frames == vec![(0, 40.0)] {
                    saw_partial_ignored = true;
                }
                if cell.frames == vec![(0, 40.0), (1, 41.25), (2, 42.0)] {
                    saw_two_lines = true;
                }
            }
            if snapshot.finished || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert!(
            saw_partial_ignored,
            "未换行的半行应先忽略（应观察到 [(0,40.0)]）：{snapshot:?}"
        );
        assert!(
            saw_two_lines,
            "补齐整行后应追加 [(0,40.0),(1,41.25),(2,42.0)]：{snapshot:?}"
        );
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.first())
            .unwrap_or_else(|| panic!("完成后应有 PSNR 单元格：{snapshot:?}"));
        assert_eq!(cell.state, QualityCellState::Done);
        assert_eq!(cell.summary, Some(41.5));
        assert_eq!(
            cell.frames,
            vec![(0, 40.0), (1, 41.25), (2, 42.0)],
            "非有限帧应忽略"
        );
        assert_eq!(cell.processed_frames, 3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_metric_reader_tolerates_incremental_vmaf_json_prefix() {
        let dir = test_dir("live-vmaf");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = format!(
            "#!/bin/sh\n{}for arg in \"$@\"; do\n  case \"$arg\" in\n    *log_path=*) file=\"${{arg#*log_path=}}\"; file=\"${{file%%:*}}\" ;;\n  esac\ndone\nprintf '{{\"version\":\"3.0.0\",\"frames\":[{{\"frameNum\":0,\"metrics\":{{\"vmaf\":93.5}}}},{{\"frameNum\":2,\"metrics\":{{\"vmaf\":88.25}}}},{{\"frameNum\":4,\"metrics\":{{\"vmaf\":' > \"$file\"\nsleep 1.2\nprintf '87.0}}}},{{\"frameNum\":6,\"metrics\":{{\"vmaf\":91.0}}}}],\"pooled_metrics\":{{\"vmaf\":{{\"mean\":90.0}}}}}}' >> \"$file\"\nsleep 1.2\nexit 0\n",
            probe_skip_prelude()
        );
        write_executable(&fake_ffmpeg, script.as_bytes());
        let fake_ffprobe = dir.join("ffprobe");
        write_executable(&fake_ffprobe, b"#!/bin/sh\nexit 1\n");
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![QualityMetric::Vmaf],
            model: None,
            subsample: 1,
            pool: VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let host = host_with_paths(FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        });
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut saw_prefix = false;
        let mut saw_full = false;
        let mut snapshot;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            snapshot = state.snapshot();
            if let Some(cell) = snapshot.files.first().and_then(|file| file.cells.get(2))
                && snapshot.running
                && cell.summary.is_none()
            {
                if cell.frames == vec![(0, 93.5), (2, 88.25)] {
                    saw_prefix = true;
                }
                if cell.frames == vec![(0, 93.5), (2, 88.25), (4, 87.0), (6, 91.0)] {
                    saw_full = true;
                }
            }
            if snapshot.finished || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert!(
            saw_prefix,
            "应容忍半段 VMAF JSON 并发布已有帧：{snapshot:?}"
        );
        assert!(saw_full, "补齐 JSON 后应替换为完整逐帧数据：{snapshot:?}");
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.get(2))
            .unwrap_or_else(|| panic!("完成后应有 VMAF 单元格：{snapshot:?}"));
        assert_eq!(cell.state, QualityCellState::Done);
        assert_eq!(cell.summary, Some(90.0));
        assert_eq!(
            cell.frames,
            vec![(0, 93.5), (2, 88.25), (4, 87.0), (6, 91.0)]
        );
        assert_eq!(cell.processed_frames, 7);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefailed_vmaf_preserve_existing_clears_old_attempt_frames_and_keeps_done_results() {
        let dir = test_dir("prefail-preserve");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let host = host_with_paths(FfmpegPaths {
            ffmpeg: PathBuf::from("/nonexistent/ffmpeg"),
            ffprobe: PathBuf::from("/nonexistent/ffprobe"),
            ffplay: None,
        });
        let state = host.quality_run_state().expect("共享状态");
        state.begin(
            "ref.mkv",
            &["dist.mkv".to_owned()],
            &[QualityMetric::Psnr, QualityMetric::Vmaf],
            "AUTO",
        );
        state.begin_file("dist.mkv");
        state.begin_metric("dist.mkv", QualityMetric::Psnr);
        state.finish_metric(
            "dist.mkv",
            QualityMetric::Psnr,
            &ffmpegfreeui_rs_core::tools::quality::QualityResult {
                summary: Some(42.0),
                frames: vec![(0, 42.0), (1, 43.0)],
                model_note: None,
                ..Default::default()
            },
        );
        state.begin_metric("dist.mkv", QualityMetric::Vmaf);
        state.replace_live_frames("dist.mkv", QualityMetric::Vmaf, &[(0, 12.5), (1, 13.5)]);
        state.fail_metric("dist.mkv", QualityMetric::Vmaf, "旧尝试失败");
        state.finish(false, None);
        assert_eq!(state.snapshot().files[0].cells[2].frames.len(), 2);

        let commands = vec![QualityCommand::prefailed(
            QualityMetric::Vmaf,
            "dist.mkv",
            "VMAF 预失败原因",
        )];
        let job = QualityJob {
            reference: PathBuf::from("ref.mkv"),
            reference_media: None,
            candidates: vec![QualityCandidate::new("dist.mkv", None)],
            metrics: vec![QualityMetric::Psnr, QualityMetric::Vmaf],
            model: None,
            subsample: 1,
            pool: VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(30),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        host.submit_quality_run(job, commands, "AUTO".to_owned(), true)
            .expect("提交质量评测");
        // 旧快照的 finished 已为 true；等待新一轮真正应用（预失败错误被写入且已结束）。
        let finished = wait_until(
            || {
                let snapshot = state.snapshot();
                snapshot.finished
                    && !snapshot.running
                    && snapshot
                        .files
                        .first()
                        .is_some_and(|file| file.cells[2].error == "VMAF 预失败原因")
            },
            Duration::from_secs(5),
        );
        let snapshot = state.snapshot();
        assert!(finished, "预失败轮次应结束：{snapshot:?}");
        assert!(snapshot.finished && !snapshot.running, "{snapshot:?}");
        let psnr = &snapshot.files[0].cells[0];
        assert_eq!(psnr.state, QualityCellState::Done);
        assert_eq!(psnr.summary, Some(42.0));
        assert_eq!(psnr.frames, vec![(0, 42.0), (1, 43.0)]);
        let vmaf = &snapshot.files[0].cells[2];
        assert_eq!(vmaf.state, QualityCellState::Failed);
        assert_eq!(vmaf.summary, None);
        assert!(
            vmaf.frames.is_empty(),
            "预失败路径不得绕过清理而残留旧 VMAF 帧：{vmaf:?}"
        );
        assert_eq!(vmaf.processed_frames, 0);
        assert_eq!(vmaf.error, "VMAF 预失败原因");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[cfg(windows)]
    #[test]
    fn windows_fake_ffmpeg_publishes_live_psnr_before_finish() {
        use ffmpegfreeui_rs_core::tools::quality::QualityCandidate;

        let dir = live_test_dir("win-runner");
        let fake_ffmpeg = dir.join("ffmpeg.cmd");
        let fake_ffprobe = dir.join("ffprobe.cmd");
        std::fs::write(&fake_ffprobe, "@exit /b 1\r\n").expect("写假 ffprobe");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let stats_path = commands[0]
            .stats_path
            .as_ref()
            .expect("PSNR 命令应有 stats_path")
            .to_string_lossy()
            .replace('%', "%%");
        let script = format!(
            concat!(
                "@echo off\r\n",
                "echo(%* | findstr /C:\"stats_file=\" >nul\r\n",
                "if errorlevel 1 exit /b 0\r\n",
                "(\r\n",
                "echo n:1 psnr_avg:40.000000\r\n",
                "echo n:2 psnr_avg:42.000000\r\n",
                ") > \"{stats}\"\r\n",
                "ping -n 2 127.0.0.1 >nul\r\n",
                ">> \"{stats}\" echo n:3 psnr_avg:44.000000\r\n",
                "echo average:42.500000 1>&2\r\n",
                "exit /b 0\r\n",
            ),
            stats = stats_path
        );
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg.cmd");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        let mut live_before_finish = None;
        for _ in 0..500 {
            snapshot = state.snapshot();
            if let Some(cell) = snapshot.files.first().and_then(|file| file.cells.first())
                && snapshot.running
                && !snapshot.finished
                && cell.state == QualityCellState::Running
                && cell.frames.len() >= 2
                && cell.summary.is_none()
            {
                live_before_finish = Some(cell.frames.clone());
            }
            if snapshot.finished {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(
            live_before_finish,
            Some(vec![(0, 40.0), (1, 42.0)]),
            "Windows 假 ffmpeg 进程结束前应已发布前两帧：{snapshot:?}"
        );
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.first())
            .unwrap_or_else(|| panic!("完成后应有 PSNR 单元格：{snapshot:?}"));
        assert_eq!(cell.state, QualityCellState::Done);
        assert_eq!(cell.summary, Some(42.5), "最终仍以完整解析为准");
        assert_eq!(cell.frames, vec![(0, 40.0), (1, 42.0), (2, 44.0)]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_quality_e2e_when_env_configured() {
        let Ok(ffmpeg) = std::env::var("FFMPEGFREEUI_RS_TEST_REAL_FFMPEG") else {
            eprintln!("跳过：未设置 FFMPEGFREEUI_RS_TEST_REAL_FFMPEG");
            return;
        };
        let Ok(reference) = std::env::var("FFMPEGFREEUI_RS_TEST_REAL_REF") else {
            eprintln!("跳过：未设置 FFMPEGFREEUI_RS_TEST_REAL_REF");
            return;
        };
        let Ok(candidate) = std::env::var("FFMPEGFREEUI_RS_TEST_REAL_CAND") else {
            eprintln!("跳过：未设置 FFMPEGFREEUI_RS_TEST_REAL_CAND");
            return;
        };
        let ffmpeg = PathBuf::from(ffmpeg);
        let ffprobe = ffmpeg.with_file_name("ffprobe");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg,
            ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        let reference_media = host
            .probe_media(FfmpegFeature::Quality, Path::new(&reference))
            .expect("探测参考视频");
        let candidate_media = host
            .probe_media(FfmpegFeature::Quality, Path::new(&candidate))
            .expect("探测对比视频");
        let mut names = host.vmaf_model_names();
        for _ in 0..200 {
            if !names.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            names = host.vmaf_model_names();
        }
        assert!(!names.is_empty(), "应扫描到 VMAF 模型");
        let items = ffmpegfreeui_rs_core::tools::quality::build_vmaf_model_items(
            &names,
            host.vmaf_cuda_available(),
        );
        let video = reference_media.primary_video().expect("参考视频流");
        let is_hdr =
            ffmpegfreeui_rs_core::tools::quality::is_hdr_transfer(video.color_transfer.as_deref());
        let hdr_available = host.vmaf_hdr_available();
        let (width, height) = video
            .display_size()
            .unwrap_or((video.width.unwrap_or(0), video.height.unwrap_or(0)));
        let (model_item, note) = ffmpegfreeui_rs_core::tools::quality::select_auto_vmaf_model(
            &items,
            width,
            height,
            video.frame_rate().unwrap_or(0.0),
            is_hdr && hdr_available,
        )
        .expect("AUTO 选型");
        eprintln!("AUTO → {}（{note}）", model_item.model.label);
        let stats_dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-real-quality-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from(&reference),
            reference_media: Some(reference_media),
            candidates: vec![QualityCandidate::new(&candidate, Some(candidate_media))],
            metrics: vec![
                quality::QualityMetric::Psnr,
                quality::QualityMetric::Ssim,
                quality::QualityMetric::Vmaf,
                quality::QualityMetric::Xpsnr,
            ],
            model: Some(model_item.model),
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(5.0),
            stats_dir,
            threads: Some(4),
            vmaf_cuda: model_item.use_cuda,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        host.submit_quality_run(job, commands, note, false)
            .expect("提交评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..1200 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        eprintln!("snapshot = {snapshot:?}");
        assert!(snapshot.finished, "真实评测未在 120 秒内结束");
        for file in &snapshot.files {
            for (index, cell) in file.cells.iter().enumerate() {
                eprintln!(
                    "metric {}: state={:?} summary={:?} error={}",
                    index, cell.state, cell.summary, cell.error
                );
            }
        }
        assert!(
            snapshot.files[0]
                .cells
                .iter()
                .all(|cell| cell.state == QualityCellState::Done),
            "四个指标应全部完成：{snapshot:?}"
        );
    }

    #[test]
    fn quality_runner_updates_shared_state_and_parses_stats() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-runner-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${arg#*stats_file=}"
      file="${file%%:*}"
      printf 'n:1 psnr_avg:40.000000\nn:2 psnr_avg:42.000000\n' > "$file"
      ;;
  esac
done
printf 'average:41.000000\n' >&2
exit 0
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..100 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert_eq!(snapshot.files.len(), 1);
        assert_eq!(
            snapshot.files[0].cells[0].state,
            QualityCellState::Done,
            "PSNR 单元格应完成：{snapshot:?}"
        );
        assert_eq!(snapshot.files[0].cells[0].summary, Some(41.0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_publishes_live_frames_before_finish_and_keeps_final_summary() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-live-psnr-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
file=
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${arg#*stats_file=}"
      file="${file%%:*}"
      ;;
  esac
done
printf 'n:1 psnr_avg:40.000000\nn:2 psnr_avg:42.000000\n' > "$file"
sleep 1
printf 'n:3 psnr_avg:44.000000\n' >> "$file"
printf 'average:42.500000\n' >&2
exit 0
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        let mut live_before_finish = None;
        for _ in 0..400 {
            snapshot = state.snapshot();
            if let Some(cell) = snapshot.files.first().and_then(|file| file.cells.first())
                && snapshot.running
                && !snapshot.finished
                && cell.state == QualityCellState::Running
                && cell.frames.len() >= 2
                && cell.summary.is_none()
            {
                live_before_finish = Some(cell.frames.clone());
            }
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        let live = live_before_finish
            .unwrap_or_else(|| panic!("进程结束前应已发布至少两帧实时数据：{snapshot:?}"));
        assert_eq!(
            live,
            vec![(0, 40.0), (1, 42.0)],
            "首屏实时帧应来自已写完的 stats 行"
        );
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.first())
            .unwrap_or_else(|| panic!("完成后应有 PSNR 单元格：{snapshot:?}"));
        assert_eq!(cell.state, QualityCellState::Done);
        assert_eq!(cell.summary, Some(42.5), "最终汇总仍以完成后的 stderr 为准");
        assert_eq!(
            cell.frames,
            vec![(0, 40.0), (1, 42.0), (2, 44.0)],
            "最终逐帧数据应完整"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_cancel_preserves_live_frames_and_remains_summary_free() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-live-cancel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
file=
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${arg#*stats_file=}"
      file="${file%%:*}"
      ;;
  esac
done
printf 'n:1 psnr_avg:38.000000\nn:2 psnr_avg:39.500000\n' > "$file"
exec sleep 10
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..400 {
            snapshot = state.snapshot();
            if snapshot
                .files
                .first()
                .and_then(|file| file.cells.first())
                .is_some_and(|cell| cell.frames.len() >= 2)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        {
            let cell = snapshot
                .files
                .first()
                .and_then(|file| file.cells.first())
                .unwrap_or_else(|| panic!("取消前应已初始化 PSNR 单元格：{snapshot:?}"));
            assert_eq!(cell.frames, vec![(0, 38.0), (1, 39.5)]);
        }
        assert!(snapshot.running && !snapshot.finished);
        let cancel_at = Instant::now();
        state.request_cancel();
        for _ in 0..300 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            cancel_at.elapsed() < Duration::from_secs(3),
            "取消应及时结束（实际 {:?}）",
            cancel_at.elapsed()
        );
        assert!(snapshot.finished && snapshot.cancelled, "{snapshot:?}");
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.first())
            .unwrap_or_else(|| panic!("取消结束后应有 PSNR 单元格：{snapshot:?}"));
        assert_eq!(cell.state, QualityCellState::Cancelled);
        assert_eq!(cell.summary, None);
        assert_eq!(
            cell.frames,
            vec![(0, 38.0), (1, 39.5)],
            "取消应保留已读到的部分逐帧数据"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_failure_without_fallback_preserves_live_frames() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-live-failure-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
file=
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${arg#*stats_file=}"
      file="${file%%:*}"
      ;;
  esac
done
printf 'n:1 psnr_avg:36.500000\nn:2 psnr_avg:37.500000\n' > "$file"
echo 'synthetic decode failure' >&2
exit 1
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let mut commands = quality::plan_jobs(&job).expect("规划命令");
        commands[0].fallback = None;
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..300 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(snapshot.finished && !snapshot.cancelled, "{snapshot:?}");
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.first())
            .unwrap_or_else(|| panic!("失败结束后应有 PSNR 单元格：{snapshot:?}"));
        assert_eq!(cell.state, QualityCellState::Failed);
        assert!(cell.error.contains("synthetic decode failure"), "{cell:?}");
        assert_eq!(cell.summary, None);
        assert_eq!(
            cell.frames,
            vec![(0, 36.5), (1, 37.5)],
            "失败项应保留已读到的部分逐帧数据供图表/导出使用"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_retries_software_decode_after_hwaccel_failure() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-fallback-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{}"
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${{arg#*stats_file=}}"
      file="${{file%%:*}}"
      printf 'n:1 psnr_avg:40.000000\n' > "$file"
      ;;
  esac
done
case " $* " in
  *" -hwaccel auto "*)
    echo 'hardware decode failed' >&2
    exit 1
    ;;
esac
printf 'average:41.000000\n' >&2
exit 0
"#,
            invocations.display()
        );
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..100 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert_eq!(
            snapshot.files[0].cells[0].state,
            QualityCellState::Done,
            "软件回退成功后 PSNR 应完成：{snapshot:?}"
        );
        assert_eq!(
            snapshot.files[0].cells[0].summary,
            Some(41.0),
            "应按软件回退命令的结果计分：{snapshot:?}"
        );
        assert!(
            snapshot
                .log
                .iter()
                .any(|line| line == "硬解失败，回退软件解码"),
            "日志应说明硬解失败回退：{:?}",
            snapshot.log
        );
        let invocations = std::fs::read_to_string(&invocations).expect("读取调用记录");
        // AppToolsHost 构造时可能用同一 ffmpeg 扫描 `-filters`，只统计质量评测调用。
        let calls: Vec<&str> = invocations
            .lines()
            .filter(|line| line.contains("-lavfi"))
            .collect();
        assert_eq!(calls.len(), 2, "应先硬解失败再软件重试一次：{invocations}");
        assert!(calls[0].contains("-hwaccel auto"), "{}", calls[0]);
        assert!(calls[1].contains("-hwaccel none"), "{}", calls[1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_cuda_vmaf_falls_back_to_software_decode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-cuda-fallback-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let invocations = dir.join("invocations.log");
        let script = format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> "{}"
case " $* " in
  *" -hwaccel cuda "*)
    for arg in "$@"; do
      case "$arg" in
        *log_path=*)
          file="${{arg#*log_path=}}"
          file="${{file%%:*}}"
          printf '{{"version":"3.0.0","frames":[{{"frameNum":0,"metrics":{{"vmaf":12.5}}}}],"pooled_metrics":{{"vmaf":{{"mean":12.5}}}}}}' > "$file"
          ;;
      esac
    done
    sleep 0.8
    echo 'CUDA hardware decode failed' >&2
    exit 1
    ;;
esac
for arg in "$@"; do
  case "$arg" in
    *log_path=*)
      file="${{arg#*log_path=}}"
      file="${{file%%:*}}"
      printf '{{"frames":[{{"frameNum":0,"metrics":{{"vmaf":90.0}}}},{{"frameNum":1,"metrics":{{"vmaf":91.0}}}}],"pooled_metrics":{{"vmaf":{{"mean":90.5}}}}}}' > "$file"
      ;;
  esac
done
exit 0
"#,
            invocations.display()
        );
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Vmaf],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: true,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        let mut saw_old_live = false;
        for _ in 0..200 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            if let Some(cell) = snapshot.files.first().and_then(|file| file.cells.get(2))
                && snapshot.running
                && cell.state == QualityCellState::Running
                && cell
                    .frames
                    .iter()
                    .any(|(_, value)| (*value - 12.5).abs() < 1e-9)
            {
                saw_old_live = true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert!(
            saw_old_live,
            "CUDA 失败尝试运行中应先发布过旧的逐帧数据：{snapshot:?}"
        );
        let cell = snapshot
            .files
            .first()
            .and_then(|file| file.cells.get(2))
            .unwrap_or_else(|| panic!("完成后应有 VMAF 单元格：{snapshot:?}"));
        assert_eq!(
            cell.state,
            QualityCellState::Done,
            "CUDA 失败后软件回退应完成 VMAF：{snapshot:?}"
        );
        assert_eq!(
            cell.summary,
            Some(90.5),
            "应按软件回退的 JSON 计分：{snapshot:?}"
        );
        assert_eq!(
            cell.frames,
            vec![(0, 90.0), (1, 91.0)],
            "软件回退必须清掉 CUDA 尝试留下的 live frames，不得混数据"
        );
        assert!(
            snapshot
                .log
                .iter()
                .any(|line| line == "硬解失败，回退软件解码"),
            "日志应说明硬解失败回退：{:?}",
            snapshot.log
        );
        let invocations = std::fs::read_to_string(&invocations).expect("读取调用记录");
        // AppToolsHost 构造时可能用同一 ffmpeg 扫描 `-filters`，只统计质量评测调用。
        let calls: Vec<&str> = invocations
            .lines()
            .filter(|line| line.contains("-lavfi"))
            .collect();
        assert_eq!(
            calls.len(),
            2,
            "应先 CUDA 硬解失败再软件重试一次：{invocations}"
        );
        assert!(calls[0].contains("-hwaccel cuda"), "{}", calls[0]);
        assert!(calls[0].contains("libvmaf_cuda="), "{}", calls[0]);
        assert!(calls[1].contains("-hwaccel none"), "{}", calls[1]);
        assert!(calls[1].contains("libvmaf="), "{}", calls[1]);
        assert!(!calls[1].contains("libvmaf_cuda"), "{}", calls[1]);
        assert!(!calls[1].contains("scale_cuda"), "{}", calls[1]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_uses_selected_vmaf_pool_like_3fui() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-pool-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    *log_path=*)
      file="${arg#*log_path=}"
      file="${file%%:*}"
      printf '{"frames":[],"pooled_metrics":{"vmaf":{"mean":90.5,"harmonic_mean":85.25,"min":70.0}}}' > "$file"
      ;;
  esac
done
exit 0
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Vmaf],
            model: None,
            subsample: 1,
            pool: quality::VmafPool::Min,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..100 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert_eq!(
            snapshot.files[0].cells[2].state,
            QualityCellState::Done,
            "VMAF 单元格应完成：{snapshot:?}"
        );
        assert_eq!(
            snapshot.files[0].cells[2].summary,
            Some(70.0),
            "汇总值应取所选 Min pool：{snapshot:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn quality_runner_isolates_prefailed_vmaf_and_keeps_other_metrics() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-prefail-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let fake_ffmpeg = dir.join("ffmpeg");
        let script = r#"#!/bin/sh
for arg in "$@"; do
  case "$arg" in
    *stats_file=*)
      file="${arg#*stats_file=}"
      file="${file%%:*}"
      printf 'n:1 psnr_avg:40.000000\nn:2 psnr_avg:42.000000\n' > "$file"
      ;;
  esac
done
printf 'average:41.000000\n' >&2
exit 0
"#;
        std::fs::write(&fake_ffmpeg, script).expect("写假 ffmpeg");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置权限");
        let fake_ffprobe = dir.join("ffprobe");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 1\n").expect("写假 ffprobe");

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../core/tests/fixtures/tools_quality_media.json");
        let text = std::fs::read_to_string(fixture).expect("读取媒体 fixture");
        let media =
            ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).expect("解析媒体 fixture");
        let stats_dir = dir.join("stats");
        std::fs::create_dir_all(&stats_dir).expect("创建 stats 目录");
        let job = QualityJob {
            reference: PathBuf::from("/videos/ref.mkv"),
            reference_media: Some(media.clone()),
            candidates: vec![QualityCandidate::new("/videos/dist.mkv", Some(media))],
            metrics: vec![quality::QualityMetric::Psnr, quality::QualityMetric::Vmaf],
            // fixture 没有 color_transfer → 非 HDR 源；HDR 模型应预失败 VMAF。
            model: Some(quality::VmafModel::builtin("hdr_vmaf_v1.1.8_3d0h")),
            subsample: 1,
            pool: quality::VmafPool::Mean,
            start: 0.0,
            duration: Some(1.0),
            stats_dir,
            threads: Some(1),
            vmaf_cuda: false,
            sampling: Default::default(),
            trim: Default::default(),
            seed: None,
            unified: false,
        };
        let commands = quality::plan_jobs(&job).expect("规划命令");
        assert_eq!(commands.len(), 2);
        assert_eq!(
            commands
                .iter()
                .find(|command| command.metric == quality::QualityMetric::Vmaf)
                .and_then(|command| command.prefailed.clone())
                .as_deref(),
            Some(quality::VMAF_NON_HDR_ERROR)
        );
        let paths = ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: fake_ffmpeg,
            ffprobe: fake_ffprobe,
            ffplay: None,
        };
        let host = host_with_paths(paths);
        host.submit_quality_run(job, commands, "test".to_owned(), false)
            .expect("提交质量评测");
        let state = host.quality_run_state().expect("共享状态");
        let mut snapshot = state.snapshot();
        for _ in 0..100 {
            snapshot = state.snapshot();
            if snapshot.finished {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(snapshot.finished, "评测应在超时前结束：{snapshot:?}");
        assert!(!snapshot.cancelled, "预失败不是取消：{snapshot:?}");
        assert_eq!(
            snapshot.files[0].cells[0].state,
            QualityCellState::Done,
            "PSNR 应照常完成：{snapshot:?}"
        );
        assert_eq!(
            snapshot.files[0].cells[2].state,
            QualityCellState::Failed,
            "VMAF 应只标记该项失败：{snapshot:?}"
        );
        assert_eq!(
            snapshot.files[0].cells[2].error,
            quality::VMAF_NON_HDR_ERROR
        );
        assert!(
            snapshot
                .log
                .iter()
                .any(|line| line.contains("非HDR，HDR模型但是是非HDR源")),
            "日志应使用统一失败文案：{:?}",
            snapshot.log
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
