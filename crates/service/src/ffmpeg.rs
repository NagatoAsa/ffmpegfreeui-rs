//! FFmpeg 版本、功能路径与能力/VMAF 服务（能力探测与缓存的唯一 owner）。
//!
//! - [`FfmpegService`]：持有当前 `FfmpegVersionSettings` 与可执行文件目录，解析 8 功能
//!   `ffmpeg`/`ffprobe` 路径表（[`resolve_feature_programs`]），按功能缓存能力探测结果
//!   （`ffmpeg -version/-encoders/-filters/-hwaccels/-formats`）与 VMAF 模型 / HDR / CUDA
//!   信息；不执行任何写盘，也不修改设置；
//! - [`FfmpegService::validate_update`]：校验并规范化 `PUT /ffmpeg/versions` 的
//!   `custom_dirs`/`feature_assignments`——8 个稳定功能 id、`null`（或空白）删除分配、
//!   目录经 `normalize_folder_path`/`identify_custom_dirs` 处理、去重保序；未知功能返回
//!   [`SettingsWriteError::InvalidValue`]（Web 层映射 422）；
//! - [`FfmpegService::scan`]：用平台 `scan_with_timeout`（[`VERSION_TIMEOUT`]）扫描候选目录，
//!   只返回 DTO，不写设置；`directories` 非空时仅扫描这些目录（作为自定义候选），为空时按
//!   当前设置的自定义目录/分配与平台默认候选（当前目录/程序目录/PATH）扫描；
//! - 能力结果按功能缓存，缓存键为解析出的 `ffmpeg` 路径；[`FfmpegService::update`] 会清空
//!   全部缓存，[`FfmpegService::invalidate_capabilities`] 可让单个功能重新探测
//!   （`ToolService` 的能力/VMAF 通过本服务委托读取，不另建探测/缓存）。
//!
//! `CapabilitiesDto` 的编码器/滤镜/硬件加速/格式列表统一按名称字节序升序排列；
//! `version` 为 `ffmpeg -version` 中带版本号的整行文本（`FfmpegCapabilities::raw_version`）。
//! `vmaf_models` 为平台扫描结果顺序（大写序数排序），`vmaf_hdr`/`vmaf_cuda` 与平台/滤镜集合
//! 判定一致。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegComponent, FfmpegFeature};
use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;
use ffmpegfreeui_rs_core::tools::quality::VMAF_MODEL_VALIDATE_TIMEOUT;

use crate::tools::runs::{ProcessSpec, ProcessStdio, ToolProcess};
use ffmpegfreeui_rs_platform::ffmpeg::{
    FfmpegCapabilities, FfmpegPaths, probe, resolve_feature, vmaf_hdr_models_supported,
    vmaf_model_names,
};
use ffmpegfreeui_rs_platform::ffmpeg_versions::{
    FfmpegVersionEntry, ScanContext, ScanError, VERSION_TIMEOUT, VersionGroup,
    identify_custom_dirs, normalize_folder_path, resolve_queue_programs, scan_with_timeout,
};

use crate::api::ffmpeg::{
    CapabilitiesDto, FfmpegComponentDto, FfmpegVersionEntryDto, FfmpegVersionGroup,
    FfmpegVersionsUpdate,
};
use crate::settings::SettingsWriteError;

/// 单个功能的能力缓存（键为解析出的 `ffmpeg` 路径）。
#[derive(Debug, Clone)]
struct CapabilityCache {
    /// 探测使用的 ffmpeg 路径（缓存键）。
    ffmpeg: PathBuf,
    /// 平台能力探测结果。
    capabilities: FfmpegCapabilities,
    /// 扫描到的 libvmaf 模型名。
    vmaf_models: Vec<String>,
    /// libvmaf 是否支持 HDR 模型（zimg）。
    vmaf_hdr: bool,
    /// 是否支持 `libvmaf_cuda`。
    vmaf_cuda: bool,
}

/// 一次 VMAF 模型扫描结果（`error_known=false` 表示只扫描了二进制模型名，尚未执行
/// `ffmpeg -filters` 查询）。能力探测为保持既有调用次数约束不额外执行滤镜查询。
#[derive(Debug, Clone)]
struct VmafScan {
    /// 从 ffmpeg 本体/运行库扫描到的模型名。
    models: Vec<String>,
    /// `ffmpeg -filters` 查询错误（`error_known=true` 时有效）。
    error: Option<String>,
    /// 是否已执行滤镜查询（扫描错误是否可信）。
    error_known: bool,
}

/// 单个功能的 VMAF 信息缓存（按解析出的 `ffmpeg` 路径失效）。
#[derive(Debug, Clone)]
struct VmafCache {
    /// 缓存键：探测使用的 ffmpeg 路径。
    ffmpeg: PathBuf,
    /// 模型名 + 滤镜查询错误（后台扫描/能力探测共享）。
    scan: Option<VmafScan>,
    /// HDR 模型支持（zimg）；`None` = 尚未扫描。
    hdr: Option<bool>,
    /// `ffmpeg -h filter=libvmaf` 输出；`Some(None)` = 已查询但不可用。
    filter_help: Option<Option<String>>,
}

/// 一次异步 VMAF 模型扫描凭据：开始扫描时取路径/代次，完成后仅当代次与路径仍一致才写入
/// （Quality 路径切换后旧扫描结果不得覆盖新结果）。
#[derive(Debug, Clone)]
pub struct VmafScanJob {
    /// 扫描使用的 ffmpeg 路径。
    pub ffmpeg: PathBuf,
    /// 代次（同一功能每次开始扫描递增）。
    pub generation: u64,
}

/// FFmpeg 版本/功能解析/能力服务。
#[derive(Debug)]
pub struct FfmpegService {
    settings: FfmpegVersionSettings,
    exe_dir: PathBuf,
    programs: FeatureProgramsTable,
    capabilities: [Option<CapabilityCache>; 8],
    vmaf: [Option<VmafCache>; 8],
    vmaf_generation: [u64; 8],
}

impl FfmpegService {
    /// 构造服务（不探测/不扫描；能力按需延迟探测并缓存）。
    pub fn new(settings: &FfmpegVersionSettings, exe_dir: impl AsRef<Path>) -> Self {
        let exe_dir = exe_dir.as_ref().to_path_buf();
        let programs = resolve_feature_programs(settings, &exe_dir);
        Self {
            settings: settings.clone(),
            exe_dir,
            programs,
            capabilities: std::array::from_fn(|_| None),
            vmaf: std::array::from_fn(|_| None),
            vmaf_generation: [0; 8],
        }
    }

    /// 当前 8 功能 `ffmpeg`/`ffprobe` 路径表（克隆）。
    pub fn feature_programs(&self) -> FeatureProgramsTable {
        self.programs.clone()
    }

