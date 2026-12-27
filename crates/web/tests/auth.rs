//! 认证/会话/审计集成测试（密码来源、Argon2id、Cookie、会话过期、审计）。
//!
//! - 真实二进制测试覆盖密码来源优先级、文件末尾换行、缺密码 exit 2、审计写入失败降级；
//! - `AuthService::with_password` + 低成本 Argon2 注入用于进程内直接测试；
//! - 路由测试通过完整 `AppState` 装配（`password_router_app`）走真实中间件/处理器。

mod support;

use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{Method, StatusCode};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ffmpegfreeui_rs_core::settings::DataPaths;
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::auth::{
    AUTH_FILE_NAME, AuthError, AuthService, LoginError, SESSION_COOKIE_NAME, SESSION_TTL_SECS,
    parse_cookie,
};
use ffmpegfreeui_rs_web::config::{PASSWORD_ENV, PASSWORD_FILE_ENV};
use ffmpegfreeui_rs_web::{AppState, StartupError, WebConfig};
use serde_json::json;
use support::*;

fn peer() -> IpAddr {
    "127.0.0.1".parse().expect("对端地址")
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间应晚于 UNIX 纪元")
        .as_secs()
}

fn password_config(fixtures: &Fixtures) -> WebConfig {
    let mut config = fixtures.config();
    config.no_auth = false;
    config
}

#[test]
fn lock_failed_is_audited_without_acquiring_lock() {
    let fixtures = Fixtures::new("auth-lock-failed", true);
    let data = DataPaths::from_root(&fixtures.data);
    data.ensure_dirs().expect("创建数据目录");
    let held = DataDirLock::acquire(&fixtures.data).expect("测试先取得数据目录锁");

    let result =
        AppState::bootstrap_with_media_roots(fixtures.config(), Some(vec![fixtures.media.clone()]));
    let error = match result {
        Ok(_) => panic!("数据锁被占用时启动必须失败"),
        Err(error) => error,
    };
    assert!(
        matches!(&error, StartupError::DataDirLocked { .. }),
        "期望 DataDirLocked，实际：{error:?}"
    );
    assert_eq!(error.exit_code(), 1);
    drop(held);

    let events = audit_entries(&fixtures);
    assert!(
        events.iter().any(|event| {
            event["event"] == "lock_failed"
                && event["outcome"] == "busy"
                && event["peer"] == "local"
        }),
        "数据锁失败应审计 lock_failed（best effort）：{events:?}"
    );
    assert!(
        events
            .iter()
            .all(|event| event["event"] != "login_ok" && event["event"] != "password_changed"),
        "锁失败发生在认证/登录之前：{events:?}"
    );
    let lock = DataDirLock::acquire(&fixtures.data).expect("启动失败必须释放/不泄漏数据目录锁");
    drop(lock);
}

#[test]
fn same_password_restart_keeps_hash_and_tightens_permissions() {
    let fixtures = Fixtures::new("auth-same-password", true);
    let first = auth_service(&fixtures, "same-password-value");
    let first_hash = auth_file_json(&fixtures)["password_hash"]
        .as_str()
        .expect("password_hash")
        .to_owned();
    assert!(
        first.verify_login("same-password-value", peer()).is_ok(),
        "首次登录"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            fixtures.data.join(AUTH_FILE_NAME),
            std::fs::Permissions::from_mode(0o644),
        )
        .expect("放宽认证文件权限以验证重启收紧");
    }
    let second = auth_service(&fixtures, "same-password-value");
    let second_hash = auth_file_json(&fixtures)["password_hash"]
        .as_str()
        .expect("password_hash")
        .to_owned();
    assert_eq!(
        first_hash, second_hash,
        "相同密码重启不得重哈希（仅校验通过即复用）"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(fixtures.data.join(AUTH_FILE_NAME))
            .expect("认证文件元数据")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "已存在认证文件权限应收紧为 0600");
    }
    let events = audit_entries(&fixtures);
    let initialized = events
        .iter()
        .filter(|event| event["event"] == "password_changed" && event["detail"] == "initialized")
        .count();
    assert_eq!(
        initialized, 1,
        "相同密码重启不得追加 password_changed：{events:?}"
    );
    assert!(
        events
            .iter()
            .all(|event| event["detail"] != "password_changed"
                && event["detail"] != "corrupt_recovered"),
        "相同密码重启不应出现改密/损坏恢复审计：{events:?}"
    );
    assert!(second.verify_login("same-password-value", peer()).is_ok());
}

