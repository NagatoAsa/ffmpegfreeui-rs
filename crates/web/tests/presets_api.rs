//! 预设 CRUD/导入导出/排序/复制/改名 API 集成测试（`/api/v1/presets*`）。
//!
//! - 列表：内置 12 + 用户 + 社区 + 用户排序；
//! - 读取：内置/用户/社区来源相互隔离，不存在 → 404 `preset_not_found`；
//! - 保存：`POST /presets/user` 走 `save_new`（绝不覆盖，重名避让）；`PUT /presets/user/{name}`
//!   走 `save_user`；请求包装显式可选 `extra_save_output_location`（默认 false）在
//!   映射到 `PresetV6` 后交给 `PresetService`，false 时清除 `output_location`（与桌面
//!   `save_with_output_location(..., false)` 等价）；不从 preset JSON 推断该标志；
//! - 路径参数 `{name}` 解码后含分隔符/`..`/前导点 → 400 `invalid_path`；body/query 名称由
//!   service 校验 → 422 `invalid_request`；
//! - 导入：原始 JSON 体 ≤1 MiB、`Content-Type: application/json`、语法/形状错误 422
//!   `invalid_preset`、超限 413 `json_too_large`、可选 `?name=`；
//! - 导出：`Content-Disposition: attachment; filename="<safe>.json"; filename*=UTF-8''<pct>`；
//! - 所有写路由自动获得会话 + CSRF/Origin 校验（本文件写请求携带合法 CSRF+Origin）。

mod support;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::preset::builtin::builtin_presets;
use ffmpegfreeui_rs_core::preset::io::PresetIo;
use ffmpegfreeui_rs_core::preset::{AutoNamingOption, PresetV6};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::{AppState, build_router};
use serde_json::{Value, json};
use support::*;
use tower::ServiceExt;

const HOST: &str = "example.test";
const ORIGIN: &str = "http://example.test";

/// 持有可观察的 `AppState` 与数据目录锁（Drop 时停后台服务/运行时再释放锁）。
struct StateApp {
    state: Arc<AppState>,
    _lock: DataDirLock,
}

impl Drop for StateApp {
    fn drop(&mut self) {
        self.state.cancel_background_services();
        let _ = self.state.shutdown_runtime();
    }
}

fn state_router(fixtures: &Fixtures) -> (Router, StateApp) {
    let bootstrap =
        AppState::bootstrap_with_media_roots(fixtures.config(), Some(vec![fixtures.media.clone()]))
            .expect("启动测试 AppState 失败");
    let state = bootstrap.state;
    let app = StateApp {
        state: Arc::clone(&state),
        _lock: bootstrap.lock,
    };
    (build_router(state), app)
}

fn encode_segment(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
                (byte as char).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hi = (bytes[index + 1] as char)
                .to_digit(16)
                .expect("百分号编码高位");
            let lo = (bytes[index + 2] as char)
                .to_digit(16)
                .expect("百分号编码低位");
            out.push(((hi << 4) | lo) as u8);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).expect("百分号解码结果应为 UTF-8")
}

fn base_preset(note: &str) -> PresetV6 {
    PresetV6 {
        preset_note: note.to_owned(),
        output_container: "mkv".to_owned(),
        auto_naming_option: AutoNamingOption::Disabled,
        ..PresetV6::default()
    }
}

fn preset_with_output(note: &str, output_location: &str, machine: &str, root: &str) -> PresetV6 {
    let mut preset = base_preset(note);
    preset.output_location = output_location.to_owned();
    preset.machine_name = machine.to_owned();
    preset.output_location_structure_root = root.to_owned();
    preset
}

fn preset_value(preset: &PresetV6) -> Value {
    serde_json::to_value(preset).expect("序列化测试预设失败")
}

fn user_preset_path(fixtures: &Fixtures, name: &str) -> PathBuf {
    fixtures
        .data
        .join("Preset_v6")
        .join("User")
        .join(format!("{name}.json"))
}

fn community_preset_path(fixtures: &Fixtures, name: &str) -> PathBuf {
    fixtures
        .data
        .join("Preset_v6")
        .join("Community")
        .join(format!("{name}.json"))
}

fn write_community_preset(fixtures: &Fixtures, name: &str, preset: &PresetV6) {
    let path = community_preset_path(fixtures, name);
    fs::create_dir_all(path.parent().expect("社区目录")).expect("创建社区目录失败");
    fs::write(&path, PresetIo::to_json_pretty(preset)).expect("写社区预设失败");
}

