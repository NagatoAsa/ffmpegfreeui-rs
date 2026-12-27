//! 密码来源、Argon2id PHC 与 `<data>/web-auth.json`。
//!
//! - 密码来源：`FFMPEGFREEUI_RS_WEB_PASSWORD_FILE`（优先）> `FFMPEGFREEUI_RS_WEB_PASSWORD`；
//!   密码文件只去除末尾换行（`\r`/`\n`），其余内容原样；空密码视作未配置；
//! - 认证文件固定 `<data>/web-auth.json`（0600）：
//!   `{version:1, algorithm:"argon2id", password_hash:"$argon2id$...", updated_at_unix}`；
//! - Argon2id 使用 PHC 编码；生产用 Argon2 默认参数，测试可注入低成本参数；
//! - 写入使用同目录临时文件 + `sync_all` + `set_permissions(0600)` + 原子 `rename`；
//! - 文件损坏（非 JSON/版本/算法/PHC 无效）由调用方按固定策略重建并审计
//!   `password_changed`，绝不静默跳过认证；读取/写入 IO 错误使启动失败（exit 2）。
//!
//! 本模块不记录、不返回明文密码；错误信息只包含路径/IO 原因。

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::{Algorithm, Argon2, Params, Version};
use rand::RngCore as _;
use serde::{Deserialize, Serialize};

use super::{AuthError, unix_seconds};
use crate::config::{PASSWORD_ENV, PASSWORD_FILE_ENV};

/// 认证文件名（`<data>/web-auth.json`）。
pub const AUTH_FILE_NAME: &str = "web-auth.json";

/// 认证文件格式版本。
const AUTH_FILE_VERSION: u32 = 1;
/// 认证文件/PHC 固定算法。
const AUTH_ALGORITHM: &str = "argon2id";
/// Argon2 盐长度（16 字节；PHC 推荐）。
const SALT_LEN: usize = 16;
/// 认证文件可接受的最大内存成本（KiB；生产默认 19 MiB，远低于此上限）。
/// 损坏/被篡改的 PHC 若声明超大参数，按损坏处理重建，避免校验时分配巨量内存。
const MAX_STORED_M_COST_KIB: u32 = 256 * 1024;
/// 认证文件可接受的最大迭代次数。
const MAX_STORED_T_COST: u32 = 16;
/// 认证文件可接受的最大并行度。
const MAX_STORED_P_COST: u32 = 16;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 密码来源。
#[derive(Debug, Clone)]
pub(crate) enum PasswordSource {
    /// 环境变量：密码文件优先，其次密码 env。
    Environment,
    /// 显式密码（测试/嵌入用；不读环境变量）。
    Explicit(String),
}

/// 认证文件读取结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LoadedAuth {
    /// 文件不存在（首次启动，需要创建）。
    Missing,
    /// 文件损坏/格式无效（需要按固定策略重建并审计）。
    Corrupt,
    /// 文件有效（PHC 结构合法）；需进一步校验配置密码。
    Valid { password_hash: String },
}

/// 认证文件 JSON 形状（字段顺序固定：version, algorithm, password_hash, updated_at_unix）。
#[derive(Debug, Serialize, Deserialize)]
struct AuthFile {
    version: u32,
    algorithm: String,
    password_hash: String,
    updated_at_unix: u64,
}

fn env_non_empty_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn trim_trailing_newlines(text: &str) -> &str {
    text.trim_end_matches(['\r', '\n'])
}

/// 读取配置密码（密码文件优先于 env；显式来源不读 env）。
///
/// 文件/环境变量密码为空（或仅换行）时视作未配置（`MissingPassword`）。
pub(crate) fn read_password(source: PasswordSource) -> Result<String, AuthError> {
    match source {
        PasswordSource::Explicit(password) => {
            if password.is_empty() {
                Err(AuthError::MissingPassword)
            } else {
                Ok(password)
            }
        }
        PasswordSource::Environment => {
            if let Some(path) = env_non_empty_path(PASSWORD_FILE_ENV) {
                // 密码文件优先：即使随后 env 有密码，也必须以文件为准；文件读取失败不得回退。
                let text =
                    std::fs::read_to_string(&path).map_err(|source| AuthError::PasswordFile {
                        path: path.clone(),
                        source,
                    })?;
                let password = trim_trailing_newlines(&text);
                if password.is_empty() {
                    return Err(AuthError::MissingPassword);
                }
                return Ok(password.to_owned());
            }
            match std::env::var_os(PASSWORD_ENV) {
                Some(value) if !value.is_empty() => {
                    let password = value.into_string().map_err(|_| AuthError::PasswordSource {
                        reason: format!("{PASSWORD_ENV} 不是有效的 UTF-8"),
                    })?;
                    if password.is_empty() {
                        return Err(AuthError::MissingPassword);
                    }
                    Ok(password)
                }
                _ => Err(AuthError::MissingPassword),
            }
        }
    }
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    rand::rng().fill_bytes(&mut bytes);
    bytes
}

