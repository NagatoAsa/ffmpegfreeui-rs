//! 质量评测页持久化服务端存储（Web 质量页唯一写入者）。
//!
//! - [`QualityPageStore`]：单锁持有 `<data>/QualityPage.json`（与桌面同一 v4 schema）的
//!   配置、运行状态机（复用 core [`QualityRunModel`]）、活动/最新运行 id 与 blocked 状态；
//! - 加载：复用 core 校验/恢复（v1–v3 配置迁移、`running`→`cancelled` 归一）；损坏/字段
//!   非法/版本 >4 → `blocked`（保留原文件、不阻止服务启动、所有写操作拒绝）；读取 IO 失败
//!   → `Io`（API 500，不覆盖未知文件）；缺失文件是正常空态（读取不创建文件）；
//! - 写入：复用 core 原子写 helper（写前校验现有文件拒绝覆盖损坏/高版本、同目录唯一临时
//!   文件 + `sync_all` + rename、失败清理临时文件）；IO/serde 由调用方（Web 路由）放入
//!   `spawn_blocking`，sink 在质量后台线程执行；无自动备份/清理；
//! - 读取视图：按共享还原规则生成 v4 文档（不写盘）；候选/结果文件仅在**媒体根内**做
//!   存在性过滤（根外字符串不探测、保留）；内部保留原始数据，读取不丢弃已存曲线；
//! - 写入语义：`apply_config` 只替换配置并保留 evaluation；`clear_records` 清记录保留候选；
//!   `remove_files` 同时移除配置候选与 evaluation 文件；`set_run_config` 为运行前 best-effort
//!   配置写入；活动质量运行期间拒绝配置/clear/remove（`RunActive`）；
//! - 页面 sink（[`QualitySink`]）：由 [`QualityPageStore::sink`] 创建；状态迁移写盘，逐帧
//!   进度/日志只在内存；写失败只记录（不使质量运行失败）；`quality_finish` 先落盘终态再
//!   清空 `active_run_id`；`evaluation_run_id` 记录产生当前 evaluation 的最近运行（内存）；
//! - 不依赖 `ui`；不访问配置/媒体路径的读写（仅在媒体根内做存在性检查）；固定页面路径
//!   `<data>/QualityPage.json`。

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use ffmpegfreeui_rs_core::tools::quality::page::{
    QualityPageConfig, QualityPageDocumentError, QualityRunModel, QualityRunSnapshot,
    page_document_json, quality_page_path, read_quality_page_text, restore_page_document,
    validate_quality_document_text, write_quality_json_atomic,
};
use ffmpegfreeui_rs_core::tools::quality::{QualityMetric, QualityResult};
use serde_json::Value;

use crate::api::tools::{QualityPageBlockedDto, QualityPageBlockedReason, QualityPageViewDto};
use crate::media::MediaRoots;
use crate::tools::runs::{QualityBegin, QualitySink};

/// 页面状态文件 blocked 时写操作返回的固定中文提示（沿用桌面语义，不暴露路径/IO 细节）。
pub const QUALITY_PAGE_BLOCKED_MESSAGE: &str =
    "质量评测页面状态文件损坏或版本不兼容，已保留原文件并暂停自动保存。";

/// 质量评测页存储错误（Web 层映射为统一错误码；细节只写服务日志）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QualityPageError {
    /// 当前存在活动质量运行（配置/clear/remove/运行前配置写入被拒绝）。
    RunActive,
    /// 页面文件损坏/字段非法/版本较新（保留原文件，暂停写）。
    Blocked,
    /// 请求形状/保留字段非法（422 级别）。
    InvalidRequest(String),
    /// 读写/序列化失败（细节供服务端日志，不回显客户端）。
    Io(String),
}

impl fmt::Display for QualityPageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RunActive => formatter.write_str("已有质量评测正在运行"),
            Self::Blocked => formatter.write_str(QUALITY_PAGE_BLOCKED_MESSAGE),
            Self::InvalidRequest(message) => formatter.write_str(message),
            Self::Io(message) => write!(formatter, "IO 失败：{message}"),
        }
    }
}

impl std::error::Error for QualityPageError {}

/// 校验页面配置请求体（PUT config / run `page_config`）：顶层必须为对象且不含保留键
/// `version`/`evaluation`；字段值按共享配置模型容错规范化。
///
/// # Errors
/// 非对象或含保留键时返回 [`QualityPageError::InvalidRequest`]。
pub fn validate_page_config_value(value: &Value) -> Result<QualityPageConfig, QualityPageError> {
    let Some(object) = value.as_object() else {
        return Err(QualityPageError::InvalidRequest(
            "页面配置必须是 JSON 对象".to_owned(),
        ));
    };
    for reserved in ["version", "evaluation"] {
        if object.contains_key(reserved) {
            return Err(QualityPageError::InvalidRequest(format!(
                "页面配置不能包含保留字段：{reserved}"
            )));
        }
    }
    Ok(QualityPageConfig::from_document(value))
}

fn blocked_from_error(error: &QualityPageDocumentError) -> QualityPageBlockedDto {
    QualityPageBlockedDto {
        reason: QualityPageBlockedReason::from_core_reason(error.reason()),
        message: error.load_message(),
    }
}

fn fallback_blocked() -> QualityPageBlockedDto {
    QualityPageBlockedDto {
        reason: QualityPageBlockedReason::Invalid,
        message: QUALITY_PAGE_BLOCKED_MESSAGE.to_owned(),
    }
}

fn report_persist(action: &str, result: Result<(), QualityPageError>) {
    match result {
        Ok(()) | Err(QualityPageError::Blocked) => {}
        Err(error) => {
            eprintln!("[ffmpegfreeui-rs] [警告] 质量评测页面持久化失败（{action}）：{error}");
        }
    }
}

/// 存储内部状态（`inner` 互斥锁保护；配置/状态机/run id/blocked 同一临界区）。
#[derive(Default)]
struct Inner {
    config: QualityPageConfig,
    model: QualityRunModel,
    /// 是否已有页面文档（文件存在并有效，或内存已有写入草稿）；缺省 → GET `document=null`。
    has_document: bool,
    active_run_id: Option<String>,
    evaluation_run_id: Option<String>,
    blocked: Option<QualityPageBlockedDto>,
    read_error: Option<String>,
    /// 运行开始前的快照与 `evaluation_run_id`（线程启动失败回滚用）。
    run_backup: Option<(QualityRunSnapshot, Option<String>)>,
}

impl Inner {
    fn is_run_active(&self) -> bool {
        self.active_run_id.is_some() || self.model.snapshot().running
    }
}

/// 质量评测页持久化存储（全局单例；Web 启动时创建并注入 `ToolService`/`AppState`）。
pub struct QualityPageStore {
    path: PathBuf,
    media: Arc<MediaRoots>,
    inner: Mutex<Inner>,
}

impl QualityPageStore {
    /// 从数据目录加载 `<data>/QualityPage.json`（缺失=空态；损坏/高版本=blocked；读取 IO
    /// 失败记录错误但不阻止启动）。
    #[must_use]
    pub fn load(data_root: &Path, media: Arc<MediaRoots>) -> Arc<Self> {
        let path = quality_page_path(data_root);
        let mut inner = Inner::default();
        match read_quality_page_text(&path) {
            Ok(None) => {}
            Ok(Some(text)) => match validate_quality_document_text(&text) {
                Ok(value) => {
                    // 加载时不做媒体存在性过滤（视图才过滤）：保留全部已存结果；
                    // 仍按共享恢复规则迁移 v1–v3 配置并把历史 running 归一为 cancelled。
                    let restored = restore_page_document(&value, &|_| true);
                    inner.config = restored.config;
                    inner
                        .model
                        .restore_snapshot(restored.snapshot.unwrap_or_default());
                    inner.has_document = true;
                }
                Err(error) => {
                    eprintln!("[ffmpegfreeui-rs] [警告] {}", error.load_message());
                    inner.blocked = Some(blocked_from_error(&error));
                }
            },
            Err(error) => {
                eprintln!(
                    "[ffmpegfreeui-rs] [警告] 读取质量评测页面状态失败（{}）：{error}",
                    path.display()
                );
                inner.read_error = Some(error.to_string());
            }
        }
        Arc::new(Self {
            path,
            media,
            inner: Mutex::new(inner),
        })
    }

    /// 页面文件路径（固定 `<data>/QualityPage.json`）。
    #[must_use]
    pub fn page_path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 媒体根内存在性判定：仅媒体根内路径探测；根外/相对/空路径按既有语义处理
    /// （空视为缺失；根外与相对字符串不探测、保留）。
    fn exists_in_media(&self, raw: &str) -> bool {
        if raw.is_empty() {
            return false;
        }
        let path = Path::new(raw);
        if !path.is_absolute() {
            return true;
        }
        if !self.media.roots().iter().any(|root| path.starts_with(root)) {
            return true;
        }
        self.media.resolve_media_file(path).is_ok()
    }