fn list_user_files(fixtures: &Fixtures) -> BTreeMap<String, Vec<u8>> {
    let dir = fixtures.data.join("Preset_v6").join("User");
    let mut files = BTreeMap::new();
    let Ok(entries) = fs::read_dir(&dir) else {
        return files;
    };
    for entry in entries {
        let entry = entry.expect("读取用户预设目录项失败");
        if entry.path().is_file() {
            files.insert(
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).expect("读取用户预设文件失败"),
            );
        }
    }
    files
}

async fn take_json(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = read_bytes(response).await;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "响应体不是 JSON（{error}）：{}",
                String::from_utf8_lossy(&bytes)
            )
        })
    };
    (status, value)
}

fn error_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("")
}

async fn authed_raw(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("x-csrf-token", session.csrf.clone());
    if let Some(content_type) = content_type {
        builder = builder.header("content-type", content_type);
    }
    router
        .clone()
        .oneshot(builder.body(Body::from(body)).expect("构造测试请求失败"))
        .await
        .expect("路由服务返回错误")
}

async fn authed_json(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    body: &Value,
) -> Response {
    authed_raw(
        router,
        session,
        method,
        uri,
        Some("application/json"),
        body.to_string().into_bytes(),
    )
    .await
}

async fn authed_get(router: &Router, session: &SessionCookie, uri: &str) -> Response {
    send_authed(
        router,
        session,
        Method::GET,
        uri,
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await
}

async fn create_user(
    router: &Router,
    session: &SessionCookie,
    name: &str,
    preset: &Value,
    extra_save_output_location: Option<bool>,
) -> String {
    let mut body = json!({ "name": name, "preset": preset });
    if let Some(extra) = extra_save_output_location {
        body["extra_save_output_location"] = json!(extra);
    }
    let response = authed_json(router, session, Method::POST, "/api/v1/presets/user", &body).await;
    let (status, value) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "创建用户预设应成功：{value}");
    value["name"]
        .as_str()
        .unwrap_or_else(|| panic!("创建预设响应缺少 name：{value}"))
        .to_owned()
}

async fn get_detail(
    router: &Router,
    session: &SessionCookie,
    source: &str,
    name: &str,
) -> (StatusCode, Value) {
    let uri = format!("/api/v1/presets/{source}/{}", encode_segment(name));
    take_json(authed_get(router, session, &uri).await).await
}

async fn create_user_from_preset(
    router: &Router,
    session: &SessionCookie,
    name: &str,
    preset: &PresetV6,
    extra: Option<bool>,
) -> String {
    create_user(router, session, name, &preset_value(preset), extra).await
}

#[tokio::test]
async fn list_presets_returns_builtin_user_community_and_order() {
    let fixtures = Fixtures::new("presets-list", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    write_community_preset(&fixtures, "社区甲", &base_preset("社区备注"));

    assert_eq!(
        create_user_from_preset(&router, &session, "甲", &base_preset("甲备注"), None).await,
        "甲"
    );
    assert_eq!(
        create_user_from_preset(&router, &session, "乙", &base_preset("乙备注"), None).await,
        "乙"
    );

    let response = authed_get(&router, &session, "/api/v1/presets").await;
    assert_eq!(
        header(&response, "cache-control"),
        Some("no-store"),
        "GET /presets 应带 Cache-Control: no-store"
    );
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "GET /presets 应成功：{body}");

    let builtin = body["builtin"].as_array().expect("builtin 数组");
    assert_eq!(builtin.len(), 12, "应返回 12 个内置预设：{builtin:?}");
    let builtin_names: Vec<&str> = builtin
        .iter()
        .map(|entry| entry["name"].as_str().expect("内置名称"))
        .collect();
    assert!(
        builtin_names.contains(&"RTX50 AV1"),
        "内置预设名称：{builtin_names:?}"
    );
    for entry in builtin {
        assert!(entry["name"].is_string() && entry["note"].is_string());
    }

    let user = body["user"].as_array().expect("user 数组");
    let user_map: BTreeMap<&str, &str> = user
        .iter()
        .map(|entry| {
            (
                entry["name"].as_str().expect("用户名称"),
                entry["note"].as_str().expect("用户备注"),
            )
        })
        .collect();
    assert_eq!(user_map.get("甲"), Some(&"甲备注"));
    assert_eq!(user_map.get("乙"), Some(&"乙备注"));

    let community = body["community"].as_array().expect("community 数组");
    assert!(
        community
            .iter()
            .any(|entry| entry["name"] == "社区甲" && entry["note"] == "社区备注"),
        "社区预设应包含备注：{community:?}"
    );

    assert_eq!(body["order"], json!(["甲.json", "乙.json"]));
}

