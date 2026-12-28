//! 运行期设置与 revision 服务（`Settings.json` 单写者语义）。
//!
//! - revision 始终为 `Settings.json` 文件字节的 SHA-256 小写十六进制（不带引号）；
//! - [`SettingsService::load`]：文件缺失→写 Web 默认设置（失败输出默认彻底删除）并回读文件
//!   字节算 revision；损坏→内存回退默认、**不覆盖坏文件**、revision 仍为当前坏文件字节哈希
//!   （保存成功后覆盖）；可读且可解析→revision=读取字节哈希，失败输出旧值「回收站」按 Web
//!   语义收敛为「彻底删除」（不改写文件，保存时落盘为彻底删除/什么都不做）；
//! - [`SettingsService::apply_patch`]：仅接受 12 个 `queue.*`/`behavior.*` 白名单字段；
//!   非白名单/未知键→[`SettingsWriteError::FieldNotWritable`]，非法值→
//!   [`SettingsWriteError::InvalidValue`]，revision 不匹配→[`SettingsWriteError::Conflict`]；
//!   全部校验通过后才原子写盘（任何失败零部分写、零内存变更、revision 不变）；
//! - [`SettingsService::update_ffmpeg`] 复用同一冲突/原子写/回读 revision 逻辑，FFmpeg 版本
//!   设置由 [`FfmpegService::validate_update`] 规范化（未知功能→422）；
//! - [`SettingsService::set_recovery`] 仅写 `queue.self_recovery_enabled`（走 `/queue/recovery`，
//!   不在 PATCH 白名单）。
//!
//! 写成功后由调用方（app/web）调用 `ServiceRuntime::reload_settings(&settings)` 与必要的
//! `ServiceRuntime::set_self_recovery(enabled)`；本模块不持有 runtime，不做回调。
//! `expected` 为不带引号的小写十六进制 SHA-256；`If-Match`/`ETag` 的解析与格式化由 Web 层负责。

use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;

use ffmpegfreeui_rs_core::settings::{
    DataPaths, FailedOutputDelete, QUEUE_LOG_KEEP_OPTIONS, QUEUE_PROGRESS_LOG_KEEP_OPTIONS,
    QUEUE_REFRESH_INTERVAL_OPTIONS_MS, Settings, SystemStateWhileRunning, TaskNameObfuscation,
};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::api::ffmpeg::FfmpegVersionsUpdate;
use crate::api::settings::SETTINGS_PATCH_WHITELIST;
pub use crate::api::settings::SettingsResponse as SettingsWrite;
use crate::ffmpeg::FfmpegService;

/// 设置服务加载失败。
#[derive(Debug, thiserror::Error)]
pub enum SettingsServiceError {
    /// 读取设置文件失败（非「不存在」；缺失文件走写默认路径）。
    #[error("无法读取设置文件 {path}：{source}")]
    Read {
        /// 设置文件路径。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
    /// 缺失时写入默认设置失败。
    #[error("无法写入设置文件 {path}：{error}")]
    Write {
        /// 设置文件路径。
        path: PathBuf,
        /// 失败详情。
        error: String,
    },
}

/// 设置写入错误（由 Web 层映射为 409/422/500）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SettingsWriteError {
    /// revision 不匹配（`If-Match` 过期/错误）；`current` 为当前 revision。
    #[error("设置 revision 冲突（当前 {current}）")]
    Conflict {
        /// 当前 revision（小写十六进制 SHA-256）。
        current: String,
        /// 可选字段（revision 冲突为 `None`）。
        field: Option<String>,
    },
    /// 字段不在白名单（`details.field` 为 `section.field` 路径）。
    #[error("设置字段不可写：{field}")]
    FieldNotWritable {
        /// 不可写字段路径。
        field: String,
    },
    /// 字段值非法（类型/取值范围/枚举）。
    #[error("设置值无效（{field}）：{reason}")]
    InvalidValue {
        /// 字段路径。
        field: String,
        /// 简体中文原因。
        reason: String,
    },
    /// 原子写盘/回读失败；内存设置与 revision 保持不变。
    #[error("设置写入失败：{0}")]
    Io(String),
}

/// 设置服务：持有内存设置与文件字节 revision，串行化全部写操作。
#[derive(Debug, Clone)]
pub struct SettingsService {
    data: DataPaths,
    settings: Settings,
    revision: String,
}