    /// 解析某功能的 `ffmpeg`/`ffprobe`/`ffplay` 路径（与平台 `resolve_feature` 一致）。
    pub fn resolve(&self, feature: FfmpegFeature) -> FfmpegPaths {
        let base = resolve_feature(&self.settings, &self.exe_dir, feature);
        let programs = self.programs.get(feature);
        FfmpegPaths {
            ffmpeg: programs.ffmpeg.clone(),
            ffprobe: programs.ffprobe.clone(),
            ffplay: base.ffplay,
        }
    }

    /// 应用桌面/Web 下发的 8 功能路径表（`ToolService::apply_feature_paths` 委托入口）。
    ///
    /// 只替换解析结果；能力/VMAF 缓存按 `ffmpeg` 路径键自动失效（下次访问重新探测）。
    pub fn apply_feature_programs(&mut self, programs: FeatureProgramsTable) {
        self.programs = programs;
    }

    /// 用新的 FFmpeg 版本设置刷新解析表并清空能力缓存。
    pub fn update(&mut self, settings: &FfmpegVersionSettings) {
        self.settings = settings.clone();
        self.programs = resolve_feature_programs(&self.settings, &self.exe_dir);
        self.invalidate_all_capabilities();
    }

    /// 校验并规范化 `PUT /ffmpeg/versions` 更新（不写盘）。
    pub fn validate_update(
        update: &FfmpegVersionsUpdate,
    ) -> Result<FfmpegVersionSettings, SettingsWriteError> {
        let mut validated = FfmpegVersionSettings {
            custom_dirs: normalize_custom_dirs(&update.custom_dirs),
            ..FfmpegVersionSettings::default()
        };
        // feature_assignments 为完整替换表：只接受 8 个稳定功能 id；null/空白删除分配；
        // 未出现在表中的功能分配被清除；目录规范化。
        for (feature_id, dir) in &update.feature_assignments {
            let Some(feature) = FfmpegFeature::from_id(feature_id) else {
                return Err(SettingsWriteError::InvalidValue {
                    field: format!("ffmpeg_versions.feature_assignments.{feature_id}"),
                    reason: "未知的 FFmpeg 功能".to_owned(),
                });
            };
            match dir {
                None => {
                    validated.feature_assignments.remove(feature.id());
                }
                Some(raw) => {
                    let normalized = normalize_folder_path(raw);
                    if normalized.is_empty() {
                        validated.feature_assignments.remove(feature.id());
                    } else {
                        validated
                            .feature_assignments
                            .insert(feature.id().to_owned(), normalized);
                    }
                }
            }
        }
        Ok(validated)
    }

    /// 扫描候选目录并返回版本条目 DTO（不修改设置）。
    pub fn scan(&self, directories: &[String]) -> Result<Vec<FfmpegVersionEntryDto>, String> {
        let (scan_settings, context) = if directories.is_empty() {
            (self.settings.clone(), ScanContext::from_env())
        } else {
            // 显式目录：仅扫描这些目录（与自定义目录相同的识别/规范化保序），不混入
            // cwd/PATH/程序目录等平台默认候选；不写回服务设置。
            let settings = FfmpegVersionSettings {
                custom_dirs: normalize_custom_dirs(directories),
                ..FfmpegVersionSettings::default()
            };
            let context = ScanContext {
                env_path: None,
                cwd: PathBuf::new(),
                exe_dir: PathBuf::new(),
            };
            (settings, context)
        };
        let entries = scan_with_timeout(&scan_settings, &context, None, VERSION_TIMEOUT)
            .map_err(|error: ScanError| format!("扫描 FFmpeg 版本失败：{error}"))?;
        Ok(entries.iter().map(version_entry_dto).collect())
    }

    /// 探测（或读取缓存）某功能的 FFmpeg 能力与 VMAF 信息。
    pub fn capabilities(&mut self, feature: FfmpegFeature) -> Result<CapabilitiesDto, String> {
        let cached = self.ensure_capabilities(feature)?;
        let capabilities = &cached.capabilities;
        Ok(CapabilitiesDto {
            feature: feature.id().to_owned(),
            ffmpeg: cached.ffmpeg.to_string_lossy().into_owned(),
            version: capabilities.raw_version.clone(),
            encoders: sorted_names(capabilities.encoders.iter().cloned()),
            filters: sorted_names(capabilities.filters.iter().cloned()),
            hwaccels: sorted_names(capabilities.hwaccels.iter().cloned()),
            formats: sorted_names(capabilities.formats.iter().cloned()),
            vmaf_models: cached.vmaf_models.clone(),
            vmaf_hdr: cached.vmaf_hdr,
            vmaf_cuda: cached.vmaf_cuda,
        })
    }

    /// 与 [`Self::capabilities`] 共用缓存，返回平台原始 `FfmpegCapabilities`（供委托）。
    pub fn raw_capabilities(
        &mut self,
        feature: FfmpegFeature,
    ) -> Result<FfmpegCapabilities, String> {
        Ok(self.ensure_capabilities(feature)?.capabilities.clone())
    }

    /// 让某功能的能力缓存失效（下次 `capabilities` 重新探测）。
    pub fn invalidate_capabilities(&mut self, feature: FfmpegFeature) {
        self.capabilities[feature as usize] = None;
    }

    /// 让全部功能的能力缓存失效。
    pub fn invalidate_all_capabilities(&mut self) {
        self.capabilities = std::array::from_fn(|_| None);
    }

    /// 读取（或延迟探测并缓存）某功能的能力；缓存键为解析出的 `ffmpeg` 路径。
    fn ensure_capabilities(&mut self, feature: FfmpegFeature) -> Result<&CapabilityCache, String> {
        let paths = self.resolve(feature);
        let index = feature as usize;
        let needs_probe = match self.capabilities[index].as_ref() {
            Some(cached) => cached.ffmpeg != paths.ffmpeg,
            None => true,
        };
        if needs_probe {
            let capabilities = probe(&paths).map_err(|error| {
                format!(
                    "探测 FFmpeg 能力失败（{}）：{error}",
                    paths.ffmpeg.display()
                )
            })?;
            let ffmpeg = paths.ffmpeg.clone();
            let vmaf = self.ensure_vmaf_cache(feature, &ffmpeg);
            if vmaf.scan.is_none() {
                vmaf.scan = Some(VmafScan {
                    models: vmaf_model_names(&ffmpeg),
                    error: None,
                    error_known: false,
                });
            }
            if vmaf.hdr.is_none() {
                vmaf.hdr = Some(vmaf_hdr_models_supported(&ffmpeg));
            }
            let vmaf_models = vmaf
                .scan
                .as_ref()
                .map(|scan| scan.models.clone())
                .unwrap_or_default();
            let vmaf_hdr = vmaf.hdr.unwrap_or(true);
            let vmaf_cuda = capabilities.filters.contains("libvmaf_cuda");
            self.capabilities[index] = Some(CapabilityCache {
                ffmpeg,
                capabilities,
                vmaf_models,
                vmaf_hdr,
                vmaf_cuda,
            });
        }
        Ok(self.capabilities[index]
            .as_ref()
            .expect("能力探测成功后缓存必定存在"))
    }

