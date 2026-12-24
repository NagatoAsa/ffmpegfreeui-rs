//! 分段编码的队列运行时与检查点状态。
//!
//! 本模块提供引擎车道 6 的运行态模型与后台 IO 端口：
//! - [`SegmentRun`]：一次分段执行的运行态（检查点目录/索引/布局/当前动作/后台 IO 等待）；
//! - [`SegmentAction`]：分段动作模型（`LoadIndex`/`MinDurationProbe`/`Scan`/`EncodeSegment`/
//!   `ValidateSegment`/`HashSegment`/`SaveIndex`/`WriteManifest`/`Merge`/`Cleanup`/
//!   `FallbackNormal`）；
//! - [`SegmentIo`]：可注入的后台 IO 端口（哈希/索引读写/清单写/扫描与校验解析），
//!   默认实现 [`ThreadSegmentIo`] 用短生命周期线程 + channel；引擎在 tick 中非阻塞轮询，
//!   停止/断开时置取消标志并丢弃结果；
//! - 索引/清单原子替换（同目录临时文件 + rename），分段文件 `writing.mp4 → 000000.mp4`
//!   也复用 [`atomic_replace`]。
//!
//! 检查点目录（`.3fui-*`）属于输出目录、不登记 `TempCleanup`，成功时只清理本次清单引用的
//! 段与清单/索引；失败/停止保留。运行态不进入任务快照（无新增队列字段）。

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use crossbeam_channel::{Receiver, Sender, unbounded};
use sha2::{Digest, Sha256};

use crate::ffmpeg::FeaturePrograms;
use crate::segment::{
    ScanAccumulator, SegmentError, SegmentIndex, SegmentSpan, ValidateAccumulator,
};

/// 分段动作模型（非进程动作由后台 IO 端口推进）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentAction {
    /// 异步读取检查点索引（`index.json`）。
    LoadIndex,
    /// 最短时长探测（`min_minutes > 0` 且无可用索引）。
    MinDurationProbe,
    /// 原片扫描（ffprobe 解析 PTS/帧率/时长）。
    Scan,
    /// 编码一个分段（ffmpeg `视频分段命令`）。
    EncodeSegment,
    /// 校验临时分段（ffprobe 帧数/PTS/时基/编码头）。
    ValidateSegment,
    /// 计算分段/临时文件 SHA-256 或后台完成扫描/校验解析。
    HashSegment,
    /// 原子保存索引（`index.json`）。
    SaveIndex,
    /// 原子写清单（`video.ffconcat`）。
    WriteManifest,
    /// 合并阶段（普通单次步骤）。
    Merge,
    /// 成功后清理本次引用的段、清单、索引与空目录。
    Cleanup,
    /// 短片回退普通编码。
    FallbackNormal,
}

/// 分段执行阶段（用于停止/失败/清理日志与防重入）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentPhase {
    /// 准备（读索引/探测/扫描/建目录/保存索引）。
    Preparing,
    /// 分段编码/校验循环。
    Encoding,
    /// 合并阶段（普通步骤循环）。
    Merging,
    /// 已完成/已收尾。
    Done,
}

/// `SaveIndex` 完成后的后续推进。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveIndexNext {
    /// 首次保存（建目录后）→ 进入段循环。
    RunLoop,
    /// 每段校验并写索引后 → 推进到下一段/清单。
    AfterSegment,
}

/// `hash_file` 的用途：复用判定或校验后计算校验和。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentHashPurpose {
    /// 复用前比对索引校验和。
    ReuseCheck,
    /// 校验成功后计算正式段 SHA-256 入索引。
    PostValidate,
}

/// 后台 IO 结果的轮询句柄（非阻塞）。
pub struct SegmentIoHandle<T> {
    rx: Receiver<T>,
}

impl<T> SegmentIoHandle<T> {
    /// 由接收端构造。
    pub fn new(rx: Receiver<T>) -> Self {
        Self { rx }
    }

    /// 由 channel 接收端构造（测试注入用）。
    pub fn from_receiver(rx: Receiver<T>) -> Self {
        Self { rx }
    }

    /// 创建发送端与句柄（测试注入用）。
    pub fn channel() -> (Sender<T>, Self) {
        let (tx, rx) = unbounded();
        (tx, Self { rx })
    }

    /// 非阻塞取结果；未完成返回 `None`。
    pub fn try_take(&self) -> Option<T> {
        self.rx.try_recv().ok()
    }
}