impl SettingsService {
    /// 载入设置并计算 revision（见模块文档）。
    pub fn load(data: &DataPaths) -> Result<(Self, Settings), SettingsServiceError> {
        let path = &data.settings_file;
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                data.save_atomic(&Settings::web_default())
                    .map_err(|error| SettingsServiceError::Write {
                        path: path.clone(),
                        error: error.to_string(),
                    })?;
                std::fs::read(path).map_err(|source| SettingsServiceError::Read {
                    path: path.clone(),
                    source,
                })?
            }
            Err(source) => {
                return Err(SettingsServiceError::Read {
                    path: path.clone(),
                    source,
                });
            }
        };
        let revision = sha256_hex(&bytes);
        let text = String::from_utf8_lossy(&bytes);
        let settings = match Settings::from_json(&text) {
            Ok(settings) => settings.web_effective(),
            Err(error) => {
                // 与桌面 `DataPaths::load_or_default` 一致：损坏时警告并回退默认，不覆盖坏文件。
                eprintln!(
                    "[ffmpegfreeui-rs][警告] 设置文件解析失败，使用默认设置：{}（{error}）",
                    path.display()
                );
                Settings::web_default()
            }
        };
        Ok((
            Self {
                data: data.clone(),
                settings: settings.clone(),
                revision,
            },
            settings,
        ))
    }

    /// 当前 revision（小写十六进制 SHA-256，不带引号）。
    pub fn revision(&self) -> &str {
        &self.revision
    }

    /// 当前内存设置。
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// 应用 `PATCH /settings` 局部更新（白名单/严格校验/冲突/原子写）。
    pub fn apply_patch(
        &mut self,
        patch: &Value,
        expected: &str,
    ) -> Result<SettingsWrite, SettingsWriteError> {
        self.ensure_expected(expected)?;
        let Some(object) = patch.as_object() else {
            return Err(invalid_value("patch", "PATCH 请求体必须是 JSON 对象"));
        };

        // 白名单优先：任何非白名单/未知键都在取值校验前整体拒绝（零部分写）。
        for (section, value) in object {
            match section.as_str() {
                "queue" | "behavior" => {
                    let Some(fields) = value.as_object() else {
                        return Err(invalid_value(section, "必须是 JSON 对象"));
                    };
                    for key in fields.keys() {
                        let field = format!("{section}.{key}");
                        if !SETTINGS_PATCH_WHITELIST.contains(&field.as_str()) {
                            return Err(SettingsWriteError::FieldNotWritable { field });
                        }
                    }
                }
                _ => {
                    return Err(SettingsWriteError::FieldNotWritable {
                        field: non_writable_field(section, value),
                    });
                }
            }
        }

        let mut next = self.settings.clone();
        let mut has_changes = false;
        if let Some(queue) = object.get("queue") {
            let Some(fields) = queue.as_object() else {
                unreachable!("白名单校验阶段已确认 queue 为对象");
            };
            for (key, value) in fields {
                let field = format!("queue.{key}");
                match key.as_str() {
                    "concurrency" => next.queue.concurrency = parse_concurrency(value, &field)?,
                    "auto_start" => next.queue.auto_start = parse_boolean(value, &field)?,
                    "refresh_interval_ms" => {
                        next.queue.refresh_interval_ms = parse_refresh_interval(value, &field)?;
                    }
                    "log_keep" => next.queue.log_keep = parse_log_keep(value, &field)?,
                    "progress_log_keep" => {
                        next.queue.progress_log_keep = parse_progress_log_keep(value, &field)?;
                    }
                    "show_latest_log" => {
                        next.queue.show_latest_log = parse_boolean(value, &field)?;
                    }
                    "log_performance" => {
                        next.queue.log_performance = parse_boolean(value, &field)?;
                    }
                    "processor_affinity" => {
                        next.queue.processor_affinity = parse_processor_affinity(value, &field)?;
                    }
                    _ => unreachable!("白名单校验阶段已拒绝未知 queue 字段"),
                }
                has_changes = true;
            }
        }
        if let Some(behavior) = object.get("behavior") {
            let Some(fields) = behavior.as_object() else {
                unreachable!("白名单校验阶段已确认 behavior 为对象");
            };
            for (key, value) in fields {
                let field = format!("behavior.{key}");
                match key.as_str() {
                    "failed_output_delete" => {
                        next.behavior.failed_output_delete = match parse_choice_i32(value, &field)?
                        {
                            // Web 端没有回收站：旧客户端/旧配置的 0 按彻底删除处理。
                            0 | 1 => FailedOutputDelete::Permanently,
                            2 => FailedOutputDelete::DoNothing,
                            _ => {
                                return Err(invalid_value(
                                    &field,
                                    "Web 端失败输出处理只接受 1（彻底删除）或 2（什么都不做）；\
                                     0（回收站）等价于彻底删除",
                                ));
                            }
                        };
                    }
                    "play_finished_sound" => {
                        next.behavior.play_finished_sound = parse_boolean(value, &field)?;
                    }
                    "system_state_while_running" => {
                        next.behavior.system_state_while_running = match parse_choice_i32(
                            value, &field,
                        )? {
                            0 => SystemStateWhileRunning::PreventSleep,
                            1 => SystemStateWhileRunning::PreventDisplaySleep,
                            2 => SystemStateWhileRunning::Default,
                            _ => {
                                return Err(invalid_value(
                                    &field,
                                    "有任务时系统保持状态只接受 0（阻止休眠）、1（阻止显示器休眠）或 2（默认）",
                                ));
                            }
                        };
                    }
                    "task_name_obfuscation" => {
                        next.behavior.task_name_obfuscation = match parse_choice_i32(value, &field)?
                        {
                            0 => TaskNameObfuscation::None,
                            1 => TaskNameObfuscation::Neko,
                            2 => TaskNameObfuscation::Huaqiang,
                            _ => {
                                return Err(invalid_value(
                                    &field,
                                    "任务名称混淆只接受 0（不混淆）、1（喵化）或 2（华强买瓜宇宙）",
                                ));
                            }
                        };
                    }
                    _ => unreachable!("白名单校验阶段已拒绝未知 behavior 字段"),
                }
                has_changes = true;
            }
        }
        if !has_changes {
            // 空 patch / 只含空节：不重写文件（避免仅因格式化改变 revision）。
            return Ok(SettingsWrite {
                settings: self.settings.clone(),
                revision: self.revision.clone(),
            });
        }
        self.commit(next)
    }

    /// 应用 `PUT /ffmpeg/versions` 更新（规范化+校验+原子写+新 revision）。
    pub fn update_ffmpeg(
        &mut self,
        update: &FfmpegVersionsUpdate,
        expected: &str,
    ) -> Result<SettingsWrite, SettingsWriteError> {
        self.ensure_expected(expected)?;
        let normalized = FfmpegService::validate_update(update)?;
        let mut next = self.settings.clone();
        next.ffmpeg_versions = normalized;
        self.commit(next)
    }

    /// 应用 `PUT /queue/recovery` 更新（仅改 `queue.self_recovery_enabled`）。
    pub fn set_recovery(
        &mut self,
        enabled: bool,
        expected: &str,
    ) -> Result<SettingsWrite, SettingsWriteError> {
        self.ensure_expected(expected)?;
        let mut next = self.settings.clone();
        next.queue.self_recovery_enabled = enabled;
        self.commit(next)
    }

    /// revision 冲突检查（`expected` 为不带引号的小写十六进制 SHA-256）。
    fn ensure_expected(&self, expected: &str) -> Result<(), SettingsWriteError> {
        if expected == self.revision {
            Ok(())
        } else {
            Err(SettingsWriteError::Conflict {
                current: self.revision.clone(),
                field: None,
            })
        }
    }

    /// 原子写盘 → 回读 `Settings.json` 文件字节计算 revision → 更新内存并返回。
    ///
    /// 写盘/回读失败时保持旧内存设置与 revision（写盘失败时旧文件由原子替换保证不变）。
    fn commit(&mut self, next: Settings) -> Result<SettingsWrite, SettingsWriteError> {
        self.data
            .save_atomic(&next)
            .map_err(|error| SettingsWriteError::Io(error.to_string()))?;
        let bytes = std::fs::read(&self.data.settings_file).map_err(|error| {
            SettingsWriteError::Io(format!(
                "无法重新读取设置文件 {}：{error}",
                self.data.settings_file.display()
            ))
        })?;
        let revision = sha256_hex(&bytes);
        self.settings = next;
        self.revision = revision.clone();
        Ok(SettingsWrite {
            settings: self.settings.clone(),
            revision,
        })
    }
}