/// 生成 Argon2id PHC 哈希（随机 16 字节盐；参数由调用方决定）。
pub(crate) fn hash_password(password: &str, params: Params) -> Result<String, AuthError> {
    let salt_bytes = random_bytes::<SALT_LEN>();
    let salt = SaltString::encode_b64(&salt_bytes).map_err(|error| AuthError::Hash {
        reason: error.to_string(),
    })?;
    let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, params);
    let hash = argon2
        .hash_password(password.as_bytes(), &salt)
        .map_err(|error| AuthError::Hash {
            reason: error.to_string(),
        })?;
    Ok(hash.to_string())
}

/// 校验密码与 PHC 哈希（验证参数从 PHC 读取；哈希格式无效/不匹配均返回 false）。
pub(crate) fn verify_password(password: &str, phc: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(phc) else {
        return false;
    };
    if parsed.algorithm.as_str() != AUTH_ALGORITHM || !stored_params_are_sane(&parsed) {
        return false;
    }
    Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::default())
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

/// 读取并校验认证文件结构（不校验密码）。
///
/// 非 NotFound 的 IO 错误 → `AuthFileRead`（启动失败）；内容解析/版本/算法/PHC 无效 →
/// `Corrupt`（由调用方重建并审计）。
pub(crate) fn load_auth_file(path: &Path) -> Result<LoadedAuth, AuthError> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let Ok(file) = serde_json::from_slice::<AuthFile>(&bytes) else {
                return Ok(LoadedAuth::Corrupt);
            };
            if file.version != AUTH_FILE_VERSION || file.algorithm != AUTH_ALGORITHM {
                return Ok(LoadedAuth::Corrupt);
            }
            let Ok(parsed) = PasswordHash::new(&file.password_hash) else {
                return Ok(LoadedAuth::Corrupt);
            };
            if parsed.algorithm.as_str() != AUTH_ALGORITHM
                || parsed.salt.is_none()
                || parsed.hash.is_none()
                || !stored_params_are_sane(&parsed)
            {
                return Ok(LoadedAuth::Corrupt);
            }
            Ok(LoadedAuth::Valid {
                password_hash: file.password_hash,
            })
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(LoadedAuth::Missing),
        Err(source) => Err(AuthError::AuthFileRead {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// 已存储 PHC 的参数必须可解析且成本有界（防损坏/恶意文件触发超大内存分配）。
fn stored_params_are_sane(parsed: &PasswordHash<'_>) -> bool {
    let Ok(params) = Params::try_from(parsed) else {
        return false;
    };
    params.m_cost() <= MAX_STORED_M_COST_KIB
        && params.t_cost() <= MAX_STORED_T_COST
        && params.p_cost() <= MAX_STORED_P_COST
}

/// 原子写入认证文件（临时文件 0600 + `sync_all` + `rename`）；内容为固定 JSON 形状。
pub(crate) fn write_auth_file(path: &Path, password_hash: &str) -> Result<(), AuthError> {
    let record = AuthFile {
        version: AUTH_FILE_VERSION,
        algorithm: AUTH_ALGORITHM.to_owned(),
        password_hash: password_hash.to_owned(),
        updated_at_unix: unix_seconds(SystemTime::now()),
    };
    let mut bytes =
        serde_json::to_vec_pretty(&record).map_err(|error| AuthError::AuthFileWrite {
            path: path.to_path_buf(),
            source: std::io::Error::other(error),
        })?;
    bytes.push(b'\n');

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(AUTH_FILE_NAME);
    let nanos = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(
        ".{file_name}.tmp-{}-{nanos}-{counter}",
        std::process::id()
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&temp, path)?;
        Ok(())
    })();
    if let Err(source) = write_result {
        let _ = std::fs::remove_file(&temp);
        return Err(AuthError::AuthFileWrite {
            path: path.to_path_buf(),
            source,
        });
    }
    Ok(())
}

/// 已有认证文件权限收紧为 0600（Unix；尽力而为，不改变启动结果）。
pub(crate) fn tighten_auth_file_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_newlines_are_trimmed_but_other_whitespace_kept() {
        assert_eq!(trim_trailing_newlines("secret\n"), "secret");
        assert_eq!(trim_trailing_newlines("secret\r\n"), "secret");
        assert_eq!(trim_trailing_newlines("secret\n\n"), "secret");
        assert_eq!(trim_trailing_newlines(" secret "), " secret ");
        assert_eq!(trim_trailing_newlines("\n\n"), "");
    }

    #[test]
    fn hash_and_verify_round_trip_and_reject_wrong_password() {
        let params = Params::new(1024, 1, 1, None).expect("测试参数");
        let phc = hash_password("correct-password", params.clone()).expect("哈希");
        assert!(phc.starts_with("$argon2id$"));
        assert!(!phc.contains("correct-password"));
        assert!(verify_password("correct-password", &phc));
        assert!(!verify_password("wrong-password", &phc));
        assert!(!verify_password("correct-password", "not-a-phc"));
        // 损坏/恶意 PHC 声明超大成本：按不匹配处理，不尝试分配巨量内存。
        assert!(!verify_password(
            "correct-password",
            "$argon2id$v=19$m=4294967295,t=1,p=1$c2FsdA$aGFzaA"
        ));
        // 同一密码每次使用随机盐 → PHC 不同。
        let second = hash_password("correct-password", params.clone()).expect("再次哈希");
        assert_ne!(phc, second);
    }
}
