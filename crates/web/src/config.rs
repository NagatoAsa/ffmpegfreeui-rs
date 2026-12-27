//! Web 服务配置：CLI 参数与环境变量。
//!
//! 优先级：CLI 参数 > 环境变量 > 默认值。`--help`/`--version` 在解析其它参数与环境变量前
//! 短路（打印后退出 0；不取数据锁、不启动服务）。`--health-check URL` 只记录 URL，
//! 由入口/`run` 在取锁前执行（同样不启动服务）。
//!
//! 密码来源（`FFMPEGFREEUI_RS_WEB_PASSWORD_FILE` 优先于 `FFMPEGFREEUI_RS_WEB_PASSWORD`）
//! 由 `auth::AuthService` 读取；本模块只把它们写入帮助文本。

use std::ffi::OsString;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_core::VERSION;
use ffmpegfreeui_rs_core::settings::DataPaths;
use ffmpegfreeui_rs_service::media::MEDIA_ROOTS_ENV;

/// 监听地址环境变量。
pub const BIND_ENV: &str = "FFMPEGFREEUI_RS_WEB_BIND";
/// 静态前端目录环境变量（`--static-dir` 优先）。
pub const STATIC_DIR_ENV: &str = "FFMPEGFREEUI_RS_WEB_STATIC_DIR";
/// 会话 Cookie `Secure` 开关环境变量（`=1` 启用）。
pub const COOKIE_SECURE_ENV: &str = "FFMPEGFREEUI_RS_WEB_COOKIE_SECURE";
/// 允许的完整 Origin 列表环境变量（逗号分隔）。
pub const ALLOWED_ORIGINS_ENV: &str = "FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS";
/// 密码环境变量（由 `auth::AuthService` 在启动校验阶段读取）。
pub const PASSWORD_ENV: &str = "FFMPEGFREEUI_RS_WEB_PASSWORD";
/// 密码文件环境变量（优先于 [`PASSWORD_ENV`]；由 `auth::AuthService` 读取）。
pub const PASSWORD_FILE_ENV: &str = "FFMPEGFREEUI_RS_WEB_PASSWORD_FILE";

/// 默认监听地址（仅回环；镜像通过 CLI `--bind 0.0.0.0:8080` 覆盖）。
pub const DEFAULT_BIND: &str = "127.0.0.1:8080";

/// Web 服务运行配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebConfig {
    /// 数据目录根（`--data-dir` > `FFMPEGFREEUI_RS_DATA_DIR` > `<exe_dir>/data`）。
    pub data_root: PathBuf,
    /// 监听地址（`--bind` > `FFMPEGFREEUI_RS_WEB_BIND` > `127.0.0.1:8080`）。
    pub bind: SocketAddr,
    /// 静态前端目录（`--static-dir` > `FFMPEGFREEUI_RS_WEB_STATIC_DIR` > `<exe_dir>/web`）。
    pub static_dir: PathBuf,
    /// 是否禁用密码认证（`--web-no-auth`；启动时仅允许回环地址）。
    pub no_auth: bool,
    /// 会话 Cookie 是否加 `Secure`（`FFMPEGFREEUI_RS_WEB_COOKIE_SECURE=1`；认证使用）。
    pub cookie_secure: bool,
    /// 允许的完整 Origin（`FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS`，已去空白/空项；CSRF/Origin
    /// 校验使用）。
    pub allowed_origins: Vec<String>,
    /// `--health-check URL`：仅做 HTTP GET 后退出，不取锁/不启动服务。
    pub health_check: Option<String>,
}

/// CLI/环境变量配置错误（退出码 2）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// 未知参数。
    #[error("未知参数：{0}")]
    UnknownArgument(String),
    /// 参数缺少取值。
    #[error("参数缺少取值：{0}")]
    MissingValue(String),
    /// 参数或环境变量取值无效。
    #[error("{name} 取值无效（{value}）：{reason}")]
    InvalidValue {
        /// 参数名或环境变量名。
        name: String,
        /// 原始取值（不包含敏感信息）。
        value: String,
        /// 简体中文原因。
        reason: String,
    },
}

impl ConfigError {
    /// 配置错误统一退出码（与 `StartupError::Config` 一致）。
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        2
    }
}

/// 解析结果：运行配置、帮助或版本。
#[derive(Debug)]
pub(crate) enum ConfigAction {
    /// 正常运行。
    Run(WebConfig),
    /// `--help`：打印帮助并退出 0。
    Help,
    /// `--version`：打印版本并退出 0。
    Version,
}