#[tokio::test]
async fn get_preset_sources_and_404s() {
    let fixtures = Fixtures::new("presets-get", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    create_user_from_preset(&router, &session, "用户甲", &base_preset("用户备注"), None).await;
    write_community_preset(&fixtures, "社区甲", &base_preset("社区备注"));

    let (status, user) = get_detail(&router, &session, "user", "用户甲").await;
    assert_eq!(status, StatusCode::OK, "GET 用户预设：{user}");
    assert_eq!(user["name"], "用户甲");
    assert_eq!(user["preset"]["预设备注"], "用户备注");

    let (status, community) = get_detail(&router, &session, "community", "社区甲").await;
    assert_eq!(status, StatusCode::OK, "GET 社区预设：{community}");
    assert_eq!(community["name"], "社区甲");
    assert_eq!(community["preset"]["预设备注"], "社区备注");

    let builtin_name = "x264 最终压制 8bit 兼容";
    let expected_note = builtin_presets()
        .into_iter()
        .find(|(name, _)| *name == builtin_name)
        .map(|(_, preset)| preset.preset_note)
        .expect("内置预设应存在");
    let (status, builtin) = get_detail(&router, &session, "builtin", builtin_name).await;
    assert_eq!(status, StatusCode::OK, "GET 内置预设：{builtin}");
    assert_eq!(builtin["name"], builtin_name);
    assert_eq!(builtin["preset"]["预设备注"], expected_note);

    // 不存在 → 404 preset_not_found；来源相互隔离。
    for (source, name) in [
        ("user", "不存在"),
        ("community", "不存在"),
        ("builtin", "不存在"),
        ("user", "社区甲"),
        ("community", "用户甲"),
    ] {
        let (status, body) = get_detail(&router, &session, source, name).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{source}/{name} 应 404：{body}"
        );
        assert_eq!(
            error_code(&body),
            "preset_not_found",
            "{source}/{name}：{body}"
        );
    }

    // 内置只读：不存在写路由（PUT/DELETE 只操作 user 目录）；对内置名 PUT/DELETE 仍表现为
    // 用户目录语义（不会改写内置）。这里验证 GET 内置后原始内置预设未被改动。
    let (_, again) = get_detail(&router, &session, "builtin", builtin_name).await;
    assert_eq!(again, builtin);
}