/// 计算 SHA-256 小写十六进制（不带引号）。
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut text = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

/// 构造 `InvalidValue` 错误（字段路径 + 简体中文原因）。
fn invalid_value(field: &str, reason: impl Into<String>) -> SettingsWriteError {
    SettingsWriteError::InvalidValue {
        field: field.to_owned(),
        reason: reason.into(),
    }
}

/// 非白名单节的字段路径：对象递归取首个叶子（如 `ui` → `ui.theme`），其它取节名。
fn non_writable_field(section: &str, value: &Value) -> String {
    if let Value::Object(map) = value
        && let Some((child, child_value)) = map.iter().next()
    {
        return format!("{section}.{}", non_writable_field(child, child_value));
    }
    section.to_owned()
}

/// 严格布尔值（不接受数字/字符串/null）。
fn parse_boolean(value: &Value, field: &str) -> Result<bool, SettingsWriteError> {
    value
        .as_bool()
        .ok_or_else(|| invalid_value(field, "必须是布尔值（true/false）"))
}

/// 严格非负整数（JSON 浮点数/null/字符串/布尔值均拒绝）。
fn parse_integer(value: &Value, field: &str) -> Result<u64, SettingsWriteError> {
    value
        .as_u64()
        .ok_or_else(|| invalid_value(field, "必须是整数"))
}

/// 队列并发：仅接受 1..=10 的整数，不做静默夹取。
fn parse_concurrency(value: &Value, field: &str) -> Result<u32, SettingsWriteError> {
    let number = parse_integer(value, field)?;
    if !(1..=10).contains(&number) {
        return Err(invalid_value(field, "并发任务数必须在 1 到 10 之间"));
    }
    u32::try_from(number).map_err(|_| invalid_value(field, "并发任务数超出范围"))
}

/// 队列刷新间隔：仅接受 core 的 5 档候选毫秒值。
fn parse_refresh_interval(value: &Value, field: &str) -> Result<u64, SettingsWriteError> {
    let number = parse_integer(value, field)?;
    if !QUEUE_REFRESH_INTERVAL_OPTIONS_MS.contains(&number) {
        return Err(invalid_value(
            field,
            "刷新间隔只接受 200/500/1000/2000/3000 毫秒",
        ));
    }
    Ok(number)
}

/// 任务日志保留条数：仅接受 core 的 4 档候选值（0 = 不限制）。
fn parse_log_keep(value: &Value, field: &str) -> Result<usize, SettingsWriteError> {
    let number = parse_integer(value, field)?;
    if !QUEUE_LOG_KEEP_OPTIONS
        .iter()
        .any(|option| u64::try_from(*option).ok() == Some(number))
    {
        return Err(invalid_value(field, "日志保留条数只接受 100/500/1000/0"));
    }
    usize::try_from(number).map_err(|_| invalid_value(field, "日志保留条数超出范围"))
}

/// 每任务进度日志保留条数：仅接受 core 的 4 档候选值（0 = 关闭）。
fn parse_progress_log_keep(value: &Value, field: &str) -> Result<usize, SettingsWriteError> {
    let number = parse_integer(value, field)?;
    if !QUEUE_PROGRESS_LOG_KEEP_OPTIONS
        .iter()
        .any(|option| u64::try_from(*option).ok() == Some(number))
    {
        return Err(invalid_value(field, "进度日志保留条数只接受 0/100/200/300"));
    }
    usize::try_from(number).map_err(|_| invalid_value(field, "进度日志保留条数超出范围"))
}

/// 指定处理器核心：空串或分隔后每个非空 token 都必须是可解析的 `u32`（与 core 解析分隔符一致）。
fn parse_processor_affinity(value: &Value, field: &str) -> Result<String, SettingsWriteError> {
    let Some(text) = value.as_str() else {
        return Err(invalid_value(field, "必须是字符串"));
    };
    let valid = text
        .split([',', '，', ';', '；', ' ', '\t'])
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .all(|token| token.parse::<u32>().is_ok());
    if !valid {
        return Err(invalid_value(
            field,
            "只能包含分隔符分隔的非负整数 CPU 序号（如 0,2,4）",
        ));
    }
    Ok(text.to_owned())
}