impl WebConfig {
    /// 解析 CLI 参数与环境变量。
    ///
    /// - `--help`/`--version`：打印到 stdout 后**直接退出 0**（不取锁/不启动）；
    /// - 其它错误返回 [`ConfigError`]（入口打印到 stderr 并 exit 2）。
    ///
    /// 需要无副作用地检查解析结果时使用 crate 内部的 [`parse_action_with`]（单测）。
    pub fn from_args_env(
        args: impl IntoIterator<Item = OsString>,
    ) -> Result<WebConfig, ConfigError> {
        let action = parse_action_with(
            args.into_iter().collect(),
            &|name| std::env::var_os(name),
            &exe_dir(),
        )?;
        match action {
            ConfigAction::Run(config) => Ok(config),
            ConfigAction::Help => {
                print!("{}", help_text());
                let _ = std::io::stdout().flush();
                std::process::exit(0);
            }
            ConfigAction::Version => {
                println!("ffmpegfreeui-rs-web {VERSION}");
                let _ = std::io::stdout().flush();
                std::process::exit(0);
            }
        }
    }
}

/// 可注入环境变量与可执行文件目录的解析入口（生产由 [`WebConfig::from_args_env`] 调用）。
pub(crate) fn parse_action_with(
    args: Vec<OsString>,
    env: &dyn Fn(&str) -> Option<OsString>,
    exe_dir: &Path,
) -> Result<ConfigAction, ConfigError> {
    // --help/--version 在读取环境变量/校验其它参数前短路（不取锁、不启动、不因坏 env 失败）。
    if args.iter().any(|arg| arg.to_str() == Some("--help")) {
        return Ok(ConfigAction::Help);
    }
    if args.iter().any(|arg| arg.to_str() == Some("--version")) {
        return Ok(ConfigAction::Version);
    }

    let mut cli_data_dir: Option<PathBuf> = None;
    let mut cli_bind: Option<String> = None;
    let mut cli_static_dir: Option<PathBuf> = None;
    let mut no_auth = false;
    let mut health_check: Option<String> = None;

    let mut iter = args.into_iter();
    while let Some(argument) = iter.next() {
        let Some(text) = argument.to_str() else {
            return Err(ConfigError::UnknownArgument(
                argument.to_string_lossy().into_owned(),
            ));
        };
        let (flag, inline) = split_flag(text);
        match flag {
            "--data-dir" => {
                let value = take_value(flag, inline, &mut iter)?;
                if value.is_empty() {
                    return Err(invalid_value(flag, "", "路径不能为空"));
                }
                cli_data_dir = Some(PathBuf::from(value));
            }
            "--bind" => {
                let value = take_value(flag, inline, &mut iter)?;
                let Some(value) = value.to_str() else {
                    return Err(invalid_value(
                        flag,
                        value.to_string_lossy(),
                        "必须是 UTF-8 的 IP:端口（如 127.0.0.1:8080）",
                    ));
                };
                if value.is_empty() {
                    return Err(invalid_value(flag, "", "监听地址不能为空"));
                }
                cli_bind = Some(value.to_owned());
            }
            "--static-dir" => {
                let value = take_value(flag, inline, &mut iter)?;
                if value.is_empty() {
                    return Err(invalid_value(flag, "", "路径不能为空"));
                }
                cli_static_dir = Some(PathBuf::from(value));
            }
            "--health-check" => {
                let value = take_value(flag, inline, &mut iter)?;
                let Some(value) = value.to_str() else {
                    return Err(invalid_value(
                        flag,
                        value.to_string_lossy(),
                        "URL 必须是 UTF-8",
                    ));
                };
                if value.is_empty() {
                    return Err(invalid_value(flag, "", "URL 不能为空"));
                }
                health_check = Some(value.to_owned());
            }
            "--web-no-auth" => {
                if let Some(inline) = inline {
                    return Err(invalid_value(
                        flag,
                        inline.to_string_lossy(),
                        "该开关不接受取值",
                    ));
                }
                no_auth = true;
            }
            _ => return Err(ConfigError::UnknownArgument(text.to_owned())),
        }
    }

    // 数据目录：--data-dir > FFMPEGFREEUI_RS_DATA_DIR（与桌面共用 DataPaths 解析）> exe_dir/data。
    let data_root = match cli_data_dir {
        Some(root) => root,
        None => DataPaths::resolve(None).root,
    };

    // 监听地址：--bind > FFMPEGFREEUI_RS_WEB_BIND > 127.0.0.1:8080。
    let (bind_source, bind_text) = match cli_bind {
        Some(value) => ("--bind".to_owned(), value),
        None => match env_non_empty(env, BIND_ENV) {
            Some(value) => (BIND_ENV.to_owned(), value.to_string_lossy().into_owned()),
            None => (BIND_ENV.to_owned(), DEFAULT_BIND.to_owned()),
        },
    };
    let bind = bind_text.parse::<SocketAddr>().map_err(|error| {
        invalid_value(
            &bind_source,
            &bind_text,
            format!("需要 IP:端口（如 127.0.0.1:8080）：{error}"),
        )
    })?;

    // 静态目录：--static-dir > FFMPEGFREEUI_RS_WEB_STATIC_DIR > <exe_dir>/web。
    let static_dir = match cli_static_dir {
        Some(path) => path,
        None => match env_non_empty(env, STATIC_DIR_ENV) {
            Some(value) => PathBuf::from(value),
            None => exe_dir.join("web"),
        },
    };

    // Cookie Secure：FFMPEGFREEUI_RS_WEB_COOKIE_SECURE=1（也接受 true；0/false/空=关闭）。
    let cookie_secure = match env_non_empty(env, COOKIE_SECURE_ENV) {
        None => false,
        Some(value) => {
            let text = value.to_string_lossy();
            match text.trim().to_ascii_lowercase().as_str() {
                "1" | "true" => true,
                "0" | "false" => false,
                _ => {
                    return Err(invalid_value(
                        COOKIE_SECURE_ENV,
                        text.as_ref(),
                        "仅接受 1/true 或 0/false",
                    ));
                }
            }
        }
    };

    // 允许的 Origin：FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS（逗号分隔完整 origin）。
    let allowed_origins = match env_non_empty(env, ALLOWED_ORIGINS_ENV) {
        None => Vec::new(),
        Some(value) => parse_allowed_origins(&value.to_string_lossy())?,
    };

    Ok(ConfigAction::Run(WebConfig {
        data_root,
        bind,
        static_dir,
        no_auth,
        cookie_secure,
        allowed_origins,
        health_check,
    }))
}