#[test]
fn auth_file_read_error_is_fatal_and_not_treated_as_corrupt() {
    let fixtures = Fixtures::new("auth-read-error", true);
    let config = password_config(&fixtures);
    let data = DataPaths::from_root(&fixtures.data);
    data.ensure_dirs().expect("创建数据目录");
    let auth_path = fixtures.data.join(AUTH_FILE_NAME);
    // 以目录占用认证文件路径：读取产生非 NotFound 的 IO 错误（不是损坏内容）。
    std::fs::create_dir_all(&auth_path).expect("以目录占用认证文件路径");
    let error = match AuthService::with_password(
        &config,
        &data,
        "read-error-password",
        fast_argon2_params(),
    ) {
        Ok(_) => panic!("认证文件读取 IO 错误必须使启动失败"),
        Err(error) => error,
    };
    assert!(
        matches!(&error, AuthError::AuthFileRead { path, .. } if path == &auth_path),
        "期望 AuthFileRead，实际：{error:?}"
    );
    assert_eq!(error.exit_code(), 2);
    let message = error.to_string();
    assert!(
        !message.contains("read-error-password"),
        "错误信息不得包含密码：{message}"
    );
    assert!(auth_path.is_dir(), "读取错误不得覆盖/删除原路径");
}

#[test]
fn missing_password_fails_startup_with_exit_2() {
    let fixtures = Fixtures::new("auth-missing-password", true);
    let output = run_command(password_command(&fixtures), Duration::from_secs(20));
    assert!(
        !output.timed_out,
        "缺密码应立即失败退出；stderr：{}",
        output.stderr
    );
    assert_eq!(
        output.code(),
        Some(2),
        "缺密码必须 exit 2；stderr：{}",
        output.stderr
    );
    assert!(
        output.stderr.contains("认证初始化失败"),
        "stderr 应说明认证初始化失败：{}",
        output.stderr
    );
    assert!(
        output.stderr.contains("密码"),
        "stderr 应说明缺少密码：{}",
        output.stderr
    );
    assert!(
        !output.stderr.contains("panicked"),
        "缺密码失败不得 panic：{}",
        output.stderr
    );
    assert!(
        !fixtures.data.join(AUTH_FILE_NAME).exists(),
        "缺密码失败不应创建 web-auth.json"
    );
    let lock = DataDirLock::acquire(&fixtures.data).expect("启动失败必须释放数据目录锁");
    drop(lock);
}

#[test]
fn password_file_takes_precedence_over_env() {
    let fixtures = Fixtures::new("auth-precedence", true);
    let password_file = fixtures.root().join("password.txt");
    std::fs::write(&password_file, "precedence-file-secret\n").expect("写密码文件");
    let mut command = password_command(&fixtures);
    command
        .env(PASSWORD_FILE_ENV, &password_file)
        .env(PASSWORD_ENV, "precedence-env-secret");
    let mut server = ChildServer::spawn_command(command);
    let addr = server.addr();

    // 密码文件优先：环境变量中的密码不得生效。
    let env_response = raw_login(addr, "precedence-env-secret");
    assert_eq!(
        env_response.status,
        401,
        "密码文件存在时环境变量密码不得生效：{}",
        env_response.text()
    );
    assert_eq!(env_response.json()["error"]["code"], "invalid_credentials");
    // 密码文件中的密码（去掉末尾换行）生效。
    let file_response = raw_login(addr, "precedence-file-secret");
    assert_eq!(
        file_response.status,
        200,
        "密码文件中的密码应生效：{}",
        file_response.text()
    );
    assert!(file_response.header("set-cookie").is_some());

    // 生产默认参数写入的认证文件：Argon2id PHC、无明文。
    let auth_text =
        std::fs::read_to_string(fixtures.data.join(AUTH_FILE_NAME)).expect("应写入 web-auth.json");
    let auth_json: serde_json::Value = serde_json::from_str(&auth_text).expect("auth JSON");
    assert_eq!(auth_json["algorithm"], "argon2id");
    assert!(
        auth_json["password_hash"]
            .as_str()
            .is_some_and(|hash| hash.starts_with("$argon2id$"))
    );
    assert!(!auth_text.contains("precedence-file-secret"));
    assert!(!auth_text.contains("precedence-env-secret"));
    // 密码/审计日志（stderr）均不得泄露密码。
    let log = server.stderr_text();
    assert!(
        !log.contains("precedence-file-secret"),
        "stderr 泄露密码：{log}"
    );
    assert!(
        !log.contains("precedence-env-secret"),
        "stderr 泄露密码：{log}"
    );

    let status = server.stop(Duration::from_secs(20));
    assert!(status.is_some(), "服务应可优雅停止");
    #[cfg(unix)]
    assert_eq!(status.and_then(|status| status.code()), Some(0));
}