/// 行为枚举的 3FUI 数值：必须是可放进 `i32` 的整数（具体范围由调用方逐枚举校验）。
fn parse_choice_i32(value: &Value, field: &str) -> Result<i32, SettingsWriteError> {
    let Some(number) = value.as_i64() else {
        return Err(invalid_value(field, "必须是整数"));
    };
    i32::try_from(number).map_err(|_| invalid_value(field, "枚举值超出范围"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    use ffmpegfreeui_rs_core::settings::{
        FailedOutputDelete, SystemStateWhileRunning, TaskNameObfuscation,
    };
    use serde_json::json;
    use sha2::{Digest, Sha256};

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
                "ffmpegfreeui-rs-service-settings-{tag}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("创建临时目录");
            Self { path }
        }

        fn data(&self) -> DataPaths {
            DataPaths::from_root(self.path.join("data"))
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for path in [&self.path, &self.path.join("data")] {
                    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
                }
            }
            let _ = fs::remove_dir_all(&self.path);
        }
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

    fn file_sha256(path: &Path) -> String {
        sha256_hex_of(&fs::read(path).expect("读取文件"))
    }

    fn assert_revision_matches_file(service: &SettingsService, data: &DataPaths, revision: &str) {
        assert_eq!(revision.len(), 64, "revision 应为 64 位十六进制");
        assert!(
            revision
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()),
            "revision 应为小写十六进制：{revision}"
        );
        assert_eq!(revision, file_sha256(&data.settings_file));
        assert_eq!(service.revision(), revision);
    }

    #[test]
    fn load_revision_equals_settings_file_sha256() {
        let root = TempRoot::new("load-sha");
        let data = root.data();
        fs::create_dir_all(&data.root).expect("创建数据目录");
        // 故意使用非 pretty 的原始字节，确保 revision 来自文件字节而非内存重新序列化。
        let file_text =
            r#"{ "queue": { "concurrency": 4 }, "behavior": { "play_finished_sound": false } }"#;
        fs::write(&data.settings_file, file_text.as_bytes()).expect("写设置文件");
        let expected_revision = sha256_hex_of(file_text.as_bytes());

        let (service, loaded) = SettingsService::load(&data).expect("加载设置");
        let mut expected = Settings::default();
        expected.queue.concurrency = 4;
        expected.behavior.play_finished_sound = false;
        // 旧文件未写 failed_output_delete（core 默认回收站）→ Web 端按彻底删除处理。
        expected.behavior.failed_output_delete = FailedOutputDelete::Permanently;
        assert_eq!(loaded, expected);
        assert_eq!(service.settings(), &expected);
        assert_eq!(service.revision(), expected_revision);
        assert_revision_matches_file(&service, &data, &expected_revision);
        assert_eq!(
            fs::read(&data.settings_file).expect("读取设置文件"),
            file_text.as_bytes(),
            "加载不应改写既有设置文件"
        );
    }

    #[test]
    fn missing_settings_writes_default_and_revision_matches_file() {
        let root = TempRoot::new("missing");
        let data = root.data();
        assert!(!data.settings_file.exists());

        let (service, settings) = SettingsService::load(&data).expect("缺失时应写默认设置");
        // Web 首次创建的默认设置：失败输出默认彻底删除（没有回收站选项）。
        assert_eq!(settings, Settings::web_default());
        assert_eq!(
            settings.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
        assert!(data.settings_file.is_file(), "缺失时应创建 Settings.json");
        let bytes = fs::read(&data.settings_file).expect("读取设置文件");
        let expected_revision = sha256_hex_of(&bytes);
        assert_revision_matches_file(&service, &data, &expected_revision);
        assert_eq!(
            Settings::from_json(&String::from_utf8_lossy(&bytes)).expect("默认设置应为合法 JSON"),
            Settings::web_default()
        );
    }

    #[test]
    fn corrupt_settings_uses_default_without_overwriting_and_save_replaces() {
        let root = TempRoot::new("corrupt");
        let data = root.data();
        fs::create_dir_all(&data.root).expect("创建数据目录");
        // 非 UTF-8 坏字节：revision 必须是原始文件字节哈希，而非 lossy 文本的哈希。
        let corrupt: &[u8] = b"\xff\xfe not json";
        fs::write(&data.settings_file, corrupt).expect("写坏设置文件");
        let corrupt_revision = sha256_hex_of(corrupt);

        let (mut service, settings) = SettingsService::load(&data).expect("损坏文件应回退默认");
        assert_eq!(settings, Settings::web_default());
        assert_eq!(service.revision(), corrupt_revision);
        assert_eq!(service.settings(), &Settings::web_default());
        assert_eq!(
            fs::read(&data.settings_file).expect("读取设置文件"),
            corrupt,
            "加载损坏文件不得覆盖它"
        );

        let write = service
            .apply_patch(&json!({"queue": {"concurrency": 3}}), &corrupt_revision)
            .expect("保存应覆盖坏文件");
        assert_eq!(write.settings.queue.concurrency, 3);
        assert_eq!(write.settings.behavior, Settings::web_default().behavior);
        assert_ne!(write.revision, corrupt_revision);
        let replaced_bytes = fs::read(&data.settings_file).expect("读取设置文件");
        assert_revision_matches_file(&service, &data, &write.revision);
        let replaced = Settings::from_json(&String::from_utf8_lossy(&replaced_bytes))
            .expect("覆盖后应为合法设置");
        assert_eq!(replaced, write.settings);
        assert_eq!(replaced.queue.concurrency, 3);
    }

    #[test]
    fn apply_patch_merges_whitelisted_queue_fields() {
        let root = TempRoot::new("patch-queue");
        let data = root.data();
        let (mut service, _) = SettingsService::load(&data).expect("加载设置");
        let before = service.settings().clone();
        let revision = service.revision().to_owned();

        let patch = json!({"queue": {
            "concurrency": 4,
            "auto_start": false,
            "refresh_interval_ms": 2000,
            "log_keep": 1000,
            "progress_log_keep": 300,
            "show_latest_log": false,
            "log_performance": false,
            "processor_affinity": "0, 2,4"
        }});
        let write = service
            .apply_patch(&patch, &revision)
            .expect("合法 queue patch");
        let settings = &write.settings;
        assert_eq!(settings.queue.concurrency, 4);
        assert!(!settings.queue.auto_start);
        assert_eq!(settings.queue.refresh_interval_ms, 2000);
        assert_eq!(settings.queue.log_keep, 1000);
        assert_eq!(settings.queue.progress_log_keep, 300);
        assert!(!settings.queue.show_latest_log);
        assert!(!settings.queue.log_performance);
        assert_eq!(settings.queue.processor_affinity, "0, 2,4");
        assert_eq!(settings.queue.processor_affinity_cores(), vec![0, 2, 4]);
        assert_eq!(
            settings.queue.self_recovery_enabled, before.queue.self_recovery_enabled,
            "queue.self_recovery_enabled 不在 PATCH 白名单，必须保持原值"
        );
        assert_eq!(settings.behavior, before.behavior);
        assert_eq!(settings.ui, before.ui);
        assert_eq!(settings.ffmpeg_versions, before.ffmpeg_versions);
        assert_eq!(service.settings(), settings);
        assert_ne!(write.revision, revision);
        assert_revision_matches_file(&service, &data, &write.revision);
        let persisted = Settings::from_json(&String::from_utf8_lossy(
            &fs::read(&data.settings_file).expect("读取设置文件"),
        ))
        .expect("持久化设置可解析");
        assert_eq!(persisted, *settings);

        // 第二次局部 patch 只改 auto_start；其余已写字段保留（合并语义）。
        let second = service
            .apply_patch(&json!({"queue": {"auto_start": true}}), &write.revision)
            .expect("第二次 queue patch");
        assert!(second.settings.queue.auto_start);
        assert_eq!(second.settings.queue.concurrency, 4);
        assert_eq!(second.settings.queue.refresh_interval_ms, 2000);
        assert_eq!(second.settings.queue.processor_affinity, "0, 2,4");
        assert_eq!(second.settings.behavior, before.behavior);
        assert_eq!(
            Settings::from_json(&String::from_utf8_lossy(
                &fs::read(&data.settings_file).expect("读取设置文件")
            ))
            .expect("持久化设置可解析")
            .queue,
            second.settings.queue
        );
        assert_revision_matches_file(&service, &data, &second.revision);
    }

    #[test]
    fn apply_patch_merges_behavior_fields() {
        let root = TempRoot::new("patch-behavior");
        let data = root.data();
        let (mut service, _) = SettingsService::load(&data).expect("加载设置");
        let before = service.settings().clone();
        let revision = service.revision().to_owned();

        let patch = json!({"behavior": {
            "failed_output_delete": 1,
            "play_finished_sound": false,
            "system_state_while_running": 2,
            "task_name_obfuscation": 2
        }});
        let write = service
            .apply_patch(&patch, &revision)
            .expect("合法 behavior patch");
        assert_eq!(
            write.settings.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
        assert!(!write.settings.behavior.play_finished_sound);
        assert_eq!(
            write.settings.behavior.system_state_while_running,
            SystemStateWhileRunning::Default
        );
        assert_eq!(
            write.settings.behavior.task_name_obfuscation,
            TaskNameObfuscation::Huaqiang
        );
        assert_eq!(write.settings.queue, before.queue);
        assert_eq!(write.settings.ui, before.ui);
        let response = serde_json::to_value(&write.settings).expect("序列化设置响应");
        assert_eq!(response["behavior"]["failed_output_delete"], "permanently");
        assert_eq!(response["behavior"]["play_finished_sound"], false);
        assert_eq!(
            response["behavior"]["system_state_while_running"],
            "default"
        );
        assert_eq!(response["behavior"]["task_name_obfuscation"], "huaqiang");
        let response_text = serde_json::to_string(&write.settings).expect("序列化设置响应");
        assert!(!response_text.contains("reset_panel_on_return"));
        assert!(!response_text.contains("open_standalone_panel_in_preset_manager"));
        assert_eq!(service.settings(), &write.settings);
        assert_revision_matches_file(&service, &data, &write.revision);
        let persisted = Settings::from_json(&String::from_utf8_lossy(
            &fs::read(&data.settings_file).expect("读取设置文件"),
        ))
        .expect("持久化设置可解析");
        assert_eq!(persisted.behavior, write.settings.behavior);

        let second = service
            .apply_patch(
                &json!({"behavior": {"play_finished_sound": true}}),
                &write.revision,
            )
            .expect("第二次 behavior patch");
        assert!(second.settings.behavior.play_finished_sound);
        assert_eq!(
            second.settings.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
        assert_eq!(
            second.settings.behavior.system_state_while_running,
            SystemStateWhileRunning::Default
        );
        assert_ne!(second.revision, write.revision);
        assert_revision_matches_file(&service, &data, &second.revision);
    }

    #[test]
    fn load_legacy_recycle_bin_and_dead_behavior_keys_as_web_effective() {
        let root = TempRoot::new("legacy-web-effective");
        let data = root.data();
        fs::create_dir_all(&data.root).expect("创建数据目录");
        let file_text = r#"{
            "queue": { "concurrency": 4 },
            "behavior": {
                "failed_output_delete": "recycle_bin",
                "play_finished_sound": false,
                "system_state_while_running": "prevent_display_sleep",
                "reset_panel_on_return": "overview",
                "task_name_obfuscation": "huaqiang",
                "open_standalone_panel_in_preset_manager": true
            }
        }"#;
        fs::write(&data.settings_file, file_text.as_bytes()).expect("写旧设置文件");
        let original_revision = sha256_hex_of(file_text.as_bytes());

        let (mut service, loaded) = SettingsService::load(&data).expect("旧设置应可加载");
        // 旧配置为回收站 → Web 按彻底删除处理；死设置键被忽略且其它字段不回退默认。
        assert_eq!(
            loaded.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
        assert!(!loaded.behavior.play_finished_sound);
        assert_eq!(
            loaded.behavior.system_state_while_running,
            SystemStateWhileRunning::PreventDisplaySleep
        );
        assert_eq!(
            loaded.behavior.task_name_obfuscation,
            TaskNameObfuscation::Huaqiang
        );
        assert_eq!(loaded.queue.concurrency, 4);
        assert_eq!(service.settings(), &loaded);
        assert_eq!(service.revision(), original_revision);
        assert_eq!(
            fs::read(&data.settings_file).expect("读取设置文件"),
            file_text.as_bytes(),
            "加载旧设置不得改写文件"
        );

        // 任意一次保存都会把生效值（彻底删除）写回，且不再写回死设置键。
        let write = service
            .apply_patch(&json!({"queue": {"auto_start": false}}), &original_revision)
            .expect("保存设置");
        assert_eq!(
            write.settings.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
        assert!(!write.settings.queue.auto_start);
        let bytes = fs::read(&data.settings_file).expect("读取设置文件");
        let persisted_text = String::from_utf8_lossy(&bytes);
        for removed in [
            "reset_panel_on_return",
            "open_standalone_panel_in_preset_manager",
        ] {
            assert!(
                !persisted_text.contains(removed),
                "死设置 {removed} 不得写回：{persisted_text}"
            );
        }
        let persisted = Settings::from_json(&persisted_text).expect("持久化设置可解析");
        assert_eq!(
            persisted.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
        assert_eq!(persisted, write.settings);
        assert_ne!(write.revision, original_revision);
        assert_revision_matches_file(&service, &data, &write.revision);
    }

    #[test]
    fn apply_patch_failed_output_delete_web_semantics() {
        let root = TempRoot::new("failed-output-web");
        let data = root.data();
        let (mut service, loaded) = SettingsService::load(&data).expect("加载设置");
        // Web 默认：彻底删除。
        assert_eq!(
            loaded.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
        let mut revision = service.revision().to_owned();

        // 旧客户端提交 0（回收站）→ 按彻底删除处理并落盘 1，不写回回收站。
        let write = service
            .apply_patch(&json!({"behavior": {"failed_output_delete": 0}}), &revision)
            .expect("Web PATCH 0 应按彻底删除处理");
        assert_eq!(
            write.settings.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
        let text = String::from_utf8_lossy(&fs::read(&data.settings_file).expect("读取设置文件"))
            .into_owned();
        assert!(
            text.contains("\"permanently\"") && !text.contains("\"recycle_bin\""),
            "落盘应为彻底删除而不是回收站：{text}"
        );
        revision = write.revision;

        let write = service
            .apply_patch(&json!({"behavior": {"failed_output_delete": 2}}), &revision)
            .expect("Web PATCH 2");
        assert_eq!(
            write.settings.behavior.failed_output_delete,
            FailedOutputDelete::DoNothing
        );
        revision = write.revision;

        let write = service
            .apply_patch(&json!({"behavior": {"failed_output_delete": 1}}), &revision)
            .expect("Web PATCH 1");
        assert_eq!(
            write.settings.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
        assert_revision_matches_file(&service, &data, &write.revision);

        // 其它值仍拒绝且不写盘。
        for value in [3, -1, 99] {
            match service.apply_patch(
                &json!({"behavior": {"failed_output_delete": value}}),
                &write.revision,
            ) {
                Err(SettingsWriteError::InvalidValue { field, reason }) => {
                    assert_eq!(field, "behavior.failed_output_delete");
                    assert!(!reason.is_empty());
                }
                other => panic!("value {value} 应返回 InvalidValue，实际 {other:?}"),
            }
        }
        assert_eq!(service.settings(), &write.settings);
        assert_revision_matches_file(&service, &data, &write.revision);
    }

    #[test]
    fn apply_patch_rejects_each_non_whitelisted_key() {
        let root = TempRoot::new("patch-not-writable");
        let data = root.data();
        let (mut service, _) = SettingsService::load(&data).expect("加载设置");
        let revision = service.revision().to_owned();
        let before_settings = service.settings().clone();
        let before_bytes = fs::read(&data.settings_file).expect("读取设置文件");

        let cases: Vec<(&str, Value, &str)> = vec![
            ("ui.theme", json!({"ui": {"theme": "light"}}), "ui.theme"),
            ("flat ui.theme", json!({"ui.theme": "light"}), "ui.theme"),
            (
                "ffmpeg_versions",
                json!({"ffmpeg_versions": {}}),
                "ffmpeg_versions",
            ),
            (
                "suppressed_notices",
                json!({"suppressed_notices": ["some.key"]}),
                "suppressed_notices",
            ),
            (
                "snoozed_notices",
                json!({"snoozed_notices": {}}),
                "snoozed_notices",
            ),
            (
                "custom_video_encoders",
                json!({"custom_video_encoders": []}),
                "custom_video_encoders",
            ),
            (
                "queue.self_recovery_enabled",
                json!({"queue": {"self_recovery_enabled": false}}),
                "queue.self_recovery_enabled",
            ),
            ("version", json!({"version": 3}), "version"),
            ("unknown_top", json!({"unknown": {}}), "unknown"),
            ("unknown_top_scalar", json!({"bogus": 1}), "bogus"),
            (
                "unknown_queue",
                json!({"queue": {"unknown": 1}}),
                "queue.unknown",
            ),
            (
                "unknown_behavior",
                json!({"behavior": {"unknown": true}}),
                "behavior.unknown",
            ),
            (
                "removed_reset_panel_on_return",
                json!({"behavior": {"reset_panel_on_return": 0}}),
                "behavior.reset_panel_on_return",
            ),
            (
                "removed_open_standalone_panel",
                json!({"behavior": {"open_standalone_panel_in_preset_manager": false}}),
                "behavior.open_standalone_panel_in_preset_manager",
            ),
            (
                "mixed_valid_invalid",
                json!({"queue": {"concurrency": 5}, "ui": {"theme": "light"}}),
                "ui.theme",
            ),
        ];
        for (label, patch, expected_field) in cases {
            match service.apply_patch(&patch, &revision) {
                Err(SettingsWriteError::FieldNotWritable { field }) => {
                    assert_eq!(field, expected_field, "{label}");
                }
                other => panic!("{label}: 应返回 FieldNotWritable，实际 {other:?}"),
            }
            assert_eq!(
                service.settings(),
                &before_settings,
                "{label}: 失败不得改内存设置"
            );
            assert_eq!(service.revision(), revision, "{label}: 失败不得改 revision");
            assert_eq!(
                fs::read(&data.settings_file).expect("读取设置文件"),
                before_bytes,
                "{label}: 失败不得写文件"
            );
        }
    }

    #[test]
    fn apply_patch_rejects_invalid_values_without_writing() {
        let root = TempRoot::new("patch-invalid");
        let data = root.data();
        let (mut service, _) = SettingsService::load(&data).expect("加载设置");
        let revision = service.revision().to_owned();
        let before_settings = service.settings().clone();
        let before_bytes = fs::read(&data.settings_file).expect("读取设置文件");

        let cases: Vec<(&str, Value, &str)> = vec![
            (
                "concurrency_0",
                json!({"queue": {"concurrency": 0}}),
                "queue.concurrency",
            ),
            (
                "concurrency_11",
                json!({"queue": {"concurrency": 11}}),
                "queue.concurrency",
            ),
            (
                "concurrency_type",
                json!({"queue": {"concurrency": "3"}}),
                "queue.concurrency",
            ),
            (
                "concurrency_float",
                json!({"queue": {"concurrency": 3.5}}),
                "queue.concurrency",
            ),
            (
                "refresh_123",
                json!({"queue": {"refresh_interval_ms": 123}}),
                "queue.refresh_interval_ms",
            ),
            (
                "log_42",
                json!({"queue": {"log_keep": 42}}),
                "queue.log_keep",
            ),
            (
                "progress_55",
                json!({"queue": {"progress_log_keep": 55}}),
                "queue.progress_log_keep",
            ),
            (
                "auto_start_type",
                json!({"queue": {"auto_start": 1}}),
                "queue.auto_start",
            ),
            (
                "show_latest_log_type",
                json!({"queue": {"show_latest_log": "yes"}}),
                "queue.show_latest_log",
            ),
            (
                "affinity_token",
                json!({"queue": {"processor_affinity": "0,abc"}}),
                "queue.processor_affinity",
            ),
            (
                "affinity_negative",
                json!({"queue": {"processor_affinity": "-1,2"}}),
                "queue.processor_affinity",
            ),
            (
                "failed_output_delete_99",
                json!({"behavior": {"failed_output_delete": 99}}),
                "behavior.failed_output_delete",
            ),
            (
                "system_state_while_running_99",
                json!({"behavior": {"system_state_while_running": 99}}),
                "behavior.system_state_while_running",
            ),
            (
                "task_name_obfuscation_99",
                json!({"behavior": {"task_name_obfuscation": 99}}),
                "behavior.task_name_obfuscation",
            ),
            (
                "play_finished_sound_type",
                json!({"behavior": {"play_finished_sound": "yes"}}),
                "behavior.play_finished_sound",
            ),
            (
                "behavior_enum_type",
                json!({"behavior": {"failed_output_delete": "permanently"}}),
                "behavior.failed_output_delete",
            ),
            ("queue_not_object", json!({"queue": []}), "queue"),
            ("behavior_not_object", json!({"behavior": 3}), "behavior"),
            ("top_not_object", json!([1, 2]), "patch"),
            (
                "mixed_valid_invalid",
                json!({"queue": {"concurrency": 5, "refresh_interval_ms": 123}}),
                "queue.refresh_interval_ms",
            ),
        ];
        for (label, patch, expected_field) in cases {
            match service.apply_patch(&patch, &revision) {
                Err(SettingsWriteError::InvalidValue { field, reason }) => {
                    assert_eq!(field, expected_field, "{label}");
                    assert!(!reason.is_empty(), "{label}: 应给出中文原因");
                }
                other => panic!("{label}: 应返回 InvalidValue，实际 {other:?}"),
            }
            assert_eq!(
                service.settings(),
                &before_settings,
                "{label}: 失败不得改内存设置"
            );
            assert_eq!(service.revision(), revision, "{label}: 失败不得改 revision");
            assert_eq!(
                fs::read(&data.settings_file).expect("读取设置文件"),
                before_bytes,
                "{label}: 失败不得写文件"
            );
        }
    }

    #[test]
    fn apply_patch_stale_revision_conflicts_without_writing() {
        let root = TempRoot::new("patch-stale");
        let data = root.data();
        let (mut service, _) = SettingsService::load(&data).expect("加载设置");
        let revision = service.revision().to_owned();
        let before_settings = service.settings().clone();
        let before_bytes = fs::read(&data.settings_file).expect("读取设置文件");
        let stale = "0".repeat(64);
        assert_ne!(stale, revision);

        match service.apply_patch(&json!({"queue": {"concurrency": 2}}), &stale) {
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

        let write = service
            .apply_patch(&json!({"queue": {"concurrency": 2}}), &revision)
            .expect("正确 revision 应写入");
        assert_eq!(write.settings.queue.concurrency, 2);
        let after_bytes = fs::read(&data.settings_file).expect("读取设置文件");
        // 同一旧 revision 再次写入（并发第二写）必须冲突且不再改文件。
        match service.apply_patch(&json!({"queue": {"concurrency": 3}}), &revision) {
            Err(SettingsWriteError::Conflict { current, field }) => {
                assert_eq!(current, write.revision);
                assert_eq!(field, None);
            }
            other => panic!("旧 revision 第二写应返回 Conflict，实际 {other:?}"),
        }
        assert_eq!(service.settings().queue.concurrency, 2);
        assert_eq!(service.revision(), write.revision);
        assert_eq!(
            fs::read(&data.settings_file).expect("读取设置文件"),
            after_bytes
        );
    }

    #[test]
    fn successful_write_revision_equals_new_file_sha256() {
        let root = TempRoot::new("write-sha");
        let data = root.data();
        let (mut service, _) = SettingsService::load(&data).expect("加载设置");
        let old_revision = service.revision().to_owned();

        let write = service
            .apply_patch(&json!({"queue": {"concurrency": 6}}), &old_revision)
            .expect("合法写入");
        assert_ne!(write.revision, old_revision);
        assert_ne!(
            write.revision,
            sha256_hex_of(
                serde_json::to_string(&write.settings)
                    .expect("序列化")
                    .as_bytes()
            ),
            "revision 必须是写入文件字节的哈希，而非其它序列化形式"
        );
        assert_revision_matches_file(&service, &data, &write.revision);
        assert_eq!(service.settings(), &write.settings);
        let bytes = fs::read(&data.settings_file).expect("读取设置文件");
        let parsed = Settings::from_json(&String::from_utf8_lossy(&bytes)).expect("写后文件可解析");
        assert_eq!(parsed, write.settings);
        assert_eq!(parsed.queue.concurrency, 6);
    }

    #[cfg(unix)]
    #[test]
    fn io_failure_keeps_settings_and_revision() {
        use std::os::unix::fs::PermissionsExt;
        let root = TempRoot::new("io-failure");
        let data = root.data();
        let (mut service, _) = SettingsService::load(&data).expect("加载设置");
        let before_settings = service.settings().clone();
        let before_revision = service.revision().to_owned();
        let before_bytes = fs::read(&data.settings_file).expect("读取设置文件");

        let set_mode = |path: &Path, mode: u32| {
            let mut permissions = fs::metadata(path).expect("元数据").permissions();
            permissions.set_mode(mode);
            fs::set_permissions(path, permissions).expect("设置权限");
        };
        set_mode(&data.root, 0o555);
        let writable = fs::write(data.root.join(".io-probe"), b"x").is_ok();
        let _ = fs::remove_file(data.root.join(".io-probe"));
        set_mode(&data.root, 0o755);

        let result = if writable {
            // root 运行：chmod 不能阻止写入；用目录占位模拟目标不可写（rename 到目录失败）。
            fs::remove_file(&data.settings_file).expect("移除设置文件");
            fs::create_dir(&data.settings_file).expect("目录占位");
            let result =
                service.apply_patch(&json!({"queue": {"concurrency": 7}}), &before_revision);
            assert!(
                data.settings_file.is_dir(),
                "失败后不得留下部分写入的设置文件"
            );
            result
        } else {
            set_mode(&data.root, 0o555);
            let result =
                service.apply_patch(&json!({"queue": {"concurrency": 7}}), &before_revision);
            set_mode(&data.root, 0o755);
            assert_eq!(
                fs::read(&data.settings_file).expect("读取设置文件"),
                before_bytes,
                "写失败后原设置文件字节必须保持不变"
            );
            result
        };
        match result {
            Err(SettingsWriteError::Io(message)) => assert!(!message.is_empty()),
            other => panic!("写盘失败应返回 Io，实际 {other:?}"),
        }
        assert_eq!(service.settings(), &before_settings, "失败不得改内存设置");
        assert_eq!(service.revision(), before_revision, "失败不得改 revision");
        for entry in fs::read_dir(&data.root).expect("读取数据目录") {
            let name = entry
                .expect("目录项")
                .file_name()
                .to_string_lossy()
                .into_owned();
            assert!(
                !name.starts_with(".Settings.json.tmp-"),
                "原子写失败不得残留临时文件：{name}"
            );
        }
    }

    #[test]
    fn set_recovery_updates_settings_and_revision() {
        let root = TempRoot::new("recovery");
        let data = root.data();
        let (mut service, _) = SettingsService::load(&data).expect("加载设置");
        let revision = service.revision().to_owned();
        let before = service.settings().clone();

        let write = service.set_recovery(false, &revision).expect("关闭自恢复");
        assert!(!write.settings.queue.self_recovery_enabled);
        assert_eq!(write.settings.queue.concurrency, before.queue.concurrency);
        assert_eq!(write.settings.queue.auto_start, before.queue.auto_start);
        assert_eq!(write.settings.behavior, before.behavior);
        assert_eq!(write.settings.ui, before.ui);
        assert_eq!(write.settings.ffmpeg_versions, before.ffmpeg_versions);
        assert_eq!(service.settings(), &write.settings);
        assert_revision_matches_file(&service, &data, &write.revision);
        assert_ne!(write.revision, revision);
        let persisted = Settings::from_json(&String::from_utf8_lossy(
            &fs::read(&data.settings_file).expect("读取设置文件"),
        ))
        .expect("持久化设置可解析");
        assert_eq!(persisted, write.settings);
        assert!(!persisted.queue.self_recovery_enabled);

        // 旧 revision 冲突：不改设置/文件。
        let bytes_after_disable = fs::read(&data.settings_file).expect("读取设置文件");
        match service.set_recovery(true, &revision) {
            Err(SettingsWriteError::Conflict { current, field }) => {
                assert_eq!(current, write.revision);
                assert_eq!(field, None);
            }
            other => panic!("旧 revision 应返回 Conflict，实际 {other:?}"),
        }
        assert!(!service.settings().queue.self_recovery_enabled);
        assert_eq!(service.revision(), write.revision);
        assert_eq!(
            fs::read(&data.settings_file).expect("读取设置文件"),
            bytes_after_disable
        );

        let reenabled = service
            .set_recovery(true, &write.revision)
            .expect("重新启用自恢复");
        assert!(reenabled.settings.queue.self_recovery_enabled);
        assert_eq!(
            reenabled.settings.queue.concurrency,
            before.queue.concurrency
        );
        assert_ne!(reenabled.revision, write.revision);
        assert_revision_matches_file(&service, &data, &reenabled.revision);
        let persisted = Settings::from_json(&String::from_utf8_lossy(
            &fs::read(&data.settings_file).expect("读取设置文件"),
        ))
        .expect("持久化设置可解析");
        assert!(persisted.queue.self_recovery_enabled);
    }
}