/// CLI `--help` 文本（含全部参数与环境变量说明）。
pub(crate) fn help_text() -> String {
    format!(
        "ffmpegfreeui-rs-web {VERSION}
FFmpegFreeUI WebUI 服务（浏览器原生界面）

用法：
  ffmpegfreeui-rs-web [选项]

选项：
  --data-dir <PATH>       数据目录（默认：<可执行文件目录>/data；或 FFMPEGFREEUI_RS_DATA_DIR）
  --bind <ADDR>           监听地址（默认：127.0.0.1:8080；或 {BIND_ENV}）
  --static-dir <PATH>     静态前端目录（默认：<可执行文件目录>/web；或 {STATIC_DIR_ENV}）
  --web-no-auth           禁用密码认证（仅允许绑定回环地址；仅直连本机时使用）
  --health-check <URL>    请求健康检查端点（默认 /healthz）后退出：200 退出 0，否则 1；不取数据锁、不启动服务
  --version               打印版本并退出
  --help                  打印本帮助并退出

环境变量：
  {BIND_ENV}                 监听地址（--bind 优先；默认 127.0.0.1:8080）
  {STATIC_DIR_ENV}           静态前端目录（--static-dir 优先；默认 <可执行文件目录>/web）
  {PASSWORD_FILE_ENV}        密码文件路径（优先于 {PASSWORD_ENV}）
  {PASSWORD_ENV}             密码（未设置且未使用 --web-no-auth 时启动失败）
  {MEDIA_ROOTS_ENV}          媒体根目录；Unix 以 `:` 分隔（默认 /media）
  {COOKIE_SECURE_ENV}=1      会话 Cookie 加 Secure 属性
  {ALLOWED_ORIGINS_ENV}      允许的完整 Origin，逗号分隔（如 https://ff.example）
  FFMPEGFREEUI_RS_DATA_DIR   数据目录（--data-dir 优先）
"
    )
}

/// 非空环境变量取值；空字符串视作未设置（便于 compose/CI 留空）。
fn env_non_empty(env: &dyn Fn(&str) -> Option<OsString>, name: &str) -> Option<OsString> {
    env(name).filter(|value| !value.is_empty())
}