#[tokio::test]
async fn save_new_does_not_overwrite_existing() {
    let fixtures = Fixtures::new("presets-save-new", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let first =
        create_user_from_preset(&router, &session, "同名", &base_preset("第一版"), None).await;
    assert_eq!(first, "同名");
    let first_bytes = fs::read(user_preset_path(&fixtures, "同名")).expect("读取第一版文件");

    let second =
        create_user_from_preset(&router, &session, "同名", &base_preset("第二版"), None).await;
    assert_eq!(second, "同名-2", "重名应自动避让，绝不覆盖");

    let (_, detail_first) = get_detail(&router, &session, "user", "同名").await;
    assert_eq!(detail_first["preset"]["预设备注"], "第一版");
    assert_eq!(
        fs::read(user_preset_path(&fixtures, "同名")).expect("读取第一版文件"),
        first_bytes,
        "既有预设文件不得被改写"
    );
    let (_, detail_second) = get_detail(&router, &session, "user", "同名-2").await;
    assert_eq!(detail_second["preset"]["预设备注"], "第二版");

    // 空名由 service/core 生成时间戳名，同样不覆盖。
    let auto = create_user_from_preset(&router, &session, "", &base_preset("自动"), None).await;
    assert!(auto.starts_with("预设-"), "空名应生成时间戳名：{auto}");
    assert_ne!(auto, "同名");
    assert_ne!(auto, "同名-2");

    let (status, list) = take_json(authed_get(&router, &session, "/api/v1/presets").await).await;
    assert_eq!(status, StatusCode::OK);
    let names: Vec<&str> = list["user"]
        .as_array()
        .expect("user 数组")
        .iter()
        .map(|entry| entry["name"].as_str().expect("name"))
        .collect();
    for expected in ["同名", "同名-2", auto.as_str()] {
        assert!(
            names.contains(&expected),
            "列表应包含 {expected}：{names:?}"
        );
    }
}

#[tokio::test]
async fn save_user_preserves_output_location_per_extra_flag() {
    let fixtures = Fixtures::new("presets-extra", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let out = fixtures.media.join("out");
    let src = fixtures.media.join("src");
    let out_text = out.to_string_lossy().into_owned();
    let src_text = src.to_string_lossy().into_owned();
    let keep_preset = preset_with_output("保留输出", &out_text, "HOST-A", &src_text);
    let keep_value = preset_value(&keep_preset);

    // POST /presets/user extra=true：输出位置/机器名/起始点全部保留。
    let name = create_user(&router, &session, "保留", &keep_value, Some(true)).await;
    assert_eq!(name, "保留");
    let (_, detail) = get_detail(&router, &session, "user", "保留").await;
    assert_eq!(detail["preset"]["输出位置"], out_text);
    assert_eq!(detail["preset"]["计算机名称"], "HOST-A");
    assert_eq!(
        detail["preset"]["输出位置_保留子文件夹结构起始点"],
        src_text
    );

    // POST /presets/user extra=false（显式）：与桌面 save_new(..., false) 等价——清空输出位置。
    let name = create_user(&router, &session, "清除", &keep_value, Some(false)).await;
    assert_eq!(name, "清除");
    let (_, detail) = get_detail(&router, &session, "user", "清除").await;
    assert_eq!(detail["preset"]["输出位置"], "");
    assert_eq!(detail["preset"]["计算机名称"], "");
    assert_eq!(detail["preset"]["输出位置_保留子文件夹结构起始点"], "");

    // 默认 false（省略包装字段）：即使 preset JSON 里塞入 `额外保存输出位置: true` 也不得推断。
    let mut injected = keep_value.clone();
    injected
        .as_object_mut()
        .expect("preset 对象")
        .insert("额外保存输出位置".to_owned(), json!(true));
    let name = create_user(&router, &session, "不推断", &injected, None).await;
    assert_eq!(name, "不推断");
    let (_, detail) = get_detail(&router, &session, "user", "不推断").await;
    assert_eq!(
        detail["preset"]["输出位置"], "",
        "不得从 preset JSON 推断 extra_save_output_location"
    );
    assert_eq!(detail["preset"]["计算机名称"], "");
    assert_eq!(detail["preset"]["输出位置_保留子文件夹结构起始点"], "");

    // PUT /presets/user/{name} extra=true：覆盖保存保留。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/presets/user/保留",
        &json!({ "preset": keep_value, "extra_save_output_location": true }),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "PUT extra=true：{body}");
    assert_eq!(body["name"], "保留");
    let (_, detail) = get_detail(&router, &session, "user", "保留").await;
    assert_eq!(detail["preset"]["输出位置"], out_text);
    assert_eq!(detail["preset"]["计算机名称"], "HOST-A");
    assert_eq!(
        detail["preset"]["输出位置_保留子文件夹结构起始点"],
        src_text
    );

    // PUT extra=true 时显式包装字段优先于 preset JSON 内同名未知键（JSON 键值 false 被忽略）。
    let mut injected_false = keep_value.clone();
    injected_false
        .as_object_mut()
        .expect("preset 对象")
        .insert("额外保存输出位置".to_owned(), json!(false));
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/presets/user/保留",
        &json!({ "preset": injected_false, "extra_save_output_location": true }),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "PUT extra=true + 注入 false：{body}"
    );
    let (_, detail) = get_detail(&router, &session, "user", "保留").await;
    assert_eq!(detail["preset"]["输出位置"], out_text);

    // PUT extra=false：覆盖保存清空（桌面 save_with_output_location(..., false) 等价）。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/presets/user/保留",
        &json!({ "preset": keep_value, "extra_save_output_location": false }),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "PUT extra=false：{body}");
    let (_, detail) = get_detail(&router, &session, "user", "保留").await;
    assert_eq!(detail["preset"]["输出位置"], "");
    assert_eq!(detail["preset"]["计算机名称"], "");
    assert_eq!(detail["preset"]["输出位置_保留子文件夹结构起始点"], "");

    // PUT 省略包装字段（默认 false）同样清空，不从 JSON 推断。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/presets/user/保留",
        &json!({ "preset": injected }),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "PUT 默认 false：{body}");
    let (_, detail) = get_detail(&router, &session, "user", "保留").await;
    assert_eq!(detail["preset"]["输出位置"], "");
    assert_eq!(detail["preset"]["计算机名称"], "");
    assert_eq!(detail["preset"]["输出位置_保留子文件夹结构起始点"], "");
}

