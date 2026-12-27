//! Web 认证、会话、CSRF/Origin、限速与审计。
//!
//! 模块：
//! - [`password`]：密码来源（文件优先于 env）、Argon2id PHC、`<data>/web-auth.json`；
//! - [`session`]：会话/登录结果/Cookie 辅助；
//! - [`csrf`]：256-bit CSRF 令牌、常量时间比较、[`origin_allowed`]；
//! - [`rate_limit`]：登录限速（10 次失败/5 分钟/对端 IP）；
//! - [`audit`]：JSONL 审计（`<data>/Logs/web-audit.log`，不记录秘密）；
//! - [`middleware`]：`require_session`、`require_csrf`、`PeerAddr`；
//! - [`AuthService`]：启动校验 + 内存会话 + 密码校验/匿名会话/登出/CSRF 验证/过期清理。
//!
//! 安全模型（单用户）：
//! - 默认强制密码（`FFMPEGFREEUI_RS_WEB_PASSWORD_FILE` 优先于 `FFMPEGFREEUI_RS_WEB_PASSWORD`）；
//!   缺密码且非 `--web-no-auth` → [`AuthError::MissingPassword`]（启动失败 exit 2）；
//! - `--web-no-auth` 仅允许回环绑定；仍发行匿名会话并要求 CSRF+Origin；
//! - 认证文件 `<data>/web-auth.json`（0600，Argon2id PHC）。启动时用配置密码校验：
//!   不匹配 → 重哈希原子覆盖；文件损坏 → 重哈希覆盖并审计 `password_changed`
//!   （detail=`corrupt_recovered`），不得静默跳过认证；两种情形都会使旧进程内存会话失效
//!   （新实例会话表为空）；
//! - 会话仅内存：`HashMap<sid, Session{csrf_token, expires_at_unix, peer}>`；256-bit 随机
//!   base64url sid/CSRF；Cookie `ffmpegfreeui_session`（HttpOnly; SameSite=Strict; Path=/;
//!   Max-Age=604800；可选 Secure）；7 天到期；
//! - 审计事件固定 `login_ok/login_fail/logout/startup/shutdown/password_changed/lock_failed`，
//!   不含密码/哈希/Cookie/会话 ID/CSRF/请求体。
//!
//! 测试可注入：`AuthService::with_params`（低成本 Argon2）、`AuthService::with_password`
//! （显式密码，不读 env）、`session_at`/`cleanup_expired` 显式时间；生产 `AuthService::new`
//! 使用 Argon2 默认参数并读取环境变量。

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use argon2::Params;
use ffmpegfreeui_rs_core::settings::DataPaths;

pub mod audit;
pub mod csrf;
pub mod middleware;
pub mod password;
pub mod rate_limit;
pub mod session;

pub use audit::{AUDIT_LOG_FILE_NAME, AuditLog};
pub use csrf::{CSRF_HEADER_NAME, constant_time_eq, generate_token, origin_allowed};
pub use password::AUTH_FILE_NAME;
pub use rate_limit::{LOGIN_FAILURE_WINDOW_SECS, LoginLimiter, MAX_LOGIN_FAILURES};
pub use session::{
    AuthenticatedSession, LoginError, LoginSuccess, SESSION_COOKIE_NAME, SESSION_TTL_SECS,
    SessionInfo, clear_session_cookie, parse_cookie, set_session_cookie,
};

use password::{
    LoadedAuth, PasswordSource, hash_password, load_auth_file, read_password,
    tighten_auth_file_permissions, verify_password, write_auth_file,
};
use session::Session;

use crate::config::WebConfig;