/// 拆分 `--flag=value` 形式（仅长参数；其余原样返回）。
fn split_flag(text: &str) -> (&str, Option<OsString>) {
    if let Some((flag, value)) = text.split_once('=')
        && flag.starts_with("--")
    {
        return (flag, Some(OsString::from(value)));
    }
    (text, None)
}

/// 取参数值：支持 `--flag value` 与 `--flag=value`；缺值（或下一个参数以 `--` 开头）报错。
fn take_value(
    flag: &str,
    inline: Option<OsString>,
    iter: &mut impl Iterator<Item = OsString>,
) -> Result<OsString, ConfigError> {
    if let Some(value) = inline {
        return Ok(value);
    }
    let Some(value) = iter.next() else {
        return Err(ConfigError::MissingValue(flag.to_owned()));
    };
    if value.to_str().is_some_and(|text| text.starts_with("--")) {
        return Err(ConfigError::MissingValue(flag.to_owned()));
    }
    Ok(value)
}

fn invalid_value(name: &str, value: impl Into<String>, reason: impl Into<String>) -> ConfigError {
    ConfigError::InvalidValue {
        name: name.to_owned(),
        value: value.into(),
        reason: reason.into(),
    }
}

/// `FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS`：逗号分隔完整 origin；去空白/空项/单个尾部斜杠，去重保序。
fn parse_allowed_origins(raw: &str) -> Result<Vec<String>, ConfigError> {
    let mut origins: Vec<String> = Vec::new();
    for item in raw.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let normalized = item.strip_suffix('/').unwrap_or(item);
        if !origin_is_valid(normalized) {
            return Err(invalid_value(
                ALLOWED_ORIGINS_ENV,
                item,
                "需为完整 origin（如 https://ff.example），逗号分隔",
            ));
        }
        if !origins.iter().any(|existing| existing == normalized) {
            origins.push(normalized.to_owned());
        }
    }
    Ok(origins)
}

/// origin 形如 `http(s)://host[:port]`（无路径/查询/片段/用户信息/空白）。
fn origin_is_valid(origin: &str) -> bool {
    let Some(rest) = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
    else {
        return false;
    };
    !rest.is_empty()
        && !rest.contains('/')
        && !rest.contains('?')
        && !rest.contains('#')
        && !rest.contains('@')
        && !rest.contains('\\')
        && !rest
            .chars()
            .any(|character| character.is_whitespace() || character.is_control())
}