    /// 确保某功能的 VMAF 缓存与当前解析出的 ffmpeg 路径一致（路径变化时重建空缓存）。
    fn ensure_vmaf_cache(&mut self, feature: FfmpegFeature, ffmpeg: &Path) -> &mut VmafCache {
        let index = feature as usize;
        let matches = self.vmaf[index]
            .as_ref()
            .is_some_and(|cache| cache.ffmpeg == ffmpeg);
        if !matches {
            self.vmaf[index] = Some(VmafCache {
                ffmpeg: ffmpeg.to_path_buf(),
                scan: None,
                hdr: None,
                filter_help: None,
            });
        }
        self.vmaf[index]
            .as_mut()
            .expect("VMAF 缓存刚对齐后必定存在")
    }

    /// 读取缓存的 VMAF 模型名（不阻塞、不触发扫描；未扫描/路径变化时为空）。
    pub fn vmaf_models_cached(&self, feature: FfmpegFeature) -> Vec<String> {
        let ffmpeg = self.resolve(feature).ffmpeg;
        self.vmaf[feature as usize]
            .as_ref()
            .filter(|cache| cache.ffmpeg == ffmpeg)
            .and_then(|cache| cache.scan.as_ref())
            .map(|scan| scan.models.clone())
            .unwrap_or_default()
    }

    /// 读取缓存的 VMAF 扫描错误（非阻断；未扫描/路径变化时为 `None`）。
    pub fn vmaf_scan_error_cached(&self, feature: FfmpegFeature) -> Option<String> {
        let ffmpeg = self.resolve(feature).ffmpeg;
        self.vmaf[feature as usize]
            .as_ref()
            .filter(|cache| cache.ffmpeg == ffmpeg)
            .and_then(|cache| cache.scan.as_ref())
            .filter(|scan| scan.error_known)
            .and_then(|scan| scan.error.clone())
    }

    /// 开始一次异步 VMAF 模型扫描（清空旧扫描结果的“已执行滤镜查询”标记以外不做写操作；
    /// 返回的凭据用于 [`Self::complete_vmaf_scan`]）。
    pub fn begin_vmaf_scan(&mut self, feature: FfmpegFeature) -> Option<VmafScanJob> {
        let ffmpeg = self.resolve(feature).ffmpeg;
        let index = feature as usize;
        self.vmaf_generation[index] = self.vmaf_generation[index].wrapping_add(1);
        self.ensure_vmaf_cache(feature, &ffmpeg);
        Some(VmafScanJob {
            ffmpeg,
            generation: self.vmaf_generation[index],
        })
    }

    /// 完成一次异步 VMAF 模型扫描并写入缓存；代次/路径已变化时忽略（旧结果不覆盖新结果）。
    pub fn complete_vmaf_scan(
        &mut self,
        feature: FfmpegFeature,
        job: VmafScanJob,
        models: Vec<String>,
        error: Option<String>,
    ) {
        let index = feature as usize;
        if self.vmaf_generation[index] != job.generation
            || self.resolve(feature).ffmpeg != job.ffmpeg
        {
            return;
        }
        let cache = self.ensure_vmaf_cache(feature, &job.ffmpeg);
        cache.scan = Some(VmafScan {
            models,
            error,
            error_known: true,
        });
    }

    /// 记录一次异步 VMAF 扫描启动失败（保留旧模型缓存，仅写入错误；代次/路径不匹配时忽略）。
    pub fn fail_vmaf_scan(&mut self, feature: FfmpegFeature, job: VmafScanJob, error: String) {
        let index = feature as usize;
        if self.vmaf_generation[index] != job.generation
            || self.resolve(feature).ffmpeg != job.ffmpeg
        {
            return;
        }
        let cache = self.ensure_vmaf_cache(feature, &job.ffmpeg);
        let models = cache
            .scan
            .as_ref()
            .map(|scan| scan.models.clone())
            .unwrap_or_default();
        cache.scan = Some(VmafScan {
            models,
            error: Some(error),
            error_known: true,
        });
    }

    /// 同步确保 VMAF 模型列表已扫描（必要时经注入进程执行滤镜查询 + 模型名扫描并缓存），
    /// 返回模型名。
    pub fn ensure_vmaf_models(
        &mut self,
        feature: FfmpegFeature,
        process: &ToolProcess,
    ) -> Vec<String> {
        let ffmpeg = self.resolve(feature).ffmpeg;
        let cache = self.ensure_vmaf_cache(feature, &ffmpeg);
        if cache.scan.is_none() {
            let (models, error) = scan_vmaf_models(process, &ffmpeg);
            cache.scan = Some(VmafScan {
                models,
                error,
                error_known: true,
            });
        }
        cache
            .scan
            .as_ref()
            .map(|scan| scan.models.clone())
            .unwrap_or_default()
    }

    /// 当前 ffmpeg 的 libvmaf 是否支持 HDR 模型（zimg）；按功能缓存。
    pub fn vmaf_hdr_available(&mut self, feature: FfmpegFeature) -> bool {
        let ffmpeg = self.resolve(feature).ffmpeg;
        let cache = self.ensure_vmaf_cache(feature, &ffmpeg);
        if let Some(hdr) = cache.hdr {
            return hdr;
        }
        let hdr = vmaf_hdr_models_supported(&ffmpeg);
        cache.hdr = Some(hdr);
        hdr
    }

    /// `ffmpeg -h filter=libvmaf` 输出（按功能缓存；不可用时 `None`）。
    ///
    /// 默认用生产进程实现；`ToolService` 用 [`Self::vmaf_filter_help_with`] 注入进程端口。
    pub fn vmaf_filter_help(&mut self, feature: FfmpegFeature) -> Option<String> {
        let process = ToolProcess::platform();
        self.vmaf_filter_help_with(feature, &process)
    }

    /// 同 [`Self::vmaf_filter_help`]，但通过注入的 [`ToolProcess`] 执行查询（测试 fake/脚本）。
    pub fn vmaf_filter_help_with(
        &mut self,
        feature: FfmpegFeature,
        process: &ToolProcess,
    ) -> Option<String> {
        let ffmpeg = self.resolve(feature).ffmpeg;
        let cache = self.ensure_vmaf_cache(feature, &ffmpeg);
        if let Some(help) = &cache.filter_help {
            return help.clone();
        }
        let spec = ProcessSpec::output(
            ffmpeg,
            vec![
                "-hide_banner".to_owned(),
                "-h".to_owned(),
                "filter=libvmaf".to_owned(),
            ],
        );
        let help = process
            .output(&spec)
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).into_owned());
        cache.filter_help = Some(help.clone());
        help
    }

    /// 当前 ffmpeg 是否支持 `libvmaf_cuda`（与能力探测共用缓存）。
    pub fn vmaf_cuda_available(&mut self, feature: FfmpegFeature) -> bool {
        self.raw_capabilities(feature)
            .is_ok_and(|capabilities| capabilities.filters.contains("libvmaf_cuda"))
    }
}