#[test]
fn password_file_trims_trailing_newline() {
    let fixtures = Fixtures::new("auth-trim-newline", true);
    let password_file = fixtures.root().join("password.txt");
    // 同时覆盖 \r\n 与 \n：末尾换行全部去除，密码主体保留。
    std::fs::write(&password_file, "trim-secret\r\n").expect("写密码文件");
    let mut command = password_command(&fixtures);
    command.env(PASSWORD_FILE_ENV, &password_file);
    let mut server = ChildServer::spawn_command(command);
    let addr = server.addr();

    let ok = raw_login(addr, "trim-secret");
    assert_eq!(ok.status, 200, "密码文件末尾换行应被去除：{}", ok.text());
    let with_lf = raw_login(addr, "trim-secret\n");
    assert_eq!(with_lf.status, 401, "带换行的密码不应匹配（换行已去除）");
    let with_cr = raw_login(addr, "trim-secret\r");
    assert_eq!(with_cr.status, 401, "带 CR 的密码不应匹配");

    let _ = server.stop(Duration::from_secs(20));
}

#[test]
fn missing_password_file_is_an_error_even_with_env_password() {
    let fixtures = Fixtures::new("auth-missing-password-file", true);
    let missing = fixtures.root().join("no-such-password-file.txt");
    let mut command = password_command(&fixtures);
    command
        .env(PASSWORD_FILE_ENV, &missing)
        .env(PASSWORD_ENV, "env-password-must-not-be-used");
    let output = run_command(command, Duration::from_secs(20));
    assert!(
        !output.timed_out,
        "密码文件缺失应立即失败；stderr：{}",
        output.stderr
    );
    assert_eq!(
        output.code(),
        Some(2),
        "密码文件缺失必须 exit 2；stderr：{}",
        output.stderr
    );
    assert!(
        output.stderr.contains("密码文件"),
        "stderr 应指出密码文件读取失败：{}",
        output.stderr
    );
    assert!(
        !output.stderr.contains("env-password-must-not-be-used"),
        "stderr 不得泄露环境变量密码：{}",
        output.stderr
    );
    assert!(!fixtures.data.join(AUTH_FILE_NAME).exists());
    let lock = DataDirLock::acquire(&fixtures.data).expect("启动失败必须释放数据目录锁");
    drop(lock);
}

#[test]
fn auth_file_written_with_argon2id_hash_and_no_plaintext() {
    let fixtures = Fixtures::new("auth-file", true);
    let password = "plaintext-secret-value-9f3c";
    let service = auth_service(&fixtures, password);
    // 认证文件可校验密码（避免仅检查字符串前缀）。
    assert!(service.verify_login(password, peer()).is_ok());

    let path = fixtures.data.join(AUTH_FILE_NAME);
    let text = std::fs::read_to_string(&path).expect("应写入 web-auth.json");
    assert!(!text.contains(password), "认证文件不得含明文密码：{text}");
    let record: serde_json::Value = serde_json::from_str(&text).expect("web-auth.json 必须是 JSON");
    assert_eq!(record["version"], 1);
    assert_eq!(record["algorithm"], "argon2id");
    let hash = record["password_hash"]
        .as_str()
        .unwrap_or_else(|| panic!("缺少 password_hash：{record}"));
    assert!(
        hash.starts_with("$argon2id$"),
        "必须是 Argon2id PHC：{hash}"
    );
    assert!(hash.contains("$v=19$"), "PHC 版本应为 19：{hash}");
    assert!(
        record["updated_at_unix"].as_u64().is_some_and(|ts| ts > 0),
        "updated_at_unix 应为正数：{record}"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("认证文件元数据")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "web-auth.json 必须 0600（实际 {mode:o}）");
    }
    // 启动审计文件也不得含明文密码。
    let audit_path = fixtures.data.join("Logs").join("web-audit.log");
    if let Ok(audit_text) = std::fs::read_to_string(&audit_path) {
        assert!(!audit_text.contains(password), "审计日志不得含明文密码");
    }
}