/// 认证初始化/密码校验错误（启动失败 → 退出码 2；消息不包含密码/哈希等敏感内容）。
#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    /// 未配置密码且未启用 `--web-no-auth`。
    #[error(
        "未配置 Web 密码：请设置 FFMPEGFREEUI_RS_WEB_PASSWORD_FILE（优先）或 FFMPEGFREEUI_RS_WEB_PASSWORD，或仅在回环地址使用 --web-no-auth"
    )]
    MissingPassword,
    /// `--web-no-auth` 绑定到非回环地址。
    #[error(
        "--web-no-auth 仅允许绑定回环地址（127.0.0.1、[::1]）；当前绑定 {bind} 不是回环地址，请改用密码认证或绑定到回环地址"
    )]
    NoAuthNonLoopback {
        /// 配置的监听地址。
        bind: SocketAddr,
    },
    /// 读取密码文件失败。
    #[error("读取密码文件失败（{path}）：{source}", path = .path.display())]
    PasswordFile {
        /// 密码文件路径。
        path: std::path::PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
    /// 密码来源取值无效。
    #[error("密码来源无效：{reason}")]
    PasswordSource {
        /// 简体中文原因（不含密码）。
        reason: String,
    },
    /// 读取认证文件失败（非 NotFound 的 IO 错误）。
    #[error("读取认证文件失败（{path}）：{source}", path = .path.display())]
    AuthFileRead {
        /// 认证文件路径。
        path: std::path::PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
    /// 写入认证文件失败。
    #[error("写入认证文件失败（{path}）：{source}", path = .path.display())]
    AuthFileWrite {
        /// 认证文件路径。
        path: std::path::PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
    /// Argon2 哈希/PHC 生成失败。
    #[error("密码哈希计算失败：{reason}")]
    Hash {
        /// 不含密码的错误原因。
        reason: String,
    },
}

impl AuthError {
    /// 启动失败退出码（认证/配置类统一 2）。
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        2
    }
}

/// Web 认证服务（单用户；会话/限速在内存，认证文件在 `<data>/web-auth.json`）。
pub struct AuthService {
    no_auth: bool,
    password_hash: Option<String>,
    sessions: Mutex<HashMap<String, Session>>,
    limiter: Mutex<LoginLimiter>,
    audit: AuditLog,
}

impl AuthService {
    /// 生产构造：读取 env 密码来源，Argon2id 默认参数，校验/创建/重建 `web-auth.json`。
    ///
    /// 失败返回 [`AuthError`]（调用方映射为启动失败 exit 2）。
    pub fn new(config: &WebConfig, data: &DataPaths) -> Result<Self, AuthError> {
        Self::build(config, data, PasswordSource::Environment, Params::default())
    }

    /// 同 [`Self::new`]，但可注入 Argon2 参数（测试低成本参数；不改变密码来源语义）。
    pub fn with_params(
        config: &WebConfig,
        data: &DataPaths,
        params: Params,
    ) -> Result<Self, AuthError> {
        Self::build(config, data, PasswordSource::Environment, params)
    }

    /// 测试/嵌入：使用显式密码与自定义 Argon2 参数（不读环境变量）。
    pub fn with_password(
        config: &WebConfig,
        data: &DataPaths,
        password: &str,
        params: Params,
    ) -> Result<Self, AuthError> {
        Self::build(
            config,
            data,
            PasswordSource::Explicit(password.to_owned()),
            params,
        )
    }

    fn build(
        config: &WebConfig,
        data: &DataPaths,
        source: PasswordSource,
        params: Params,
    ) -> Result<Self, AuthError> {
        if config.no_auth && !is_loopback_bind(config.bind) {
            return Err(AuthError::NoAuthNonLoopback { bind: config.bind });
        }
        let audit = AuditLog::new(data.log_dir.join(AUDIT_LOG_FILE_NAME));
        if config.no_auth {
            // 无密码认证：不读取/创建 web-auth.json，不发行密码会话；匿名会话仍走 CSRF+Origin。
            audit.log("startup", "local", "ok", Some("no_auth"));
            return Ok(Self {
                no_auth: true,
                password_hash: None,
                sessions: Mutex::new(HashMap::new()),
                limiter: Mutex::new(LoginLimiter::new()),
                audit,
            });
        }

        let password = read_password(source)?;
        let auth_file_path = data.root.join(AUTH_FILE_NAME);
        let loaded = load_auth_file(&auth_file_path)?;
        let mut changed_detail = None;
        let password_hash = match loaded {
            LoadedAuth::Missing => {
                let hash = hash_password(&password, params)?;
                write_auth_file(&auth_file_path, &hash)?;
                changed_detail = Some("initialized");
                hash
            }
            LoadedAuth::Corrupt => {
                // 固定策略：损坏 → 重哈希覆盖并审计 password_changed，绝不静默跳过认证。
                let hash = hash_password(&password, params)?;
                write_auth_file(&auth_file_path, &hash)?;
                changed_detail = Some("corrupt_recovered");
                hash
            }
            LoadedAuth::Valid { password_hash } => {
                if verify_password(&password, &password_hash) {
                    tighten_auth_file_permissions(&auth_file_path);
                    password_hash
                } else {
                    // 密码变化（来源内容变化）：重哈希原子写 0600；旧进程会话随进程/实例失效。
                    let hash = hash_password(&password, params)?;
                    write_auth_file(&auth_file_path, &hash)?;
                    changed_detail = Some("password_changed");
                    hash
                }
            }
        };
        if let Some(detail) = changed_detail {
            audit.log("password_changed", "local", "ok", Some(detail));
        }
        audit.log("startup", "local", "ok", Some("password"));
        Ok(Self {
            no_auth: false,
            password_hash: Some(password_hash),
            sessions: Mutex::new(HashMap::new()),
            limiter: Mutex::new(LoginLimiter::new()),
            audit,
        })
    }

    /// 是否处于 `--web-no-auth` 模式。
    #[must_use]
    pub fn is_no_auth(&self) -> bool {
        self.no_auth
    }

    /// 密码登录（限速 10 次失败/5 分钟/对端 IP；成功清零并发行会话）。
    ///
    /// 限速“检查 + 占用”在单次加锁内原子完成（并发下最多受理 10 次尝试，其余直接 429）；
    /// 占用成功即按潜在失败计数，密码校验失败无需二次记账，成功则清零。Argon2 校验本身是
    /// 同步 CPU 操作：异步路由在 `spawn_blocking` 中调用本方法，避免阻塞 async worker。
    ///
    /// 失败：`InvalidCredentials`（401）或 `RateLimited { retry_after_secs }`（429）。
    pub fn verify_login(&self, password: &str, peer: IpAddr) -> Result<LoginSuccess, LoginError> {
        let now = SystemTime::now();
        let peer_text = peer.to_string();
        let acquired = {
            let mut limiter = self
                .limiter
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            limiter.try_acquire(peer, now)
        };
        if let Err(retry_after_secs) = acquired {
            self.audit
                .log("login_fail", &peer_text, "rate_limited", None);
            return Err(LoginError::RateLimited { retry_after_secs });
        }
        // 占用成功后才做 Argon2 校验；失败时占用已计入（无需再操作限速器）。
        let matched = self
            .password_hash
            .as_deref()
            .is_some_and(|stored| verify_password(password, stored));
        if !matched {
            self.audit
                .log("login_fail", &peer_text, "invalid_credentials", None);
            return Err(LoginError::InvalidCredentials);
        }
        {
            let mut limiter = self
                .limiter
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            limiter.record_success(peer);
        }
        let success = self.create_session(peer, now);
        self.audit.log("login_ok", &peer_text, "ok", None);
        Ok(success)
    }

    /// 发行匿名会话（仅 `--web-no-auth`；不做密码校验/不限速；仍强制 CSRF+Origin）。
    pub fn issue_anonymous_session(&self, peer: IpAddr) -> Result<LoginSuccess, LoginError> {
        if !self.no_auth {
            return Err(LoginError::AnonymousNotAllowed);
        }
        let now = SystemTime::now();
        let success = self.create_session(peer, now);
        self.audit
            .log("login_ok", &peer.to_string(), "ok", Some("no_auth"));
        Ok(success)
    }

    /// 登出：删除会话；存在则审计 `logout`（peer 取登录时的对端 IP）。
    pub fn logout(&self, sid: &str) {
        let removed = {
            let mut sessions = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            sessions.remove(sid)
        };
        if let Some(session) = removed {
            self.audit
                .log("logout", &session.peer.to_string(), "ok", None);
        }
    }

    /// 当前时间下的会话信息（过期/未知返回 `None`）。
    #[must_use]
    pub fn session(&self, sid: &str) -> Option<SessionInfo> {
        self.session_at(sid, SystemTime::now())
    }

    /// 指定时间下的会话信息（测试注入时间；过期即拒绝并移除）。
    #[must_use]
    pub fn session_at(&self, sid: &str, now: SystemTime) -> Option<SessionInfo> {
        let now_unix = unix_seconds(now);
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match sessions.get(sid) {
            Some(session) if session.expires_at_unix > now_unix => Some(SessionInfo {
                csrf_token: session.csrf_token.clone(),
                expires_at_unix: session.expires_at_unix,
            }),
            Some(_) => {
                sessions.remove(sid);
                None
            }
            None => None,
        }
    }

    /// 校验会话 CSRF 令牌（恒时比较；过期/未知/错误一律 false）。
    #[must_use]
    pub fn validate_csrf(&self, sid: &str, token: &str) -> bool {
        let Some(info) = self.session_at(sid, SystemTime::now()) else {
            return false;
        };
        constant_time_eq(&info.csrf_token, token)
    }

    /// 清理已过期会话（显式时间，供后台/测试调用）。
    pub fn cleanup_expired(&self, now: SystemTime) {
        let now_unix = unix_seconds(now);
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.retain(|_, session| session.expires_at_unix > now_unix);
    }

    /// 审计 `shutdown`（由关闭阶段调用；不阻塞退出）。
    pub fn audit_shutdown(&self) {
        self.audit.log("shutdown", "local", "ok", None);
    }

    fn create_session(&self, peer: IpAddr, now: SystemTime) -> LoginSuccess {
        let now_unix = unix_seconds(now);
        let expires_at_unix = now_unix.saturating_add(SESSION_TTL_SECS);
        let sid = generate_token();
        let csrf_token = generate_token();
        {
            let mut sessions = self
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // 顺带清理过期会话，避免长时间运行下无限累积。
            sessions.retain(|_, session| session.expires_at_unix > now_unix);
            sessions.insert(
                sid.clone(),
                Session {
                    csrf_token: csrf_token.clone(),
                    expires_at_unix,
                    peer,
                },
            );
        }
        LoginSuccess {
            sid,
            csrf_token,
            expires_at_unix,
        }
    }
}

/// Unix 秒（早于纪元/溢出时回退 0）。
pub(crate) fn unix_seconds(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// 回环绑定校验（`127.0.0.0/8`、`::1`、IPv4-mapped 回环）；`0.0.0.0`/`::` 不算回环。
#[must_use]
pub fn is_loopback_bind(addr: SocketAddr) -> bool {
    match addr.ip() {
        IpAddr::V4(ip) => ip.is_loopback(),
        IpAddr::V6(ip) => {
            ip.is_loopback()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|mapped| mapped.is_loopback())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-web-auth-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("创建单元测试数据目录");
        root
    }

    fn config_for(root: &Path, no_auth: bool, bind: &str) -> WebConfig {
        WebConfig {
            data_root: root.to_path_buf(),
            bind: bind.parse().expect("绑定地址"),
            static_dir: root.join("web"),
            no_auth,
            cookie_secure: false,
            allowed_origins: Vec::new(),
            health_check: None,
        }
    }

    #[test]
    fn loopback_bind_detection() {
        for good in [
            "127.0.0.1:8080",
            "127.1.2.3:80",
            "[::1]:8080",
            "[::ffff:127.0.0.1]:8080",
        ] {
            assert!(
                is_loopback_bind(good.parse().expect("地址")),
                "应识别为回环：{good}"
            );
        }
        for bad in [
            "0.0.0.0:8080",
            "[::]:8080",
            "192.168.1.10:8080",
            "[::ffff:10.0.0.1]:80",
        ] {
            assert!(
                !is_loopback_bind(bad.parse().expect("地址")),
                "不得识别为回环：{bad}"
            );
        }
    }

    #[test]
    fn no_auth_service_issues_anonymous_session_without_auth_file() {
        let root = temp_root("no-auth");
        let config = config_for(&root, true, "127.0.0.1:0");
        let data = DataPaths::from_root(&root);
        data.ensure_dirs().expect("创建目录");
        let service = AuthService::with_params(
            &config,
            &data,
            Params::new(1024, 1, 1, None).expect("测试参数"),
        )
        .expect("no-auth 构造不应要求密码");
        assert!(service.is_no_auth());
        assert!(
            !root.join(AUTH_FILE_NAME).exists(),
            "no-auth 不创建 web-auth.json"
        );
        let peer: IpAddr = "127.0.0.1".parse().expect("peer");
        let success = service.issue_anonymous_session(peer).expect("匿名会话");
        assert!(
            service
                .session_at(&success.sid, SystemTime::now())
                .is_some(),
            "匿名会话应有效"
        );
        assert!(
            matches!(
                service.verify_login("anything", peer),
                Err(LoginError::InvalidCredentials)
            ),
            "no-auth 下密码登录不得成功"
        );
        // 审计 startup/login_ok 已落盘。
        let audit =
            std::fs::read_to_string(root.join("Logs").join(AUDIT_LOG_FILE_NAME)).expect("审计日志");
        assert!(audit.contains("\"startup\""));
        assert!(audit.contains("\"login_ok\""));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn password_mode_rejects_anonymous_session() {
        let root = temp_root("anonymous-rejected");
        let config = config_for(&root, false, "127.0.0.1:0");
        let data = DataPaths::from_root(&root);
        data.ensure_dirs().expect("创建目录");
        let service = AuthService::with_password(
            &config,
            &data,
            "unit-test-password",
            Params::new(1024, 1, 1, None).expect("测试参数"),
        )
        .expect("密码模式构造");
        assert!(!service.is_no_auth());
        assert!(matches!(
            service.issue_anonymous_session("127.0.0.1".parse().expect("peer")),
            Err(LoginError::AnonymousNotAllowed)
        ));
        let record: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join(AUTH_FILE_NAME)).expect("auth 文件"),
        )
        .expect("auth JSON");
        assert_eq!(record["algorithm"], "argon2id");
        let _ = std::fs::remove_dir_all(&root);
    }
}