/// 引擎等待中的后台 IO（一次仅一个；结果 token 与 `SegmentRun::wait_token` 匹配才接受）。
pub enum SegmentIoWait {
    /// 读索引：`Ok(None)` = 文件不存在。
    LoadIndex {
        /// 结果令牌。
        token: u64,
        /// 后台句柄。
        handle: SegmentIoHandle<Result<Option<Vec<u8>>, String>>,
    },
    /// 保存索引。
    SaveIndex {
        /// 结果令牌。
        token: u64,
        /// 完成后推进方向。
        next: SaveIndexNext,
        /// 后台句柄。
        handle: SegmentIoHandle<Result<(), String>>,
    },
    /// 写清单。
    WriteManifest {
        /// 结果令牌。
        token: u64,
        /// 后台句柄。
        handle: SegmentIoHandle<Result<(), String>>,
    },
    /// 哈希文件。
    Hash {
        /// 结果令牌。
        token: u64,
        /// 用途。
        purpose: SegmentHashPurpose,
        /// 段序号（复用检查或校验后入索引）。
        index: usize,
        /// 后台句柄。
        handle: SegmentIoHandle<Result<String, String>>,
    },
    /// 扫描解析（PTS 排序/CFR 判定）。
    FinishScan {
        /// 结果令牌。
        token: u64,
        /// 后台句柄。
        handle: SegmentIoHandle<Result<SegmentIndex, SegmentError>>,
    },
    /// 校验解析（帧槽/时基/编码头）。
    FinishValidate {
        /// 结果令牌。
        token: u64,
        /// 段序号。
        index: usize,
        /// 期望帧数。
        frames: u64,
        /// 后台句柄。
        handle: SegmentIoHandle<Result<String, SegmentError>>,
    },
}