    /// 读取规范化页面视图（不写盘）。
    ///
    /// # Errors
    /// 启动时读取页面文件 IO 失败 → [`QualityPageError::Io`]；序列化/解析内部错误同。
    pub fn view(&self) -> Result<QualityPageViewDto, QualityPageError> {
        let inner = self.lock();
        if let Some(error) = &inner.read_error {
            return Err(QualityPageError::Io(error.clone()));
        }
        let active_run_id = inner.active_run_id.clone();
        let evaluation_run_id = inner.evaluation_run_id.clone();
        if let Some(blocked) = &inner.blocked {
            return Ok(QualityPageViewDto {
                document: None,
                active_run_id,
                evaluation_run_id,
                blocked: Some(blocked.clone()),
            });
        }
        let document = self.view_document(&inner)?;
        Ok(QualityPageViewDto {
            document,
            active_run_id,
            evaluation_run_id,
            blocked: None,
        })
    }

    fn parse_document(text: &str) -> Result<Value, QualityPageError> {
        serde_json::from_str(text)
            .map_err(|error| QualityPageError::Io(format!("解析质量评测页面文档失败：{error}")))
    }

    fn view_document(&self, inner: &Inner) -> Result<Option<Value>, QualityPageError> {
        if !inner.has_document {
            return Ok(None);
        }
        let snapshot = inner.model.snapshot();
        if inner.active_run_id.is_some() {
            // 活动运行：保留 running/live 状态；仅按共享存在性规则过滤候选与文件。
            let mut config = inner.config.clone();
            config
                .candidates
                .retain(|candidate| self.exists_in_media(candidate));
            let mut active = snapshot;
            let mut files = Vec::new();
            for candidate in &config.candidates {
                if let Some(file) = active.files.iter().find(|file| &file.path == candidate) {
                    files.push(file.clone());
                }
            }
            active.files = files;
            if active.metrics.is_empty() {
                active.metrics = config.selected_metrics();
            }
            if active.actual_model.is_empty() {
                active.actual_model = active
                    .files
                    .iter()
                    .flat_map(|file| file.cells.iter())
                    .map(|cell| cell.actual_model.clone())
                    .find(|model| !model.is_empty())
                    .unwrap_or_default();
            }
            let text = page_document_json(&config, &active);
            return Self::parse_document(&text).map(Some);
        }
        // 空闲：全部候选在媒体根内存在（或根外保留）且无遗留 running → 直接输出规范文档。
        let all_exist = inner
            .config
            .candidates
            .iter()
            .all(|candidate| self.exists_in_media(candidate));
        let raw_text = page_document_json(&inner.config, &snapshot);
        if all_exist && !snapshot.running {
            return Self::parse_document(&raw_text).map(Some);
        }
        // 有缺失/需归一：按共享恢复规则生成视图（不修改内部状态/不写盘）。
        let raw = Self::parse_document(&raw_text)?;
        let restored = restore_page_document(&raw, &|candidate| self.exists_in_media(candidate));
        let restored_snapshot = restored.snapshot.unwrap_or_default();
        let text = page_document_json(&restored.config, &restored_snapshot);
        Self::parse_document(&text).map(Some)
    }

    /// 写前校验失败时分类现有文件（保留原文件）。
    fn classify_blocked(&self) -> QualityPageBlockedDto {
        match read_quality_page_text(&self.path) {
            Ok(Some(text)) => match validate_quality_document_text(&text) {
                Ok(_) => fallback_blocked(),
                Err(error) => blocked_from_error(&error),
            },
            _ => fallback_blocked(),
        }
    }