#[test]
fn password_change_rehashes_and_invalidates_sessions() {
    let fixtures = Fixtures::new("auth-change", true);
    let first = auth_service(&fixtures, "first-password");
    let login = first
        .verify_login("first-password", peer())
        .expect("旧密码登录");
    let first_hash = auth_file_json(&fixtures)["password_hash"]
        .as_str()
        .expect("password_hash")
        .to_owned();
    let events_before = audit_entries(&fixtures);
    assert!(
        events_before
            .iter()
            .all(|event| event["detail"] != "password_changed"),
        "首次创建不应出现 password_changed 变更事件：{events_before:?}"
    );

    // 新密码构造新 AuthService：重哈希、旧会话失效、审计 password_changed。
    let second = auth_service(&fixtures, "second-password");
    assert!(
        second.session_at(&login.sid, SystemTime::now()).is_none(),
        "新密码构造后旧 sid 必须失效"
    );
    assert!(
        second.session(&login.sid).is_none(),
        "session() 也不得接受旧 sid"
    );
    let second_hash = auth_file_json(&fixtures)["password_hash"]
        .as_str()
        .expect("password_hash")
        .to_owned();
    assert_ne!(first_hash, second_hash, "密码变化必须重哈希（新盐/新哈希）");
    let events_after = audit_entries(&fixtures);
    let changed: Vec<&serde_json::Value> = events_after
        .iter()
        .filter(|event| {
            event["event"] == "password_changed" && event["detail"] == "password_changed"
        })
        .collect();
    assert_eq!(
        changed.len(),
        1,
        "密码变化应审计一次 password_changed（detail=password_changed）：{events_after:?}"
    );
    assert_eq!(changed[0]["outcome"], "ok");

    // 新密码可登录、旧密码不可登录。
    assert!(
        second.verify_login("second-password", peer()).is_ok(),
        "新密码应可登录"
    );
    assert!(
        matches!(
            second.verify_login("first-password", peer()),
            Err(LoginError::InvalidCredentials)
        ),
        "旧密码必须拒绝"
    );
}

#[test]
fn corrupt_auth_file_is_recovered_and_audited() {
    let fixtures = Fixtures::new("auth-corrupt", true);
    let config = password_config(&fixtures);
    let data = ffmpegfreeui_rs_core::settings::DataPaths::from_root(&fixtures.data);
    data.ensure_dirs().expect("创建数据目录");
    let _first = ffmpegfreeui_rs_web::auth::AuthService::with_password(
        &config,
        &data,
        "recover-password",
        fast_argon2_params(),
    )
    .expect("首次构造");

    let auth_path = fixtures.data.join(AUTH_FILE_NAME);
    let corrupt_contents = [
        "{not-json",
        "[]",
        "",
        "{\"version\":2,\"algorithm\":\"argon2id\",\"password_hash\":\"$argon2id$v=19$m=1024,t=1,p=1$c2FsdA$aGFzaA\",\"updated_at_unix\":1}",
        "{\"version\":1,\"algorithm\":\"bcrypt\",\"password_hash\":\"$argon2id$v=19$m=1024,t=1,p=1$c2FsdA$aGFzaA\",\"updated_at_unix\":1}",
        "{\"version\":1,\"algorithm\":\"argon2id\",\"password_hash\":\"not-a-phc\",\"updated_at_unix\":1}",
        "{\"version\":1,\"algorithm\":\"argon2id\",\"password_hash\":\"$argon2id$v=19$m=4294967295,t=1,p=1$c2FsdA$aGFzaA\",\"updated_at_unix\":1}",
    ];
    for (index, corrupt) in corrupt_contents.iter().enumerate() {
        std::fs::write(&auth_path, corrupt).expect("写损坏认证文件");
        let recovered = ffmpegfreeui_rs_web::auth::AuthService::with_password(
            &config,
            &data,
            "recover-password",
            fast_argon2_params(),
        )
        .unwrap_or_else(|error| panic!("损坏认证文件应被安全重建（第 {index} 种）：{error}"));
        let record = auth_file_json(&fixtures);
        assert_eq!(record["algorithm"], "argon2id");
        assert!(
            record["password_hash"]
                .as_str()
                .is_some_and(|hash| hash.starts_with("$argon2id$")),
            "重建后必须是 Argon2id PHC：{record}"
        );
        // 损坏恢复不得静默跳过认证：错误密码仍必须拒绝。
        let events_after_recovery = audit_entries(&fixtures);
        let recovered_events = events_after_recovery
            .iter()
            .filter(|event| {
                event["event"] == "password_changed" && event["detail"] == "corrupt_recovered"
            })
            .count();
        assert_eq!(
            recovered_events,
            index + 1,
            "每次损坏恢复应审计一次 password_changed（detail=corrupt_recovered）：{events_after_recovery:?}"
        );
        assert!(
            matches!(
                recovered.verify_login("wrong-password", peer()),
                Err(LoginError::InvalidCredentials)
            ),
            "损坏恢复后仍必须校验密码"
        );
        assert!(recovered.verify_login("recover-password", peer()).is_ok());
    }

    let record = auth_file_json(&fixtures);
    assert_eq!(record["version"], 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&auth_path)
            .expect("认证文件元数据")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "重建后的 web-auth.json 必须 0600");
    }
}