// ---------------------------------------------------------------------------
// VMAF 扫描/模型验证辅助（唯一探测实现；ToolService 委托本模块）
// ---------------------------------------------------------------------------

/// 3FUI `获取FFmpegVmaf模型列表Async` 前置校验：ffmpeg `-filters` 可运行且包含 libvmaf。
pub fn vmaf_filters_query_error(process: &ToolProcess, ffmpeg: &Path) -> Option<String> {
    let spec = ProcessSpec::output(
        ffmpeg.to_path_buf(),
        vec!["-hide_banner".to_owned(), "-filters".to_owned()],
    );
    match process.output(&spec) {
        Err(_) => Some("无法运行 FFmpeg 滤镜查询（ffmpeg 不可执行）".to_owned()),
        Ok(output) if !output.status.success() => Some(format!(
            "FFmpeg 滤镜查询失败（退出码 {}）",
            output.status.code().unwrap_or(-1)
        )),
        Ok(output) => {
            let text = String::from_utf8_lossy(&output.stdout);
            let has_libvmaf = text.lines().any(|line| {
                line.split_whitespace()
                    .nth(1)
                    .is_some_and(|name| name.eq_ignore_ascii_case("libvmaf"))
            });
            if has_libvmaf {
                None
            } else {
                Some("当前 FFmpeg 不支持 libvmaf 滤镜".to_owned())
            }
        }
    }
}

/// 执行一次 VMAF 模型列表扫描：`ffmpeg -filters` 查询错误 + 二进制/运行库模型名扫描。
pub fn scan_vmaf_models(process: &ToolProcess, ffmpeg: &Path) -> (Vec<String>, Option<String>) {
    let error = vmaf_filters_query_error(process, ffmpeg);
    let models = vmaf_model_names(ffmpeg);
    (models, error)
}

/// 3FUI 原命令验证单个其他 VMAF 模型（默认 10s 超时；超时/错误都视为不可用）。
pub fn validate_vmaf_model_process(process: &ToolProcess, ffmpeg: &Path, model: &str) -> bool {
    validate_vmaf_model_process_with_timeout(process, ffmpeg, model, VMAF_MODEL_VALIDATE_TIMEOUT)
}

/// 可注入超时的验证实现（单测用假 ffmpeg 脚本）。
pub fn validate_vmaf_model_process_with_timeout(
    process: &ToolProcess,
    ffmpeg: &Path,
    model: &str,
    timeout: Duration,
) -> bool {
    validate_vmaf_model_process_cancellable(process, ffmpeg, model, timeout, &|| false)
}

/// 验证实现：等待期间轮询取消与超时；取消/超时经 [`ProcessControl`] kill 整个进程组
/// （Unix `process_group(0)`），并收尸子进程。
pub fn validate_vmaf_model_process_cancellable(
    process: &ToolProcess,
    ffmpeg: &Path,
    model: &str,
    timeout: Duration,
    cancel_requested: &(dyn Fn() -> bool + Send + Sync),
) -> bool {
    validate_vmaf_model_process_cancellable_tracked(
        process,
        ffmpeg,
        model,
        timeout,
        cancel_requested,
        None,
    )
}

/// 同 [`validate_vmaf_model_process_cancellable`]，并在校验子进程存活期间把其 PID 写入
/// `child_pid`（未运行/已回收时为 0），供宿主关闭路径同步终止整个进程组。
pub fn validate_vmaf_model_process_cancellable_tracked(
    process: &ToolProcess,
    ffmpeg: &Path,
    model: &str,
    timeout: Duration,
    cancel_requested: &(dyn Fn() -> bool + Send + Sync),
    child_pid: Option<&AtomicU32>,
) -> bool {
    let args = ffmpegfreeui_rs_core::tools::quality::validate_vmaf_model_args(model);
    let spec = ProcessSpec::spawn(
        ffmpeg.to_path_buf(),
        args,
        ProcessStdio::Null,
        ProcessStdio::Null,
        ProcessStdio::Null,
        true,
    );
    let Ok(mut child) = process.spawn(&spec) else {
        return false;
    };
    if let Some(slot) = child_pid {
        slot.store(child.id(), Ordering::SeqCst);
    }
    let deadline = Instant::now() + timeout;
    let result = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                if cancel_requested() || Instant::now() >= deadline {
                    process.terminate_child(&mut child);
                    break false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => {
                process.terminate_child(&mut child);
                break false;
            }
        }
    };
    if let Some(slot) = child_pid {
        slot.store(0, Ordering::SeqCst);
    }
    result
}

/// 供 app/runtime 解析 8 功能程序路径表（语义与平台 `resolve_queue_programs` 相同）。
pub fn resolve_feature_programs(
    settings: &FfmpegVersionSettings,
    exe_dir: impl AsRef<Path>,
) -> FeatureProgramsTable {
    resolve_queue_programs(settings, exe_dir.as_ref())
}

/// 平台扫描条目 → API DTO（分组/组件枚举映射；保留原始顺序与字段）。
fn version_entry_dto(entry: &FfmpegVersionEntry) -> FfmpegVersionEntryDto {
    FfmpegVersionEntryDto {
        folder: entry.folder.clone(),
        group: match entry.group {
            VersionGroup::CurrentDir => FfmpegVersionGroup::CurrentDir,
            VersionGroup::Environment => FfmpegVersionGroup::Environment,
            VersionGroup::Custom => FfmpegVersionGroup::Custom,
        },
        version: entry.version.clone(),
        components: entry
            .components
            .iter()
            .map(|component| match component {
                FfmpegComponent::Ffmpeg => FfmpegComponentDto::Ffmpeg,
                FfmpegComponent::Ffprobe => FfmpegComponentDto::Ffprobe,
                FfmpegComponent::Ffplay => FfmpegComponentDto::Ffplay,
            })
            .collect(),
        shared: entry.shared,
        available: entry.available,
    }
}

/// 名称集合 → 升序 `Vec`（固定 DTO 列表顺序）。
fn sorted_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut sorted: Vec<String> = names.into_iter().collect();
    sorted.sort();
    sorted
}