/// 后台分段 IO 端口（测试可注入可阻塞假实现）。
///
/// 引擎在事件循环中只做非阻塞 `try_take`；停止/断开时置 `cancel` 并丢弃结果。
/// 索引/清单保存必须原子替换（同目录临时文件 + rename），取消时不得留下未完成写操作。
pub trait SegmentIo: Send + Sync {
    /// 读取索引文件（不存在 → `Ok(None)`；IO/权限错误 → `Err`）。
    fn load_index(
        &self,
        path: &Path,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<Option<Vec<u8>>, String>>;

    /// 原子保存索引（`index.json.tmp` → `index.json`）。
    fn save_index(
        &self,
        path: &Path,
        bytes: Vec<u8>,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<(), String>>;

    /// 原子写清单（`video.ffconcat.tmp` → `video.ffconcat`）。
    fn write_manifest(
        &self,
        path: &Path,
        bytes: Vec<u8>,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<(), String>>;

    /// 计算文件 SHA-256（大写十六进制；分块读取并周期检查取消）。
    fn hash_file(
        &self,
        path: &Path,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<String, String>>;

    /// 后台完成扫描解析（PTS 排序/恒帧率判定）。
    fn finish_scan(
        &self,
        accumulator: ScanAccumulator,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<SegmentIndex, SegmentError>>;

    /// 后台完成校验解析（帧槽/时基/编码头）。
    fn finish_validate(
        &self,
        accumulator: ValidateAccumulator,
        frames: u64,
        index: SegmentIndex,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<String, SegmentError>>;
}

/// 默认后台实现：每次操作一个短生命周期线程 + channel（不阻塞引擎事件循环）。
#[derive(Debug, Default, Clone, Copy)]
pub struct ThreadSegmentIo;

impl ThreadSegmentIo {
    /// 新建默认后台 IO 实现。
    pub fn new() -> Self {
        Self
    }

    fn spawn<T, F>(job: F) -> SegmentIoHandle<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (tx, handle) = SegmentIoHandle::channel();
        let _ = thread::Builder::new()
            .name("segment-io".to_owned())
            .spawn(move || {
                let result = job();
                let _ = tx.send(result);
            });
        handle
    }
}

impl SegmentIo for ThreadSegmentIo {
    fn load_index(
        &self,
        path: &Path,
        _cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<Option<Vec<u8>>, String>> {
        let path = path.to_path_buf();
        Self::spawn(move || match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("读取检查点索引失败：{error}")),
        })
    }

    fn save_index(
        &self,
        path: &Path,
        bytes: Vec<u8>,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<(), String>> {
        let path = path.to_path_buf();
        Self::spawn(move || write_atomic_cancellable(&path, &bytes, &cancel))
    }

    fn write_manifest(
        &self,
        path: &Path,
        bytes: Vec<u8>,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<(), String>> {
        let path = path.to_path_buf();
        Self::spawn(move || write_atomic_cancellable(&path, &bytes, &cancel))
    }

    fn hash_file(
        &self,
        path: &Path,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<String, String>> {
        let path = path.to_path_buf();
        Self::spawn(move || hash_file_blocking(&path, &cancel))
    }

    fn finish_scan(
        &self,
        accumulator: ScanAccumulator,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<SegmentIndex, SegmentError>> {
        Self::spawn(move || {
            if cancel.load(Ordering::SeqCst) {
                return Err(SegmentError::InvalidIndex);
            }
            accumulator.finish()
        })
    }

    fn finish_validate(
        &self,
        accumulator: ValidateAccumulator,
        frames: u64,
        index: SegmentIndex,
        cancel: Arc<AtomicBool>,
    ) -> SegmentIoHandle<Result<String, SegmentError>> {
        Self::spawn(move || {
            if cancel.load(Ordering::SeqCst) {
                return Err(SegmentError::InvalidIndex);
            }
            accumulator.finish(frames, &index)
        })
    }
}

/// 分块哈希文件（1 MiB/块；每块检查取消；返回大写十六进制 SHA-256）。
fn hash_file_blocking(path: &Path, cancel: &AtomicBool) -> Result<String, String> {
    if cancel.load(Ordering::SeqCst) {
        return Err("已取消".to_owned());
    }
    let mut file = fs::File::open(path).map_err(|error| format!("打开文件失败：{error}"))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err("已取消".to_owned());
        }
        let read = file
            .read(&mut buffer)
            .map_err(|error| format!("读取文件失败：{error}"))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    if cancel.load(Ordering::SeqCst) {
        return Err("已取消".to_owned());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02X}"));
    }
    Ok(out)
}

/// 同目录临时文件 + rename 的原子替换；`from` 与 `to` 必须同文件系统/目录。
///
/// Unix `rename` 原子覆盖；Windows `rename` 目标存在会失败，此时删除目标后重试
/// （对应 VB `File.Move(..., overwrite:=true)`）。
pub fn atomic_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(first) => {
            if to.exists() {
                fs::remove_file(to)?;
                fs::rename(from, to)
            } else {
                Err(first)
            }
        }
    }
}

/// 原子写文件（临时文件 `{文件名}.tmp`，写完后 rename）；取消时删除临时文件且不改正式文件。
fn write_atomic_cancellable(path: &Path, bytes: &[u8], cancel: &AtomicBool) -> Result<(), String> {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| "目标路径缺少文件名".to_owned())?;
    let tmp = path.with_file_name(format!("{file_name}.tmp"));
    if cancel.load(Ordering::SeqCst) {
        return Err("已取消".to_owned());
    }
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(format!("写入临时文件失败：{error}"));
    }
    if cancel.load(Ordering::SeqCst) {
        let _ = fs::remove_file(&tmp);
        return Err("已取消".to_owned());
    }
    if let Err(error) = atomic_replace(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!("替换目标文件失败：{error}"));
    }
    Ok(())
}

/// 一次分段执行的运行态（仅存在于 `RunningTask`；不进入任务/步骤快照）。
pub struct SegmentRun {
    /// 本次任务启动时按功能解析出的程序快照（ffmpeg/ffprobe 全程沿用）。
    pub programs: FeaturePrograms,
    /// 检查点目录 `<输出父目录>/.3fui-<32 位大写 hex>`。
    pub folder: PathBuf,
    /// `index.json` 路径。
    pub index_path: PathBuf,
    /// `video.ffconcat` 路径。
    pub manifest_path: PathBuf,
    /// 当前可复用索引（`None` = 需探测/扫描）。
    pub index: Option<SegmentIndex>,
    /// 按绝对帧号计算的布局（`layout`）。
    pub spans: Vec<SegmentSpan>,
    /// 当前动作（用于步骤/进度/完成路由/失败文案）。
    pub action: Option<SegmentAction>,
    /// 执行阶段。
    pub phase: SegmentPhase,
    /// 取消标志（停止/断开时置位；后台线程尽快结束并丢弃结果）。
    pub cancel: Arc<AtomicBool>,
    /// 等待中的后台 IO（一次一个；结果令牌必须等于 `wait_token`）。
    pub wait: Option<SegmentIoWait>,
    /// 最近一次提交的后台 IO 令牌（单调递增）。
    pub wait_token: u64,
    /// 下一个待处理段序号（0 起）。
    pub next_index: usize,
    /// 已合并/已处理的段数（成功后只清理 `0..merged_count` 引用的段）。
    pub merged_count: usize,
    /// 当前正在编码/校验的段序号。
    pub active_index: Option<usize>,
    /// 当前正在编码/校验的段跨度。
    pub active_span: Option<SegmentSpan>,
    /// 扫描 stdout 累加器（不写步骤缓存/日志/进度）。
    pub scan: Option<ScanAccumulator>,
    /// 校验 stdout 累加器。
    pub validate: Option<ValidateAccumulator>,
    /// 最短时长探测 stdout 行（不写步骤缓存/日志/进度）。
    pub duration_lines: Vec<String>,
    /// 检查点目录是否已创建（只在首次准备时创建一次、只记一次日志）。
    pub folder_ready: bool,
    /// 成功清理是否已执行（防重入）。
    pub cleanup_done: bool,
}

impl SegmentRun {
    /// 新建运行态（`action=None`；由引擎立刻提交 `LoadIndex`）。
    pub fn new(
        programs: FeaturePrograms,
        folder: PathBuf,
        index_path: PathBuf,
        manifest_path: PathBuf,
    ) -> Self {
        Self {
            programs,
            folder,
            index_path,
            manifest_path,
            index: None,
            spans: Vec::new(),
            action: None,
            phase: SegmentPhase::Preparing,
            cancel: Arc::new(AtomicBool::new(false)),
            wait: None,
            wait_token: 0,
            next_index: 0,
            merged_count: 0,
            active_index: None,
            active_span: None,
            scan: None,
            validate: None,
            duration_lines: Vec::new(),
            folder_ready: false,
            cleanup_done: false,
        }
    }