    /// 在持有 `inner` 锁时生成 v4 文档并原子写盘（写前校验由 core helper 完成）。
    ///
    /// - 已 blocked / 读错误 → 不触碰文件；
    /// - 现有文件损坏/高版本（`InvalidData`）→ 记录 blocked 并保留原文件；
    /// - 其它 IO 失败 → 返回 `Io`（内存草稿保留，后续写入重试）。
    fn persist_locked(
        &self,
        inner: &mut Inner,
        config: &QualityPageConfig,
        snapshot: &QualityRunSnapshot,
    ) -> Result<(), QualityPageError> {
        if inner.blocked.is_some() {
            return Err(QualityPageError::Blocked);
        }
        if let Some(error) = &inner.read_error {
            return Err(QualityPageError::Io(error.clone()));
        }
        let text = page_document_json(config, snapshot);
        match write_quality_json_atomic(&self.path, &text) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                let blocked = self.classify_blocked();
                eprintln!(
                    "[ffmpegfreeui-rs] [警告] 写入质量评测页面状态被拒绝（保留原文件）：{}",
                    blocked.message
                );
                inner.blocked = Some(blocked);
                Err(QualityPageError::Blocked)
            }
            Err(error) => {
                eprintln!("[ffmpegfreeui-rs] [警告] 写入质量评测页面状态失败：{error}");
                Err(QualityPageError::Io(error.to_string()))
            }
        }
    }

    /// 保存页面配置（请求体为配置对象）：只替换配置部分并保留 evaluation。
    ///
    /// # Errors
    /// - 非法形状 → [`QualityPageError::InvalidRequest`]；
    /// - blocked → [`QualityPageError::Blocked`]（不修改内存/文件）；
    /// - 活动运行 → [`QualityPageError::RunActive`]（不修改内存/文件）；
    /// - 写失败 → [`QualityPageError::Io`]（保留已应用的内存草稿，后续写入重试）。
    pub fn apply_config(&self, value: &Value) -> Result<(), QualityPageError> {
        let config = validate_page_config_value(value)?;
        let mut inner = self.lock();
        if inner.blocked.is_some() {
            return Err(QualityPageError::Blocked);
        }
        if let Some(error) = &inner.read_error {
            return Err(QualityPageError::Io(error.clone()));
        }
        if inner.is_run_active() {
            return Err(QualityPageError::RunActive);
        }
        let snapshot = inner.model.snapshot();
        match self.persist_locked(&mut inner, &config, &snapshot) {
            Ok(()) => {
                inner.config = config;
                inner.has_document = true;
                Ok(())
            }
            Err(QualityPageError::Blocked) => Err(QualityPageError::Blocked),
            Err(error @ QualityPageError::Io(_)) => {
                // 桌面同义：保留已应用的内存草稿，后续帧末/写入重试。
                inner.config = config;
                inner.has_document = true;
                Err(error)
            }
            Err(other) => Err(other),
        }
    }

    /// 清除记录（等同桌面 `QualityRunState::clear_records`）：`path=None` 清全部；否则只清匹配
    /// 文件。状态置 waiting、清 recent_error 与全部 cell 数据；保留配置/候选与其它文件。
    ///
    /// # Errors
    /// blocked / 活动运行 / 写失败语义同 [`Self::apply_config`]。
    pub fn clear_records(&self, path: Option<&str>) -> Result<(), QualityPageError> {
        let mut inner = self.lock();
        if inner.blocked.is_some() {
            return Err(QualityPageError::Blocked);
        }
        if let Some(error) = &inner.read_error {
            return Err(QualityPageError::Io(error.clone()));
        }
        if inner.is_run_active() {
            return Err(QualityPageError::RunActive);
        }
        if !inner.has_document {
            return Ok(());
        }
        let previous = inner.model.snapshot();
        let matched = previous
            .files
            .iter()
            .any(|file| path.is_none_or(|target| target == file.path));
        if !matched {
            return Ok(());
        }
        let config = inner.config.clone();
        if !inner.model.clear_records(path) {
            return Err(QualityPageError::RunActive);
        }
        let updated = inner.model.snapshot();
        let result = self.persist_locked(&mut inner, &config, &updated);
        if result == Err(QualityPageError::Blocked) {
            inner.model.restore_snapshot(previous);
        }
        result
    }

    /// 移除文件及其记录：`all=true` 忽略 `paths` 移除全部候选与文件；否则按 `paths` 精确
    /// 字符串移除（去重）。不访问 `paths` 对应的本地文件。
    ///
    /// # Errors
    /// blocked / 活动运行 / 写失败语义同 [`Self::apply_config`]。
    pub fn remove_files(&self, paths: &[String], all: bool) -> Result<(), QualityPageError> {
        let mut inner = self.lock();
        if inner.blocked.is_some() {
            return Err(QualityPageError::Blocked);
        }
        if let Some(error) = &inner.read_error {
            return Err(QualityPageError::Io(error.clone()));
        }
        if inner.is_run_active() {
            return Err(QualityPageError::RunActive);
        }
        if !inner.has_document {
            return Ok(());
        }
        let previous_snapshot = inner.model.snapshot();
        let targets: std::collections::BTreeSet<&str> = paths.iter().map(String::as_str).collect();
        let touches_config = if all {
            !inner.config.candidates.is_empty()
        } else {
            inner
                .config
                .candidates
                .iter()
                .any(|candidate| targets.contains(candidate.as_str()))
        };
        let touches_evaluation = if all {
            !previous_snapshot.files.is_empty()
        } else {
            previous_snapshot
                .files
                .iter()
                .any(|file| targets.contains(file.path.as_str()))
        };
        if !touches_config && !touches_evaluation {
            return Ok(());
        }
        let mut new_config = inner.config.clone();
        if all {
            new_config.candidates.clear();
            inner.model.remove_all();
        } else {
            new_config
                .candidates
                .retain(|candidate| !targets.contains(candidate.as_str()));
            for target in &targets {
                inner.model.remove_file(target);
            }
        }
        let updated = inner.model.snapshot();
        match self.persist_locked(&mut inner, &new_config, &updated) {
            Ok(()) => {
                inner.config = new_config;
                inner.has_document = true;
                Ok(())
            }
            Err(QualityPageError::Blocked) => {
                inner.model.restore_snapshot(previous_snapshot);
                Err(QualityPageError::Blocked)
            }
            Err(error) => {
                inner.config = new_config;
                inner.has_document = true;
                Err(error)
            }
        }
    }

    /// 运行前 best-effort 写入页面配置（不阻断运行；blocked/活动运行不做任何修改）。
    ///
    /// # Errors
    /// 非法形状 → [`QualityPageError::InvalidRequest`]；blocked → [`QualityPageError::Blocked`]；
    /// 活动运行 → [`QualityPageError::RunActive`]；写失败 → [`QualityPageError::Io`]
    /// （IO 失败保留内存配置草稿供运行 begin 与后续写入使用）。
    pub fn set_run_config(&self, value: &Value) -> Result<(), QualityPageError> {
        let config = validate_page_config_value(value)?;
        let mut inner = self.lock();
        if inner.blocked.is_some() {
            return Err(QualityPageError::Blocked);
        }
        if let Some(error) = &inner.read_error {
            return Err(QualityPageError::Io(error.clone()));
        }
        if inner.is_run_active() {
            return Err(QualityPageError::RunActive);
        }
        let snapshot = inner.model.snapshot();
        match self.persist_locked(&mut inner, &config, &snapshot) {
            Ok(()) => {
                inner.config = config;
                inner.has_document = true;
                Ok(())
            }
            Err(QualityPageError::Blocked) => Err(QualityPageError::Blocked),
            Err(error @ QualityPageError::Io(_)) => {
                inner.config = config;
                inner.has_document = true;
                Err(error)
            }
            Err(other) => Err(other),
        }
    }

    /// 创建页面质量 sink（由 `ToolService` 安装到质量运行；桌面不注入页面存储）。
    #[must_use]
    pub fn sink(self: &Arc<Self>, run_id: impl Into<String>) -> Arc<dyn QualitySink> {
        Arc::new(PageQualitySink {
            store: Arc::clone(self),
            run_id: run_id.into(),
        })
    }

    fn with_model(&self, update: impl FnOnce(&QualityRunModel)) {
        let inner = self.lock();
        update(&inner.model);
    }

    fn transition(&self, update: impl FnOnce(&QualityRunModel) -> bool) {
        let mut inner = self.lock();
        if !update(&inner.model) {
            return;
        }
        let config = inner.config.clone();
        let snapshot = inner.model.snapshot();
        let result = self.persist_locked(&mut inner, &config, &snapshot);
        report_persist("状态迁移", result);
    }

    fn sink_begin(&self, run_id: &str, begin: &QualityBegin) {
        let mut inner = self.lock();
        // ToolService 在启动线程前已同步投递同一 run 的 begin；引擎线程再次投递时幂等跳过。
        if inner.active_run_id.as_deref() == Some(run_id) && inner.model.snapshot().running {
            return;
        }
        if inner.blocked.is_some() {
            eprintln!(
                "[ffmpegfreeui-rs] [警告] {QUALITY_PAGE_BLOCKED_MESSAGE}运行结果不会写入页面"
            );
        }
        inner.run_backup = Some((inner.model.snapshot(), inner.evaluation_run_id.clone()));
        inner.active_run_id = Some(run_id.to_owned());
        inner.evaluation_run_id = Some(run_id.to_owned());
        let step = inner.config.subsample_step();
        inner.model.begin_with_timing(
            &begin.reference,
            &begin.candidates,
            &begin.candidate_fps,
            begin.start_seconds,
            &begin.metrics,
            &begin.note,
            begin.preserve_existing,
            step,
        );
        inner.has_document = true;
        let config = inner.config.clone();
        let snapshot = inner.model.snapshot();
        let result = self.persist_locked(&mut inner, &config, &snapshot);
        report_persist("开始", result);
    }

    fn sink_finish(&self, cancelled: bool, error: Option<&str>) {
        let mut inner = self.lock();
        if !inner.model.finish(cancelled, error) {
            return;
        }
        let config = inner.config.clone();
        let snapshot = inner.model.snapshot();
        // 终态在 sink 返回前落盘；引擎随后才把运行注册表置为终态。
        let result = self.persist_locked(&mut inner, &config, &snapshot);
        inner.active_run_id = None;
        inner.run_backup = None;
        report_persist("结束", result);
    }

    /// 线程启动失败时回滚本次 begin（恢复启动前快照/`evaluation_run_id` 并清理活动 run id）。
    pub fn abort_run(&self, run_id: &str) {
        let mut inner = self.lock();
        if inner.active_run_id.as_deref() != Some(run_id) {
            return;
        }
        let backup = inner.run_backup.take();
        inner.model.finish(true, None);
        if let Some((snapshot, evaluation_run_id)) = backup {
            inner.model.restore_snapshot(snapshot);
            inner.evaluation_run_id = evaluation_run_id;
        } else {
            inner.evaluation_run_id = None;
        }
        inner.active_run_id = None;
        let config = inner.config.clone();
        let snapshot = inner.model.snapshot();
        let result = self.persist_locked(&mut inner, &config, &snapshot);
        if let Err(error) = result {
            eprintln!("[ffmpegfreeui-rs] [警告] 回滚质量评测页面状态失败：{error}");
        }
    }
}

/// 页面持久化 sink：把质量运行回调转发到 `QualityPageStore` 的共享状态机并落盘。
struct PageQualitySink {
    store: Arc<QualityPageStore>,
    run_id: String,
}

impl QualitySink for PageQualitySink {
    fn quality_begin(&self, begin: QualityBegin) {
        self.store.sink_begin(&self.run_id, &begin);
    }

    fn quality_begin_file(&self, path: &str) {
        self.store.transition(|model| model.begin_file(path));
    }

    fn quality_begin_metric(&self, path: &str, metric: QualityMetric) {
        self.store
            .transition(|model| model.begin_metric(path, metric));
    }

    fn quality_reset_live_metric(&self, path: &str, metric: QualityMetric) {
        self.store
            .with_model(|model| model.reset_live_metric(path, metric));
    }

    fn quality_log(&self, line: &str) {
        self.store.with_model(|model| model.log(line));
    }

    fn quality_finish_metric(&self, path: &str, metric: QualityMetric, result: &QualityResult) {
        self.store
            .transition(|model| model.finish_metric(path, metric, result));
    }

    fn quality_fail_metric(&self, path: &str, metric: QualityMetric, error: &str) {
        self.store
            .transition(|model| model.fail_metric(path, metric, error));
    }

    fn quality_cancel_metric(&self, path: &str, metric: QualityMetric) {
        self.store
            .transition(|model| model.cancel_metric(path, metric));
    }

    fn quality_finish_file(&self, path: &str) {
        self.store.transition(|model| model.finish_file(path));
    }

    fn quality_set_processed_frames(&self, path: &str, metric: QualityMetric, frames: u32) {
        self.store
            .with_model(|model| model.set_processed_frames(path, metric, frames));
    }

    fn quality_append_live_frames(&self, path: &str, metric: QualityMetric, frames: &[(u32, f64)]) {
        self.store
            .with_model(|model| model.append_live_frames(path, metric, frames));
    }

    fn quality_replace_live_frames(
        &self,
        path: &str,
        metric: QualityMetric,
        frames: &[(u32, f64)],
    ) {
        self.store
            .with_model(|model| model.replace_live_frames(path, metric, frames));
    }