/// 可执行文件所在目录（默认数据/静态目录的起点；取不到时为相对路径）。
fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<OsString> {
        list.iter().map(OsString::from).collect()
    }

    fn env_map(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
        let map: std::collections::HashMap<String, OsString> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    fn exe_dir() -> PathBuf {
        PathBuf::from("/opt/ffmpegfreeui-rs")
    }

    fn parse(list: &[&str], pairs: &[(&str, &str)]) -> Result<WebConfig, ConfigError> {
        match parse_action_with(args(list), &env_map(pairs), &exe_dir())? {
            ConfigAction::Run(config) => Ok(config),
            ConfigAction::Help => panic!("预期运行配置，实际为帮助"),
            ConfigAction::Version => panic!("预期运行配置，实际为版本"),
        }
    }

    #[test]
    fn defaults_are_loopback_8080_exe_static_dir_and_auth_required() {
        let config = parse(&["--data-dir", "/tmp/task11-data"], &[]).unwrap();
        assert_eq!(config.data_root, PathBuf::from("/tmp/task11-data"));
        assert_eq!(config.bind, "127.0.0.1:8080".parse::<SocketAddr>().unwrap());
        assert_eq!(config.static_dir, PathBuf::from("/opt/ffmpegfreeui-rs/web"));
        assert!(!config.no_auth, "默认必须要求密码认证");
        assert!(!config.cookie_secure);
        assert!(config.allowed_origins.is_empty());
        assert_eq!(config.health_check, None);
    }

    #[test]
    fn cli_flags_override_env_and_env_fills_unspecified() {
        let config = parse(
            &[
                "--data-dir",
                "/tmp/task11-data",
                "--bind",
                "127.0.0.1:9090",
                "--static-dir",
                "/srv/web",
                "--web-no-auth",
                "--health-check",
                "http://127.0.0.1:9090/healthz",
            ],
            &[
                (BIND_ENV, "127.0.0.1:7070"),
                (STATIC_DIR_ENV, "/env/web"),
                (COOKIE_SECURE_ENV, "1"),
                (
                    ALLOWED_ORIGINS_ENV,
                    "https://ff.example, http://localhost:5173",
                ),
            ],
        )
        .unwrap();
        assert_eq!(config.bind, "127.0.0.1:9090".parse().unwrap());
        assert_eq!(config.static_dir, PathBuf::from("/srv/web"));
        assert!(config.no_auth);
        assert!(config.cookie_secure);
        assert_eq!(
            config.allowed_origins,
            vec![
                "https://ff.example".to_owned(),
                "http://localhost:5173".to_owned()
            ]
        );
        assert_eq!(
            config.health_check.as_deref(),
            Some("http://127.0.0.1:9090/healthz")
        );
    }

    #[test]
    fn env_bind_static_cookie_secure_and_allowed_origins_are_used() {
        let config = parse(
            &["--data-dir", "/tmp/task11-data"],
            &[
                (BIND_ENV, "127.0.0.1:8181"),
                (STATIC_DIR_ENV, "/env/web"),
                (COOKIE_SECURE_ENV, "1"),
                (
                    ALLOWED_ORIGINS_ENV,
                    "https://ff.example,http://localhost:3000",
                ),
                ("FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS", "/ignored-for-config"),
            ],
        )
        .unwrap();
        assert_eq!(config.bind, "127.0.0.1:8181".parse().unwrap());
        assert_eq!(config.static_dir, PathBuf::from("/env/web"));
        assert!(config.cookie_secure);
        assert_eq!(
            config.allowed_origins,
            vec![
                "https://ff.example".to_owned(),
                "http://localhost:3000".to_owned()
            ]
        );
        assert!(!config.no_auth, "环境变量不得开启 --web-no-auth");
    }

    #[test]
    fn empty_env_values_fall_back_to_defaults() {
        let config = parse(
            &["--data-dir", "/tmp/task11-data"],
            &[
                (BIND_ENV, ""),
                (STATIC_DIR_ENV, ""),
                (COOKIE_SECURE_ENV, ""),
                (ALLOWED_ORIGINS_ENV, ""),
            ],
        )
        .unwrap();
        assert_eq!(config.bind, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(config.static_dir, PathBuf::from("/opt/ffmpegfreeui-rs/web"));
        assert!(!config.cookie_secure);
        assert!(config.allowed_origins.is_empty());
    }

    #[test]
    fn invalid_bind_from_cli_and_env_is_a_config_error() {
        let error = parse(
            &["--data-dir", "/tmp/task11-data", "--bind", "localhost:8080"],
            &[],
        )
        .unwrap_err();
        match &error {
            ConfigError::InvalidValue { name, value, .. } => {
                assert_eq!(name, "--bind");
                assert_eq!(value, "localhost:8080");
            }
            other => panic!("期望 InvalidValue，实际：{other:?}"),
        }
        assert_eq!(error.exit_code(), 2);

        let error = parse(
            &["--data-dir", "/tmp/task11-data"],
            &[(BIND_ENV, "0.0.0.0")],
        )
        .unwrap_err();
        match &error {
            ConfigError::InvalidValue { name, value, .. } => {
                assert_eq!(name, BIND_ENV);
                assert_eq!(value, "0.0.0.0");
            }
            other => panic!("期望 InvalidValue，实际：{other:?}"),
        }
    }

    #[test]
    fn allowed_origins_are_normalized_and_validated() {
        let config = parse(
            &["--data-dir", "/tmp/task11-data"],
            &[(
                ALLOWED_ORIGINS_ENV,
                " https://ff.example/ , ,https://ff.example,http://127.0.0.1:5173 ",
            )],
        )
        .unwrap();
        assert_eq!(
            config.allowed_origins,
            vec![
                "https://ff.example".to_owned(),
                "http://127.0.0.1:5173".to_owned()
            ],
            "应去空白、去空项、去掉单个尾部斜杠并去重保序"
        );

        for bad in [
            "ff.example",
            "https://ff.example/path",
            "https://ff.example?x=1",
            "ftp://ff.example",
            "https://",
            "https://ff example",
        ] {
            let error = parse(
                &["--data-dir", "/tmp/task11-data"],
                &[(ALLOWED_ORIGINS_ENV, bad)],
            )
            .unwrap_err();
            assert!(
                matches!(error, ConfigError::InvalidValue { .. }),
                "无效 origin 应报配置错误：{bad}"
            );
        }
    }

    #[test]
    fn cookie_secure_env_accepts_only_boolean_values() {
        for (value, expected) in [("1", true), ("true", true), ("0", false), ("false", false)] {
            let config = parse(
                &["--data-dir", "/tmp/task11-data"],
                &[(COOKIE_SECURE_ENV, value)],
            )
            .unwrap();
            assert_eq!(config.cookie_secure, expected, "COOKIE_SECURE={value}");
        }
        let error = parse(
            &["--data-dir", "/tmp/task11-data"],
            &[(COOKIE_SECURE_ENV, "yes")],
        )
        .unwrap_err();
        match &error {
            ConfigError::InvalidValue { name, value, .. } => {
                assert_eq!(name, COOKIE_SECURE_ENV);
                assert_eq!(value, "yes");
            }
            other => panic!("期望 InvalidValue，实际：{other:?}"),
        }
    }

    #[test]
    fn unknown_argument_missing_value_and_empty_values_are_config_errors() {
        assert!(matches!(
            parse(&["--data-dir", "/tmp/task11-data", "--bogus"], &[]),
            Err(ConfigError::UnknownArgument(_))
        ));
        assert!(matches!(
            parse(&["--data-dir"], &[]),
            Err(ConfigError::MissingValue(_))
        ));
        assert!(matches!(
            parse(&["--data-dir", "/tmp/task11-data", "--bind"], &[]),
            Err(ConfigError::MissingValue(_))
        ));
        assert!(matches!(
            parse(&["--data-dir", "/tmp/task11-data", "--static-dir", ""], &[]),
            Err(ConfigError::InvalidValue { .. })
        ));
        assert!(matches!(
            parse(
                &["--data-dir", "/tmp/task11-data", "--health-check", ""],
                &[]
            ),
            Err(ConfigError::InvalidValue { .. })
        ));
        assert!(matches!(
            parse(&["positional"], &[]),
            Err(ConfigError::UnknownArgument(_))
        ));
    }

    #[test]
    fn flag_equals_value_form_is_supported() {
        let config = parse(
            &["--data-dir=/tmp/task11-data", "--bind=127.0.0.1:8282"],
            &[],
        )
        .unwrap();
        assert_eq!(config.data_root, PathBuf::from("/tmp/task11-data"));
        assert_eq!(config.bind, "127.0.0.1:8282".parse().unwrap());
    }

    #[test]
    fn help_and_version_short_circuit_before_validation_and_env() {
        // 无效环境变量 + 不完整参数也不得阻止 --help/--version。
        let env = env_map(&[(COOKIE_SECURE_ENV, "bogus"), (BIND_ENV, "not-an-address")]);
        let action = parse_action_with(args(&["--help"]), &env, &exe_dir()).unwrap();
        assert!(matches!(action, ConfigAction::Help));
        let action =
            parse_action_with(args(&["--web-no-auth", "--version"]), &env, &exe_dir()).unwrap();
        assert!(matches!(action, ConfigAction::Version));
        let action = parse_action_with(args(&["--help", "--bogus"]), &env, &exe_dir()).unwrap();
        assert!(matches!(action, ConfigAction::Help));
    }

    #[test]
    fn help_text_documents_cli_and_env_surface() {
        let help = help_text();
        for needle in [
            "--data-dir",
            "--bind",
            "--static-dir",
            "--web-no-auth",
            "--health-check",
            "--version",
            "--help",
            BIND_ENV,
            STATIC_DIR_ENV,
            COOKIE_SECURE_ENV,
            ALLOWED_ORIGINS_ENV,
            PASSWORD_ENV,
            PASSWORD_FILE_ENV,
            "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS",
        ] {
            assert!(help.contains(needle), "帮助缺少 {needle}");
        }
        assert!(help.contains(VERSION), "帮助应包含版本");
    }

    #[test]
    fn error_exit_code_is_2() {
        assert_eq!(
            ConfigError::UnknownArgument("--x".to_owned()).exit_code(),
            2
        );
        assert_eq!(
            ConfigError::MissingValue("--bind".to_owned()).exit_code(),
            2
        );
    }

    // 该测试固定异常：帮助/版本经 from_args_env 会打印并 process::exit，不在此调用。
    #[test]
    fn from_args_env_rejects_unknown_argument_without_exiting() {
        let error = WebConfig::from_args_env([OsString::from("--definitely-unknown")]).unwrap_err();
        assert!(matches!(error, ConfigError::UnknownArgument(_)));
    }
}