#[tokio::test]
async fn login_sets_cookie_with_httponly_samesite_strict_and_optional_secure() {
    for secure in [false, true] {
        let mut fixtures = Fixtures::new(
            if secure {
                "auth-cookie-secure"
            } else {
                "auth-cookie-plain"
            },
            true,
        );
        fixtures.config.cookie_secure = secure;
        let (router, _app) = password_router_app(&fixtures);
        let response = login_password(&router, TEST_PASSWORD, peer()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let set_cookie = header(&response, "set-cookie")
            .unwrap_or_else(|| panic!("登录成功必须 Set-Cookie（secure={secure}）"))
            .to_owned();
        assert!(
            set_cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=")),
            "Cookie 名必须是 {SESSION_COOKIE_NAME}：{set_cookie}"
        );
        for attribute in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=604800"] {
            assert!(
                set_cookie.contains(attribute),
                "Set-Cookie 缺少 {attribute}（secure={secure}）：{set_cookie}"
            );
        }
        assert_eq!(
            set_cookie.contains("Secure"),
            secure,
            "Secure 属性必须由配置决定（secure={secure}）：{set_cookie}"
        );
        let sid = parse_cookie(&set_cookie, SESSION_COOKIE_NAME).expect("Set-Cookie 应可解析");
        let decoded = URL_SAFE_NO_PAD
            .decode(sid)
            .unwrap_or_else(|error| panic!("会话 ID 不是 base64url：{error}"));
        assert_eq!(decoded.len(), 32, "会话 ID 必须是 256-bit 随机值");
    }
}

#[tokio::test]
async fn login_success_returns_csrf_and_expiry() {
    let fixtures = Fixtures::new("auth-login-ok", true);
    let (router, _app) = password_router_app(&fixtures);
    let before = unix_now();
    let response = login_password(&router, TEST_PASSWORD, peer()).await;
    let status = response.status();
    let set_cookie = header(&response, "set-cookie")
        .expect("登录响应必须带 Set-Cookie")
        .to_owned();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header(&response, "content-type"), Some("application/json"));
    let body = read_json(response).await;
    let object = body
        .as_object()
        .unwrap_or_else(|| panic!("登录响应必须是 JSON 对象：{body}"));
    assert_eq!(
        object.len(),
        2,
        "登录响应只应包含 csrf_token/expires_at_unix：{body}"
    );
    let csrf = object
        .get("csrf_token")
        .and_then(|value| value.as_str())
        .unwrap_or_else(|| panic!("缺少 csrf_token：{body}"));
    let decoded = URL_SAFE_NO_PAD
        .decode(csrf)
        .unwrap_or_else(|error| panic!("CSRF 令牌不是 base64url：{error}"));
    assert_eq!(decoded.len(), 32, "CSRF 令牌必须是 256-bit 随机值");
    let expires_at_unix = object
        .get("expires_at_unix")
        .and_then(|value| value.as_u64())
        .unwrap_or_else(|| panic!("缺少 expires_at_unix：{body}"));
    let after = unix_now();
    assert!(
        expires_at_unix >= before + SESSION_TTL_SECS && expires_at_unix <= after + SESSION_TTL_SECS,
        "到期时间应约为 now+{SESSION_TTL_SECS}（before={before}, expires={expires_at_unix}, after={after}）"
    );

    // GET /api/v1/auth/session 带回同一会话的 CSRF 与到期。
    let sid = parse_cookie(&set_cookie, SESSION_COOKIE_NAME).expect("解析会话 Cookie");
    let cookie_header = format!("{SESSION_COOKIE_NAME}={sid}");
    let response = send(
        &router,
        Method::GET,
        "/api/v1/auth/session",
        &[("cookie", cookie_header.as_str())],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let session_body = read_json(response).await;
    assert_eq!(session_body["csrf_token"], csrf);
    assert_eq!(session_body["expires_at_unix"], expires_at_unix);
    assert_eq!(
        session_body.as_object().map(|object| object.len()),
        Some(2),
        "auth/session 只应包含 csrf_token/expires_at_unix：{session_body}"
    );
}