    fn quality_finish(&self, cancelled: bool, error: Option<&str>) {
        self.store.sink_finish(cancelled, error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::tools::QualityPageBlockedReason;
    use crate::media::MediaRoots;
    use crate::tools::runs::QualityBegin;
    use ffmpegfreeui_rs_core::tools::quality::page::{
        QualityCellSnapshot, QualityCellState, QualityFileSnapshot, QualityPageConfig,
        QualityRunSnapshot, page_document_json, quality_page_path,
    };
    use ffmpegfreeui_rs_core::tools::quality::{QualityMetric, QualityResult, VmafPool};
    use serde_json::{Value, json};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TestRoot {
        root: PathBuf,
        data: PathBuf,
        media: PathBuf,
    }

    impl TestRoot {
        fn new(tag: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-quality-page-store-{tag}-{}-{}",
                std::process::id(),
                TEST_SEQ.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&root);
            let data = root.join("data");
            let media = root.join("media");
            fs::create_dir_all(&data).expect("创建数据目录");
            fs::create_dir_all(&media).expect("创建媒体根");
            Self { root, data, media }
        }

        fn media_roots(&self) -> Arc<MediaRoots> {
            Arc::new(
                MediaRoots::from_roots(std::slice::from_ref(&self.media), &self.data)
                    .expect("构建媒体根"),
            )
        }

        fn store(&self) -> Arc<QualityPageStore> {
            QualityPageStore::load(&self.data, self.media_roots())
        }

        fn page_path(&self) -> PathBuf {
            quality_page_path(&self.data)
        }

        fn media_file(&self, name: &str) -> String {
            let path = self.media.join(name);
            fs::write(&path, b"media").expect("写媒体文件");
            path.to_string_lossy().into_owned()
        }

        fn media_path(&self, name: &str) -> String {
            self.media.join(name).to_string_lossy().into_owned()
        }

        fn outside_file(&self, name: &str) -> String {
            let path = self.root.join(name);
            fs::write(&path, b"outside").expect("写根外文件");
            path.to_string_lossy().into_owned()
        }

        fn seed_document(&self, config: &QualityPageConfig, snapshot: &QualityRunSnapshot) {
            fs::write(self.page_path(), page_document_json(config, snapshot)).expect("写页面文件");
        }

        fn tmp_entries(&self) -> Vec<String> {
            fs::read_dir(&self.data)
                .map(|entries| {
                    entries
                        .filter_map(Result::ok)
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .filter(|name| name.contains(".tmp"))
                        .collect()
                })
                .unwrap_or_default()
        }
    }

    impl Drop for TestRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn config_with(reference: &str, candidates: &[String]) -> QualityPageConfig {
        QualityPageConfig {
            reference: reference.to_owned(),
            candidates: candidates.to_vec(),
            ..QualityPageConfig::default()
        }
    }

    fn done_cell(summary: f64, frames: &[(u32, f64)]) -> QualityCellSnapshot {
        QualityCellSnapshot {
            state: QualityCellState::Done,
            summary: Some(summary),
            frames: frames.to_vec(),
            processed_frames: frames.len() as u32,
            frame_step: 1,
            ..QualityCellSnapshot::default()
        }
    }

    fn file_with(path: &str, cells: [QualityCellSnapshot; 4]) -> QualityFileSnapshot {
        QualityFileSnapshot {
            path: path.to_owned(),
            state: QualityCellState::Done,
            fps: 25.0,
            cells,
            ..QualityFileSnapshot::default()
        }
    }

    fn finished_snapshot(
        files: Vec<QualityFileSnapshot>,
        metrics: Vec<QualityMetric>,
    ) -> QualityRunSnapshot {
        QualityRunSnapshot {
            running: false,
            finished: true,
            reference: "/videos/ref.mkv".to_owned(),
            metrics,
            files,
            log: vec!["日志".to_owned()],
            frame_step: 1,
            actual_model: "actual-model".to_owned(),
            ..QualityRunSnapshot::default()
        }
    }

    fn begin_for(
        reference: &str,
        candidates: &[String],
        metrics: Vec<QualityMetric>,
        preserve_existing: bool,
    ) -> QualityBegin {
        QualityBegin {
            reference: reference.to_owned(),
            candidates: candidates.to_vec(),
            candidate_fps: vec![25.0; candidates.len()],
            start_seconds: 0.0,
            metrics,
            note: "AUTO".to_owned(),
            preserve_existing,
            pool: VmafPool::Mean,
        }
    }

    fn psnr_result(summary: f64, frames: &[(u32, f64)]) -> QualityResult {
        QualityResult {
            summary: Some(summary),
            frames: frames.to_vec(),
            processed_frames: frames.len() as u32,
            total_frames: frames.len() as u32,
            frame_step: 1,
            ..QualityResult::default()
        }
    }

    fn parse_json(text: &str) -> Value {
        serde_json::from_str(text).unwrap_or_else(|error| panic!("JSON 解析失败：{error}；{text}"))
    }

    fn view_document(store: &QualityPageStore) -> Value {
        store
            .view()
            .expect("读取页面视图")
            .document
            .expect("应返回页面文档")
    }

    fn read_document(root: &TestRoot) -> Value {
        parse_json(&fs::read_to_string(root.page_path()).expect("读取页面文件"))
    }

    #[test]
    fn empty_store_view_has_no_document_and_never_creates_file() {
        let root = TestRoot::new("empty");
        let store = root.store();
        let view = store.view().expect("读取视图");
        assert_eq!(view.document, None);
        assert_eq!(view.active_run_id, None);
        assert_eq!(view.evaluation_run_id, None);
        assert_eq!(view.blocked, None);
        assert!(!root.page_path().exists(), "读取视图不得创建页面文件");
        store.clear_records(None).expect("空页面清除记录应幂等");
        store
            .clear_records(Some("/videos/absent.mkv"))
            .expect("空页面清除单文件应幂等");
        store
            .remove_files(&["/videos/absent.mkv".to_owned()], false)
            .expect("空页面移除文件应幂等");
        store.remove_files(&[], true).expect("空页面移除全部应幂等");
        assert!(!root.page_path().exists(), "空页面动作不得创建页面文件");
        assert!(root.tmp_entries().is_empty());
    }

    #[test]
    fn apply_config_replaces_config_only_and_preserves_evaluation_frames() {
        let root = TestRoot::new("apply-config");
        let candidate = root.media_file("a.mkv");
        let config = config_with("/videos/old-ref.mkv", std::slice::from_ref(&candidate));
        let mut cells: [QualityCellSnapshot; 4] = Default::default();
        cells[0] = done_cell(41.5, &[(0, 40.0), (1, 43.0)]);
        let snapshot = finished_snapshot(
            vec![file_with(&candidate, cells)],
            vec![QualityMetric::Psnr],
        );
        root.seed_document(&config, &snapshot);
        let before = fs::read(root.page_path()).expect("读页面");
        let store = root.store();
        let before_view = view_document(&store);
        assert_eq!(before_view["version"], json!(4));
        assert_eq!(before_view["reference"], json!("/videos/old-ref.mkv"));
        assert_eq!(
            before_view["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([40.0, 43.0])
        );

        let new_config = json!({
            "reference": "/videos/new-ref.mkv",
            "candidates": [candidate],
            "metric_flags": [false, true, true, true],
            "sampling_flags": [false, true, true, true],
            "thresholds": ["0.1", "0.001", "0.1", "0.1"],
            "trim_edges": false,
            "trim_outliers": true,
            "pool_index": 2,
            "subsample_index": 3,
            "model": {"label": "AUTO", "cuda": true, "local": false},
            "local_models": ["/models/m.json"],
            "chart_metric": 3
        });
        store.apply_config(&new_config).expect("保存配置");
        let after = read_document(&root);
        assert_eq!(after["version"], json!(4));
        assert_eq!(after["reference"], json!("/videos/new-ref.mkv"));
        assert_eq!(after["trim_outliers"], json!(true));
        assert_eq!(after["pool_index"], json!(2));
        assert_eq!(after["subsample_index"], json!(3));
        assert_eq!(after["model"]["label"], json!("AUTO"));
        assert_eq!(
            after["model"]["cuda"],
            json!(false),
            "AUTO 归一化不得保留旧 cuda 标志"
        );
        assert_eq!(after["local_models"], json!(["/models/m.json"]));
        assert_eq!(after["chart_metric"], json!(3));
        assert_eq!(
            after["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            json!("done")
        );
        assert_eq!(
            after["evaluation"]["files"][0]["results"]["PSNR"]["summary"],
            json!(41.5)
        );
        assert_eq!(
            after["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([40.0, 43.0])
        );
        assert_eq!(
            after["evaluation"]["files"][0]["results"]["PSNR"]["frame_numbers"],
            json!([0, 1])
        );
        assert_eq!(after["evaluation"]["log"], json!(["日志"]));
        assert_eq!(
            after["evaluation"]["reference"],
            json!("/videos/ref.mkv"),
            "保存配置不得改写 evaluation 元数据"
        );
        assert_ne!(
            before,
            fs::read(root.page_path()).expect("读页面"),
            "文件应已更新"
        );
        assert_eq!(view_document(&store), after, "视图应与落盘文档一致");
        assert!(root.tmp_entries().is_empty(), "临时文件应清理");
    }

    #[test]
    fn v3_config_migrates_on_read_without_rewriting_disk() {
        let root = TestRoot::new("v3-migrate");
        let candidate = root.media_file("a.mkv");
        let v3 = format!(
            r#"{{
                "version": 3,
                "reference": "/videos/ref.mkv",
                "candidates": ["{candidate}"],
                "start": "00:05",
                "duration": "10",
                "metric_flags": [true, false, true, false],
                "thresholds": ["0.2", "0.001", "0.1", "0.1"],
                "pool_index": 1,
                "subsample_index": 2,
                "chart_metric": 7,
                "evaluation": {{
                    "reference": "/videos/ref.mkv",
                    "running": false,
                    "finished": true,
                    "cancelled": false,
                    "metrics": ["psnr"],
                    "log": [],
                    "files": [{{
                        "path": "{candidate}",
                        "status": "done",
                        "recent_error": "",
                        "fps": 25.0,
                        "start_seconds": 0.0,
                        "results": {{
                            "PSNR": {{
                                "status": "done",
                                "success": true,
                                "summary": 44.0,
                                "frames": [41.0, 42.0],
                                "frame_numbers": [3, 4],
                                "fps": 25.0,
                                "start_seconds": 0.0,
                                "frame_step": 1,
                                "processed_frames": 5,
                                "error": "",
                                "actual_model": "",
                                "model_note": "",
                                "sampled": false,
                                "total_frames": 5,
                                "first_frame": 0
                            }}
                        }}
                    }}]
                }}
            }}"#
        );
        let raw = v3.clone();
        fs::write(root.page_path(), &raw).expect("写 v3 页面");
        let store = root.store();
        let doc = view_document(&store);
        assert_eq!(doc["version"], json!(4), "读取视图应迁移为 v4");
        assert_eq!(doc["head"], json!("00:05"));
        assert_eq!(doc["tail"], json!("15"));
        assert!(doc.get("start").is_none() && doc.get("duration").is_none());
        assert_eq!(doc["metric_flags"], json!([true, false, true, false]));
        assert_eq!(
            doc["sampling_flags"],
            json!([false, false, false, false]),
            "旧配置缺 sampling_flags：启用项按全量，关闭项清零"
        );
        assert_eq!(doc["chart_metric"], json!(3), "越界 chart_metric 夹紧");
        assert_eq!(doc["subsample_index"], json!(2));
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([41.0, 42.0])
        );
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["frame_numbers"],
            json!([3, 4])
        );
        assert_eq!(
            fs::read_to_string(root.page_path()).expect("读页面"),
            raw,
            "读取视图不得改写磁盘文件"
        );
        assert!(root.tmp_entries().is_empty());
    }