#[tokio::test]
async fn rename_delete_copy_and_order_work() {
    let fixtures = Fixtures::new("presets-crud", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    create_user_from_preset(&router, &session, "甲", &base_preset("甲备注"), None).await;
    create_user_from_preset(&router, &session, "乙", &base_preset("乙备注"), None).await;
    write_community_preset(&fixtures, "社区丙", &base_preset("社区备注"));

    // 复制用户预设：缺省名自动避让；显式名。
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/user/%E7%94%B2/copy",
        &json!({}),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "复制用户预设：{body}");
    assert_eq!(body["name"], "甲-2");
    let (_, detail) = get_detail(&router, &session, "user", "甲-2").await;
    assert_eq!(detail["preset"]["预设备注"], "甲备注");

    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/user/%E7%94%B2/copy",
        &json!({ "name": "副本" }),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "复制到指定名：{body}");
    assert_eq!(body["name"], "副本");

    // 复制社区预设到用户目录（社区只读，不改写社区文件）。
    let community_before =
        fs::read(community_preset_path(&fixtures, "社区丙")).expect("读社区文件");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/user/%E7%A4%BE%E5%8C%BA%E4%B8%99/copy",
        &json!({ "name": "社区副本" }),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "复制社区预设：{body}");
    assert_eq!(body["name"], "社区副本");
    let (_, detail) = get_detail(&router, &session, "user", "社区副本").await;
    assert_eq!(detail["preset"]["预设备注"], "社区备注");
    assert_eq!(
        fs::read(community_preset_path(&fixtures, "社区丙")).expect("读社区文件"),
        community_before,
        "复制不得改写社区预设"
    );

    // 复制/改名非法名称由 service 拒绝 → 422 invalid_request。
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/user/%E7%94%B2/copy",
        &json!({ "name": "bad/name" }),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "非法复制名：{body}"
    );
    assert_eq!(error_code(&body), "invalid_request");

    // 排序：写入 .preset-order.txt，GET /presets 的 order 反映。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/presets/order",
        &json!({ "names": ["乙.json", "甲.json"] }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(
        read_bytes(response).await.is_empty(),
        "排序成功应返回空 204 体"
    );
    let (_, list) = take_json(authed_get(&router, &session, "/api/v1/presets").await).await;
    assert_eq!(list["order"], json!(["乙.json", "甲.json"]));

    // 排序非法名称：422 且零写入（顺序不变）。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/presets/order",
        &json!({ "names": ["bad/name"] }),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "非法排序名：{body}"
    );
    assert_eq!(error_code(&body), "invalid_request");
    let (_, list) = take_json(authed_get(&router, &session, "/api/v1/presets").await).await;
    assert_eq!(
        list["order"],
        json!(["乙.json", "甲.json"]),
        "非法排序不得改写顺序"
    );

    // 改名：旧名消失、新名可读、order 中的旧名替换为新名。
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/user/%E7%94%B2/rename",
        &json!({ "new_name": "丙" }),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "改名：{body}");
    assert_eq!(body["name"], "丙");
    let (status, _) = get_detail(&router, &session, "user", "甲").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "改名后旧名应不存在");
    let (status, detail) = get_detail(&router, &session, "user", "丙").await;
    assert_eq!(status, StatusCode::OK, "改名后新名可读：{detail}");
    assert_eq!(detail["preset"]["预设备注"], "甲备注");
    let (_, list) = take_json(authed_get(&router, &session, "/api/v1/presets").await).await;
    assert!(
        list["order"]
            .as_array()
            .expect("order")
            .contains(&json!("丙.json")),
        "改名后排序应更新为新名：{}",
        list["order"]
    );
    assert!(
        !list["order"]
            .as_array()
            .expect("order")
            .contains(&json!("甲.json")),
        "改名后排序不应保留旧名：{}",
        list["order"]
    );

    // 改名非法/不存在。
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/user/%E4%B8%99/rename",
        &json!({ "new_name": "bad/name" }),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "非法新名：{body}");
    assert_eq!(error_code(&body), "invalid_request");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/user/not-found/rename",
        &json!({ "new_name": "next" }),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "改不存在预设：{body}");
    assert_eq!(error_code(&body), "preset_not_found");

    // 删除：204 空体；再次删除 404；社区预设经 user 路径删除 → 404（社区只读）。
    let response = authed_raw(
        &router,
        &session,
        Method::DELETE,
        "/api/v1/presets/user/%E4%B9%99",
        None,
        Vec::new(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert!(
        read_bytes(response).await.is_empty(),
        "删除成功应返回空 204 体"
    );
    let (status, _) = get_detail(&router, &session, "user", "乙").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let response = authed_raw(
        &router,
        &session,
        Method::DELETE,
        "/api/v1/presets/user/%E4%B9%99",
        None,
        Vec::new(),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "删除不存在预设：{body}");
    assert_eq!(error_code(&body), "preset_not_found");

    let response = authed_raw(
        &router,
        &session,
        Method::DELETE,
        "/api/v1/presets/user/%E7%A4%BE%E5%8C%BA%E4%B8%99",
        None,
        Vec::new(),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "删除社区预设：{body}");
    assert_eq!(error_code(&body), "preset_not_found");
    let (status, _) = get_detail(&router, &session, "community", "社区丙").await;
    assert_eq!(status, StatusCode::OK, "社区预设应保持只读可读");
}

#[tokio::test]
async fn export_sets_attachment_and_import_roundtrips() {
    let fixtures = Fixtures::new("presets-export-import", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let out = fixtures.media.join("out");
    let out_text = out.to_string_lossy().into_owned();
    let export_name = "导出测试甲";
    let preset = preset_with_output("导入导出测试", &out_text, "HOST-EXPORT", "/media/src");
    create_user_from_preset(&router, &session, export_name, &preset, Some(true)).await;
    let original_file = user_preset_path(&fixtures, export_name);
    let original_bytes = fs::read(&original_file).expect("读取导出源文件");

    let export_uri = format!(
        "/api/v1/presets/user/{}/export",
        encode_segment(export_name)
    );
    let response = authed_get(&router, &session, &export_uri).await;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = header(&response, "content-type").unwrap_or("");
    assert!(
        content_type.starts_with("application/json"),
        "导出 Content-Type：{content_type}"
    );
    let disposition = header(&response, "content-disposition")
        .expect("导出应带 Content-Disposition")
        .to_owned();
    let (prefix, encoded) = disposition
        .split_once("; filename*=UTF-8''")
        .unwrap_or_else(|| panic!("Content-Disposition 形状错误：{disposition}"));
    let safe = prefix
        .strip_prefix("attachment; filename=\"")
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or_else(|| panic!("Content-Disposition 形状错误：{disposition}"));
    assert!(
        safe.ends_with(".json"),
        "safe 文件名应以 .json 结尾：{safe}"
    );
    assert!(safe.is_ascii(), "safe 文件名必须为 ASCII：{safe}");
    assert!(
        !safe.contains('"') && !safe.contains('\\') && !safe.contains('/'),
        "safe 文件名不得含引号/分隔符：{safe}"
    );
    assert_eq!(
        percent_decode(encoded),
        format!("{export_name}.json"),
        "filename* 应解码为 UTF-8 预设名"
    );
    let exported_bytes = read_bytes(response).await;
    assert_eq!(
        exported_bytes, original_bytes,
        "导出应为用户预设原始 JSON 字节"
    );
    assert!(
        String::from_utf8(exported_bytes.clone()).is_ok(),
        "导出 JSON 应为 UTF-8"
    );

    // 导入（无 ?name=）：名称由 core new_preset_name 生成并避让，不覆盖。
    let response = authed_raw(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/import",
        Some("application/json"),
        exported_bytes.clone(),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "导入应成功：{body}");
    let generated = body["name"]
        .as_str()
        .unwrap_or_else(|| panic!("导入响应缺少 name：{body}"))
        .to_owned();
    assert!(generated.starts_with("预设-"), "缺省导入名：{generated}");
    let (_, detail) = get_detail(&router, &session, "user", &generated).await;
    assert_eq!(detail["preset"]["预设备注"], "导入导出测试");
    assert_eq!(
        detail["preset"]["输出位置"], out_text,
        "导入应保留 output_location"
    );
    assert_eq!(detail["preset"]["计算机名称"], "HOST-EXPORT");

    // 导入（?name=已有名称）：经 save_new 避让为 -2，不覆盖已有文件。
    let import_uri = format!(
        "/api/v1/presets/import?name={}",
        encode_segment(export_name)
    );
    let response = authed_raw(
        &router,
        &session,
        Method::POST,
        &import_uri,
        Some("application/json"),
        exported_bytes.clone(),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "指定名称导入：{body}");
    assert_eq!(body["name"], format!("{export_name}-2"));
    assert_eq!(
        fs::read(user_preset_path(&fixtures, export_name)).expect("读取原文件"),
        original_bytes,
        "导入不得覆盖已有预设"
    );

    // 导入（?name=新名称）：使用指定名称。
    let import_uri = format!("/api/v1/presets/import?name={}", encode_segment("再导入"));
    let response = authed_raw(
        &router,
        &session,
        Method::POST,
        &import_uri,
        Some("application/json; charset=utf-8"),
        exported_bytes.clone(),
    )
    .await;
    let (status, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "指定新名导入：{body}");
    assert_eq!(body["name"], "再导入");
    let (_, detail) = get_detail(&router, &session, "user", "再导入").await;
    assert_eq!(detail["preset"]["预设备注"], "导入导出测试");
    assert_eq!(detail["preset"]["输出位置"], out_text);

    // 再导出往返：再次导入导出内容命名成功且内容一致。
    let reexport_uri = format!("/api/v1/presets/user/{}/export", encode_segment("再导入"));
    let response = authed_get(&router, &session, &reexport_uri).await;
    assert_eq!(response.status(), StatusCode::OK);
    let reexported_bytes = read_bytes(response).await;
    let same = serde_json::from_slice::<Value>(&reexported_bytes).expect("再导出 JSON");
    let original = serde_json::from_slice::<Value>(&original_bytes).expect("原始 JSON");
    assert_eq!(same, original, "导入再导出内容应与原始预设语义一致");
}

#[tokio::test]
async fn import_rejects_over_1mib_with_413() {
    let fixtures = Fixtures::new("presets-import-limit", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let before = list_user_files(&fixtures);
    for size in [1024 * 1024 + 1, 1536 * 1024] {
        // 默认 JSON 体限为 2 MiB；导入路由单独收紧到 1 MiB，1.5 MiB 也必须被拒。
        let mut body = String::with_capacity(size);
        body.push_str("{\"预设备注\":\"");
        body.push_str(&"a".repeat(size.saturating_sub(12)));
        body.push_str("\"}");
        assert!(body.len() > 1024 * 1024, "夹具应超过 1 MiB");
        let response = authed_raw(
            &router,
            &session,
            Method::POST,
            "/api/v1/presets/import",
            Some("application/json"),
            body.into_bytes(),
        )
        .await;
        let (status, error) = take_json(response).await;
        assert_eq!(
            status,
            StatusCode::PAYLOAD_TOO_LARGE,
            "超过 1 MiB 应 413：{error}"
        );
        assert_eq!(error_code(&error), "json_too_large");
    }

    assert_eq!(
        list_user_files(&fixtures),
        before,
        "超限导入不得写入任何预设文件"
    );
    let (_, list) = take_json(authed_get(&router, &session, "/api/v1/presets").await).await;
    assert!(list["user"].as_array().expect("user").is_empty());
}

#[tokio::test]
async fn import_invalid_json_422_invalid_preset() {
    let fixtures = Fixtures::new("presets-import-invalid", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let before = list_user_files(&fixtures);
    for body in [
        "{这不是合法 JSON".as_bytes().to_vec(),
        b"[]".to_vec(),
        r#"{"输出容器":{"x":1}}"#.as_bytes().to_vec(),
        Vec::new(),
    ] {
        let response = authed_raw(
            &router,
            &session,
            Method::POST,
            "/api/v1/presets/import",
            Some("application/json"),
            body,
        )
        .await;
        let (status, error) = take_json(response).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "非法/无效预设立即 422：{error}"
        );
        assert_eq!(error_code(&error), "invalid_preset", "{error}");
    }

    // 缺少/不支持的 Content-Type → 415。
    let response = authed_raw(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/import",
        Some("text/plain"),
        b"{}".to_vec(),
    )
    .await;
    let (status, error) = take_json(response).await;
    assert_eq!(
        status,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "错误 Content-Type：{error}"
    );
    assert_eq!(error_code(&error), "unsupported_media_type");

    assert_eq!(list_user_files(&fixtures), before, "失败导入不得写入预设");
}

#[tokio::test]
async fn preset_name_with_separator_is_rejected_400() {
    let fixtures = Fixtures::new("presets-name", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    create_user_from_preset(&router, &session, "正常", &base_preset("正常备注"), None).await;
    let user_dir_before = list_user_files(&fixtures);
    let body = json!({ "preset": preset_value(&base_preset("写入")) });

    // 路径参数（百分号解码后）含分隔符/`..` → 400 invalid_path。
    for (method, uri, payload) in [
        (Method::GET, "/api/v1/presets/user/a%2Fb", None),
        (Method::GET, "/api/v1/presets/user/%2e%2e", None),
        (Method::GET, "/api/v1/presets/user/a%5Cb", None),
        (Method::GET, "/api/v1/presets/community/a%2Fb", None),
        (Method::GET, "/api/v1/presets/builtin/%2e%2e", None),
        (Method::PUT, "/api/v1/presets/user/a%2Fb", Some(&body)),
        (Method::DELETE, "/api/v1/presets/user/a%2Fb", None),
        (
            Method::POST,
            "/api/v1/presets/user/a%2Fb/rename",
            Some(&json!({ "new_name": "x" })),
        ),
        (
            Method::POST,
            "/api/v1/presets/user/a%2Fb/copy",
            Some(&json!({})),
        ),
        (Method::GET, "/api/v1/presets/user/a%2Fb/export", None),
    ] {
        let response = match (method, payload) {
            (Method::GET, _) => authed_get(&router, &session, uri).await,
            (method, Some(payload)) => authed_json(&router, &session, method, uri, payload).await,
            (method, None) => authed_raw(&router, &session, method, uri, None, Vec::new()).await,
        };
        let (status, error) = take_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} 应 400：{error}");
        assert_eq!(error_code(&error), "invalid_path", "{uri}：{error}");
    }

    // body/query 中的非法名称由 service 校验 → 422 invalid_request。
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/user",
        &json!({ "name": "a/b", "preset": preset_value(&base_preset("非法")) }),
    )
    .await;
    let (status, error) = take_json(response).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "POST 非法名：{error}"
    );
    assert_eq!(error_code(&error), "invalid_request");

    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/user/%E6%AD%A3%E5%B8%B8/rename",
        &json!({ "new_name": "a/b" }),
    )
    .await;
    let (status, error) = take_json(response).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "rename 非法名：{error}"
    );
    assert_eq!(error_code(&error), "invalid_request");

    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/user/%E6%AD%A3%E5%B8%B8/copy",
        &json!({ "name": "a/b" }),
    )
    .await;
    let (status, error) = take_json(response).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "copy 非法名：{error}"
    );
    assert_eq!(error_code(&error), "invalid_request");

    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/presets/order",
        &json!({ "names": ["a/b"] }),
    )
    .await;
    let (status, error) = take_json(response).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "order 非法名：{error}"
    );
    assert_eq!(error_code(&error), "invalid_request");

    let import_uri = format!("/api/v1/presets/import?name={}", encode_segment("a/b"));
    let response = authed_raw(
        &router,
        &session,
        Method::POST,
        &import_uri,
        Some("application/json"),
        serde_json::to_vec(&preset_value(&base_preset("导入"))).expect("序列化"),
    )
    .await;
    let (status, error) = take_json(response).await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "import 非法名：{error}"
    );
    assert_eq!(error_code(&error), "invalid_request");

    assert_eq!(
        list_user_files(&fixtures),
        user_dir_before,
        "非法名称不得创建/改写用户预设文件"
    );
}