#[tokio::test]
async fn wrong_password_returns_401() {
    let fixtures = Fixtures::new("auth-wrong-password", true);
    let (router, _app) = password_router_app(&fixtures);
    let wrong = "wrong-password-value-7d2a";
    let bodies = [
        json!({"password": wrong}).to_string(),
        "{}".to_owned(),
        json!({"password": 123}).to_string(),
    ];
    for body in bodies {
        let response = send_from(
            &router,
            peer(),
            Method::POST,
            "/api/v1/auth/login",
            &[("content-type", "application/json")],
            Body::from(body),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "错误/缺失密码必须 401"
        );
        assert_eq!(
            header(&response, "set-cookie"),
            None,
            "失败登录不得发放会话 Cookie"
        );
        let text = read_text(response).await;
        assert!(!text.contains(wrong), "错误响应不得回显密码：{text}");
        let parsed: serde_json::Value = serde_json::from_str(&text).expect("错误响应 JSON");
        assert_eq!(parsed["error"]["code"], "invalid_credentials");
    }
    // 未达限速阈值时正确密码仍可登录。
    let response = login_password(&router, TEST_PASSWORD, peer()).await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn logout_clears_session_and_cookie() {
    let fixtures = Fixtures::new("auth-logout", true);
    let (router, _app) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        None,
        Some(&session.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let clear_cookie = header(&response, "set-cookie")
        .expect("登出必须清除 Cookie")
        .to_owned();
    assert!(
        clear_cookie.starts_with(&format!("{SESSION_COOKIE_NAME}=;")),
        "登出 Cookie 应清空会话值：{clear_cookie}"
    );
    for attribute in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=0"] {
        assert!(
            clear_cookie.contains(attribute),
            "清除 Cookie 缺少 {attribute}：{clear_cookie}"
        );
    }
    assert_eq!(read_bytes(response).await.len(), 0, "204 不应有响应体");

    // 旧 Cookie 不再可用：GET /auth/session → 401 unauthenticated。
    let response = send(
        &router,
        Method::GET,
        "/api/v1/auth/session",
        &[("cookie", session.cookie.as_str())],
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        read_json(response).await["error"]["code"],
        "unauthenticated"
    );
    // 会话已删除：再次登出同样 401。
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        None,
        Some(&session.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let events = audit_entries(&fixtures);
    assert!(
        events
            .iter()
            .any(|event| event["event"] == "logout" && event["outcome"] == "ok"),
        "登出应写审计 logout：{events:?}"
    );
}

#[test]
fn expired_session_is_rejected() {
    let fixtures = Fixtures::new("auth-expired", true);
    let service = auth_service(&fixtures, TEST_PASSWORD);
    let login = service.verify_login(TEST_PASSWORD, peer()).expect("登录");
    let expiry = UNIX_EPOCH + Duration::from_secs(login.expires_at_unix);
    let before_expiry = expiry - Duration::from_secs(1);

    let info = service
        .session_at(&login.sid, before_expiry)
        .expect("到期前 1 秒会话仍应有效");
    assert_eq!(info.csrf_token, login.csrf_token);
    assert_eq!(info.expires_at_unix, login.expires_at_unix);
    assert!(
        service.validate_csrf(&login.sid, &login.csrf_token),
        "有效会话的正确 CSRF 应通过"
    );
    assert!(
        !service.validate_csrf(&login.sid, "wrong-token"),
        "错误 CSRF 必须拒绝"
    );
    // 清理未到期会话不影响其有效性。
    service.cleanup_expired(before_expiry);
    assert!(service.session_at(&login.sid, before_expiry).is_some());
    // 到期即拒绝并从会话表移除。
    assert!(
        service.session_at(&login.sid, expiry).is_none(),
        "已到期会话必须拒绝"
    );
    assert!(
        service.session_at(&login.sid, before_expiry).is_none(),
        "到期会话应被移除（不能回退时间复用）"
    );
    // cleanup_expired 显式清理到期会话。
    let second = service
        .verify_login(TEST_PASSWORD, peer())
        .expect("第二次登录");
    let second_expiry = UNIX_EPOCH + Duration::from_secs(second.expires_at_unix);
    service.cleanup_expired(second_expiry);
    assert!(
        service
            .session_at(&second.sid, second_expiry - Duration::from_secs(1))
            .is_none(),
        "cleanup_expired 应移除到期会话"
    );
    assert!(
        service
            .session_at("no-such-session", SystemTime::now())
            .is_none(),
        "未知 sid 必须返回 None"
    );
}

#[tokio::test]
async fn each_login_issues_distinct_session_and_csrf_tokens() {
    let fixtures = Fixtures::new("auth-distinct", true);
    let (router, _app) = password_router_app(&fixtures);
    let first = login_password_ok(&router, TEST_PASSWORD, peer()).await;
    let second = login_password_ok(&router, TEST_PASSWORD, peer()).await;
    assert_ne!(first.sid, second.sid, "每次登录必须生成不同会话 ID");
    assert_ne!(first.csrf, second.csrf, "每次登录必须生成不同 CSRF 令牌");
    assert_ne!(first.sid, first.csrf, "会话 ID 与 CSRF 令牌不得相同");
    // 两个会话都有效。
    for session in [&first, &second] {
        let response = send(
            &router,
            Method::GET,
            "/api/v1/auth/session",
            &[("cookie", session.cookie.as_str())],
            Body::empty(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
}

#[tokio::test]
async fn logout_clear_cookie_is_secure_when_configured() {
    let mut fixtures = Fixtures::new("auth-logout-secure", true);
    fixtures.config.cookie_secure = true;
    let (router, _app) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;
    assert!(session.set_cookie.contains("Secure"));
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        None,
        Some(&session.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let clear_cookie = header(&response, "set-cookie")
        .expect("登出必须清除 Cookie")
        .to_owned();
    assert!(
        clear_cookie.contains("Max-Age=0"),
        "清除 Cookie 应立即过期：{clear_cookie}"
    );
    assert!(
        clear_cookie.contains("Secure"),
        "配置 cookie_secure 时清除 Cookie 也必须带 Secure：{clear_cookie}"
    );
}

/// 单 worker 的 async runtime 上，慢速 Argon2 密码校验不得阻塞其它任务：
/// 登录期间 ticker 必须持续获得调度（实现把校验放到 `spawn_blocking`）。
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn password_verification_does_not_block_async_runtime() {
    let fixtures = Fixtures::new("auth-nonblocking", true);
    let (router, _app) =
        password_router_app_with_params(&fixtures, TEST_PASSWORD, heavy_argon2_params());
    let ticks: Arc<std::sync::Mutex<Vec<Instant>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let ticker_ticks = Arc::clone(&ticks);
    let ticker = tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_millis(2)).await;
            ticker_ticks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(Instant::now());
        }
    });
    // 先让 ticker 在单 worker 上稳定运行几拍。
    tokio::time::sleep(Duration::from_millis(20)).await;

    // 登录必须在 runtime worker 上执行（spawn），单 worker 才能暴露同步阻塞；
    // 若直接在测试主线程 await `oneshot`，处理器会跑在主线程而非 worker 上。
    let started = Instant::now();
    let login_router = router.clone();
    let login_task = tokio::spawn(async move {
        let response = login_password(&login_router, TEST_PASSWORD, peer()).await;
        let finished = Instant::now();
        (response.status(), finished)
    });
    let (status, finished) = login_task.await.expect("登录任务不得 panic");
    ticker.abort();

    assert_eq!(
        status,
        StatusCode::OK,
        "正确密码应登录成功（spawn_blocking 不改变验证结果语义）"
    );
    let ticks = ticks
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let during = ticks
        .iter()
        .filter(|tick| **tick > started && **tick < finished)
        .count();
    assert!(
        during >= 5,
        "密码校验期间单 worker 的 async runtime 应继续调度其它任务；during={during}, elapsed={:?}",
        finished - started
    );
}

#[tokio::test]
async fn audit_log_is_jsonl_and_contains_no_password_cookie_or_csrf() {
    let fixtures = Fixtures::new("auth-audit", true);
    let (router, _app) = password_router_app(&fixtures);
    let wrong_password = "audit-wrong-password-secret-51bb";
    let response = login_password(&router, wrong_password, peer()).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;
    let response = send_authed(
        &router,
        &session,
        Method::POST,
        "/api/v1/auth/logout",
        "example.test",
        Some("http://example.test"),
        Some(&session.csrf),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let audit_path = fixtures.data.join("Logs").join("web-audit.log");
    let text = std::fs::read_to_string(&audit_path).expect("审计日志应存在");
    assert!(!text.is_empty(), "审计日志不得为空");
    let mut events = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let record: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|error| panic!("审计日志不是 JSONL：{line}（{error}）"));
        let object = record
            .as_object()
            .unwrap_or_else(|| panic!("审计条目必须是 JSON 对象：{line}"));
        assert!(object.contains_key("ts"), "审计条目缺少 ts：{record}");
        assert!(object["ts"].as_u64().is_some(), "ts 必须是整数：{record}");
        assert!(
            object["event"]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "审计条目缺少 event：{record}"
        );
        assert!(
            object["peer"]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "审计条目缺少 peer：{record}"
        );
        assert!(
            object["outcome"]
                .as_str()
                .is_some_and(|value| !value.is_empty()),
            "审计条目缺少 outcome：{record}"
        );
        events.push(record);
    }
    let names: Vec<&str> = events
        .iter()
        .filter_map(|event| event["event"].as_str())
        .collect();
    for expected in [
        "startup",
        "password_changed",
        "login_fail",
        "login_ok",
        "logout",
    ] {
        assert!(
            names.contains(&expected),
            "审计缺少事件 {expected}：{names:?}"
        );
    }
    let login_ok = events
        .iter()
        .find(|event| event["event"] == "login_ok")
        .expect("应有 login_ok 审计");
    assert_eq!(login_ok["outcome"], "ok");
    assert_eq!(login_ok["peer"], "127.0.0.1");
    let logout = events
        .iter()
        .find(|event| event["event"] == "logout")
        .expect("应有 logout 审计");
    assert_eq!(logout["peer"], "127.0.0.1");

    // 审计不得包含密码、Cookie/会话、CSRF、哈希或相关头名/字段名。
    for secret in [
        wrong_password,
        TEST_PASSWORD,
        session.sid.as_str(),
        session.csrf.as_str(),
        "$argon2",
        SESSION_COOKIE_NAME,
    ] {
        assert!(
            !text.contains(secret),
            "审计日志不得包含敏感值「{secret}」：{text}"
        );
    }
    let lower = text.to_ascii_lowercase();
    assert!(!lower.contains("cookie"), "审计不得记录 Cookie：{text}");
    assert!(
        !lower.contains("csrf_token") && !lower.contains("x-csrf-token"),
        "审计不得记录 CSRF 令牌：{text}"
    );
}

#[test]
fn audit_failure_writes_stderr_not_panic() {
    let fixtures = Fixtures::new("auth-audit-failure", true);
    // 让 `<data>/Logs/web-audit.log` 成为目录：审计追加必然失败。
    let log_path = fixtures.data.join("Logs").join("web-audit.log");
    std::fs::create_dir_all(&log_path).expect("预创建同名目录使审计写入失败");
    let mut server = ChildServer::spawn(&fixtures);
    let addr = server.addr();

    // 审计写入失败不得影响请求：匿名登录仍返回 200。
    let response = raw_login_anonymous(addr);
    assert_eq!(
        response.status,
        200,
        "审计写入失败不得影响登录请求：{}",
        response.text()
    );
    let body = response.json();
    assert!(
        body["csrf_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty()),
        "登录仍应返回 CSRF 令牌：{body}"
    );
    assert!(body["expires_at_unix"].as_u64().is_some());

    let status = server.stop(Duration::from_secs(20));
    assert!(status.is_some(), "服务应可停止");
    let log = server.stderr_text();
    assert!(!log.contains("panicked"), "审计写入失败不得 panic：\n{log}");
    assert_eq!(
        log.matches("写入审计日志失败").count(),
        1,
        "审计失败只应在 stderr 记录一次：\n{log}"
    );
}

#[tokio::test]
async fn shutdown_is_audited_when_runtime_stops() {
    let fixtures = Fixtures::new("auth-shutdown-audit", true);
    let (router, app) = password_router_app(&fixtures);
    drop(router);
    drop(app);
    let events = audit_entries(&fixtures);
    assert!(
        events.iter().any(|event| {
            event["event"] == "shutdown" && event["outcome"] == "ok" && event["peer"] == "local"
        }),
        "正常停止运行时审计 shutdown：{events:?}"
    );
}

#[tokio::test]
async fn auth_storage_never_written_to_settings() {
    let fixtures = Fixtures::new("auth-settings", true);
    let (router, _app) = password_router_app(&fixtures);
    let session = login_password_ok(&router, TEST_PASSWORD, peer()).await;
    let settings_path = fixtures.data.join("Settings.json");
    let text = std::fs::read_to_string(&settings_path).expect("Settings.json 应存在");
    let media_root = fixtures.media.to_str().expect("媒体根路径 UTF-8");
    for forbidden in [
        TEST_PASSWORD,
        session.sid.as_str(),
        session.csrf.as_str(),
        SESSION_COOKIE_NAME,
        "web-auth",
        "web-audit",
        "media_roots",
        "session",
        media_root,
    ] {
        assert!(
            !text.contains(forbidden),
            "Settings.json 不得包含认证/会话/媒体根信息「{forbidden}」：{text}"
        );
    }
    assert!(
        fixtures.data.join(AUTH_FILE_NAME).is_file(),
        "认证数据应在独立 web-auth.json"
    );
    assert!(
        fixtures.data.join("Logs").join("web-audit.log").is_file(),
        "审计应在独立 web-audit.log"
    );
}
