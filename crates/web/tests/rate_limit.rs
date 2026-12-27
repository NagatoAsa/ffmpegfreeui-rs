//! 登录限速测试：10 次失败/5 分钟/对端 IP、成功清零、429 + Retry-After。
//!
//! 路由级测试使用密码认证夹具（低成本 Argon2）并通过 `ConnectInfo` 注入对端 IP；
//! 时间窗口到期通过 `LoginLimiter` 的显式时间参数验证（不真实等待 5 分钟）。

mod support;

use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Barrier};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::StatusCode;
use ffmpegfreeui_rs_web::auth::{
    LOGIN_FAILURE_WINDOW_SECS, LoginError, LoginLimiter, MAX_LOGIN_FAILURES,
};
use ffmpegfreeui_rs_web::config::PASSWORD_FILE_ENV;
use support::*;

fn ip(last: u8) -> IpAddr {
    IpAddr::V4(Ipv4Addr::new(127, 0, 0, last))
}

#[tokio::test]
async fn ten_failed_logins_then_429_with_retry_after() {
    let fixtures = Fixtures::new("rate-ten", true);
    let (router, _app) = password_router_app(&fixtures);
    let client = ip(1);
    for attempt in 1..=MAX_LOGIN_FAILURES {
        let response = login_password(&router, "wrong-password", client).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "第 {attempt} 次失败应返回 401"
        );
        assert_eq!(
            read_json(response).await["error"]["code"],
            "invalid_credentials"
        );
    }
    // 第 11 次：即使密码正确，也先被限速拦截。
    let response = login_password(&router, TEST_PASSWORD, client).await;
    assert_eq!(
        response.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "10 次失败后必须 429"
    );
    assert_eq!(
        header(&response, "set-cookie"),
        None,
        "限速不得发放会话 Cookie"
    );
    assert_eq!(
        header(&response, "cache-control"),
        Some("no-store"),
        "429 也应带 Cache-Control: no-store"
    );
    assert_eq!(
        header(&response, "x-content-type-options"),
        Some("nosniff"),
        "429 也应带安全头"
    );
    let retry_after = header(&response, "retry-after")
        .expect("429 必须带 Retry-After 头")
        .parse::<u64>()
        .expect("Retry-After 必须是秒数");
    assert!(
        (1..=LOGIN_FAILURE_WINDOW_SECS).contains(&retry_after),
        "Retry-After 应在 1..={LOGIN_FAILURE_WINDOW_SECS} 秒内：{retry_after}"
    );
    let body = read_json(response).await;
    assert_eq!(body["error"]["code"], "rate_limited");
    assert!(
        body["error"]["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );
    // 继续尝试仍被限速。
    let response = login_password(&router, TEST_PASSWORD, client).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn successful_login_resets_failure_count() {
    let fixtures = Fixtures::new("rate-reset", true);
    let (router, _app) = password_router_app(&fixtures);
    let client = ip(1);

    for _ in 0..MAX_LOGIN_FAILURES - 1 {
        let response = login_password(&router, "wrong-password", client).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    // 第 10 次尝试使用正确密码：成功并清零失败计数（未触发 429）。
    let response = login_password(&router, TEST_PASSWORD, client).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "未达限速阈值的成功登录应清零失败计数"
    );
    // 再次累计 9 次失败，仍可成功（若未清零，此时早已超过 10 次失败）。
    for _ in 0..MAX_LOGIN_FAILURES - 1 {
        let response = login_password(&router, "wrong-password", client).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = login_password(&router, TEST_PASSWORD, client).await;
    assert_eq!(response.status(), StatusCode::OK, "成功登录应再次清零");
    // 清零不改变限速本身：连续 10 次失败后仍会 429。
    for _ in 0..MAX_LOGIN_FAILURES {
        let response = login_password(&router, "wrong-password", client).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    let response = login_password(&router, TEST_PASSWORD, client).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn rate_limit_is_per_peer_ip() {
    let fixtures = Fixtures::new("rate-per-ip", true);
    let (router, _app) = password_router_app(&fixtures);
    let blocked = ip(1);
    let other = ip(2);
    let clean = ip(3);

    for _ in 0..MAX_LOGIN_FAILURES {
        let response = login_password(&router, "wrong-password", blocked).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    // 被限速的 IP 即使密码正确也 429。
    let response = login_password(&router, TEST_PASSWORD, blocked).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

    // 其它对端 IP 不受影响。
    let response = login_password(&router, TEST_PASSWORD, other).await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "限速必须按对端 IP 隔离（另一 IP 不受影响）"
    );
    let response = login_password(&router, "wrong-password", clean).await;
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "未失败的其它 IP 不应被 429"
    );
}

#[test]
fn limiter_blocks_after_ten_failures_and_reports_retry_after() {
    let mut limiter = LoginLimiter::new();
    let start = UNIX_EPOCH + Duration::from_secs(1_000_000);
    let client = ip(9);
    for attempt in 1..=MAX_LOGIN_FAILURES {
        assert_eq!(
            limiter.is_limited(client, start),
            None,
            "第 {attempt} 次尝试前不应限速"
        );
        limiter
            .try_acquire(client, start)
            .expect("前 10 次尝试应受理（占用即潜在失败计数）");
    }
    let retry_after = limiter
        .try_acquire(client, start)
        .expect_err("第 11 次尝试必须被拒绝");
    assert!(
        (LOGIN_FAILURE_WINDOW_SECS - 1..=LOGIN_FAILURE_WINDOW_SECS).contains(&retry_after),
        "刚开始的固定窗口 Retry-After 应接近窗口长度：{retry_after}"
    );
    assert!(limiter.is_limited(client, start).is_some());
    // 被拒绝的尝试不得延长窗口/增加计数。
    assert_eq!(
        limiter.is_limited(
            client,
            start + Duration::from_secs(LOGIN_FAILURE_WINDOW_SECS)
        ),
        None,
        "被拒绝的尝试不得延长固定窗口"
    );
    let later = limiter
        .is_limited(client, start + Duration::from_secs(120))
        .expect("窗口内仍被限速");
    assert!(
        (1..=LOGIN_FAILURE_WINDOW_SECS - 120).contains(&later),
        "剩余重试时间应递减：{later}"
    );
    // 窗口到期后解除并重新计数。
    let after_window = start + Duration::from_secs(LOGIN_FAILURE_WINDOW_SECS);
    assert_eq!(limiter.is_limited(client, after_window), None);
    limiter
        .try_acquire(client, after_window)
        .expect("窗口到期后应开启新窗口并受理");
    assert_eq!(
        limiter.is_limited(client, after_window),
        None,
        "窗口到期后单次失败不应立即限速"
    );
}

#[test]
fn limiter_window_expiry_and_success_clear() {
    let mut limiter = LoginLimiter::new();
    let start = UNIX_EPOCH + Duration::from_secs(2_000_000);
    let client = ip(10);
    for _ in 0..MAX_LOGIN_FAILURES {
        limiter.try_acquire(client, start).expect("未达上限应受理");
    }
    assert!(limiter.is_limited(client, start).is_some());
    // 成功清零失败计数。
    limiter.record_success(client);
    assert_eq!(
        limiter.is_limited(client, start),
        None,
        "成功登录必须清零失败计数"
    );
    for _ in 0..MAX_LOGIN_FAILURES - 1 {
        limiter.try_acquire(client, start).expect("未达上限应受理");
    }
    assert_eq!(limiter.is_limited(client, start), None);
    // 不同 IP 独立计数。
    assert_eq!(limiter.is_limited(ip(11), start), None);
    limiter
        .try_acquire(ip(11), start)
        .expect("其它 IP 未达上限应受理");
    assert_eq!(
        limiter.is_limited(client, start),
        None,
        "其它 IP 的失败不应影响当前 IP"
    );
    // 当前 IP 补足第 10 次失败后触发限速。
    limiter
        .try_acquire(client, start)
        .expect("第 10 次尝试应受理");
    assert!(limiter.is_limited(client, start).is_some());
    assert_eq!(
        limiter.is_limited(
            client,
            start + Duration::from_secs(LOGIN_FAILURE_WINDOW_SECS)
        ),
        None,
        "窗口结束后应解除限速"
    );
}

#[test]
fn limiter_exposes_documented_limits() {
    assert_eq!(MAX_LOGIN_FAILURES, 10);
    assert_eq!(LOGIN_FAILURE_WINDOW_SECS, 300);
    let limiter = LoginLimiter::new();
    // 新鲜限速器对任意 IP 均不限制。
    assert_eq!(limiter.is_limited(ip(20), SystemTime::now()), None);
}

/// 真实 TCP 连接路径：限速使用 `ConnectInfo` 对端 IP（`into_make_service_with_connect_info`）。
#[test]
fn binary_rate_limit_uses_real_peer_ip_and_returns_retry_after() {
    let fixtures = Fixtures::new("rate-binary", true);
    let password_file = fixtures.root().join("password.txt");
    std::fs::write(&password_file, "binary-rate-password").expect("写密码文件");
    let mut command = password_command(&fixtures);
    command.env(PASSWORD_FILE_ENV, &password_file);
    let mut server = ChildServer::spawn_command(command);
    let addr = server.addr();

    for attempt in 1..=MAX_LOGIN_FAILURES {
        let response = raw_login(addr, "wrong-password");
        assert_eq!(
            response.status,
            401,
            "第 {attempt} 次失败应 401：{}",
            response.text()
        );
    }
    let response = raw_login(addr, "binary-rate-password");
    assert_eq!(
        response.status,
        429,
        "真实二进制第 11 次登录应 429（按真实对端 IP 计数）：{}",
        response.text()
    );
    let retry_after = response
        .header("retry-after")
        .expect("429 必须带 Retry-After")
        .parse::<u64>()
        .expect("Retry-After 必须是秒数");
    assert!(
        (1..=LOGIN_FAILURE_WINDOW_SECS).contains(&retry_after),
        "Retry-After 应在 1..={LOGIN_FAILURE_WINDOW_SECS}：{retry_after}"
    );
    assert_eq!(response.json()["error"]["code"], "rate_limited");
    assert_eq!(response.header("set-cookie"), None);

    let _ = server.stop(Duration::from_secs(20));
}

/// 并发 HTTP 登录：原子检查+占用保证同一对端 IP 最多受理 10 次失败尝试，其余立即 429。
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_failed_logins_cannot_exceed_limit() {
    let fixtures = Fixtures::new("rate-concurrent-http", true);
    let (router, _app) =
        password_router_app_with_params(&fixtures, TEST_PASSWORD, heavy_argon2_params());
    let client = ip(1);
    let requests = 20usize;
    let mut handles = Vec::new();
    for _ in 0..requests {
        let router = router.clone();
        handles.push(tokio::spawn(async move {
            login_password(&router, "wrong-password", client).await
        }));
    }
    let mut invalid = 0usize;
    let mut limited = 0usize;
    for handle in handles {
        let response = handle.await.expect("并发登录任务不得 panic");
        match response.status() {
            StatusCode::UNAUTHORIZED => {
                assert_eq!(
                    read_json(response).await["error"]["code"],
                    "invalid_credentials"
                );
                invalid += 1;
            }
            StatusCode::TOO_MANY_REQUESTS => {
                let retry_after = header(&response, "retry-after")
                    .expect("并发限速 429 必须带 Retry-After")
                    .parse::<u64>()
                    .expect("Retry-After 必须是秒数");
                assert!((1..=LOGIN_FAILURE_WINDOW_SECS).contains(&retry_after));
                assert_eq!(read_json(response).await["error"]["code"], "rate_limited");
                limited += 1;
            }
            other => panic!("并发登录出现意外状态：{other}"),
        }
    }
    assert_eq!(
        invalid, MAX_LOGIN_FAILURES as usize,
        "并发下最多受理 10 次失败尝试（旧实现检查/计数分锁会超限）：invalid={invalid}, limited={limited}"
    );
    assert_eq!(
        limited,
        requests - MAX_LOGIN_FAILURES as usize,
        "其余并发请求必须 429：invalid={invalid}, limited={limited}"
    );
}

/// 直接并发调用 `AuthService::verify_login`（同步多线程）：限速检查+占用原子，不超限。
#[test]
fn concurrent_verify_login_calls_cannot_exceed_limit() {
    let fixtures = Fixtures::new("rate-concurrent-direct", true);
    let service = Arc::new(auth_service_with_params(
        &fixtures,
        TEST_PASSWORD,
        heavy_argon2_params(),
    ));
    let client = ip(1);
    let threads = 20usize;
    let barrier = Arc::new(Barrier::new(threads));
    let mut handles = Vec::new();
    for _ in 0..threads {
        let service = Arc::clone(&service);
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            service.verify_login("wrong-password", client)
        }));
    }
    let mut invalid = 0usize;
    let mut limited = 0usize;
    for handle in handles {
        match handle.join().expect("并发登录线程不得 panic") {
            Err(LoginError::InvalidCredentials) => invalid += 1,
            Err(LoginError::RateLimited { retry_after_secs }) => {
                assert!((1..=LOGIN_FAILURE_WINDOW_SECS).contains(&retry_after_secs));
                limited += 1;
            }
            Ok(_) => panic!("错误密码不得登录成功"),
            Err(other) => panic!("意外登录错误：{other:?}"),
        }
    }
    assert_eq!(
        invalid, MAX_LOGIN_FAILURES as usize,
        "并发下最多受理 10 次失败尝试：invalid={invalid}, limited={limited}"
    );
    assert_eq!(
        limited,
        threads - MAX_LOGIN_FAILURES as usize,
        "其余并发尝试必须 429：invalid={invalid}, limited={limited}"
    );
    // 达到上限后即使密码正确也必须限速（成功清零仅在成功校验时发生）。
    assert!(matches!(
        service.verify_login(TEST_PASSWORD, client),
        Err(LoginError::RateLimited { .. })
    ));
}