#[tokio::test]
async fn presets_and_enqueue_require_auth_and_csrf() {
    let fixtures = Fixtures::new("presets-auth", true);
    let (router, _app) = state_router(&fixtures);

    // 未认证：预设/预览/入队 API 全部 401。
    for (method, uri, body) in [
        (Method::GET, "/api/v1/presets", Vec::new()),
        (Method::GET, "/api/v1/presets/schema", Vec::new()),
        (
            Method::POST,
            "/api/v1/presets/preview",
            br#"{"preset":{}}"#.to_vec(),
        ),
        (Method::POST, "/api/v1/presets/import", b"{}".to_vec()),
        (
            Method::POST,
            "/api/v1/presets/user",
            br#"{"name":"x","preset":{}}"#.to_vec(),
        ),
        (
            Method::POST,
            "/api/v1/queue/files",
            br#"{"preset":"x","inputs":["/media/a.mp4"]}"#.to_vec(),
        ),
    ] {
        let mut builder = Request::builder().method(method).uri(uri);
        if !body.is_empty() {
            builder = builder.header("content-type", "application/json");
        }
        let response = router
            .clone()
            .oneshot(builder.body(Body::from(body)).expect("构造请求"))
            .await
            .expect("路由服务返回错误");
        let (status, error) = take_json(response).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{uri} 未认证应 401：{error}"
        );
        assert_eq!(error_code(&error), "unauthenticated");
    }

    let session = login_anonymous(&router).await;

    // 已认证但缺 CSRF：写路由 403 csrf_failed（先于 handler，零写入）。
    let requests = [
        (
            Method::POST,
            "/api/v1/presets/user",
            json!({ "name": "csrf", "preset": preset_value(&base_preset("csrf")) })
                .to_string()
                .into_bytes(),
        ),
        (Method::POST, "/api/v1/presets/import", b"{}".to_vec()),
        (
            Method::POST,
            "/api/v1/presets/preview",
            json!({ "preset": preset_value(&base_preset("csrf")) })
                .to_string()
                .into_bytes(),
        ),
        (
            Method::PUT,
            "/api/v1/presets/order",
            br#"{"names":[]}"#.to_vec(),
        ),
        (
            Method::POST,
            "/api/v1/queue/files",
            br#"{"preset":"x","inputs":["/media/a.mp4"]}"#.to_vec(),
        ),
        (
            Method::DELETE,
            "/api/v1/presets/user/%E6%AD%A3%E5%B8%B8",
            Vec::new(),
        ),
    ];
    for (method, uri, body) in requests {
        let response = send_authed(
            &router,
            &session,
            method,
            uri,
            HOST,
            Some(ORIGIN),
            None,
            Body::from(body),
        )
        .await;
        let (status, error) = take_json(response).await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{uri} 缺 CSRF 应 403：{error}"
        );
        assert_eq!(error_code(&error), "csrf_failed");
    }
    assert!(
        list_user_files(&fixtures).is_empty(),
        "缺 CSRF 的写请求不得创建预设"
    );

    // GET 不需要 CSRF；已认证可访问。
    let response = authed_get(&router, &session, "/api/v1/presets").await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = authed_get(&router, &session, "/api/v1/presets/user/not-found").await;
    let (status, error) = take_json(response).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(error_code(&error), "preset_not_found");
}