/// 规范化自定义目录列表：优先按平台「识别自定义目录」（展开 `bin`、文件取父目录）；
/// 未被识别的路径保留其规范化形式（允许运行期才放入可执行文件的任意目录）；去重保序。
fn normalize_custom_dirs(inputs: &[String]) -> Vec<String> {
    let mut normalized = FfmpegVersionSettings::default();
    for raw in inputs {
        let identified = identify_custom_dirs(std::slice::from_ref(raw));
        if identified.is_empty() {
            let path = normalize_folder_path(raw);
            if !path.is_empty() {
                normalized.add_custom_dir(&path);
            }
        } else {
            for candidate in identified {
                normalized.add_custom_dir(&candidate);
            }
        }
    }
    normalized.custom_dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use ffmpegfreeui_rs_core::ffmpeg::{ALL_FFMPEG_FEATURES, FfmpegComponent};
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
    use ffmpegfreeui_rs_platform::ffmpeg::FfmpegVersion;
    use sha2::{Digest, Sha256};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use crate::api::ffmpeg::FfmpegVersionGroup;
    use crate::settings::SettingsService;

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("系统时间")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-service-ffmpeg-{tag}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("创建临时目录");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_file_with_mode(path: &Path, bytes: &[u8], executable: bool) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("创建父目录");
        }
        fs::write(path, bytes).expect("写测试文件");
        #[cfg(unix)]
        if executable {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(path).expect("元数据").permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).expect("设置可执行权限");
        }
        #[cfg(not(unix))]
        let _ = executable;
    }

    fn sha256_hex_of(bytes: &[u8]) -> String {
        use std::fmt::Write as _;
        let digest = Sha256::digest(bytes);
        let mut text = String::with_capacity(64);
        for byte in digest {
            let _ = write!(text, "{byte:02x}");
        }
        text
    }

    fn count_lines(path: &Path) -> usize {
        fs::read_to_string(path)
            .map(|text| text.lines().count())
            .unwrap_or(0)
    }

    #[test]
    fn update_normalizes_dirs_and_assignments_and_persists() {
        let root = TempRoot::new("update");
        let data = DataPaths::from_root(root.path().join("data"));
        let tool_a = root.path().join("tool-a");
        let tool_b = root.path().join("tool-b");
        let tool_b_bin = tool_b.join("bin");
        let arbitrary = root.path().join("not-yet-populated");
        write_file_with_mode(&tool_a.join("ffmpeg"), b"#!/bin/sh\nexit 0\n", true);
        write_file_with_mode(&tool_b_bin.join("ffmpeg"), b"#!/bin/sh\nexit 0\n", true);
        let (mut service, _) = SettingsService::load(&data).expect("加载设置");

        let tool_a_text = tool_a.to_string_lossy().into_owned();
        let tool_b_text = tool_b.to_string_lossy().into_owned();
        let tool_b_bin_text = tool_b_bin.to_string_lossy().into_owned();
        let arbitrary_text = arbitrary.to_string_lossy().into_owned();
        let expected_primary = normalize_folder_path(&format!("{tool_a_text}/"));
        let expected_quality = normalize_folder_path(&format!("{tool_b_bin_text}/"));
        let expected_custom = vec![
            normalize_folder_path(&tool_a_text),
            normalize_folder_path(&tool_b_bin_text),
            normalize_folder_path(&arbitrary_text),
        ];
        let mut assignments = BTreeMap::new();
        assignments.insert("primary_encode".to_owned(), Some(format!("{tool_a_text}/")));
        assignments.insert("quality".to_owned(), Some(format!("{tool_b_bin_text}/")));
        let update = FfmpegVersionsUpdate {
            custom_dirs: vec![
                format!("{tool_a_text}/"),
                tool_a_text.clone(),
                tool_b_text,
                format!("{arbitrary_text}/"),
            ],
            feature_assignments: assignments,
        };
        let before_revision = service.revision().to_owned();
        let write = service
            .update_ffmpeg(&update, &before_revision)
            .expect("更新 FFmpeg 设置");

        assert_eq!(
            write.settings.ffmpeg_versions.custom_dirs, expected_custom,
            "目录应规范化、识别 bin 子目录、去重保序，并保留未识别的任意目录"
        );
        let mut expected_assignments = BTreeMap::new();
        expected_assignments.insert("primary_encode".to_owned(), expected_primary);
        expected_assignments.insert("quality".to_owned(), expected_quality);
        assert_eq!(
            write.settings.ffmpeg_versions.feature_assignments,
            expected_assignments
        );
        assert_eq!(service.settings(), &write.settings);
        let file_bytes = fs::read(&data.settings_file).expect("读取设置文件");
        assert_eq!(write.revision, sha256_hex_of(&file_bytes));
        assert_eq!(service.revision(), write.revision);
        assert_ne!(write.revision, before_revision);
        let persisted =
            Settings::from_json(&String::from_utf8_lossy(&file_bytes)).expect("持久化设置可解析");
        assert_eq!(persisted, write.settings);
        assert_eq!(
            persisted.ffmpeg_versions.custom_dirs,
            write.settings.ffmpeg_versions.custom_dirs
        );

        let exe_dir = root.path().join("exe");
        let ffmpeg_service = FfmpegService::new(&write.settings.ffmpeg_versions, &exe_dir);
        let primary_paths = ffmpeg_service.resolve(FfmpegFeature::PrimaryEncode);
        let tool_a_dir = normalize_folder_path(&tool_a_text);
        assert_eq!(
            primary_paths.ffmpeg,
            PathBuf::from(&tool_a_dir).join(FfmpegComponent::Ffmpeg.file_name())
        );
        assert_eq!(
            primary_paths.ffprobe,
            PathBuf::from(&tool_a_dir).join(FfmpegComponent::Ffprobe.file_name())
        );
        let quality_paths = ffmpeg_service.resolve(FfmpegFeature::Quality);
        let tool_b_bin_dir = normalize_folder_path(&tool_b_bin_text);
        assert_eq!(
            quality_paths.ffmpeg,
            PathBuf::from(&tool_b_bin_dir).join(FfmpegComponent::Ffmpeg.file_name())
        );
        assert_eq!(
            quality_paths.ffprobe,
            PathBuf::from(&tool_b_bin_dir).join(FfmpegComponent::Ffprobe.file_name())
        );
        let programs = ffmpeg_service.feature_programs();
        assert_eq!(
            programs.get(FfmpegFeature::PrimaryEncode).ffmpeg,
            primary_paths.ffmpeg
        );
        assert_eq!(
            programs.get(FfmpegFeature::Quality).ffprobe,
            quality_paths.ffprobe
        );
    }

    #[test]
    fn update_rejects_unknown_feature_and_invalid_revision() {
        let root = TempRoot::new("reject");
        let data = DataPaths::from_root(root.path().join("data"));
        let (mut service, _) = SettingsService::load(&data).expect("加载设置");
        let revision = service.revision().to_owned();
        let before_settings = service.settings().clone();
        let before_bytes = fs::read(&data.settings_file).expect("读取设置文件");

        let mut assignments = BTreeMap::new();
        assignments.insert("not_a_feature".to_owned(), Some("/opt/ffmpeg".to_owned()));
        let bad_update = FfmpegVersionsUpdate {
            custom_dirs: vec![],
            feature_assignments: assignments,
        };
        match service.update_ffmpeg(&bad_update, &revision) {
            Err(SettingsWriteError::InvalidValue { field, reason }) => {
                assert_eq!(field, "ffmpeg_versions.feature_assignments.not_a_feature");
                assert!(!reason.is_empty(), "应给出中文原因");
            }
            other => panic!("未知功能应返回 InvalidValue，实际 {other:?}"),
        }
        assert!(matches!(
            FfmpegService::validate_update(&bad_update),
            Err(SettingsWriteError::InvalidValue { .. })
        ));
        assert_eq!(service.settings(), &before_settings);
        assert_eq!(service.revision(), revision);
        assert_eq!(
            fs::read(&data.settings_file).expect("读取设置文件"),
            before_bytes
        );

        let mut assignments = BTreeMap::new();
        assignments.insert("primary_encode".to_owned(), Some("/opt/ffmpeg".to_owned()));
        let valid_update = FfmpegVersionsUpdate {
            custom_dirs: vec![],
            feature_assignments: assignments,
        };
        let stale = "0".repeat(64);
        assert_ne!(stale, revision);
        match service.update_ffmpeg(&valid_update, &stale) {
            Err(SettingsWriteError::Conflict { current, field }) => {
                assert_eq!(current, revision);
                assert_eq!(field, None);
            }
            other => panic!("过期 revision 应返回 Conflict，实际 {other:?}"),
        }
        assert_eq!(service.settings(), &before_settings);
        assert_eq!(service.revision(), revision);
        assert_eq!(
            fs::read(&data.settings_file).expect("读取设置文件"),
            before_bytes
        );
    }

    #[test]
    fn update_removes_assignment_with_null() {
        let root = TempRoot::new("null");
        let data = DataPaths::from_root(root.path().join("data"));
        let tool_dir = root.path().join("tool");
        write_file_with_mode(&tool_dir.join("ffmpeg"), b"#!/bin/sh\nexit 0\n", true);
        let tool = normalize_folder_path(&tool_dir.to_string_lossy());
        let (mut service, _) = SettingsService::load(&data).expect("加载设置");

        let mut assignments = BTreeMap::new();
        assignments.insert("primary_encode".to_owned(), Some(tool.clone()));
        assignments.insert("mux".to_owned(), Some(tool.clone()));
        assignments.insert("concat".to_owned(), Some(tool.clone()));
        let update = FfmpegVersionsUpdate {
            custom_dirs: vec![tool.clone()],
            feature_assignments: assignments,
        };
        let revision = service.revision().to_owned();
        let first = service
            .update_ffmpeg(&update, &revision)
            .expect("首次设置分配");
        assert_eq!(
            first
                .settings
                .ffmpeg_versions
                .feature_assignments
                .get("primary_encode"),
            Some(&tool)
        );
        assert_eq!(
            first
                .settings
                .ffmpeg_versions
                .feature_assignments
                .get("mux"),
            Some(&tool)
        );
        assert_eq!(
            first
                .settings
                .ffmpeg_versions
                .feature_assignments
                .get("concat"),
            Some(&tool)
        );

        let mut removal = BTreeMap::new();
        removal.insert("primary_encode".to_owned(), None);
        removal.insert("mux".to_owned(), Some(tool.clone()));
        let update_with_null = FfmpegVersionsUpdate {
            custom_dirs: first.settings.ffmpeg_versions.custom_dirs.clone(),
            feature_assignments: removal,
        };
        let second = service
            .update_ffmpeg(&update_with_null, &first.revision)
            .expect("null 删除分配");
        assert!(
            !second
                .settings
                .ffmpeg_versions
                .feature_assignments
                .contains_key("primary_encode"),
            "null 应删除对应功能分配"
        );
        assert_eq!(
            second
                .settings
                .ffmpeg_versions
                .feature_assignments
                .get("mux"),
            Some(&tool),
            "同一更新中显式给出的 mux 分配应保留"
        );
        assert!(
            !second
                .settings
                .ffmpeg_versions
                .feature_assignments
                .contains_key("concat"),
            "feature_assignments 为完整替换表：未在更新中给出的分配应被清除"
        );
        assert_eq!(
            second.settings.ffmpeg_versions.custom_dirs,
            first.settings.ffmpeg_versions.custom_dirs
        );
        let file_bytes = fs::read(&data.settings_file).expect("读取设置文件");
        let persisted =
            Settings::from_json(&String::from_utf8_lossy(&file_bytes)).expect("持久化设置可解析");
        assert!(
            !persisted
                .ffmpeg_versions
                .feature_assignments
                .contains_key("primary_encode")
        );
        assert_eq!(
            persisted.ffmpeg_versions.feature_assignments.get("mux"),
            Some(&tool)
        );
        assert!(
            !persisted
                .ffmpeg_versions
                .feature_assignments
                .contains_key("concat")
        );
        assert_eq!(second.revision, sha256_hex_of(&file_bytes));
        assert_eq!(service.revision(), second.revision);
        assert_ne!(second.revision, first.revision);

        // 空白字符串按未分配处理（与 core `set_feature_dir`/`assigned_dir` 一致）。
        let mut blank = BTreeMap::new();
        blank.insert("mux".to_owned(), Some("   ".to_owned()));
        let update_blank = FfmpegVersionsUpdate {
            custom_dirs: second.settings.ffmpeg_versions.custom_dirs.clone(),
            feature_assignments: blank,
        };
        let third = service
            .update_ffmpeg(&update_blank, &second.revision)
            .expect("空白分配应删除");
        assert!(
            third
                .settings
                .ffmpeg_versions
                .feature_assignments
                .is_empty()
        );
        let persisted = Settings::from_json(&String::from_utf8_lossy(
            &fs::read(&data.settings_file).expect("读取设置文件"),
        ))
        .expect("持久化设置可解析");
        assert!(persisted.ffmpeg_versions.feature_assignments.is_empty());
    }

    #[test]
    fn resolve_feature_programs_matches_platform_resolution() {
        let root = TempRoot::new("resolve");
        let exe_dir = root.path().join("exe");
        let mut version_settings = FfmpegVersionSettings::default();
        for (index, feature) in ALL_FFMPEG_FEATURES.iter().enumerate() {
            let dir = root.path().join(format!("feature-{index}"));
            let dir_text = dir.to_string_lossy().into_owned();
            version_settings.set_feature_dir(*feature, Some(&dir_text));
        }

        let platform_table = resolve_queue_programs(&version_settings, &exe_dir);
        assert_eq!(
            resolve_feature_programs(&version_settings, &exe_dir),
            platform_table
        );
        let service = FfmpegService::new(&version_settings, &exe_dir);
        assert_eq!(service.feature_programs(), platform_table);
        for feature in ALL_FFMPEG_FEATURES {
            let expected_platform = resolve_feature(&version_settings, &exe_dir, feature);
            let actual = service.resolve(feature);
            assert_eq!(actual, expected_platform, "功能 {}", feature.id());
            let assigned = version_settings.assigned_dir(feature).expect("已分配");
            assert_eq!(
                actual.ffmpeg,
                PathBuf::from(assigned).join(FfmpegComponent::Ffmpeg.file_name())
            );
            assert_eq!(
                actual.ffprobe,
                PathBuf::from(assigned).join(FfmpegComponent::Ffprobe.file_name())
            );
            let programs = service.feature_programs();
            assert_eq!(programs.get(feature).ffmpeg, actual.ffmpeg);
            assert_eq!(programs.get(feature).ffprobe, actual.ffprobe);
        }

        let mut changed = version_settings.clone();
        let new_primary = root.path().join("new-primary");
        let new_primary_text = new_primary.to_string_lossy().into_owned();
        changed.set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&new_primary_text));
        let updated_platform = resolve_queue_programs(&changed, &exe_dir);
        let mut service = service;
        service.update(&changed);
        assert_eq!(service.feature_programs(), updated_platform);
        assert_eq!(
            service.resolve(FfmpegFeature::PrimaryEncode).ffmpeg,
            new_primary.join(FfmpegComponent::Ffmpeg.file_name())
        );
        assert_eq!(
            service
                .feature_programs()
                .get(FfmpegFeature::PrimaryEncode)
                .ffprobe,
            new_primary.join(FfmpegComponent::Ffprobe.file_name())
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_finds_fake_ffmpeg_in_temp_dirs() {
        let root = TempRoot::new("scan");
        let tool_dir = root.path().join("tool");
        let script = "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then echo \"ffmpeg version 9.1.2 Copyright (c) 2000-2026 the FFmpeg developers\"; exit 0; fi\nexit 1\n";
        write_file_with_mode(&tool_dir.join("ffmpeg"), script.as_bytes(), true);
        let exe_dir = root.path().join("exe");
        let service = FfmpegService::new(&FfmpegVersionSettings::default(), &exe_dir);
        let entries = service
            .scan(&[format!("{}/", tool_dir.display())])
            .expect("扫描假目录");
        assert_eq!(
            entries.len(),
            1,
            "显式目录扫描只应返回这些目录（不混入平台默认候选）：{entries:?}"
        );
        let expected_folder = normalize_folder_path(&tool_dir.to_string_lossy());
        let entry = entries
            .iter()
            .find(|entry| entry.folder == expected_folder)
            .unwrap_or_else(|| panic!("应找到临时目录条目：{entries:?}"));
        assert_eq!(entry.group, FfmpegVersionGroup::Custom);
        assert_eq!(entry.version.as_deref(), Some("9.1.2"));
        assert_eq!(entry.components, vec![FfmpegComponentDto::Ffmpeg]);
        assert!(entry.available);
        assert!(!entry.shared);

        // directories 为空：按当前设置的自定义目录扫描（不写设置）。
        let mut configured = FfmpegVersionSettings::default();
        configured.add_custom_dir(&expected_folder);
        let configured_service = FfmpegService::new(&configured, &exe_dir);
        let entries = configured_service.scan(&[]).expect("按当前设置扫描");
        assert!(
            entries
                .iter()
                .any(|entry| entry.folder == expected_folder && entry.available)
        );
        assert_eq!(configured.custom_dirs, vec![expected_folder]);
    }

    #[cfg(unix)]
    #[test]
    fn capabilities_cached_and_handles_missing_ffmpeg() {
        let root = TempRoot::new("capabilities");
        let tool_dir = root.path().join("quality-tool");
        let counter = root.path().join("probe-counter.txt");
        let script = format!(
            "#!/bin/sh\necho run >> '{}'\ncase \"$*\" in\n  *-version*) echo \"ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers\" ;;\n  *-encoders*) printf 'Encoders:\\n V..... zlib zlib wrapper\\n V..... libx264 H.264\\n' ;;\n  *-filters*) printf 'Filters:\\n ... libvmaf VV->V VMAF\\n ... libvmaf_cuda VV->V CUDA VMAF\\n' ;;\n  *-hwaccels*) printf 'Hardware acceleration methods:\\nvaapi\\n' ;;\n  *-formats*) printf 'Formats:\\n DE matroska\\n' ;;\n  *) exit 1 ;;\nesac\n",
            counter.display()
        );
        write_file_with_mode(&tool_dir.join("ffmpeg"), script.as_bytes(), true);
        write_file_with_mode(
            &tool_dir.join("libavfilter.so.1"),
            b"vmaf_v1.0.16_3d0h hdr_vmaf_v1.0.16_3d0h",
            false,
        );
        let mut version_settings = FfmpegVersionSettings::default();
        let quality_dir = normalize_folder_path(&tool_dir.to_string_lossy());
        version_settings.set_feature_dir(FfmpegFeature::Quality, Some(&quality_dir));
        let exe_dir = root.path().join("exe");
        let mut service = FfmpegService::new(&version_settings, &exe_dir);

        let capabilities = service
            .capabilities(FfmpegFeature::Quality)
            .expect("能力探测应成功");
        assert_eq!(capabilities.feature, "quality");
        assert_eq!(
            capabilities.ffmpeg,
            tool_dir.join("ffmpeg").to_string_lossy().into_owned()
        );
        assert!(
            capabilities.version.contains("9.0.0"),
            "version 应为带版本号的文本：{}",
            capabilities.version
        );
        assert_eq!(capabilities.encoders, vec!["libx264", "zlib"]);
        assert_eq!(capabilities.filters, vec!["libvmaf", "libvmaf_cuda"]);
        assert_eq!(capabilities.hwaccels, vec!["vaapi"]);
        assert_eq!(capabilities.formats, vec!["matroska"]);
        assert_eq!(
            capabilities.vmaf_models,
            vec!["hdr_vmaf_v1.0.16_3d0h", "vmaf_v1.0.16_3d0h"]
        );
        assert!(capabilities.vmaf_hdr, "无 zimg 缺失标记时应为支持 HDR");
        assert!(capabilities.vmaf_cuda, "filters 含 libvmaf_cuda 时应为真");
        let runs_after_first = count_lines(&counter);
        assert_eq!(
            runs_after_first, 5,
            "首次探测应各运行一次 -version/-encoders/-filters/-hwaccels/-formats"
        );

        let second = service
            .capabilities(FfmpegFeature::Quality)
            .expect("第二次能力探测");
        assert_eq!(second, capabilities, "第二次应返回同一缓存结果");
        assert_eq!(
            count_lines(&counter),
            runs_after_first,
            "命中缓存时不得重新运行 ffmpeg"
        );
        let raw = service
            .raw_capabilities(FfmpegFeature::Quality)
            .expect("原始能力应与缓存同源");
        assert_eq!(raw.executable, tool_dir.join("ffmpeg"));
        assert_eq!(raw.version, FfmpegVersion::new(9, 0, 0));
        assert!(raw.has_encoder("libx264"));
        assert!(raw.has_filter("libvmaf_cuda"));
        assert_eq!(
            count_lines(&counter),
            runs_after_first,
            "raw_capabilities 应复用同一缓存"
        );

        service.invalidate_capabilities(FfmpegFeature::Quality);
        let refreshed = service
            .capabilities(FfmpegFeature::Quality)
            .expect("失效后重新探测");
        assert_eq!(refreshed, capabilities);
        assert_eq!(
            count_lines(&counter),
            runs_after_first * 2,
            "失效后应重新探测"
        );

        // 缺失 ffmpeg：返回错误而非 panic。
        let missing_dir = root.path().join("missing-tool");
        let mut missing_settings = FfmpegVersionSettings::default();
        let missing_text = normalize_folder_path(&missing_dir.to_string_lossy());
        missing_settings.set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&missing_text));
        let mut missing_service = FfmpegService::new(&missing_settings, &exe_dir);
        let error = missing_service
            .capabilities(FfmpegFeature::PrimaryEncode)
            .expect_err("缺失 ffmpeg 应失败");
        assert!(
            error.contains("探测 FFmpeg 能力失败"),
            "错误应说明能力探测失败：{error}"
        );
        assert!(
            error.contains(&missing_dir.join("ffmpeg").to_string_lossy().into_owned()),
            "错误应含 ffmpeg 路径：{error}"
        );
        assert!(
            missing_service
                .raw_capabilities(FfmpegFeature::PrimaryEncode)
                .is_err()
        );
    }
    // ------------------------------------------------------------------
    // VMAF 模型扫描/验证辅助（自 app tool_host 迁移）
    // ------------------------------------------------------------------

    fn test_process() -> ToolProcess {
        ToolProcess::platform()
    }

    fn temp_tool_script(name: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-service-vmaf-{name}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建临时目录");
        let path = dir.join("ffmpeg");
        fs::write(&path, body).expect("写假 ffmpeg");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&path).expect("元数据").permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&path, permissions).expect("设置权限");
            // 并行测试中其他 spawn 的 fork 可能继承本线程刚写入脚本的 fd，等待其 exec。
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        path
    }

    #[test]
    fn validate_vmaf_model_process_handles_exit_zero_one_and_timeout() {
        let ok = temp_tool_script("ok", "#!/bin/sh\nexit 0\n");
        let process = test_process();
        assert!(validate_vmaf_model_process_with_timeout(
            &process,
            &ok,
            "vmaf_v0.6.1",
            Duration::from_millis(500)
        ));
        let fail = temp_tool_script("fail", "#!/bin/sh\nexit 1\n");
        assert!(!validate_vmaf_model_process_with_timeout(
            &process,
            &fail,
            "vmaf_v0.6.1",
            Duration::from_millis(500)
        ));
        let hang = temp_tool_script("hang", "#!/bin/sh\nsleep 5\nexit 0\n");
        let started = Instant::now();
        assert!(!validate_vmaf_model_process_with_timeout(
            &process,
            &hang,
            "vmaf_v0.6.1",
            Duration::from_millis(300)
        ));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "超时应及时返回，不被 sleep 拖住"
        );
    }

    #[test]
    fn cancel_kills_running_ffmpeg_process_group_within_one_second() {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-service-vmaf-cancel-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建临时目录");
        let pid_file = dir.join("child.pid");
        let script = format!(
            "#!/bin/sh\necho $$ > {}\nexec sleep 5\n",
            pid_file.display()
        );
        let script_path = dir.join("ffmpeg");
        fs::write(&script_path, script).expect("写假 ffmpeg");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(&script_path).expect("元数据").permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&script_path, permissions).expect("设置权限");
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_cancel = Arc::clone(&cancel);
        let ffmpeg = script_path.clone();
        let handle = std::thread::spawn(move || {
            let cancelled = || thread_cancel.load(Ordering::SeqCst);
            validate_vmaf_model_process_cancellable(
                &test_process(),
                &ffmpeg,
                "vmaf_v0.6.1",
                Duration::from_secs(10),
                &cancelled,
            )
        });
        // 等待子进程真正启动（最多 2s）。
        let mut pid = None;
        for _ in 0..100 {
            if let Ok(text) = fs::read_to_string(&pid_file)
                && let Ok(value) = text.trim().parse::<u32>()
            {
                pid = Some(value);
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let pid = pid.expect("子进程应已启动并写入 pid");
        assert!(
            Path::new(&format!("/proc/{pid}")).exists(),
            "取消前子进程应存活"
        );
        let cancel_at = Instant::now();
        cancel.store(true, Ordering::SeqCst);
        let valid = handle.join().expect("验证线程应正常结束");
        assert!(!valid, "取消后验证应返回不可用");
        assert!(
            cancel_at.elapsed() < Duration::from_secs(1),
            "取消后应在 1s 内返回（实际 {:?}）",
            cancel_at.elapsed()
        );
        let mut gone = false;
        for _ in 0..100 {
            if !Path::new(&format!("/proc/{pid}")).exists() {
                gone = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(gone, "取消后子进程 {pid} 应在 1s 内从 /proc 消失");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vmaf_filters_query_error_matches_3fui_messages() {
        let no_libvmaf = temp_tool_script(
            "filters-missing",
            "#!/bin/sh\necho ' T. scale V->V x'\nexit 0\n",
        );
        let process = test_process();
        let error = vmaf_filters_query_error(&process, &no_libvmaf).expect("缺 libvmaf 应报错");
        assert_eq!(error, "当前 FFmpeg 不支持 libvmaf 滤镜");
        let has_libvmaf = temp_tool_script(
            "filters-ok",
            "#!/bin/sh\necho ' T. libvmaf VV->V Calculate VMAF'\nexit 0\n",
        );
        assert!(vmaf_filters_query_error(&process, &has_libvmaf).is_none());
        let failing = temp_tool_script("filters-fail", "#!/bin/sh\nexit 3\n");
        let error = vmaf_filters_query_error(&process, &failing).expect("非零退出应报错");
        assert!(error.contains("退出码 3"), "实际：{error}");
    }

    #[test]
    fn validate_vmaf_model_process_real_libvmaf_gated() {
        if std::env::var("FFMPEGFREEUI_RS_TEST_VMAF_FFMPEG")
            .ok()
            .as_deref()
            != Some("1")
        {
            return;
        }
        let ffmpeg = std::env::var("FFMPEGFREEUI_RS_TEST_FFMPEG")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("ffmpeg"));
        if std::process::Command::new(&ffmpeg)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| !status.success())
            .unwrap_or(true)
        {
            eprintln!("跳过：找不到真实 ffmpeg {ffmpeg:?}");
            return;
        }
        let started = Instant::now();
        let valid = validate_vmaf_model_process(&test_process(), &ffmpeg, "vmaf_v0.6.1neg");
        assert!(
            valid,
            "FFMPEGFREEUI_RS_TEST_VMAF_FFMPEG=1 时真实 ffmpeg 应能加载 vmaf_v0.6.1neg"
        );
        assert!(
            started.elapsed() < Duration::from_secs(12),
            "真实验证超过 12s：{:?}",
            started.elapsed()
        );
    }
}