    /// 取消后台 IO（停止/断开/失败收尾；结果丢弃）。
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// 是否已取消。
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 分配下一次后台 IO 的结果令牌并返回。
    pub fn next_wait_token(&mut self) -> u64 {
        self.wait_token = self.wait_token.wrapping_add(1);
        self.wait_token
    }

    /// 丢弃等待中的后台 IO（结果到达也不会被接受）。
    pub fn discard_wait(&mut self) {
        self.wait = None;
    }

    /// 进入扫描：新建累加器。
    pub fn begin_scan(&mut self) {
        self.scan = Some(ScanAccumulator::new());
        self.action = Some(SegmentAction::Scan);
    }

    /// 进入校验：新建累加器。
    pub fn begin_validate(&mut self) {
        self.validate = Some(ValidateAccumulator::new());
        self.action = Some(SegmentAction::ValidateSegment);
    }

    /// 进入最短时长探测：清空 stdout 行。
    pub fn begin_duration_probe(&mut self) {
        self.duration_lines.clear();
        self.action = Some(SegmentAction::MinDurationProbe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait<T>(handle: SegmentIoHandle<T>) -> T {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(value) = handle.try_take() {
                return value;
            }
            assert!(std::time::Instant::now() < deadline, "等待后台 IO 超时");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    #[test]
    fn thread_io_hash_matches_sha256_and_cancels() {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-segment-io-hash-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("payload.bin");
        fs::write(&file, b"hello segment").unwrap();
        let io = ThreadSegmentIo::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let hash = wait(io.hash_file(&file, cancel.clone())).expect("哈希成功");
        assert_eq!(hash.len(), 64);
        assert!(
            hash.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_lowercase())
        );
        // 参考值：`sha256sum` 之外的独立路径：同一实现重复确定性 + 空文件已知值。
        let empty = dir.join("empty.bin");
        fs::write(&empty, b"").unwrap();
        let empty_hash = wait(io.hash_file(&empty, cancel.clone())).expect("空文件哈希");
        assert_eq!(
            empty_hash,
            "E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855"
        );
        cancel.store(true, Ordering::SeqCst);
        let cancelled = wait(io.hash_file(&file, cancel));
        assert!(cancelled.is_err(), "取消后哈希应返回错误");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn thread_io_atomic_replaces_index_and_manifest_without_tmp() {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-segment-io-atomic-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let io = ThreadSegmentIo::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let index = dir.join("index.json");
        fs::write(&index, b"old").unwrap();
        wait(io.save_index(&index, b"new-index".to_vec(), cancel.clone())).expect("保存索引");
        assert_eq!(fs::read(&index).unwrap(), b"new-index");
        assert!(!dir.join("index.json.tmp").exists(), "不得残留临时索引文件");
        let manifest = dir.join("video.ffconcat");
        wait(io.write_manifest(
            &manifest,
            b"ffconcat version 1.0\n".to_vec(),
            cancel.clone(),
        ))
        .expect("写清单");
        assert_eq!(
            fs::read(&manifest).unwrap(),
            b"ffconcat version 1.0\n".to_vec()
        );
        assert!(
            !dir.join("video.ffconcat.tmp").exists(),
            "不得残留临时清单文件"
        );
        assert_eq!(
            wait(io.load_index(&index, cancel.clone())).expect("读取索引"),
            Some(b"new-index".to_vec())
        );
        assert_eq!(
            wait(io.load_index(&dir.join("missing.json"), cancel.clone())).expect("缺失索引"),
            None
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