    #[test]
    fn stale_running_document_is_normalized_in_view_without_rewriting_disk() {
        let root = TestRoot::new("stale-running");
        let candidate = root.media_file("a.mkv");
        let mut cells: [QualityCellSnapshot; 4] = Default::default();
        cells[0] = QualityCellSnapshot {
            state: QualityCellState::Running,
            frames: vec![(0, 40.0)],
            processed_frames: 1,
            frame_step: 1,
            ..QualityCellSnapshot::default()
        };
        let snapshot = QualityRunSnapshot {
            running: true,
            finished: false,
            reference: "/videos/ref.mkv".to_owned(),
            metrics: vec![QualityMetric::Psnr],
            files: vec![QualityFileSnapshot {
                path: candidate.clone(),
                state: QualityCellState::Running,
                cells,
                ..QualityFileSnapshot::default()
            }],
            ..QualityRunSnapshot::default()
        };
        let config = config_with("/videos/ref.mkv", std::slice::from_ref(&candidate));
        fs::write(root.page_path(), page_document_json(&config, &snapshot))
            .expect("写 running 页面");
        let before = fs::read(root.page_path()).expect("读页面");
        let store = root.store();
        let doc = view_document(&store);
        assert_eq!(doc["evaluation"]["running"], json!(false));
        assert_eq!(doc["evaluation"]["finished"], json!(true));
        assert_eq!(doc["evaluation"]["cancelled"], json!(true));
        assert_eq!(doc["evaluation"]["files"][0]["status"], json!("cancelled"));
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            json!("cancelled")
        );
        assert_eq!(
            fs::read(root.page_path()).expect("读页面"),
            before,
            "视图归一不写盘"
        );
        let view = store.view().expect("视图");
        assert_eq!(view.active_run_id, None);
    }

    #[test]
    fn view_filters_missing_files_inside_media_root_and_keeps_outside_paths() {
        let root = TestRoot::new("view-filter");
        let keep = root.media_file("keep.mkv");
        let missing = root.media_path("missing.mkv");
        let outside_existing = root.outside_file("outside.mkv");
        let outside_missing = "/outside/missing.mkv".to_owned();
        let candidates = vec![
            keep.clone(),
            missing.clone(),
            outside_existing.clone(),
            outside_missing.clone(),
        ];
        let config = config_with("/videos/ref.mkv", &candidates);
        let mut files = Vec::new();
        for (index, candidate) in candidates.iter().enumerate() {
            let mut cells: [QualityCellSnapshot; 4] = Default::default();
            cells[0] = done_cell(40.0 + index as f64, &[(0, 40.0 + index as f64)]);
            files.push(file_with(candidate, cells));
        }
        root.seed_document(
            &config,
            &finished_snapshot(files, vec![QualityMetric::Psnr]),
        );
        let raw = fs::read_to_string(root.page_path()).expect("读页面");
        let store = root.store();
        let doc = view_document(&store);
        assert_eq!(
            doc["candidates"],
            json!([
                keep.clone(),
                outside_existing.clone(),
                outside_missing.clone()
            ]),
            "仅过滤媒体根内缺失文件；根外字符串保留且不探测"
        );
        let listed: Vec<String> = doc["evaluation"]["files"]
            .as_array()
            .expect("files")
            .iter()
            .map(|file| file["path"].as_str().expect("path").to_owned())
            .collect();
        assert_eq!(
            listed,
            vec![
                keep.clone(),
                outside_existing.clone(),
                outside_missing.clone()
            ]
        );
        assert_eq!(
            fs::read_to_string(root.page_path()).expect("读页面"),
            raw,
            "过滤视图不得改写磁盘文件"
        );

        // 读取不丢弃已存曲线：文件恢复后重新出现（内存仍保留原数据）。
        fs::write(&missing, b"restored").expect("恢复媒体文件");
        let doc = view_document(&store);
        assert_eq!(
            doc["candidates"],
            json!([
                keep,
                missing,
                outside_existing.clone(),
                outside_missing.clone()
            ])
        );
        assert_eq!(
            doc["evaluation"]["files"][1]["results"]["PSNR"]["frames"],
            json!([41.0])
        );
        assert_eq!(
            fs::read_to_string(root.page_path()).expect("读页面"),
            raw,
            "视图不得写盘裁剪已存结果"
        );
    }

    #[test]
    fn sink_persists_transitions_but_not_live_progress_and_roundtrips_frames() {
        let root = TestRoot::new("sink-roundtrip");
        let candidate = root.media_file("a.mkv");
        let store = root.store();
        store
            .apply_config(&json!({
                "reference": "/videos/ref.mkv",
                "candidates": [candidate],
                "subsample_index": 2
            }))
            .expect("写入配置");
        let sink = store.sink("quality-1".to_owned());
        let metrics = vec![QualityMetric::Psnr, QualityMetric::Vmaf];
        sink.quality_begin(begin_for(
            "/videos/ref.mkv",
            std::slice::from_ref(&candidate),
            metrics,
            false,
        ));
        let view = store.view().expect("视图");
        assert_eq!(view.active_run_id.as_deref(), Some("quality-1"));
        assert_eq!(view.evaluation_run_id.as_deref(), Some("quality-1"));
        let doc = view.document.expect("运行中文档");
        assert_eq!(doc["evaluation"]["running"], json!(true));
        assert_eq!(doc["evaluation"]["finished"], json!(false));
        assert_eq!(
            doc["evaluation"]["frame_step"],
            json!(3),
            "begin 的 VMAF 步长来自页面配置 subsample_index"
        );

        sink.quality_begin_file(&candidate);
        sink.quality_begin_metric(&candidate, QualityMetric::Psnr);
        let running_disk = read_document(&root);
        assert_eq!(
            running_disk["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            json!("running")
        );
        assert_eq!(
            running_disk["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([]),
            "begin_metric 时尚未有帧数据"
        );

        // 逐帧进度只在内存：不写盘。
        sink.quality_set_processed_frames(&candidate, QualityMetric::Psnr, 1);
        sink.quality_append_live_frames(&candidate, QualityMetric::Psnr, &[(0, 40.0)]);
        let progress_disk = read_document(&root);
        assert_eq!(
            progress_disk["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([]),
            "逐帧进度不得触发写盘"
        );
        let live = view_document(&store);
        assert_eq!(
            live["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([40.0]),
            "运行中视图含内存逐帧数据"
        );

        sink.quality_finish_metric(
            &candidate,
            QualityMetric::Psnr,
            &psnr_result(41.0, &[(0, 40.0), (2, 42.5)]),
        );
        sink.quality_finish_file(&candidate);
        let done_disk = read_document(&root);
        assert_eq!(
            done_disk["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            json!("done")
        );
        assert_eq!(
            done_disk["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([40.0, 42.5])
        );
        assert_eq!(
            done_disk["evaluation"]["files"][0]["results"]["PSNR"]["frame_numbers"],
            json!([0, 2])
        );
        assert_eq!(
            done_disk["evaluation"]["files"][0]["results"]["PSNR"]["summary"],
            json!(41.0)
        );

        sink.quality_finish(false, None);
        let finished_disk = read_document(&root);
        assert_eq!(finished_disk["evaluation"]["running"], json!(false));
        assert_eq!(finished_disk["evaluation"]["finished"], json!(true));
        assert_eq!(finished_disk["evaluation"]["cancelled"], json!(false));
        let view = store.view().expect("终态视图");
        assert_eq!(view.active_run_id, None, "终态后清空活动 run id");
        assert_eq!(view.evaluation_run_id.as_deref(), Some("quality-1"));
        assert_eq!(view.document.expect("终态文档"), finished_disk);

        // 重新加载（模拟服务重启）：frames 完整还原，run id 元数据仅在内存。
        let reloaded = root.store();
        let view = reloaded.view().expect("重载视图");
        assert_eq!(view.active_run_id, None);
        assert_eq!(
            view.evaluation_run_id, None,
            "重启后 evaluation_run_id 为 null"
        );
        let doc = view.document.expect("重载文档");
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([40.0, 42.5])
        );
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["frame_numbers"],
            json!([0, 2])
        );
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["summary"],
            json!(41.0)
        );
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            json!("done")
        );
        assert!(root.tmp_entries().is_empty());
    }

    #[test]
    fn sink_safely_ignores_duplicate_begin_for_same_run() {
        let root = TestRoot::new("sink-idempotent-begin");
        let candidate = root.media_file("a.mkv");
        let store = root.store();
        store
            .apply_config(&json!({
                "reference": "/videos/ref.mkv",
                "candidates": [candidate]
            }))
            .expect("写入配置");
        let sink = store.sink("quality-dup".to_owned());
        let begin = begin_for(
            "/videos/ref.mkv",
            std::slice::from_ref(&candidate),
            vec![QualityMetric::Psnr],
            false,
        );
        sink.quality_begin(begin.clone());
        sink.quality_begin_file(&candidate);
        sink.quality_begin_metric(&candidate, QualityMetric::Psnr);
        sink.quality_finish_metric(
            &candidate,
            QualityMetric::Psnr,
            &psnr_result(40.0, &[(0, 40.0)]),
        );
        // 引擎线程可能再次投递同一轮 begin：不得重置已完成的单元格。
        sink.quality_begin(begin);
        let doc = view_document(&store);
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            json!("done"),
            "重复 begin 不得重置同一轮状态"
        );
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([40.0])
        );
        sink.quality_finish(false, None);
        assert_eq!(store.view().expect("视图").active_run_id, None);
    }

    #[test]
    fn sink_preserve_existing_keeps_done_cells_and_resets_other_attempts() {
        let root = TestRoot::new("sink-preserve");
        let a = root.media_file("a.mkv");
        let b = root.media_file("b.mkv");
        let config = config_with("/videos/ref.mkv", &[a.clone(), b.clone()]);
        let mut a_cells: [QualityCellSnapshot; 4] = Default::default();
        a_cells[0] = done_cell(41.0, &[(0, 41.0), (1, 42.0)]);
        a_cells[1] = QualityCellSnapshot {
            state: QualityCellState::Failed,
            error: "旧失败".to_owned(),
            frames: vec![(0, 0.5)],
            frame_step: 1,
            ..QualityCellSnapshot::default()
        };
        let mut b_cells: [QualityCellSnapshot; 4] = Default::default();
        b_cells[0] = QualityCellSnapshot {
            state: QualityCellState::Failed,
            error: "旧失败".to_owned(),
            frames: vec![(0, 30.0)],
            frame_step: 1,
            ..QualityCellSnapshot::default()
        };
        let mut a_file = file_with(&a, a_cells);
        a_file.recent_error = "旧失败".to_owned();
        let b_file = file_with(&b, b_cells);
        let snapshot = finished_snapshot(
            vec![a_file, b_file],
            vec![QualityMetric::Psnr, QualityMetric::Ssim],
        );
        root.seed_document(&config, &snapshot);
        let store = root.store();

        let sink = store.sink("quality-preserve".to_owned());
        sink.quality_begin(begin_for(
            "/videos/ref.mkv",
            &[a.clone(), b.clone()],
            vec![QualityMetric::Psnr, QualityMetric::Ssim],
            true,
        ));
        let doc = view_document(&store);
        let results_a = &doc["evaluation"]["files"][0]["results"];
        assert_eq!(
            results_a["PSNR"]["status"],
            json!("done"),
            "不覆盖：Done 成绩保留"
        );
        assert_eq!(results_a["PSNR"]["frames"], json!([41.0, 42.0]));
        assert_eq!(results_a["PSNR"]["summary"], json!(41.0));
        assert!(
            results_a.get("SSIM").is_none(),
            "不覆盖：非 Done 旧尝试清空：{results_a}"
        );
        assert!(
            doc["evaluation"]["files"][1]["results"]
                .as_object()
                .is_none_or(|results| results.is_empty()),
            "不覆盖：非 Done 文件旧尝试清空：{}",
            doc["evaluation"]["files"][1]
        );
        assert_eq!(
            doc["evaluation"]["files"][1]["status"],
            json!("waiting"),
            "文件状态重置为 waiting"
        );
        sink.quality_finish(false, None);
        let disk = read_document(&root);
        assert_eq!(
            disk["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            json!("done")
        );
        assert_eq!(
            disk["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([41.0, 42.0])
        );

        // 非保留模式：Done 也被重置。
        let sink = store.sink("quality-overwrite".to_owned());
        sink.quality_begin(begin_for(
            "/videos/ref.mkv",
            &[a.clone(), b.clone()],
            vec![QualityMetric::Psnr],
            false,
        ));
        let doc = view_document(&store);
        assert!(
            doc["evaluation"]["files"][0]["results"]
                .as_object()
                .is_none_or(|results| results.is_empty()),
            "覆盖模式开始时应清空旧成绩：{}",
            doc["evaluation"]["files"][0]
        );
        sink.quality_finish(false, None);
        let disk = read_document(&root);
        assert_eq!(
            disk["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([]),
            "覆盖模式结束后不得残留旧帧"
        );
        assert_eq!(
            disk["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            json!("failed")
        );
    }

    #[test]
    fn clear_records_and_remove_files_update_config_and_evaluation() {
        let root = TestRoot::new("clear-remove");
        let a = root.media_file("a.mkv");
        let b = root.media_file("b.mkv");
        let config = config_with("/videos/ref.mkv", &[a.clone(), b.clone()]);
        let mut a_cells: [QualityCellSnapshot; 4] = Default::default();
        a_cells[0] = done_cell(41.0, &[(0, 41.0), (1, 42.0)]);
        let mut b_cells: [QualityCellSnapshot; 4] = Default::default();
        b_cells[0] = QualityCellSnapshot {
            state: QualityCellState::Failed,
            error: "失败".to_owned(),
            frame_step: 1,
            ..QualityCellSnapshot::default()
        };
        let mut a_file = file_with(&a, a_cells);
        a_file.recent_error = "a-error".to_owned();
        let mut b_file = file_with(&b, b_cells);
        b_file.state = QualityCellState::Failed;
        b_file.recent_error = "b-error".to_owned();
        let snapshot = finished_snapshot(
            vec![a_file, b_file],
            vec![QualityMetric::Psnr, QualityMetric::Ssim],
        );
        root.seed_document(&config, &snapshot);
        let store = root.store();

        // 清除单个文件的记录：只动匹配文件，保留候选/配置与其它文件。
        store.clear_records(Some(&b)).expect("清除 b 记录");
        let doc = read_document(&root);
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            json!("done")
        );
        assert_eq!(doc["evaluation"]["files"][1]["status"], json!("waiting"));
        assert_eq!(doc["evaluation"]["files"][1]["recent_error"], json!(""));
        assert!(
            doc["evaluation"]["files"][1]["results"]
                .as_object()
                .is_none_or(|results| results.is_empty()),
            "清除记录应清空 cell 数据：{}",
            doc["evaluation"]["files"][1]
        );
        assert_eq!(doc["candidates"], json!([a, b]));
        assert_eq!(doc["reference"], json!("/videos/ref.mkv"));

        // 不存在的 path 是幂等 no-op（不写盘）。
        let before = fs::read(root.page_path()).expect("读页面");
        store
            .clear_records(Some("/videos/absent.mkv"))
            .expect("不存在 path 幂等");
        assert_eq!(fs::read(root.page_path()).expect("读页面"), before);

        // 清除全部记录：保留候选，清空所有文件 cell。
        store.clear_records(None).expect("清除全部记录");
        let doc = read_document(&root);
        assert_eq!(doc["candidates"], json!([a, b]));
        assert_eq!(doc["evaluation"]["files"][0]["status"], json!("waiting"));
        assert_eq!(doc["evaluation"]["files"][1]["status"], json!("waiting"));
        assert!(
            doc["evaluation"]["files"][0]["results"]
                .as_object()
                .is_none_or(|results| results.is_empty())
        );

        // 移除单个文件：同时从 candidates 与 evaluation.files 删除；媒体文件不被触碰。
        store
            .remove_files(std::slice::from_ref(&b), false)
            .expect("移除 b");
        let doc = read_document(&root);
        assert_eq!(doc["candidates"], json!([a]));
        assert_eq!(
            doc["evaluation"]["files"]
                .as_array()
                .expect("files")
                .iter()
                .map(|file| file["path"].as_str().expect("path").to_owned())
                .collect::<Vec<_>>(),
            vec![a.clone()]
        );
        assert!(root.media.join("a.mkv").is_file() && root.media.join("b.mkv").is_file());

        // 空 paths / 不存在路径：幂等 no-op。
        let before = fs::read(root.page_path()).expect("读页面");
        store.remove_files(&[], false).expect("空 paths no-op");
        store
            .remove_files(&["/videos/absent.mkv".to_owned()], false)
            .expect("不存在路径 no-op");
        assert_eq!(fs::read(root.page_path()).expect("读页面"), before);

        // 去重 + 移除剩余。
        store
            .remove_files(&[a.clone(), a.clone()], false)
            .expect("移除 a");
        let doc = read_document(&root);
        assert_eq!(doc["candidates"], json!([]));
        assert_eq!(doc["evaluation"]["files"], json!([]));
        assert!(root.media.join("a.mkv").is_file(), "不得删除媒体文件");

        // all=true：清除全部候选与文件（重新准备一份数据）。
        let config = config_with("/videos/ref.mkv", &[a.clone(), b.clone()]);
        let mut a_cells: [QualityCellSnapshot; 4] = Default::default();
        a_cells[0] = done_cell(41.0, &[(0, 41.0)]);
        let snapshot = finished_snapshot(
            vec![file_with(&a, a_cells), file_with(&b, Default::default())],
            vec![QualityMetric::Psnr],
        );
        root.seed_document(&config, &snapshot);
        let store = root.store();
        store.remove_files(&[], true).expect("移除全部");
        let doc = read_document(&root);
        assert_eq!(doc["candidates"], json!([]));
        assert_eq!(doc["evaluation"]["files"], json!([]));
        assert_eq!(doc["reference"], json!("/videos/ref.mkv"));
        assert!(root.media.join("a.mkv").is_file() && root.media.join("b.mkv").is_file());
        assert!(root.tmp_entries().is_empty());
    }

    #[test]
    fn blocked_documents_are_reported_and_never_overwritten() {
        let cases: [(&str, String, QualityPageBlockedReason); 5] = [
            (
                "corrupt",
                "{broken json".to_owned(),
                QualityPageBlockedReason::Corrupt,
            ),
            (
                "not-object",
                "[]".to_owned(),
                QualityPageBlockedReason::Corrupt,
            ),
            (
                "invalid-version",
                json!({"version": "4"}).to_string(),
                QualityPageBlockedReason::Invalid,
            ),
            (
                "newer",
                json!({"version": 5, "reference": "/videos/ref.mkv"}).to_string(),
                QualityPageBlockedReason::VersionNewer,
            ),
            (
                "invalid-evaluation",
                json!({"version": 4, "evaluation": []}).to_string(),
                QualityPageBlockedReason::Invalid,
            ),
        ];
        for (tag, content, expected_reason) in cases {
            let root = TestRoot::new(&format!("blocked-{tag}"));
            fs::write(root.page_path(), &content).expect("写损坏页面");
            let store = root.store();
            let view = store.view().expect("blocked 仍是成功读取");
            assert_eq!(view.document, None, "{tag}");
            assert_eq!(view.active_run_id, None, "{tag}");
            assert_eq!(view.evaluation_run_id, None, "{tag}");
            let blocked = view.blocked.unwrap_or_else(|| panic!("{tag} 应 blocked"));
            assert_eq!(blocked.reason, expected_reason, "{tag}");
            assert!(!blocked.message.is_empty(), "{tag} 消息不得为空");
            if expected_reason == QualityPageBlockedReason::VersionNewer {
                assert!(
                    blocked.message.contains("版本较新"),
                    "{tag}: {}",
                    blocked.message
                );
            }
            let config = json!({"reference": "/videos/new.mkv", "candidates": []});
            assert_eq!(
                store.apply_config(&config),
                Err(QualityPageError::Blocked),
                "{tag}: 写配置必须拒绝"
            );
            assert_eq!(
                store.clear_records(None),
                Err(QualityPageError::Blocked),
                "{tag}: clear 必须拒绝"
            );
            assert_eq!(
                store.remove_files(&[], true),
                Err(QualityPageError::Blocked),
                "{tag}: remove 必须拒绝"
            );
            assert_eq!(
                store.set_run_config(&config),
                Err(QualityPageError::Blocked),
                "{tag}: run 配置写入必须拒绝"
            );
            assert_eq!(
                fs::read_to_string(root.page_path()).expect("读页面"),
                content,
                "{tag}: 原文件必须保留"
            );
            assert!(root.tmp_entries().is_empty(), "{tag}: 不得遗留临时文件");
        }
    }

    #[test]
    fn apply_config_clear_and_remove_reject_while_quality_run_is_active() {
        let root = TestRoot::new("active-reject");
        let candidate = root.media_file("a.mkv");
        let config = config_with("/videos/ref.mkv", std::slice::from_ref(&candidate));
        let mut cells: [QualityCellSnapshot; 4] = Default::default();
        cells[0] = done_cell(41.0, &[(0, 41.0)]);
        root.seed_document(
            &config,
            &finished_snapshot(
                vec![file_with(&candidate, cells)],
                vec![QualityMetric::Psnr],
            ),
        );
        let store = root.store();
        let before = fs::read(root.page_path()).expect("读页面");
        let sink = store.sink("quality-active".to_owned());
        sink.quality_begin(begin_for(
            "/videos/ref.mkv",
            std::slice::from_ref(&candidate),
            vec![QualityMetric::Psnr],
            false,
        ));
        let running_file = fs::read(root.page_path()).expect("读页面");
        assert_ne!(running_file, before, "运行开始应写入 running 状态");
        let new_config = json!({"reference": "/videos/other.mkv", "candidates": []});
        assert_eq!(
            store.apply_config(&new_config),
            Err(QualityPageError::RunActive)
        );
        assert_eq!(
            store.set_run_config(&new_config),
            Err(QualityPageError::RunActive)
        );
        assert_eq!(store.clear_records(None), Err(QualityPageError::RunActive));
        assert_eq!(
            store.remove_files(&[], true),
            Err(QualityPageError::RunActive)
        );
        assert_eq!(
            fs::read(root.page_path()).expect("读页面"),
            running_file,
            "被拒绝的写入不得改动文件"
        );
        let doc = read_document(&root);
        assert_eq!(doc["reference"], json!("/videos/ref.mkv"));
        sink.quality_finish(false, None);
        let after = store.view().expect("终态视图");
        assert_eq!(after.active_run_id, None);
        store.clear_records(None).expect("终态后允许清除记录");
        assert_eq!(
            store.apply_config(&new_config).expect("终态后允许保存配置"),
            ()
        );
        let doc = read_document(&root);
        assert_eq!(doc["reference"], json!("/videos/other.mkv"));
    }

    #[test]
    fn set_run_config_applies_best_effort_and_preserves_evaluation() {
        let root = TestRoot::new("set-run-config");
        let candidate = root.media_file("a.mkv");
        let config = config_with("/videos/old-ref.mkv", std::slice::from_ref(&candidate));
        let mut cells: [QualityCellSnapshot; 4] = Default::default();
        cells[0] = done_cell(41.0, &[(0, 41.0)]);
        root.seed_document(
            &config,
            &finished_snapshot(
                vec![file_with(&candidate, cells)],
                vec![QualityMetric::Psnr],
            ),
        );
        let store = root.store();
        store
            .set_run_config(&json!({
                "reference": "/videos/run-ref.mkv",
                "candidates": [candidate],
                "subsample_index": 3
            }))
            .expect("启动前配置写入");
        let doc = read_document(&root);
        assert_eq!(doc["reference"], json!("/videos/run-ref.mkv"));
        assert_eq!(doc["subsample_index"], json!(3));
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([41.0]),
            "保留当前 evaluation"
        );
        assert_eq!(
            store.set_run_config(&json!({"version": 4})),
            Err(QualityPageError::InvalidRequest(
                "页面配置不能包含保留字段：version".to_owned()
            ))
        );
        assert_eq!(
            store.set_run_config(&json!([1, 2])),
            Err(QualityPageError::InvalidRequest(
                "页面配置必须是 JSON 对象".to_owned()
            ))
        );
    }

    #[test]
    fn write_failure_keeps_memory_draft_and_does_not_block_run_or_recovery() {
        let root = TestRoot::new("write-failure");
        let candidate = root.media_file("a.mkv");
        let store = root.store();
        // 用同名目录制造写入 IO 失败（非损坏、非版本问题）。
        fs::create_dir(root.page_path()).expect("创建冲突目录");
        let config = json!({
            "reference": "/videos/ref.mkv",
            "candidates": [candidate],
            "subsample_index": 0
        });
        let error = store.apply_config(&config).expect_err("写入应失败");
        assert!(matches!(error, QualityPageError::Io(_)), "{error:?}");
        let view = store.view().expect("视图仍可读内存草稿");
        assert_eq!(view.blocked, None);
        assert_eq!(
            view.document.expect("内存草稿")["reference"],
            json!("/videos/ref.mkv")
        );

        let sink = store.sink("quality-io".to_owned());
        sink.quality_begin(begin_for(
            "/videos/ref.mkv",
            std::slice::from_ref(&candidate),
            vec![QualityMetric::Psnr],
            false,
        ));
        sink.quality_begin_file(&candidate);
        sink.quality_begin_metric(&candidate, QualityMetric::Psnr);
        sink.quality_finish_metric(
            &candidate,
            QualityMetric::Psnr,
            &psnr_result(40.0, &[(0, 40.0)]),
        );
        sink.quality_finish_file(&candidate);
        sink.quality_finish(false, None);
        let view = store.view().expect("写失败不阻断运行");
        assert_eq!(view.active_run_id, None);
        assert_eq!(view.evaluation_run_id.as_deref(), Some("quality-io"));
        let doc = view.document.expect("写失败仍保留内存结果");
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([40.0])
        );
        assert_eq!(doc["evaluation"]["finished"], json!(true));

        // 阻塞解除后，后续写入重试成功并落盘内存状态。
        fs::remove_dir(root.page_path()).expect("移除冲突目录");
        store
            .apply_config(&json!({
                "reference": "/videos/ref.mkv",
                "candidates": [candidate],
                "subsample_index": 0
            }))
            .expect("恢复后写入成功");
        let disk = read_document(&root);
        assert_eq!(
            disk["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([40.0]),
            "恢复写入应包含先前内存中的评测结果"
        );
        assert!(root.tmp_entries().is_empty());
    }

    #[test]
    fn sink_blocks_when_existing_file_becomes_corrupt_without_overwriting() {
        let root = TestRoot::new("sink-corrupt");
        let candidate = root.media_file("a.mkv");
        let store = root.store();
        store
            .apply_config(&json!({
                "reference": "/videos/ref.mkv",
                "candidates": [candidate]
            }))
            .expect("初始配置");
        // 外部写入损坏文件（运行前仍加载为正常，写入时再校验发现）。
        fs::write(root.page_path(), b"{corrupt").expect("写入损坏文件");
        let corrupt = fs::read(root.page_path()).expect("读页面");
        let sink = store.sink("quality-corrupt".to_owned());
        sink.quality_begin(begin_for(
            "/videos/ref.mkv",
            std::slice::from_ref(&candidate),
            vec![QualityMetric::Psnr],
            false,
        ));
        sink.quality_begin_file(&candidate);
        sink.quality_begin_metric(&candidate, QualityMetric::Psnr);
        sink.quality_finish_metric(
            &candidate,
            QualityMetric::Psnr,
            &psnr_result(40.0, &[(0, 40.0)]),
        );
        sink.quality_finish(false, None);
        assert_eq!(
            fs::read(root.page_path()).expect("读页面"),
            corrupt,
            "写前校验发现损坏时必须保留原文件"
        );
        let view = store.view().expect("视图");
        assert_eq!(view.document, None);
        let blocked = view.blocked.expect("应标记 blocked");
        assert_eq!(blocked.reason, QualityPageBlockedReason::Corrupt);
        assert_eq!(view.active_run_id, None);
        assert_eq!(view.evaluation_run_id.as_deref(), Some("quality-corrupt"));
        assert_eq!(
            store.apply_config(&json!({"reference": "/videos/x.mkv"})),
            Err(QualityPageError::Blocked)
        );
        assert_eq!(
            fs::read(root.page_path()).expect("读页面"),
            corrupt,
            "后续写入不得覆盖损坏原文件"
        );
        assert!(root.tmp_entries().is_empty());
    }

    #[test]
    fn concurrent_writers_and_sink_keep_file_valid_and_serialized() {
        let root = TestRoot::new("concurrent");
        let candidate = root.media_file("a.mkv");
        let config = config_with("/videos/ref.mkv", std::slice::from_ref(&candidate));
        let mut cells: [QualityCellSnapshot; 4] = Default::default();
        cells[0] = done_cell(41.0, &[(0, 41.0)]);
        root.seed_document(
            &config,
            &finished_snapshot(
                vec![file_with(&candidate, cells)],
                vec![QualityMetric::Psnr],
            ),
        );
        let store = root.store();
        let mut handles = Vec::new();
        for index in 0..8 {
            let store = Arc::clone(&store);
            let candidate = candidate.clone();
            handles.push(std::thread::spawn(move || {
                for round in 0..10 {
                    let reference = format!("/videos/ref-{index}-{round}.mkv");
                    store
                        .apply_config(&json!({
                            "reference": reference,
                            "candidates": [candidate]
                        }))
                        .expect("并发保存配置");
                }
            }));
        }
        for handle in handles {
            handle.join().expect("配置线程");
        }
        let doc = read_document(&root);
        assert_eq!(doc["version"], json!(4));
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([41.0]),
            "并发配置保存不得丢失 evaluation"
        );
        assert!(root.tmp_entries().is_empty(), "并发写入不得遗留临时文件");

        // 运行线程与配置/读取并发：配置写入在活动运行时被拒绝，文件最终完整。
        let sink = store.sink("quality-concurrent".to_owned());
        let sink_candidate = candidate.clone();
        let sink_thread = std::thread::spawn(move || {
            sink.quality_begin(begin_for(
                "/videos/ref.mkv",
                std::slice::from_ref(&sink_candidate),
                vec![QualityMetric::Psnr],
                false,
            ));
            std::thread::sleep(std::time::Duration::from_millis(50));
            sink.quality_begin_file(&sink_candidate);
            sink.quality_begin_metric(&sink_candidate, QualityMetric::Psnr);
            sink.quality_finish_metric(
                &sink_candidate,
                QualityMetric::Psnr,
                &psnr_result(42.0, &[(0, 42.0), (1, 43.0)]),
            );
            sink.quality_finish_file(&sink_candidate);
            sink.quality_finish(false, None);
        });
        for round in 0..20 {
            let result = store.apply_config(&json!({
                "reference": format!("/videos/race-{round}.mkv"),
                "candidates": [candidate]
            }));
            if let Err(error) = &result {
                assert_eq!(error, &QualityPageError::RunActive, "{error:?}");
            }
            let _ = store.view().expect("并发视图");
        }
        sink_thread.join().expect("运行线程");
        let doc = read_document(&root);
        assert_eq!(doc["version"], json!(4));
        assert_eq!(doc["evaluation"]["running"], json!(false));
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([42.0, 43.0]),
            "运行结果应完整落盘"
        );
        let view = store.view().expect("终态视图");
        assert_eq!(view.active_run_id, None);
        assert_eq!(
            view.evaluation_run_id.as_deref(),
            Some("quality-concurrent")
        );
        assert!(root.tmp_entries().is_empty());
    }

    #[test]
    fn abort_run_restores_previous_snapshot_and_ids() {
        let root = TestRoot::new("abort-run");
        let candidate = root.media_file("a.mkv");
        let config = config_with("/videos/ref.mkv", std::slice::from_ref(&candidate));
        let mut cells: [QualityCellSnapshot; 4] = Default::default();
        cells[0] = done_cell(41.0, &[(0, 41.0)]);
        root.seed_document(
            &config,
            &finished_snapshot(
                vec![file_with(&candidate, cells)],
                vec![QualityMetric::Psnr],
            ),
        );
        let store = root.store();
        let sink = store.sink("quality-abort".to_owned());
        sink.quality_begin(begin_for(
            "/videos/ref.mkv",
            std::slice::from_ref(&candidate),
            vec![QualityMetric::Psnr],
            false,
        ));
        assert_eq!(
            store.view().expect("运行视图").active_run_id.as_deref(),
            Some("quality-abort")
        );
        store.abort_run("quality-abort");
        let view = store.view().expect("回滚视图");
        assert_eq!(view.active_run_id, None);
        assert_eq!(view.evaluation_run_id, None);
        let doc = view.document.expect("回滚文档");
        assert_eq!(doc["evaluation"]["running"], json!(false));
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            json!("done")
        );
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            json!([41.0])
        );
        let disk = read_document(&root);
        assert_eq!(disk, doc, "回滚应写回启动前状态");
    }
}
