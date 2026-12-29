//! 接口契约测试：错误信封/错误码/SSE 事件/preset-schema/映射/白名单/工具默认值/金样。
//!
//! 金样与断言直接对应；这些测试是契约审查与前端 fixtures 的基线。

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use serde_json::{Value, json};

use ffmpegfreeui_rs_core::ffmpeg::{ALL_FFMPEG_FEATURES, FfmpegFeature};
use ffmpegfreeui_rs_core::preset::PRESET_FIELD_KEYS;
use ffmpegfreeui_rs_core::queue::log::{LogCategory, LogEntry, format_wall_time_hms};
use ffmpegfreeui_rs_core::queue::progress::Progress;
use ffmpegfreeui_rs_core::queue::{StepState, TaskFailureSummary, TaskId, TaskState, TaskSummary};
use ffmpegfreeui_rs_service::api::*;

// ---------------------------------------------------------------------------
// 共享夹具
// ---------------------------------------------------------------------------

fn sample_progress() -> Progress {
    Progress {
        percent: 0.425,
        speed: 1.5,
        bitrate: 2500.0,
        size_kb: 1024,
        ..Progress::default()
    }
}

fn sample_summary(state: TaskState, step_state: StepState) -> TaskSummary {
    TaskSummary {
        id: TaskId::from_string("task-1"),
        name: "示例任务".to_owned(),
        input: PathBuf::from("/media/input.mp4"),
        output: PathBuf::from("/media/output.mp4"),
        output_auto_named: true,
        feature: FfmpegFeature::PrimaryEncode,
        state,
        progress: sample_progress(),
        current_step: 0,
        step_count: 1,
        step_display: "编码".to_owned(),
        step_state,
        allow_auto_start: true,
        manual_stop: false,
        disconnected: false,
        input_size: 2_097_152,
        elapsed: Duration::from_millis(12_500),
        executing: true,
        pid: Some(1234),
        revision: 3,
        step_commands: vec!["ffmpeg -i <输入文件> <输出文件>".to_owned()],
        preset: None,
        failure: None,
        command_line_args: None,
    }
}

// ---------------------------------------------------------------------------
// 错误信封与错误码
// ---------------------------------------------------------------------------

#[test]
fn error_envelope_serializes_code_and_message() {
    let error = ApiError::new(ErrorCode::InvalidRequest, "请求参数无效")
        .with_details(json!({"field": "queue.concurrency", "reason": "range"}));
    assert_eq!(error.http_status(), 422);
    assert!(error.to_string().contains("invalid_request"));
    assert!(error.to_string().contains("请求参数无效"));

    let envelope = ErrorResponse::from(error);
    let value = serde_json::to_value(&envelope).expect("序列化错误信封");
    assert_eq!(
        value,
        json!({
            "error": {
                "code": "invalid_request",
                "message": "请求参数无效",
                "details": {"field": "queue.concurrency", "reason": "range"},
            }
        })
    );

    // 无 details 时不得出现 details 键。
    let plain = serde_json::to_value(ErrorResponse::from(ApiError::new(
        ErrorCode::NotFound,
        "资源不存在",
    )))
    .expect("序列化错误信封");
    assert_eq!(
        plain,
        json!({"error": {"code": "not_found", "message": "资源不存在"}})
    );
    assert!(plain["error"].get("details").is_none());

    // 反序列化回同一信封。
    let roundtrip: ErrorResponse = serde_json::from_value(value).expect("反序列化错误信封");
    assert_eq!(roundtrip.error.code, ErrorCode::InvalidRequest);
    assert_eq!(roundtrip.error.message, "请求参数无效");
    assert_eq!(
        roundtrip.error.details,
        Some(json!({"field": "queue.concurrency", "reason": "range"}))
    );

    // 默认消息为简体中文且非空；错误码 Display 为稳定字符串。
    for code in ErrorCode::ALL {
        let message = code.default_message();
        assert!(!message.trim().is_empty(), "{code:?} 缺少默认消息");
        assert!(
            message
                .chars()
                .any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)),
            "{code:?} 的默认消息应为简体中文：{message}"
        );
        assert_eq!(code.to_string(), code.as_str());
    }
}

#[test]
fn all_error_codes_have_unique_stable_codes_and_status() {
    // 冻结表：顺序、稳定码字符串、HTTP 状态。
    let expected: [(&str, u16); 27] = [
        ("bad_request", 400),
        ("invalid_json", 400),
        ("invalid_path", 400),
        ("path_outside_root", 400),
        ("output_out_of_root", 400),
        ("unauthenticated", 401),
        ("invalid_credentials", 401),
        ("csrf_failed", 403),
        ("origin_not_allowed", 403),
        ("not_found", 404),
        ("preset_not_found", 404),
        ("task_not_found", 404),
        ("run_not_found", 404),
        ("method_not_allowed", 405),
        ("conflict", 409),
        ("preset_exists", 409),
        ("settings_revision_conflict", 409),
        ("json_too_large", 413),
        ("unsupported_media_type", 415),
        ("invalid_preset", 422),
        ("invalid_request", 422),
        ("settings_field_not_writable", 422),
        ("invalid_settings_value", 422),
        ("precondition_required", 428),
        ("rate_limited", 429),
        ("internal", 500),
        ("service_unavailable", 503),
    ];

    assert_eq!(ErrorCode::ALL.len(), expected.len());
    let mut seen = BTreeSet::new();
    for (code, (expected_code, expected_status)) in ErrorCode::ALL.iter().zip(expected) {
        assert_eq!(code.as_str(), expected_code, "错误码字符串漂移");
        assert_eq!(
            code.http_status(),
            expected_status,
            "{expected_code} 状态映射漂移"
        );
        assert!(seen.insert(expected_code), "错误码重复：{expected_code}");

        // serde 表示必须与 as_str 一致（信封里写出的 code 即稳定码）。
        let serialized = serde_json::to_value(code).expect("序列化错误码");
        assert_eq!(serialized, Value::String(expected_code.to_owned()));
        let deserialized: ErrorCode = serde_json::from_value(serialized).expect("反序列化错误码");
        assert_eq!(deserialized, *code);
    }
}

// ---------------------------------------------------------------------------
// SSE 事件名与 data 形状
// ---------------------------------------------------------------------------

#[test]
fn sse_event_names_exact_order_and_unique() {
    assert_eq!(
        SSE_EVENT_NAMES,
        [
            "snapshot",
            "task",
            "progress",
            "log",
            "task_failed",
            "notice",
            "error",
            "batch",
            "resync"
        ]
    );
    let unique: BTreeSet<&str> = SSE_EVENT_NAMES.into_iter().collect();
    assert_eq!(unique.len(), SSE_EVENT_NAMES.len(), "SSE 事件名必须唯一");
}

#[test]
fn event_payload_shapes_match_frozen_contract() {
    // progress：作为事件 data 时带 id/state；嵌套在 TaskDto 中时省略二者。
    let progress = sample_progress();
    let event = task_progress_event_dto("t1", TaskState::Running, &progress, 1234);
    let value = serde_json::to_value(&event).expect("序列化 progress 事件");
    assert_eq!(value["id"], "t1");
    assert_eq!(value["state"], "running");
    assert_eq!(value["percent"], 42.5);
    assert_eq!(value["speed"], 1.5);
    assert_eq!(value["bitrate"], 2500.0);
    assert_eq!(value["size_bytes"], 1_048_576);
    assert_eq!(value["elapsed_ms"], 1234);
    let mut keys: Vec<&str> = value
        .as_object()
        .expect("对象")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "bitrate",
            "elapsed_ms",
            "id",
            "percent",
            "size_bytes",
            "speed",
            "state"
        ]
    );

    let nested = serde_json::to_value(TaskProgressDto {
        id: None,
        state: None,
        ..event
    })
    .expect("序列化嵌套进度");
    assert!(nested.get("id").is_none());
    assert!(nested.get("state").is_none());
    assert_eq!(nested["percent"], 42.5);

    // notice：level ∈ info/warning/error；key 可选。
    let notice = serde_json::to_value(NoticeEventDto {
        level: NoticeLevel::Warning,
        text: "示例通知".to_owned(),
        key: None,
    })
    .expect("序列化 notice");
    assert_eq!(notice, json!({"level": "warning", "text": "示例通知"}));
    assert_eq!(
        serde_json::to_value(NoticeLevel::Info).unwrap(),
        json!("info")
    );
    assert_eq!(
        serde_json::to_value(NoticeLevel::Error).unwrap(),
        json!("error")
    );

    // error：{title, text}。
    let error = serde_json::to_value(ErrorEventDto {
        title: "错误".to_owned(),
        text: "详情".to_owned(),
    })
    .expect("序列化 error");
    assert_eq!(error, json!({"title": "错误", "text": "详情"}));

    // batch：{request_id, added, failures:[{input, message}]}。
    let batch = serde_json::to_value(BatchEventDto {
        request_id: 7,
        added: 2,
        failures: vec![BatchFailureDto {
            input: "/media/bad.mp4".to_owned(),
            message: "输入不在媒体根内".to_owned(),
        }],
    })
    .expect("序列化 batch");
    assert_eq!(
        batch,
        json!({
            "request_id": 7,
            "added": 2,
            "failures": [{"input": "/media/bad.mp4", "message": "输入不在媒体根内"}],
        })
    );

    // resync：{reason:"gap"|"server_restart"}。
    assert_eq!(
        serde_json::to_value(ResyncEventDto {
            reason: ResyncReason::Gap
        })
        .unwrap(),
        json!({"reason": "gap"})
    );
    assert_eq!(
        serde_json::to_value(ResyncEventDto {
            reason: ResyncReason::ServerRestart
        })
        .unwrap(),
        json!({"reason": "server_restart"})
    );

    // log：{task_id, entries, next_seq}。
    let log = serde_json::to_value(LogEventDto {
        task_id: "t1".to_owned(),
        entries: vec![LogEntryDto {
            seq: 3,
            time: "12:00:00".to_owned(),
            category: "output".to_owned(),
            text: "frame= 10".to_owned(),
        }],
        next_seq: 4,
    })
    .expect("序列化 log 事件");
    assert_eq!(
        log,
        json!({
            "task_id": "t1",
            "entries": [{"seq": 3, "time": "12:00:00", "category": "output", "text": "frame= 10"}],
            "next_seq": 4,
        })
    );

    // task_failed：{id, name, title, exit_code?, key_log?, suggestions, suppress_key?}。
    let failed = serde_json::to_value(TaskFailedDto {
        id: "t1".to_owned(),
        name: "示例任务".to_owned(),
        title: "编码失败（退出码 1）".to_owned(),
        exit_code: Some(1),
        key_log: Some("Invalid data found".to_owned()),
        suggestions: vec!["检查输入文件".to_owned()],
        suppress_key: Some("notice.queue.task_failed".to_owned()),
    })
    .expect("序列化 task_failed");
    assert_eq!(failed["exit_code"], 1);
    assert_eq!(failed["key_log"], "Invalid data found");
    assert_eq!(failed["suggestions"], json!(["检查输入文件"]));
    assert_eq!(failed["suppress_key"], "notice.queue.task_failed");
    let minimal = serde_json::to_value(TaskFailedDto {
        id: "t1".to_owned(),
        name: "示例任务".to_owned(),
        title: "启动失败".to_owned(),
        ..TaskFailedDto::default()
    })
    .expect("序列化最小 task_failed");
    assert!(minimal.get("exit_code").is_none());
    assert!(minimal.get("key_log").is_none());
    assert!(minimal.get("suppress_key").is_none());
}

// ---------------------------------------------------------------------------
// preset-schema 覆盖与有效性
// ---------------------------------------------------------------------------

const EXPECTED_GROUPS: [(&str, &str); 13] = [
    ("output", "输出文件设置"),
    ("decode", "解码设置"),
    ("video-encoder", "视频参数 | 编码器"),
    ("frame", "视频参数 | 画面帧"),
    ("quality", "视频参数 | 质量"),
    ("color", "视频参数 | 色彩管理"),
    ("audio", "音频参数"),
    ("clip", "剪辑区间"),
    ("filter-order", "滤镜排序"),
    ("custom-args", "自定义参数"),
    ("stream-control", "流控制"),
    ("extras", "附加内容"),
    ("frame-server", "视频帧服务器"),
];

const EXPECTED_GROUP_FIELD_COUNTS: [(&str, usize); 13] = [
    ("output", 18),
    ("decode", 5),
    ("video-encoder", 11),
    ("frame", 81),
    ("quality", 8),
    ("color", 17),
    ("audio", 15),
    ("clip", 4),
    ("filter-order", 3),
    ("custom-args", 7),
    ("stream-control", 14),
    ("extras", 4),
    ("frame-server", 4),
];

const EXPECTED_DIALOGS: [(&str, &str); 13] = [
    ("burn_subtitles", "烧录字幕"),
    ("crop", "画面区域选择"),
    ("deband", "平滑断层"),
    ("denoise", "降噪"),
    ("flip", "画面翻转"),
    ("frame_extract", "视频抽帧"),
    ("fruc", "NVIDIA Vulkan FRUC 光流加速插帧"),
    ("grain", "胶片颗粒"),
    ("interlace", "扫描方式"),
    ("interp", "简易插帧"),
    ("motion_blur", "动态模糊"),
    ("sharpen", "锐化"),
    ("superres", "着色器超分"),
];

/// 各滤镜弹窗字段的预设键（顺序按桌面弹窗控件顺序）。
fn expected_dialog_keys(dialog: &str) -> Vec<&'static str> {
    match dialog {
        "burn_subtitles" => vec![
            "视频参数_烧录字幕_滤镜选择",
            "视频参数_烧录字幕_字幕来源是外部文件",
            "视频参数_烧录字幕_字幕格式优先级",
            "视频参数_烧录字幕_外部字幕文件名",
            "视频参数_烧录字幕_外部字幕文件夹位置",
            "视频参数_烧录字幕_指定内嵌的流",
            "视频参数_烧录字幕_基本样式_名称",
            "视频参数_烧录字幕_基本样式_大小",
            "视频参数_烧录字幕_基本样式_粗体",
            "视频参数_烧录字幕_基本样式_斜体",
            "视频参数_烧录字幕_基本样式_下划线",
            "视频参数_烧录字幕_基本样式_删除线",
            "视频参数_烧录字幕_边框样式",
            "视频参数_烧录字幕_描边宽度",
            "视频参数_烧录字幕_阴影距离",
            "视频参数_烧录字幕_主要颜色",
            "视频参数_烧录字幕_次要颜色",
            "视频参数_烧录字幕_描边颜色",
            "视频参数_烧录字幕_背景颜色",
            "视频参数_烧录字幕_字体文件夹",
            "视频参数_烧录字幕_对齐方位",
            "视频参数_烧录字幕_垂直边距",
            "视频参数_烧录字幕_左边距",
            "视频参数_烧录字幕_右边距",
            "视频参数_烧录字幕_字距",
            "视频参数_烧录字幕_行距",
            "视频参数_烧录字幕_补充样式",
            "视频参数_烧录字幕_自己写滤镜取代所有设置",
        ],
        "crop" => vec!["视频参数_分辨率_裁剪滤镜参数"],
        "deband" => vec![
            "视频参数_平滑断层_方式",
            "视频参数_平滑断层_参数1",
            "视频参数_平滑断层_参数2",
            "视频参数_平滑断层_参数3",
            "视频参数_平滑断层_参数4",
            "视频参数_平滑断层_参数1",
            "视频参数_平滑断层_参数2",
            "视频参数_平滑断层_参数3",
            "视频参数_平滑断层_参数4",
            "视频参数_平滑断层_参数1",
            "视频参数_平滑断层_参数2",
            "视频参数_平滑断层_参数1",
            "视频参数_平滑断层_参数2",
            "视频参数_平滑断层_参数3",
            "视频参数_平滑断层_参数4",
        ],
        "denoise" => vec![
            "视频参数_降噪_方式",
            "视频参数_降噪_参数1",
            "视频参数_降噪_参数2",
            "视频参数_降噪_参数3",
            "视频参数_降噪_参数4",
            "视频参数_降噪_参数1",
            "视频参数_降噪_参数2",
            "视频参数_降噪_参数3",
            "视频参数_降噪_参数4",
            "视频参数_降噪_参数1",
            "视频参数_降噪_参数2",
            "视频参数_降噪_参数3",
            "视频参数_降噪_参数4",
            "视频参数_降噪_参数1",
            "视频参数_降噪_参数2",
            "视频参数_降噪_参数3",
            "视频参数_降噪_参数4",
            "视频参数_降噪_参数1",
            "视频参数_降噪_参数2",
            "视频参数_降噪_参数3",
        ],
        "flip" => vec!["视频参数_画面翻转_角度翻转", "视频参数_画面翻转_镜像翻转"],
        "frame_extract" => vec![
            "视频参数_抽帧_max",
            "视频参数_抽帧_keep",
            "视频参数_抽帧_hi",
            "视频参数_抽帧_lo",
            "视频参数_抽帧_frac",
        ],
        "fruc" => vec![
            "视频参数_NV_FRUC_目标帧率",
            "视频参数_NV_FRUC_质量和速度",
            "视频参数_NV_FRUC_网格大小",
        ],
        "grain" => vec![
            "视频参数_胶片颗粒_方式",
            "视频参数_胶片颗粒_参数1",
            "视频参数_胶片颗粒_参数2",
            "视频参数_胶片颗粒_参数1",
            "视频参数_胶片颗粒_参数2",
            "视频参数_胶片颗粒_参数3",
            "视频参数_胶片颗粒_参数1",
            "视频参数_胶片颗粒_参数2",
            "视频参数_胶片颗粒_参数1",
        ],
        "interlace" => vec!["视频参数_处理扫描方式"],
        "interp" => vec![
            "视频参数_插帧_目标帧率",
            "视频参数_插帧_插帧模式",
            "视频参数_插帧_运动估计模式",
            "视频参数_插帧_运动估计算法",
            "视频参数_插帧_运动补偿模式",
            "视频参数_插帧_可变块大小的运动补偿",
            "视频参数_插帧_块大小",
            "视频参数_插帧_搜索范围",
            "视频参数_插帧_场景变化检测强度",
        ],
        "motion_blur" => vec![
            "视频参数_动态模糊_连续混合帧数",
            "视频参数_动态模糊_每帧权重",
            "视频参数_动态模糊_输出缩放系数",
            "视频参数_动态模糊_处理颜色平面",
        ],
        "sharpen" => vec![
            "视频参数_锐化_方式",
            "视频参数_锐化_参数1",
            "视频参数_锐化_参数2",
            "视频参数_锐化_参数1",
            "视频参数_锐化_参数2",
            "视频参数_锐化_参数3",
        ],
        "superres" => vec!["视频参数_超分_直接面板", "视频参数_超分_滤镜叠加策略组"],
        other => panic!("未知滤镜弹窗：{other}"),
    }
}

fn all_group_fields(schema: &PresetSchemaDto) -> Vec<&FieldMeta> {
    schema
        .groups
        .iter()
        .flat_map(|group| group.fields.iter())
        .collect()
}

fn all_fields(schema: &PresetSchemaDto) -> Vec<&FieldMeta> {
    let mut fields = all_group_fields(schema);
    for dialog in &schema.filters {
        fields.extend(dialog.fields.iter());
    }
    fields
}

#[test]
fn preset_schema_covers_all_191_preset_field_keys_exactly_once() {
    let schema = preset_schema();
    assert_eq!(schema.version, 1);

    let mut keys = Vec::new();
    for group in &schema.groups {
        for field in &group.fields {
            keys.push(field.key.as_str());
        }
    }
    assert_eq!(keys.len(), PRESET_FIELD_KEYS.len(), "分组字段总数应为 191");
    assert_eq!(keys.len(), 191);

    let expected: BTreeSet<&str> = PRESET_FIELD_KEYS.into_iter().collect();
    let actual: BTreeSet<&str> = keys.iter().copied().collect();
    assert_eq!(
        actual, expected,
        "字段键必须恰好等于 PRESET_FIELD_KEYS（无漏项/自造键）"
    );
    assert_eq!(actual.len(), keys.len(), "字段键不得重复");

    // 分组内字段数量固定（output 18 / decode 5 / … / frame-server 4）。
    for (id, expected_count) in EXPECTED_GROUP_FIELD_COUNTS {
        let group = schema
            .groups
            .iter()
            .find(|group| group.id == id)
            .unwrap_or_else(|| panic!("缺少分组 {id}"));
        assert_eq!(group.fields.len(), expected_count, "分组 {id} 字段数");
    }
}

#[test]
fn preset_schema_has_13_groups_matching_editable_param_pages() {
    let schema = preset_schema();
    assert_eq!(schema.groups.len(), 13, "应恰有 13 个可编辑参数分组");

    let actual: Vec<(&str, &str)> = schema
        .groups
        .iter()
        .map(|group| (group.id.as_str(), group.title.as_str()))
        .collect();
    assert_eq!(
        actual, EXPECTED_GROUPS,
        "分组 id 与标题须与桌面 ParamPage 一致"
    );

    // 分组内 path 唯一且为稳定 snake id。
    let mut paths = BTreeSet::new();
    for field in all_group_fields(&schema) {
        assert!(
            paths.insert(field.path.as_str()),
            "字段 path 重复：{}",
            field.path
        );
    }
}

#[test]
fn preset_schema_has_13_filter_dialogs() {
    let schema = preset_schema();
    assert_eq!(schema.filters.len(), 13, "应恰有 13 个滤镜弹窗");

    let actual: Vec<(&str, &str)> = schema
        .filters
        .iter()
        .map(|dialog| (dialog.id.as_str(), dialog.title.as_str()))
        .collect();
    assert_eq!(
        actual, EXPECTED_DIALOGS,
        "滤镜弹窗 id 与标题须与桌面 filters_dialogs 一致"
    );

    let group_by_key: BTreeMap<&str, &FieldMeta> = all_group_fields(&schema)
        .into_iter()
        .map(|field| (field.key.as_str(), field))
        .collect();
    for dialog in &schema.filters {
        let expected = expected_dialog_keys(&dialog.id);
        let actual_keys: Vec<&str> = dialog
            .fields
            .iter()
            .map(|field| field.key.as_str())
            .collect();
        assert_eq!(actual_keys, expected, "弹窗 {} 的字段顺序/键", dialog.id);
        let method_dependent = matches!(
            dialog.id.as_str(),
            "deband" | "denoise" | "grain" | "sharpen"
        );
        let mut dialog_paths = BTreeSet::new();
        for (index, field) in dialog.fields.iter().enumerate() {
            assert!(
                dialog_paths.insert(field.path.as_str()),
                "弹窗 {} 字段 path 重复：{}",
                dialog.id,
                field.path
            );
            let group_field = group_by_key
                .get(field.key.as_str())
                .unwrap_or_else(|| panic!("弹窗 {} 字段键不在分组中：{}", dialog.id, field.key));
            if method_dependent && index > 0 {
                // 方式相关参数：弹窗按方式给出真实元数据（label/min/max/step/default 随方式变化），
                // 与分组占位字段只共享 key/kind。
                assert_eq!(field.kind, group_field.kind, "弹窗 {} 参数 kind", dialog.id);
            } else {
                assert_eq!(
                    &field, group_field,
                    "弹窗 {} 的字段元数据应与分组字段一致：{}",
                    dialog.id, field.key
                );
            }
        }
    }
}

/// 两种“方式相关”滤镜参数（降噪/锐化/胶片颗粒/平滑断层）必须给出真实元数据：
/// 每个方式变体含桌面标签、min/max/step 与 `ParamSliderSpec::default_text()` 默认文本；
/// 字段按方式选项顺序排列（跳过“未选择”），每组从 param1 起；`key` 为写回的预设根键。
#[test]
fn filter_dialog_method_params_have_real_per_method_metadata() {
    let schema = preset_schema();
    let method_keys = [
        ("deband", "视频参数_平滑断层_方式"),
        ("denoise", "视频参数_降噪_方式"),
        ("grain", "视频参数_胶片颗粒_方式"),
        ("sharpen", "视频参数_锐化_方式"),
    ];
    for (dialog_id, method_key) in method_keys {
        let dialog = schema
            .filters
            .iter()
            .find(|dialog| dialog.id == dialog_id)
            .unwrap_or_else(|| panic!("缺少滤镜弹窗 {dialog_id}"));
        assert_eq!(
            dialog.fields[0].key, method_key,
            "{dialog_id} 首字段应为方式"
        );
        let expected = expected_method_param_fields(dialog_id);
        let actual = &dialog.fields[1..];
        assert_eq!(actual.len(), expected.len(), "{dialog_id} 参数变体数");
        for (field, (key, path, label, min, max, step, default)) in actual.iter().zip(expected) {
            assert_eq!(field.key, key);
            assert_eq!(field.path, path);
            assert_eq!(field.label, label);
            assert_eq!(field.kind, FieldKind::Float);
            assert_eq!(field.min, Some(min), "{path} min");
            assert_eq!(field.max, Some(max), "{path} max");
            assert_eq!(field.step, Some(step), "{path} step");
            assert_eq!(
                field.default.as_ref(),
                Some(&Value::String(default.to_owned())),
                "{path} default"
            );
            assert!(field.options.is_none(), "{path} 不应带 options");
            assert!(field.advanced.is_none(), "{path} 不应标 advanced");
        }

        // 分组规则：变体按方式 options 顺序（跳过“未选择”）；每组从参数1开始。
        let method_field = &dialog.fields[0];
        let method_options = method_field.options.as_ref().expect("方式 options");
        let group_count = actual
            .iter()
            .filter(|field| field.key.ends_with("参数1"))
            .count();
        assert_eq!(
            group_count,
            method_options.len() - 1,
            "{dialog_id} 方式分组数应等于 options 数（去掉未选择）"
        );
        // 每组内 key 依次为 参数1、参数2…（与桌面 param_fields().zip(params(method)) 一致）。
        let mut slot = 0usize;
        for field in actual {
            if field.key.ends_with("参数1") {
                slot = 1;
            } else {
                slot += 1;
            }
            assert!(
                field.key.ends_with(&format!("参数{slot}")),
                "{dialog_id} 字段 {} 应为参数{slot}",
                field.key
            );
        }
    }

    // 分组内 15 个根字段取首个方式的真实元数据（无弹窗上下文时可校验/回退）。
    let group_by_key: BTreeMap<&str, &FieldMeta> = all_group_fields(&schema)
        .into_iter()
        .map(|field| (field.key.as_str(), field))
        .collect();
    for (key, expected_key, expected_label, min, max, step, default) in [
        (
            "视频参数_降噪_参数1",
            "video_denoise_param1",
            "亮度空间强度 luma_spatial 默认 4",
            0.0,
            10.0,
            0.1,
            "4.0",
        ),
        (
            "视频参数_锐化_参数1",
            "video_sharpen_param1",
            "锐化强度 strength 默认 0，建议 0.20~0.35",
            0.0,
            1.0,
            0.01,
            "0.25",
        ),
        (
            "视频参数_胶片颗粒_参数1",
            "video_film_grain_param1",
            "颗粒强度 all_strength 默认 6，范围 0~100",
            0.0,
            100.0,
            1.0,
            "6",
        ),
        (
            "视频参数_平滑断层_参数1",
            "video_deband_param1",
            "阈值 1thr/2thr/3thr 默认 0.020，范围 0.00003~0.5",
            0.00003,
            0.5,
            0.001,
            "0.020",
        ),
    ] {
        let field = group_by_key
            .get(key)
            .unwrap_or_else(|| panic!("缺少分组字段 {key}"));
        assert_eq!(field.path, expected_key);
        assert_eq!(field.label, expected_label);
        assert_eq!(field.min, Some(min));
        assert_eq!(field.max, Some(max));
        assert_eq!(field.step, Some(step));
        assert_eq!(
            field.default.as_ref(),
            Some(&Value::String(default.to_owned()))
        );
    }

    // 胶片颗粒参数4 为 3FUI 遗留字段（无任何方式使用）：保留预设默认空串并标 advanced。
    let grain4 = group_by_key
        .get("视频参数_胶片颗粒_参数4")
        .expect("胶片颗粒参数4");
    assert_eq!(grain4.advanced, Some(true));
    assert_eq!(grain4.label, "胶片颗粒参数 4（未使用）");
    assert_eq!(grain4.default.as_ref(), Some(&Value::String(String::new())));
    assert!(grain4.min.is_none() && grain4.max.is_none() && grain4.step.is_none());
}

/// 方式相关滤镜参数的桌面期望表：`(key, path, label, min, max, step, default)`。
// 桌面方向滑块原文范围 -6.28..6.28（不是 TAU 近似值）。
#[allow(clippy::type_complexity, clippy::approx_constant)]
fn expected_method_param_fields(
    dialog: &str,
) -> Vec<(
    &'static str,
    &'static str,
    &'static str,
    f64,
    f64,
    f64,
    &'static str,
)> {
    match dialog {
        "denoise" => vec![
            (
                "视频参数_降噪_参数1",
                "video_denoise_param1_hqdn3d",
                "亮度空间强度 luma_spatial 默认 4",
                0.0,
                10.0,
                0.1,
                "4.0",
            ),
            (
                "视频参数_降噪_参数2",
                "video_denoise_param2_hqdn3d",
                "色度空间强度 chroma_spatial 默认 3",
                0.0,
                10.0,
                0.1,
                "3.0",
            ),
            (
                "视频参数_降噪_参数3",
                "video_denoise_param3_hqdn3d",
                "亮度时间强度 luma_tmp 默认 6",
                0.0,
                12.0,
                0.1,
                "6.0",
            ),
            (
                "视频参数_降噪_参数4",
                "video_denoise_param4_hqdn3d",
                "色度时间强度 chroma_tmp 默认 4.5",
                0.0,
                12.0,
                0.1,
                "4.5",
            ),
            (
                "视频参数_降噪_参数1",
                "video_denoise_param1_nlmeans",
                "降噪强度 s (strength) 默认 1.0",
                1.0,
                10.0,
                0.1,
                "1.0",
            ),
            (
                "视频参数_降噪_参数2",
                "video_denoise_param2_nlmeans",
                "参考像素块大小 p (patch size) 默认 7，须奇数",
                0.0,
                11.0,
                1.0,
                "7",
            ),
            (
                "视频参数_降噪_参数3",
                "video_denoise_param3_nlmeans",
                "色度参考像素块大小 pc 默认 0，须奇数",
                0.0,
                11.0,
                1.0,
                "0",
            ),
            (
                "视频参数_降噪_参数4",
                "video_denoise_param4_nlmeans",
                "搜索半径 r (research size) 默认 15",
                0.0,
                21.0,
                1.0,
                "15",
            ),
            (
                "视频参数_降噪_参数1",
                "video_denoise_param1_atadenoise",
                "亮度静态帧加权 0a 默认 0.02",
                0.0,
                0.3,
                0.01,
                "0.02",
            ),
            (
                "视频参数_降噪_参数2",
                "video_denoise_param2_atadenoise",
                "亮度动态帧加权 0b 默认 0.04",
                0.0,
                0.3,
                0.01,
                "0.04",
            ),
            (
                "视频参数_降噪_参数3",
                "video_denoise_param3_atadenoise",
                "色度静态加权 1a 默认 0.02",
                0.0,
                0.3,
                0.01,
                "0.02",
            ),
            (
                "视频参数_降噪_参数4",
                "video_denoise_param4_atadenoise",
                "色度动态加权 1b 默认 0.04",
                0.0,
                0.3,
                0.01,
                "0.04",
            ),
            (
                "视频参数_降噪_参数1",
                "video_denoise_param1_bm3d",
                "噪声强度 sigma 默认 1",
                0.0,
                30.0,
                0.1,
                "1.0",
            ),
            (
                "视频参数_降噪_参数2",
                "video_denoise_param2_bm3d",
                "块大小 block 默认 16",
                8.0,
                32.0,
                1.0,
                "16",
            ),
            (
                "视频参数_降噪_参数3",
                "video_denoise_param3_bm3d",
                "块步长 bstep 默认 4",
                1.0,
                8.0,
                1.0,
                "4",
            ),
            (
                "视频参数_降噪_参数4",
                "video_denoise_param4_bm3d",
                "相似块数量 group 默认 1",
                1.0,
                32.0,
                1.0,
                "1",
            ),
            (
                "视频参数_降噪_参数1",
                "video_denoise_param1_bilateral_cuda",
                "空间 sigma sigmaS 默认 0.1",
                0.1,
                10.0,
                0.1,
                "0.1",
            ),
            (
                "视频参数_降噪_参数2",
                "video_denoise_param2_bilateral_cuda",
                "范围 sigma sigmaR 默认 0.1",
                0.1,
                10.0,
                0.1,
                "0.1",
            ),
            (
                "视频参数_降噪_参数3",
                "video_denoise_param3_bilateral_cuda",
                "邻域窗口大小 window_size 默认 1",
                1.0,
                31.0,
                1.0,
                "1",
            ),
        ],
        "sharpen" => vec![
            (
                "视频参数_锐化_参数1",
                "video_sharpen_param1_cas",
                "锐化强度 strength 默认 0，建议 0.20~0.35",
                0.0,
                1.0,
                0.01,
                "0.25",
            ),
            (
                "视频参数_锐化_参数2",
                "video_sharpen_param2_cas",
                "处理颜色平面 planes 默认 7，1/2/4 分别对应前三个平面",
                0.0,
                15.0,
                1.0,
                "7",
            ),
            (
                "视频参数_锐化_参数1",
                "video_sharpen_param1_unsharp",
                "横向矩阵尺寸 luma_msize_x 默认 5，范围 3~23",
                3.0,
                23.0,
                1.0,
                "5",
            ),
            (
                "视频参数_锐化_参数2",
                "video_sharpen_param2_unsharp",
                "纵向矩阵尺寸 luma_msize_y 默认 5，范围 3~23",
                3.0,
                23.0,
                1.0,
                "5",
            ),
            (
                "视频参数_锐化_参数3",
                "video_sharpen_param3_unsharp",
                "锐化强度 luma_amount 默认 1，范围 -2~5",
                -2.0,
                5.0,
                0.1,
                "1.0",
            ),
        ],
        "grain" => vec![
            (
                "视频参数_胶片颗粒_参数1",
                "video_film_grain_param1_all_planes",
                "颗粒强度 all_strength 默认 6，范围 0~100",
                0.0,
                100.0,
                1.0,
                "6",
            ),
            (
                "视频参数_胶片颗粒_参数2",
                "video_film_grain_param2_all_planes",
                "随机种子 all_seed 默认 -1 自动随机",
                -1.0,
                2147483647.0,
                1.0,
                "-1",
            ),
            (
                "视频参数_胶片颗粒_参数1",
                "video_film_grain_param1_luma_dynamic",
                "亮度颗粒强度 c0_strength 默认 6，范围 0~100",
                0.0,
                100.0,
                1.0,
                "6",
            ),
            (
                "视频参数_胶片颗粒_参数2",
                "video_film_grain_param2_luma_dynamic",
                "色度颗粒强度 c1/c2_strength 默认 2，范围 0~100",
                0.0,
                100.0,
                1.0,
                "2",
            ),
            (
                "视频参数_胶片颗粒_参数3",
                "video_film_grain_param3_luma_dynamic",
                "随机种子 all_seed 默认 -1 自动随机",
                -1.0,
                2147483647.0,
                1.0,
                "-1",
            ),
            (
                "视频参数_胶片颗粒_参数1",
                "video_film_grain_param1_soft_average",
                "柔和颗粒强度 all_strength 默认 5，范围 0~100",
                0.0,
                100.0,
                1.0,
                "5",
            ),
            (
                "视频参数_胶片颗粒_参数2",
                "video_film_grain_param2_soft_average",
                "随机种子 all_seed 默认 -1 自动随机",
                -1.0,
                2147483647.0,
                1.0,
                "-1",
            ),
            (
                "视频参数_胶片颗粒_参数1",
                "video_film_grain_param1_libplacebo",
                "应用片源 film grain 元数据 固定 true",
                1.0,
                1.0,
                1.0,
                "1",
            ),
        ],
        "deband" => vec![
            (
                "视频参数_平滑断层_参数1",
                "video_deband_param1_standard",
                "阈值 1thr/2thr/3thr 默认 0.020，范围 0.00003~0.5",
                3e-05,
                0.5,
                0.001,
                "0.020",
            ),
            (
                "视频参数_平滑断层_参数2",
                "video_deband_param2_standard",
                "采样范围 range 默认 16，可按画面尺寸提高",
                1.0,
                128.0,
                1.0,
                "16",
            ),
            (
                "视频参数_平滑断层_参数3",
                "video_deband_param3_standard",
                "方向 direction 默认 0，范围 -6.28~6.28",
                -6.28,
                6.28,
                0.01,
                "0.00",
            ),
            (
                "视频参数_平滑断层_参数4",
                "video_deband_param4_standard",
                "平面耦合 coupling 默认 0，0/1",
                0.0,
                1.0,
                1.0,
                "0",
            ),
            (
                "视频参数_平滑断层_参数1",
                "video_deband_param1_strong",
                "强力阈值 1thr/2thr/3thr 默认 0.035，范围 0.00003~0.5",
                3e-05,
                0.5,
                0.001,
                "0.035",
            ),
            (
                "视频参数_平滑断层_参数2",
                "video_deband_param2_strong",
                "强力采样范围 range 默认 32，可按画面尺寸提高",
                1.0,
                256.0,
                1.0,
                "32",
            ),
            (
                "视频参数_平滑断层_参数3",
                "video_deband_param3_strong",
                "方向 direction 默认 0，范围 -6.28~6.28",
                -6.28,
                6.28,
                0.01,
                "0.00",
            ),
            (
                "视频参数_平滑断层_参数4",
                "video_deband_param4_strong",
                "平面耦合 coupling 默认 1，0/1",
                0.0,
                1.0,
                1.0,
                "1",
            ),
            (
                "视频参数_平滑断层_参数1",
                "video_deband_param1_gradfun",
                "平滑强度 strength 默认 1.2，范围 0.51~64",
                0.51,
                64.0,
                0.01,
                "1.20",
            ),
            (
                "视频参数_平滑断层_参数2",
                "video_deband_param2_gradfun",
                "渐变拟合半径 radius 默认 16，范围 4~32",
                4.0,
                32.0,
                1.0,
                "16",
            ),
            (
                "视频参数_平滑断层_参数1",
                "video_deband_param1_libplacebo",
                "迭代次数 deband_iterations 默认 1，范围 0~16",
                0.0,
                16.0,
                1.0,
                "1",
            ),
            (
                "视频参数_平滑断层_参数2",
                "video_deband_param2_libplacebo",
                "阈值 deband_threshold 默认 4，范围 0~1024",
                0.0,
                1024.0,
                0.1,
                "4.0",
            ),
            (
                "视频参数_平滑断层_参数3",
                "video_deband_param3_libplacebo",
                "半径 deband_radius 默认 16，范围 0~1024",
                0.0,
                1024.0,
                0.1,
                "16.0",
            ),
            (
                "视频参数_平滑断层_参数4",
                "video_deband_param4_libplacebo",
                "补偿颗粒 deband_grain 默认 6，范围 0~1024",
                0.0,
                1024.0,
                0.1,
                "6.0",
            ),
        ],
        other => panic!("非方式相关弹窗：{other}"),
    }
}

#[test]
fn field_meta_kinds_and_options_are_valid() {
    let schema = preset_schema();
    let allowed_kinds: BTreeSet<&str> = FieldKind::ALL.iter().map(|kind| kind.as_str()).collect();
    assert_eq!(
        allowed_kinds,
        BTreeSet::from([
            "bool",
            "int",
            "float",
            "text",
            "textarea",
            "enum",
            "string_list",
            "struct_list",
            "color",
            "duration",
            "custom",
        ])
    );

    // 至少存在每种 kind 的实例（防止 kind 名写错导致全部落到 text）。
    let mut seen_kinds = BTreeSet::new();
    let fields = all_fields(&schema);
    assert!(!fields.is_empty(), "schema 不得为空");
    for field in &fields {
        // path：稳定 snake id。
        assert!(
            !field.path.is_empty()
                && field
                    .path
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
                && field.path.as_bytes()[0].is_ascii_lowercase(),
            "非法 path：{}",
            field.path
        );
        assert!(!field.key.trim().is_empty(), "字段 key 不得为空");
        assert!(
            !field.label.trim().is_empty(),
            "字段 {} 缺少 label",
            field.key
        );

        let kind_value = serde_json::to_value(field.kind).expect("序列化 kind");
        assert_eq!(kind_value, Value::String(field.kind.as_str().to_owned()));
        assert!(allowed_kinds.contains(field.kind.as_str()));
        seen_kinds.insert(field.kind.as_str());

        // default：每个字段都必须有（桌面初始/回退默认）。
        assert!(field.default.is_some(), "字段 {} 缺少 default", field.key);

        match &field.options {
            Some(options) => {
                assert!(
                    !options.is_empty(),
                    "字段 {} 的 options 不得为空数组",
                    field.key
                );
                let mut values = BTreeSet::new();
                for option in options {
                    assert!(
                        !option.label.trim().is_empty(),
                        "字段 {} 存在空 label 的选项",
                        field.key
                    );
                    let canonical = serde_json::to_string(&option.value).expect("序列化选项值");
                    assert!(values.insert(canonical), "字段 {} 的选项值重复", field.key);
                }
                if matches!(field.kind, FieldKind::Enum) {
                    let default = field.default.as_ref().expect("default");
                    let empty = match default {
                        Value::String(text) => text.is_empty(),
                        Value::Null => true,
                        Value::Array(items) => items.is_empty(),
                        _ => false,
                    };
                    if !empty {
                        assert!(
                            values
                                .contains(&serde_json::to_string(default).expect("default 序列化")),
                            "枚举字段 {} 的默认值必须属于 options",
                            field.key
                        );
                    }
                }
            }
            None => {
                assert!(
                    !matches!(field.kind, FieldKind::Enum),
                    "枚举字段 {} 必须提供 options",
                    field.key
                );
            }
        }

        // 数值范围：min <= max；step > 0。
        if let (Some(min), Some(max)) = (field.min, field.max) {
            assert!(
                min.is_finite() && max.is_finite(),
                "字段 {} 范围非有限",
                field.key
            );
            assert!(min <= max, "字段 {} 的 min > max", field.key);
        }
        if let Some(step) = field.step {
            assert!(
                step.is_finite() && step > 0.0,
                "字段 {} 的 step 非正",
                field.key
            );
        }
        if let Some(unit) = &field.unit {
            assert!(!unit.trim().is_empty(), "字段 {} 的 unit 为空", field.key);
        }
        if let Some(advanced) = field.advanced {
            assert!(
                advanced,
                "字段 {} 的 advanced 只允许 true 或省略",
                field.key
            );
        }
    }

    // 11 种 kind 至少各出现一次（本 schema 的预期：全部覆盖）。
    assert_eq!(seen_kinds, allowed_kinds, "schema 应覆盖全部 11 种 kind");

    // 数值控件必须带范围/步长（颜色/响度/字体大小）。
    let by_key: BTreeMap<&str, &FieldMeta> = fields
        .iter()
        .map(|field| (field.key.as_str(), *field))
        .collect();
    let numeric = [
        ("视频参数_色彩管理_亮度", -1.0, 1.0, 0.01),
        ("视频参数_色彩管理_对比度", 0.0, 2.0, 0.01),
        ("视频参数_色彩管理_饱和度", 0.0, 3.0, 0.01),
        ("视频参数_色彩管理_伽马", 0.1, 10.0, 0.01),
        ("视频参数_烧录字幕_基本样式_大小", 0.0, 400.0, 1.0),
        ("音频参数_响度标准化_目标响度", -36.0, -8.0, 1.0),
        ("音频参数_响度标准化_动态范围", 1.0, 40.0, 1.0),
        ("音频参数_响度标准化_峰值电平", -5.0, 0.0, 0.1),
    ];
    for (key, min, max, step) in numeric {
        let field = by_key.get(key).unwrap_or_else(|| panic!("缺少字段 {key}"));
        assert_eq!(field.kind, FieldKind::Float, "{key} 应为 float kind");
        assert_eq!(field.min, Some(min), "{key} min");
        assert_eq!(field.max, Some(max), "{key} max");
        assert_eq!(field.step, Some(step), "{key} step");
    }
}

/// 桌面 UI 回退默认（预设字段默认值为空串，但滑块启用时/总览使用以下回退值）。
const UI_FALLBACK_DEFAULTS: [(&str, &str); 7] = [
    ("视频参数_色彩管理_亮度", "0"),
    ("视频参数_色彩管理_对比度", "1"),
    ("视频参数_色彩管理_饱和度", "1"),
    ("视频参数_色彩管理_伽马", "1"),
    ("音频参数_响度标准化_目标响度", "-24"),
    ("音频参数_响度标准化_动态范围", "1"),
    ("音频参数_响度标准化_峰值电平", "-1"),
];

/// 滤镜弹窗方法相关参数：分组元数据取首个方式（hqdn3d/cas/all_planes/standard）的桌面默认文本；
/// 完整的多方式元数据在 `filters`（见 `filter_dialog_method_params_have_real_per_method_metadata`）。
/// `video_film_grain_param4` 无任何方式使用（保留预设默认空串），不在此表。
const FILTER_PARAM_UI_DEFAULTS: [(&str, &str); 14] = [
    ("视频参数_降噪_参数1", "4.0"),
    ("视频参数_降噪_参数2", "3.0"),
    ("视频参数_降噪_参数3", "6.0"),
    ("视频参数_降噪_参数4", "4.5"),
    ("视频参数_锐化_参数1", "0.25"),
    ("视频参数_锐化_参数2", "7"),
    ("视频参数_锐化_参数3", "1.0"),
    ("视频参数_胶片颗粒_参数1", "6"),
    ("视频参数_胶片颗粒_参数2", "-1"),
    ("视频参数_胶片颗粒_参数3", "2"),
    ("视频参数_平滑断层_参数1", "0.020"),
    ("视频参数_平滑断层_参数2", "16"),
    ("视频参数_平滑断层_参数3", "0.00"),
    ("视频参数_平滑断层_参数4", "0"),
];

#[test]
fn preset_schema_defaults_match_core_or_documented_ui_fallbacks() {
    let schema = preset_schema();
    let defaults: BTreeMap<&str, &Value> = all_group_fields(&schema)
        .into_iter()
        .map(|field| (field.key.as_str(), field.default.as_ref().expect("default")))
        .collect();

    let core_default = serde_json::to_value(ffmpegfreeui_rs_core::preset::PresetV6::default())
        .expect("序列化默认预设");
    let core_default = core_default.as_object().expect("默认预设对象");
    let fallback: BTreeMap<&str, &str> = UI_FALLBACK_DEFAULTS
        .iter()
        .map(|(key, value)| (*key, *value))
        .collect();
    let filter_fallback: BTreeMap<&str, &str> = FILTER_PARAM_UI_DEFAULTS
        .iter()
        .map(|(key, value)| (*key, *value))
        .collect();

    for key in PRESET_FIELD_KEYS {
        let actual = defaults
            .get(key)
            .unwrap_or_else(|| panic!("缺少默认值：{key}"));
        if key == "额外保存输出位置" || key == "运行时使用输出位置" {
            // 运行时字段不持久化（serde skip），默认 false。
            assert_eq!(**actual, json!(false), "{key} 默认值");
        } else if let Some(expected_fallback) = fallback.get(key) {
            assert_eq!(
                *actual,
                &Value::String((*expected_fallback).to_owned()),
                "{key} 应使用桌面 UI 回退默认"
            );
        } else if let Some(expected_default) = filter_fallback.get(key) {
            assert_eq!(
                *actual,
                &Value::String((*expected_default).to_owned()),
                "{key} 应为桌面方式默认文本"
            );
        } else {
            assert_eq!(
                (*actual).clone(),
                core_default
                    .get(key)
                    .unwrap_or_else(|| panic!("默认预设缺少键：{key}"))
                    .clone(),
                "{key} 默认值应与 PresetV6::default() 一致"
            );
        }
    }

    // 关键桌面默认（抽查证据）。
    let by_key: BTreeMap<&str, &FieldMeta> = all_group_fields(&schema)
        .into_iter()
        .map(|field| (field.key.as_str(), field))
        .collect();
    let expect_default = |key: &str, expected: Value| {
        assert_eq!(
            by_key
                .get(key)
                .unwrap_or_else(|| panic!("缺少字段 {key}"))
                .default,
            Some(expected),
            "{key} 默认值"
        );
    };
    expect_default("输出_输出文件参数使用方法", json!("正常使用"));
    expect_default("输出_自动命名选项", json!("附加_递增时间戳"));
    expect_default("视频参数_编码器_类型", json!("未选择"));
    expect_default("视频参数_分段分钟", json!(0));
    expect_default("视频参数_分段最低分钟", json!(0));
    expect_default("视频参数_比特率_控制方式", json!("未选择"));
    expect_default("视频参数_处理扫描方式", json!("未选择"));
    expect_default("视频参数_分辨率自动计算_缩放滤镜", json!(""));
    expect_default("音频参数_编码器_代号", json!(""));
    expect_default("音频参数_比特率", json!(""));
    expect_default("音频参数_采样率", json!(""));
    expect_default("剪辑区间_方法", json!("未知"));
    expect_default("剪辑区间_入点", json!(""));
    expect_default("剪辑区间_出点", json!(""));
    expect_default("流控制_启用保留其他视频流", json!(false));
    expect_default("流控制_如何操作指定的字幕", json!("未选择"));
    expect_default("章节_来源", json!("未选择"));
    expect_default("自定义参数_完全自己写", json!(""));
    expect_default("滤镜排序系统", json!([]));
    expect_default("元数据_要写入的信息", json!([]));
    expect_default("附件_要写入的附件", json!([]));

    // 选项与桌面一致的关键枚举（抽查：质量方式 6 项、扫描方式 15 项、自动命名 13 项）。
    let option_values = |key: &str| -> Vec<Value> {
        by_key
            .get(key)
            .unwrap_or_else(|| panic!("缺少字段 {key}"))
            .options
            .as_ref()
            .unwrap_or_else(|| panic!("字段 {key} 缺少 options"))
            .iter()
            .map(|option| option.value.clone())
            .collect()
    };
    assert_eq!(option_values("视频参数_比特率_控制方式").len(), 6);
    assert_eq!(option_values("视频参数_处理扫描方式").len(), 15);
    assert_eq!(option_values("输出_自动命名选项").len(), 13);
    assert_eq!(
        option_values("视频参数_分段分钟"),
        vec![
            json!(0),
            json!(1),
            json!(2),
            json!(3),
            json!(5),
            json!(10),
            json!(15),
            json!(20),
            json!(30),
            json!(60)
        ]
    );
    assert_eq!(
        option_values("视频参数_分段最低分钟"),
        vec![json!(0), json!(10), json!(20), json!(30), json!(60)]
    );
    assert_eq!(
        option_values("视频参数_编码器_类型"),
        vec![json!("未选择"), json!("视频"), json!("图片")]
    );

    // 编码器/音频编码器 options 来自 core 数据库（动态但确定）：分类 30、编码器 74、
    // 音频编码器 39 + 空项。
    assert_eq!(option_values("视频参数_编码器_分类名称").len(), 30);
    assert_eq!(option_values("视频参数_编码器_具体编码").len(), 74);
    assert_eq!(option_values("音频参数_编码器_代号").len(), 40);
    assert_eq!(option_values("音频参数_编码器_代号")[0], json!(""));
    assert_eq!(
        option_values("视频参数_编码器_分类名称")[0],
        json!("复制流")
    );
}

// ---------------------------------------------------------------------------
// 映射函数
// ---------------------------------------------------------------------------

#[test]
fn task_dto_state_mapping_is_snake_case() {
    // 任务状态 6 态。
    let states = [
        (TaskState::Pending, "pending"),
        (TaskState::Running, "running"),
        (TaskState::Paused, "paused"),
        (TaskState::Completed, "completed"),
        (TaskState::Stopped, "stopped"),
        (TaskState::Error, "error"),
    ];
    for (state, expected) in states {
        let summary = sample_summary(state, StepState::Pending);
        let dto = task_dto(&summary);
        assert_eq!(dto.state, expected, "任务状态映射");
        assert_eq!(dto.step_state, "pending");
    }

    // 步骤状态 5 态。
    let step_states = [
        (StepState::Pending, "pending"),
        (StepState::Running, "running"),
        (StepState::Completed, "completed"),
        (StepState::Stopped, "stopped"),
        (StepState::Error, "error"),
    ];
    for (step_state, expected) in step_states {
        let summary = sample_summary(TaskState::Running, step_state);
        let dto = task_dto(&summary);
        assert_eq!(dto.step_state, expected, "步骤状态映射");
    }

    // 8 个功能稳定 id。
    for feature in ALL_FFMPEG_FEATURES {
        let mut summary = sample_summary(TaskState::Running, StepState::Running);
        summary.feature = feature;
        let dto = task_dto(&summary);
        assert_eq!(dto.feature, feature.id());
    }

    // 字段映射 + 进度单位（percent ×100；size_kb ×1024；elapsed → ms）。
    let summary = sample_summary(TaskState::Running, StepState::Running);
    let dto = task_dto(&summary);
    assert_eq!(dto.id, "task-1");
    assert_eq!(dto.name, "示例任务");
    assert_eq!(dto.input, "/media/input.mp4");
    assert_eq!(dto.output, "/media/output.mp4");
    assert!(dto.output_auto_named);
    assert_eq!(dto.feature, "primary_encode");
    assert_eq!(dto.current_step, 0);
    assert_eq!(dto.step_count, 1);
    assert_eq!(dto.step_display, "编码");
    assert!(dto.allow_auto_start);
    assert!(!dto.manual_stop);
    assert!(!dto.disconnected);
    assert_eq!(dto.input_size, 2_097_152);
    assert_eq!(dto.elapsed_ms, 12_500);
    assert!(dto.executing);
    assert_eq!(dto.pid, Some(1234));
    assert_eq!(dto.revision, 3);
    assert_eq!(dto.step_commands, vec!["ffmpeg -i <输入文件> <输出文件>"]);
    assert_eq!(dto.command_line_args, None);
    assert_eq!(dto.progress.id, None);
    assert_eq!(dto.progress.state, None);
    assert_eq!(dto.progress.percent, Some(42.5));
    assert_eq!(dto.progress.speed, Some(1.5));
    assert_eq!(dto.progress.fps, None);
    assert_eq!(dto.progress.bitrate, Some(2500.0));
    assert_eq!(dto.progress.size_bytes, Some(1_048_576));
    assert_eq!(dto.progress.elapsed_ms, Some(12_500));
    assert_eq!(dto.failure, None);

    // `preset` 不进列表：序列化后的 TaskDto 不得出现 preset 键。
    let value = serde_json::to_value(&dto).expect("序列化 TaskDto");
    assert!(
        value.get("preset").is_none(),
        "TaskDto 不得包含 preset 字段"
    );
    assert!(value["progress"].get("id").is_none());
    assert!(value["progress"].get("state").is_none());

    // 失败摘要映射（SpawnFailed / StageExit）。
    let mut spawn_failed = sample_summary(TaskState::Error, StepState::Error);
    spawn_failed.failure = Some(TaskFailureSummary::SpawnFailed);
    let dto = task_dto(&spawn_failed);
    assert_eq!(dto.failure, Some(TaskFailureDto::SpawnFailed));
    assert_eq!(
        serde_json::to_value(TaskFailureDto::SpawnFailed).unwrap(),
        json!({"kind": "spawn_failed"})
    );

    let mut stage_exit = sample_summary(TaskState::Error, StepState::Error);
    stage_exit.failure = Some(TaskFailureSummary::StageExit {
        exit_code: Some(1),
        advice: "检查输入文件".to_owned(),
        key_log: Some("Invalid data found".to_owned()),
        stage_display: "编码".to_owned(),
        is_probe: false,
    });
    stage_exit.command_line_args = Some(vec!["-i".to_owned(), "/media/input.mp4".to_owned()]);
    let dto = task_dto(&stage_exit);
    assert_eq!(
        dto.failure,
        Some(TaskFailureDto::StageExit {
            exit_code: Some(1),
            advice: "检查输入文件".to_owned(),
            key_log: Some("Invalid data found".to_owned()),
            stage_display: "编码".to_owned(),
            is_probe: false,
        })
    );
    let value = serde_json::to_value(dto.failure.as_ref().unwrap()).expect("序列化失败摘要");
    assert_eq!(
        value,
        json!({
            "kind": "stage_exit",
            "exit_code": 1,
            "advice": "检查输入文件",
            "key_log": "Invalid data found",
            "stage_display": "编码",
            "is_probe": false,
        })
    );

    // 事件进度带 id/state。
    let progress = sample_progress();
    let event = task_progress_event_dto("task-1", TaskState::Paused, &progress, 999);
    assert_eq!(event.id.as_deref(), Some("task-1"));
    assert_eq!(event.state.as_deref(), Some("paused"));
    assert_eq!(event.percent, Some(42.5));
    assert_eq!(event.elapsed_ms, Some(999));
}

#[test]
fn log_entry_dto_assigns_seq_and_category() {
    let time = SystemTime::UNIX_EPOCH + Duration::from_secs(3723);
    let expected_time = format_wall_time_hms(time);
    assert_eq!(expected_time.len(), 8, "时间文本格式应为 HH:MM:SS");

    let make = |category: LogCategory, text: &str| LogEntry {
        seq: 999,
        time,
        stage: "编码".to_owned(),
        text: text.to_owned(),
        category,
        is_error: category == LogCategory::Error,
    };

    // 调用方分配的会话内序号覆盖 entry.seq。
    let dto = log_entry_dto(&make(LogCategory::Output, "frame=   10 fps=0.0"), 42);
    assert_eq!(dto.seq, 42);
    assert_eq!(dto.time, expected_time);
    assert_eq!(dto.category, "output");
    assert_eq!(dto.text, "frame=   10 fps=0.0");

    let cases = [
        (LogCategory::System, "system"),
        (LogCategory::Output, "output"),
        (LogCategory::Progress, "progress"),
        (LogCategory::Error, "error"),
    ];
    for (category, expected) in cases {
        let dto = log_entry_dto(&make(category, "示例"), 7);
        assert_eq!(dto.category, expected, "日志类别映射");
        let value = serde_json::to_value(&dto).expect("序列化 LogEntryDto");
        assert_eq!(
            value,
            json!({"seq": 7, "time": expected_time, "category": expected, "text": "示例"})
        );
        let keys: BTreeSet<&str> = value
            .as_object()
            .expect("对象")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, BTreeSet::from(["seq", "time", "category", "text"]));
    }
}

// ---------------------------------------------------------------------------
// 白名单与工具请求默认值
// ---------------------------------------------------------------------------

#[test]
fn settings_patch_whitelist_exact() {
    let expected = [
        "queue.concurrency",
        "queue.auto_start",
        "queue.refresh_interval_ms",
        "queue.log_keep",
        "queue.progress_log_keep",
        "queue.show_latest_log",
        "queue.log_performance",
        "queue.processor_affinity",
        "behavior.failed_output_delete",
        "behavior.play_finished_sound",
        "behavior.system_state_while_running",
        "behavior.task_name_obfuscation",
    ];
    assert_eq!(SETTINGS_PATCH_WHITELIST, expected);
    let unique: BTreeSet<&str> = SETTINGS_PATCH_WHITELIST.into_iter().collect();
    assert_eq!(unique.len(), 12);

    // SettingsWrite 序列化出的键必须与白名单逐项一致。
    let write = SettingsWrite {
        queue: Some(QueueSettingsWrite {
            concurrency: Some(4),
            auto_start: Some(true),
            refresh_interval_ms: Some(1000),
            log_keep: Some(500),
            progress_log_keep: Some(100),
            show_latest_log: Some(false),
            log_performance: Some(true),
            processor_affinity: Some("0,2".to_owned()),
        }),
        behavior: Some(BehaviorSettingsWrite {
            failed_output_delete: Some(1),
            play_finished_sound: Some(true),
            system_state_while_running: Some(1),
            task_name_obfuscation: Some(2),
        }),
    };
    let value = serde_json::to_value(&write).expect("序列化 SettingsWrite");
    let mut fields = Vec::new();
    for section in ["queue", "behavior"] {
        let object = value[section].as_object().expect("节对象");
        for key in object.keys() {
            fields.push(format!("{section}.{key}"));
        }
    }
    fields.sort();
    let mut expected_sorted: Vec<String> =
        expected.iter().map(|field| (*field).to_owned()).collect();
    expected_sorted.sort();
    assert_eq!(fields, expected_sorted, "SettingsWrite 键 = 白名单");

    // 合法局部请求可反序列化。
    let parsed: SettingsWrite =
        serde_json::from_value(json!({"queue": {"concurrency": 4, "auto_start": false}}))
            .expect("合法局部 PATCH");
    assert_eq!(parsed.queue.as_ref().unwrap().concurrency, Some(4));
    assert_eq!(parsed.queue.as_ref().unwrap().auto_start, Some(false));
    assert_eq!(parsed.behavior, None);

    // 非白名单/未知字段必须拒绝（路由映射为 422 settings_field_not_writable）。
    for invalid in [
        json!({"queue": {"self_recovery_enabled": true}}),
        json!({"ui": {"theme": "dark"}}),
        json!({"version": 2}),
        json!({"ffmpeg_versions": {}}),
        json!({"suppressed_notices": []}),
        json!({"snoozed_notices": {}}),
        json!({"custom_video_encoders": []}),
        json!({"behavior": {"unknown": true}}),
        json!({"queue": {"unknown": 1}}),
        json!({"unknown": {}}),
    ] {
        assert!(
            serde_json::from_value::<SettingsWrite>(invalid.clone()).is_err(),
            "非白名单键必须被拒绝：{invalid}"
        );
    }
}

#[test]
fn tool_request_defaults_roundtrip() {
    // 默认请求序列化为显式金样（独立期望，非自比较），且显式 JSON 可反序列化回默认请求。
    let concat_expected = json!({"files": [], "output": ""});
    assert_eq!(
        serde_json::to_value(ConcatRequest::default()).unwrap(),
        concat_expected
    );
    assert_eq!(
        serde_json::from_value::<ConcatRequest>(concat_expected.clone()).unwrap(),
        ConcatRequest::default()
    );

    let mux_expected = json!({"files": [], "output": ""});
    assert_eq!(
        serde_json::to_value(MuxRequest::default()).unwrap(),
        mux_expected
    );
    assert_eq!(
        serde_json::from_value::<MuxRequest>(mux_expected.clone()).unwrap(),
        MuxRequest::default()
    );

    let extract_expected = json!({"source": "", "output_dir": "", "targets": []});
    assert_eq!(
        serde_json::to_value(ExtractRequest::default()).unwrap(),
        extract_expected
    );
    assert_eq!(
        serde_json::from_value::<ExtractRequest>(extract_expected.clone()).unwrap(),
        ExtractRequest::default()
    );

    let quality_expected = json!({
        "reference": "",
        "candidates": [],
        "metrics": ["ssim", "vmaf", "xpsnr"],
        "subsample": 1,
        "pool": "mean",
        "start": 0.0,
        "vmaf_cuda": false,
        "sampling": true,
        "thresholds": {"psnr": 0.1, "ssim": 0.001, "vmaf": 0.1, "xpsnr": 0.1},
        "trim": false,
        "outliers": false,
        "preserve_existing": false
    });
    assert_eq!(
        serde_json::to_value(QualityRequest::default()).unwrap(),
        quality_expected
    );
    assert_eq!(
        serde_json::from_value::<QualityRequest>(quality_expected.clone()).unwrap(),
        QualityRequest::default()
    );

    let bitrate_expected = json!({
        "files": [],
        "precision": "per_second",
        "view": "both"
    });
    assert_eq!(
        serde_json::to_value(BitrateRequest::default()).unwrap(),
        bitrate_expected
    );
    assert_eq!(
        serde_json::from_value::<BitrateRequest>(bitrate_expected.clone()).unwrap(),
        BitrateRequest::default()
    );

    let whisper_expected = json!({
        "input": "",
        "audio_stream": null,
        "model": "",
        "language": "auto",
        "translate": false,
        "queue": 20,
        "gpu": "auto",
        "destination": "",
        "format": "srt",
        "max_len": 42,
        "vad_model": null,
        "vad_threshold": 0.5,
        "vad_min_speech_duration": 0.1,
        "vad_min_silence_duration": 0.5
    });
    assert_eq!(
        serde_json::to_value(WhisperRequest::default()).unwrap(),
        whisper_expected
    );
    assert_eq!(
        serde_json::from_value::<WhisperRequest>(whisper_expected.clone()).unwrap(),
        WhisperRequest::default()
    );

    let probe = serde_json::to_value(ToolProbeRequest::default()).unwrap();
    assert_eq!(probe, json!({"path": ""}));
    assert_eq!(
        serde_json::from_value::<ToolProbeRequest>(probe).unwrap(),
        ToolProbeRequest::default()
    );

    // 缺省字段 = 桌面工具页/core 默认。
    let quality = QualityRequest::default();
    assert_eq!(
        quality.metrics,
        vec![
            QualityMetricDto::Ssim,
            QualityMetricDto::Vmaf,
            QualityMetricDto::Xpsnr
        ],
        "默认与上游统一：抽样 SSIM/VMAF/XPSNR，PSNR 默认关闭"
    );
    assert_eq!(quality.subsample, 1);
    assert_eq!(quality.pool, VmafPoolDto::Mean);
    assert_eq!(quality.start, 0.0);
    assert_eq!(quality.model, None);
    assert!(!quality.vmaf_cuda);
    assert!(quality.sampling);
    assert_eq!(quality.thresholds.psnr, 0.1);
    assert_eq!(quality.thresholds.ssim, 0.001);
    assert_eq!(quality.thresholds.vmaf, 0.1);
    assert_eq!(quality.thresholds.xpsnr, 0.1);
    assert!(!quality.trim);
    assert_eq!(quality.head, None);
    assert_eq!(quality.tail, None);
    assert!(!quality.outliers);
    assert!(
        !quality.preserve_existing,
        "preserve_existing 缺省 false（plan 忽略、run 使用）"
    );
    assert_eq!(quality.seed, None);
    let metrics_value = serde_json::to_value(&quality.metrics).unwrap();
    assert_eq!(metrics_value, json!(["ssim", "vmaf", "xpsnr"]));

    let whisper = WhisperRequest::default();
    assert_eq!(whisper.language, WhisperLanguageDto::Auto);
    assert!(!whisper.translate);
    assert_eq!(whisper.queue, 20);
    assert_eq!(whisper.gpu, WhisperGpuDto::Auto);
    assert_eq!(whisper.format, WhisperFormatDto::Srt);
    assert_eq!(whisper.max_len, 42);
    assert_eq!(whisper.audio_stream, None);
    assert_eq!(whisper.vad_model, None);
    assert_eq!(whisper.vad_threshold, Some(0.5));
    assert_eq!(whisper.vad_min_speech_duration, Some(0.1));
    assert_eq!(whisper.vad_min_silence_duration, Some(0.5));

    let bitrate = BitrateRequest::default();
    assert_eq!(bitrate.precision, BitratePrecisionDto::PerSecond);
    assert_eq!(bitrate.view, BitrateViewDto::Both);

    // 缺省 JSON 字段也使用工具页默认（显式只给必填输入）。
    let minimal: QualityRequest =
        serde_json::from_value(json!({"reference": "/media/a.mp4"})).unwrap();
    assert_eq!(minimal.metrics.len(), 3);
    assert_eq!(minimal.subsample, 1);
    assert_eq!(minimal.pool, VmafPoolDto::Mean);
    assert!(minimal.sampling);
    assert!(!minimal.trim);
    assert_eq!(minimal.thresholds.ssim, 0.001);
    // 显式传旧字段（四项指标 + 关闭抽样）仍兼容并可回退全量。
    let legacy: QualityRequest = serde_json::from_value(json!({
        "reference": "/media/a.mp4",
        "metrics": ["psnr", "ssim", "vmaf", "xpsnr"],
        "sampling": false
    }))
    .unwrap();
    assert_eq!(legacy.metrics.len(), 4);
    assert!(!legacy.sampling);
    let minimal_whisper: WhisperRequest =
        serde_json::from_value(json!({"input": "/media/a.mp4"})).unwrap();
    assert_eq!(minimal_whisper.queue, 20);
    assert_eq!(minimal_whisper.max_len, 42);
    assert_eq!(minimal_whisper.vad_threshold, Some(0.5));

    // 统一请求枚举：以 `tool` 标签区分，六工具往返。
    let requests = [
        ("concat", ToolRequestDto::Concat(ConcatRequest::default())),
        ("mux", ToolRequestDto::Mux(MuxRequest::default())),
        (
            "extract",
            ToolRequestDto::Extract(ExtractRequest::default()),
        ),
        (
            "quality",
            ToolRequestDto::Quality(QualityRequest::default()),
        ),
        (
            "bitrate",
            ToolRequestDto::Bitrate(BitrateRequest::default()),
        ),
        (
            "whisper",
            ToolRequestDto::Whisper(WhisperRequest::default()),
        ),
    ];
    for (tool, request) in requests {
        assert_eq!(request.tool().as_str(), tool);
        let value = serde_json::to_value(&request).expect("序列化 ToolRequestDto");
        assert_eq!(value["tool"], tool);
        let roundtrip: ToolRequestDto =
            serde_json::from_value(value).expect("反序列化 ToolRequestDto");
        assert_eq!(roundtrip, request);
    }

    // 枚举字符串与 core/前端约定一致。
    assert_eq!(
        serde_json::to_value(ToolKind::Whisper).unwrap(),
        json!("whisper")
    );
    for kind in ToolKind::ALL {
        assert_eq!(serde_json::to_value(kind).unwrap(), json!(kind.as_str()));
    }
    assert_eq!(
        serde_json::to_value(ToolProgramDto::Ffmpeg).unwrap(),
        json!("ffmpeg")
    );
    assert_eq!(
        serde_json::to_value(ToolProgramDto::Ffprobe).unwrap(),
        json!("ffprobe")
    );
    assert_eq!(
        serde_json::to_value(ToolProgramDto::Whisper).unwrap(),
        json!("whisper")
    );
    assert_eq!(
        serde_json::to_value(WhisperLanguageDto::Zh).unwrap(),
        json!("zh")
    );
    assert_eq!(
        serde_json::to_value(WhisperFormatDto::Text).unwrap(),
        json!("text")
    );
    assert_eq!(
        serde_json::to_value(WhisperGpuDto::Disabled).unwrap(),
        json!("disabled")
    );
    assert_eq!(
        serde_json::to_value(WhisperGpuDto::Enabled { device: 1 }).unwrap(),
        json!({"enabled": {"device": 1}})
    );
    assert_eq!(
        serde_json::to_value(BitratePrecisionDto::PerKeyframe).unwrap(),
        json!("per_keyframe")
    );
    assert_eq!(
        serde_json::to_value(BitrateViewDto::AudioOnly).unwrap(),
        json!("audio_only")
    );
    assert_eq!(
        serde_json::to_value(VmafPoolDto::HarmonicMean).unwrap(),
        json!("harmonic_mean")
    );

    // ToolRunResponse：kind 标签枚举。
    let task = serde_json::to_value(ToolRunResponse::Task {
        task_id: "task-1".to_owned(),
    })
    .expect("序列化 run task");
    assert_eq!(task, json!({"kind": "task", "task_id": "task-1"}));
    let run = serde_json::to_value(ToolRunResponse::Run {
        run_id: "run-1".to_owned(),
    })
    .expect("序列化 run run");
    assert_eq!(run, json!({"kind": "run", "run_id": "run-1"}));
    assert_eq!(
        serde_json::from_value::<ToolRunResponse>(task).unwrap(),
        ToolRunResponse::Task {
            task_id: "task-1".to_owned()
        }
    );

    // 工具计划/运行 DTO 形状。
    let plan = serde_json::to_value(ToolPlanDto {
        name: "合并任务 120000".to_owned(),
        commands: vec![ToolCommandDto {
            program: ToolProgramDto::Ffmpeg,
            argv: vec![
                "-hide_banner".to_owned(),
                "-i".to_owned(),
                "<输入文件>".to_owned(),
            ],
            display: "ffmpeg -hide_banner -i <输入文件>".to_owned(),
            output: Some("/media/out.mp4".to_owned()),
        }],
        warnings: vec!["示例警告".to_owned()],
        errors: vec![],
    })
    .expect("序列化 ToolPlanDto");
    assert_eq!(
        plan,
        json!({
            "name": "合并任务 120000",
            "commands": [{
                "program": "ffmpeg",
                "argv": ["-hide_banner", "-i", "<输入文件>"],
                "display": "ffmpeg -hide_banner -i <输入文件>",
                "output": "/media/out.mp4",
            }],
            "warnings": ["示例警告"],
            "errors": [],
        })
    );
    let status = serde_json::to_value(ToolRunDto {
        id: "run-1".to_owned(),
        tool: ToolKind::Extract,
        state: ToolRunState::Running,
        progress: ToolRunProgressDto {
            percent: Some(12.5),
            message: Some("抽流中".to_owned()),
        },
        outputs: vec![],
        error: None,
        bitrate: None,
    })
    .expect("序列化 ToolRunDto");
    assert_eq!(
        status,
        json!({
            "id": "run-1",
            "tool": "extract",
            "state": "running",
            "progress": {"percent": 12.5, "message": "抽流中"},
            "outputs": [],
        })
    );
    // 运行中/非比特率运行不带 bitrate 字段（字段省略）；不承诺与旧服务端版本偏斜兼容。
    let minimal: ToolRunDto =
        serde_json::from_value(status.clone()).expect("缺少 bitrate 的运行状态应可反序列化");
    assert!(minimal.bitrate.is_none());
    for (state, expected) in [
        (ToolRunState::Running, "running"),
        (ToolRunState::Completed, "completed"),
        (ToolRunState::Failed, "failed"),
        (ToolRunState::Cancelled, "cancelled"),
    ] {
        assert_eq!(serde_json::to_value(state).unwrap(), json!(expected));
    }
}

// ---------------------------------------------------------------------------
// 产品副标题/路由常量
// ---------------------------------------------------------------------------

#[test]
fn product_subtitle_web_is_browser_specific() {
    assert_eq!(PRODUCT_SUBTITLE_WEB, "FFmpeg 图形界面（WebUI）");
    assert!(PRODUCT_SUBTITLE_WEB.contains("WebUI"));
    for forbidden in ["egui", "3FUI", "FFmpegFreeUI", "LakeUI", "原版"] {
        assert!(
            !PRODUCT_SUBTITLE_WEB.contains(forbidden),
            "Web 副标题不得包含「{forbidden}」：{PRODUCT_SUBTITLE_WEB}"
        );
    }
    // 与桌面副标题区分，且不冒充桌面形态。
    assert_ne!(PRODUCT_SUBTITLE_WEB, ffmpegfreeui_rs_core::PRODUCT_SUBTITLE);

    // API 版本常量与基路径一致。
    assert_eq!(API_VERSION, "v1");
    assert_eq!(API_BASE, "/api/v1");
    assert!(API_BASE.ends_with(API_VERSION));
}

#[test]
fn route_constants_match_frozen_table() {
    let expected = [
        (routes::HEALTHZ, "/healthz"),
        (routes::AUTH_LOGIN, "/api/v1/auth/login"),
        (routes::AUTH_LOGOUT, "/api/v1/auth/logout"),
        (routes::AUTH_SESSION, "/api/v1/auth/session"),
        (routes::SETTINGS, "/api/v1/settings"),
        (routes::FFMPEG, "/api/v1/ffmpeg"),
        (routes::FFMPEG_SCAN, "/api/v1/ffmpeg/scan"),
        (routes::FFMPEG_VERSIONS, "/api/v1/ffmpeg/versions"),
        (routes::FFMPEG_CAPABILITIES, "/api/v1/ffmpeg/capabilities"),
        (routes::PRESETS, "/api/v1/presets"),
        (routes::PRESETS_SCHEMA, "/api/v1/presets/schema"),
        (routes::PRESETS_PREVIEW, "/api/v1/presets/preview"),
        (routes::PRESETS_CLIP_PREVIEW, "/api/v1/presets/clip-preview"),
        (routes::PRESETS_IMPORT, "/api/v1/presets/import"),
        (routes::PRESETS_USER, "/api/v1/presets/user"),
        (routes::PRESETS_USER_ITEM, "/api/v1/presets/user/{name}"),
        (
            routes::PRESETS_COMMUNITY_ITEM,
            "/api/v1/presets/community/{name}",
        ),
        (
            routes::PRESETS_BUILTIN_ITEM,
            "/api/v1/presets/builtin/{name}",
        ),
        (
            routes::PRESETS_USER_COPY,
            "/api/v1/presets/user/{name}/copy",
        ),
        (
            routes::PRESETS_USER_RENAME,
            "/api/v1/presets/user/{name}/rename",
        ),
        (
            routes::PRESETS_USER_EXPORT,
            "/api/v1/presets/user/{name}/export",
        ),
        (routes::PRESETS_ORDER, "/api/v1/presets/order"),
        (routes::QUEUE, "/api/v1/queue"),
        (routes::QUEUE_FILES, "/api/v1/queue/files"),
        (routes::QUEUE_ACTIONS, "/api/v1/queue/actions"),
        (routes::QUEUE_ORDER, "/api/v1/queue/order"),
        (routes::QUEUE_RECOVERY, "/api/v1/queue/recovery"),
        (routes::TASK_ITEM, "/api/v1/tasks/{id}"),
        (routes::TASK_LOG, "/api/v1/tasks/{id}/log"),
        (routes::TASK_LOG_EXPORT, "/api/v1/tasks/{id}/log/export"),
        (routes::EVENTS, "/api/v1/events"),
        (routes::FS_ROOTS, "/api/v1/fs/roots"),
        (routes::FS_LIST, "/api/v1/fs/list"),
        (routes::MEDIA, "/api/v1/media"),
        (routes::TOOLS_CAPABILITIES, "/api/v1/tools/capabilities"),
        (routes::TOOLS_PROBE, "/api/v1/tools/probe"),
        (routes::TOOLS_PROBE_RAW, "/api/v1/tools/probe/raw"),
        (routes::TOOLS_TOOL_PLAN, "/api/v1/tools/{tool}/plan"),
        (routes::TOOLS_TOOL_RUN, "/api/v1/tools/{tool}/run"),
        (routes::TOOLS_RUN_ITEM, "/api/v1/tools/runs/{run_id}"),
        (
            routes::TOOLS_RUN_BITRATE_POINTS,
            "/api/v1/tools/runs/{run_id}/bitrate/files/{index}/points",
        ),
        (routes::QUALITY_PAGE, "/api/v1/quality/page"),
        (routes::QUALITY_PAGE_CONFIG, "/api/v1/quality/page/config"),
        (routes::QUALITY_PAGE_CLEAR, "/api/v1/quality/page/clear"),
        (routes::QUALITY_PAGE_REMOVE, "/api/v1/quality/page/remove"),
        (routes::MONITOR, "/api/v1/monitor"),
        (routes::BENCHMARK_RUNS, "/api/v1/benchmark/runs"),
        (routes::BENCHMARK_RUN_ITEM, "/api/v1/benchmark/runs/{id}"),
        (routes::ABOUT, "/api/v1/about"),
    ];
    for (actual, frozen) in expected {
        assert_eq!(actual, frozen, "路由常量与冻结表不一致");
    }
    // 除 /healthz 外全部位于 /api/v1 下。
    for (_, frozen) in expected {
        if frozen != "/healthz" {
            assert!(
                frozen.starts_with("/api/v1/"),
                "API 路由必须位于 /api/v1 下：{frozen}"
            );
        }
    }
    assert_eq!(
        routes::TOOL_NAMES,
        ["concat", "mux", "extract", "quality", "bitrate", "whisper"]
    );

    // 队列动作字符串固定。
    let actions: Vec<&str> = QueueAction::ALL
        .iter()
        .map(|action| action.as_str())
        .collect();
    assert_eq!(
        actions,
        [
            "start",
            "pause",
            "resume",
            "stop",
            "reset",
            "remove",
            "cancel_auto_start",
            "move_up",
            "move_down",
            "apply_preset"
        ]
    );
    for action in QueueAction::ALL {
        assert_eq!(
            serde_json::to_value(action).unwrap(),
            json!(action.as_str())
        );
    }
}

// ---------------------------------------------------------------------------
// 质量评测页持久化 API 契约（B 阶段）
// ---------------------------------------------------------------------------

#[test]
fn quality_page_dto_contract() {
    // GET 视图：四个字段恒出现（缺省为 null）。
    let view = QualityPageViewDto {
        document: None,
        active_run_id: None,
        evaluation_run_id: None,
        blocked: None,
    };
    assert_eq!(
        serde_json::to_value(&view).unwrap(),
        json!({
            "document": null,
            "active_run_id": null,
            "evaluation_run_id": null,
            "blocked": null
        })
    );
    let view = QualityPageViewDto {
        document: Some(json!({"version": 4})),
        active_run_id: Some("quality-1".to_owned()),
        evaluation_run_id: Some("quality-2".to_owned()),
        blocked: Some(QualityPageBlockedDto {
            reason: QualityPageBlockedReason::VersionNewer,
            message: "质量评测页面状态版本较新".to_owned(),
        }),
    };
    let value = serde_json::to_value(&view).unwrap();
    assert_eq!(value["blocked"]["reason"], json!("version_newer"));
    assert_eq!(value["active_run_id"], json!("quality-1"));
    assert_eq!(value["evaluation_run_id"], json!("quality-2"));
    assert_eq!(value["document"], json!({"version": 4}));
    assert_eq!(
        serde_json::from_value::<QualityPageViewDto>(value).unwrap(),
        view
    );
    for (reason, expected) in [
        (QualityPageBlockedReason::Corrupt, "corrupt"),
        (QualityPageBlockedReason::Invalid, "invalid"),
        (QualityPageBlockedReason::VersionNewer, "version_newer"),
    ] {
        assert_eq!(reason.as_str(), expected);
        assert_eq!(serde_json::to_value(reason).unwrap(), json!(expected));
        assert_eq!(QualityPageBlockedReason::from_core_reason(expected), reason);
    }
    assert_eq!(
        QualityPageBlockedReason::from_core_reason("unknown"),
        QualityPageBlockedReason::Invalid
    );

    // clear 请求：省略/null = 清除全部；path 仅接受字符串；未知字段拒绝。
    assert_eq!(
        serde_json::from_value::<QualityPageClearRequest>(json!({})).unwrap(),
        QualityPageClearRequest::default()
    );
    assert_eq!(
        serde_json::from_value::<QualityPageClearRequest>(json!({"path": null})).unwrap(),
        QualityPageClearRequest::default()
    );
    assert_eq!(
        serde_json::from_value::<QualityPageClearRequest>(json!({"path": "/media/a.mkv"}))
            .unwrap()
            .path,
        Some("/media/a.mkv".to_owned())
    );
    for invalid in [
        json!({"path": 5}),
        json!({"path": ["/media/a.mkv"]}),
        json!({"path": "/media/a.mkv", "action": "clear"}),
        json!([]),
    ] {
        assert!(
            serde_json::from_value::<QualityPageClearRequest>(invalid.clone()).is_err(),
            "非法 clear 请求应拒绝：{invalid}"
        );
    }

    // remove 请求：all=true 可省略 paths；paths 必须是字符串数组；未知字段拒绝。
    let all = serde_json::from_value::<QualityPageRemoveRequest>(json!({"all": true})).unwrap();
    assert!(all.all && all.paths.is_none());
    let paths = serde_json::from_value::<QualityPageRemoveRequest>(
        json!({"all": false, "paths": ["/media/a.mkv", "/media/b.mkv"]}),
    )
    .unwrap();
    assert!(!paths.all);
    assert_eq!(
        paths.paths,
        Some(vec!["/media/a.mkv".to_owned(), "/media/b.mkv".to_owned()])
    );
    let empty_paths =
        serde_json::from_value::<QualityPageRemoveRequest>(json!({"paths": []})).unwrap();
    assert_eq!(empty_paths.paths, Some(Vec::new()));
    for invalid in [
        json!({"all": "true"}),
        json!({"paths": "a.mkv"}),
        json!({"paths": [1]}),
        json!({"all": true, "paths": [], "extra": 1}),
        json!(null),
    ] {
        assert!(
            serde_json::from_value::<QualityPageRemoveRequest>(invalid.clone()).is_err(),
            "非法 remove 请求应拒绝：{invalid}"
        );
    }

    // run 请求的 preserve_existing 显式 true/false 均可反序列化。
    let preserved: QualityRequest =
        serde_json::from_value(json!({"reference": "/media/a.mp4", "preserve_existing": true}))
            .unwrap();
    assert!(preserved.preserve_existing);
}

// ---------------------------------------------------------------------------
// 队列快照金样
// ---------------------------------------------------------------------------

#[test]
fn queue_snapshot_sample_golden() {
    let snapshot = QueueSnapshotDto {
        tasks: vec![
            TaskDto {
                id: "t1".to_owned(),
                name: "示例任务".to_owned(),
                input: "/media/in.mp4".to_owned(),
                output: "/media/out.mp4".to_owned(),
                output_auto_named: true,
                feature: "primary_encode".to_owned(),
                state: "running".to_owned(),
                progress: TaskProgressDto {
                    percent: Some(42.5),
                    speed: Some(1.5),
                    fps: None,
                    bitrate: Some(2500.0),
                    size_bytes: Some(1_048_576),
                    elapsed_ms: Some(12_500),
                    ..TaskProgressDto::default()
                },
                current_step: 0,
                step_count: 1,
                step_display: "编码".to_owned(),
                step_state: "running".to_owned(),
                allow_auto_start: true,
                manual_stop: false,
                disconnected: false,
                input_size: 2_097_152,
                elapsed_ms: 12_500,
                executing: true,
                pid: Some(1234),
                revision: 3,
                step_commands: vec!["ffmpeg -i <输入文件> <输出文件>".to_owned()],
                failure: None,
                command_line_args: None,
            },
            TaskDto {
                id: "t2".to_owned(),
                name: "失败任务".to_owned(),
                input: "/media/bad.mp4".to_owned(),
                output: "/media/bad-out.mp4".to_owned(),
                output_auto_named: false,
                feature: "mux".to_owned(),
                state: "error".to_owned(),
                progress: TaskProgressDto {
                    percent: Some(0.0),
                    speed: Some(0.0),
                    fps: None,
                    bitrate: Some(0.0),
                    size_bytes: Some(0),
                    elapsed_ms: Some(1000),
                    ..TaskProgressDto::default()
                },
                current_step: -1,
                step_count: 2,
                step_display: String::new(),
                step_state: "error".to_owned(),
                allow_auto_start: false,
                manual_stop: true,
                disconnected: false,
                input_size: 0,
                elapsed_ms: 1000,
                executing: false,
                pid: None,
                revision: 7,
                step_commands: vec![],
                failure: Some(TaskFailureDto::StageExit {
                    exit_code: Some(1),
                    advice: "检查输入文件".to_owned(),
                    key_log: Some("Invalid data found".to_owned()),
                    stage_display: "编码".to_owned(),
                    is_probe: false,
                }),
                command_line_args: Some(vec!["-i".to_owned(), "/media/bad.mp4".to_owned()]),
            },
        ],
        auto_start: true,
        concurrency: 2,
        generated_at_unix_ms: 1_700_000_000_000,
    };

    // 字段名/顺序无关（Value 相等）、枚举值固定的金样。
    let golden = json!({
        "tasks": [
            {
                "id": "t1",
                "name": "示例任务",
                "input": "/media/in.mp4",
                "output": "/media/out.mp4",
                "output_auto_named": true,
                "feature": "primary_encode",
                "state": "running",
                "progress": {
                    "percent": 42.5,
                    "speed": 1.5,
                    "bitrate": 2500.0,
                    "size_bytes": 1048576,
                    "elapsed_ms": 12500
                },
                "current_step": 0,
                "step_count": 1,
                "step_display": "编码",
                "step_state": "running",
                "allow_auto_start": true,
                "manual_stop": false,
                "disconnected": false,
                "input_size": 2097152,
                "elapsed_ms": 12500,
                "executing": true,
                "pid": 1234,
                "revision": 3,
                "step_commands": ["ffmpeg -i <输入文件> <输出文件>"]
            },
            {
                "id": "t2",
                "name": "失败任务",
                "input": "/media/bad.mp4",
                "output": "/media/bad-out.mp4",
                "output_auto_named": false,
                "feature": "mux",
                "state": "error",
                "progress": {
                    "percent": 0.0,
                    "speed": 0.0,
                    "bitrate": 0.0,
                    "size_bytes": 0,
                    "elapsed_ms": 1000
                },
                "current_step": -1,
                "step_count": 2,
                "step_display": "",
                "step_state": "error",
                "allow_auto_start": false,
                "manual_stop": true,
                "disconnected": false,
                "input_size": 0,
                "elapsed_ms": 1000,
                "executing": false,
                "revision": 7,
                "step_commands": [],
                "failure": {
                    "kind": "stage_exit",
                    "exit_code": 1,
                    "advice": "检查输入文件",
                    "key_log": "Invalid data found",
                    "stage_display": "编码",
                    "is_probe": false
                },
                "command_line_args": ["-i", "/media/bad.mp4"]
            }
        ],
        "auto_start": true,
        "concurrency": 2,
        "generated_at_unix_ms": 1700000000000u64
    });

    let value = serde_json::to_value(&snapshot).expect("序列化队列快照");
    assert_eq!(value, golden, "队列快照金样漂移");

    // 金样也支持反序列化回 DTO（前端 fixtures 可复用）。
    let roundtrip: QueueSnapshotDto = serde_json::from_value(golden).expect("反序列化快照金样");
    assert_eq!(roundtrip, snapshot);

    // 列表项不得泄露预设全文；进度嵌套不带 id/state。
    assert!(value["tasks"][0].get("preset").is_none());
    assert!(value["tasks"][0]["progress"].get("id").is_none());
    assert!(value["tasks"][0]["progress"].get("state").is_none());
}

// ---------------------------------------------------------------------------
// 比特率终态摘要 / 分页协议
// ---------------------------------------------------------------------------

#[test]
fn tool_bitrate_terminal_summary_and_points_page_contract() {
    use ffmpegfreeui_rs_core::tools::bitrate::{BitrateAnalysis, BitratePoint};

    // 终态 `analysis` 只输出摘要字段（含 point_count，不含 points）。
    let summary = ToolBitrateAnalysisSummary {
        avg_kbps: 123.5,
        min_kbps: 0.0,
        max_kbps: 456.0,
        duration: 3.0,
        has_video: true,
        has_audio: true,
        point_count: 3,
    };
    let run = ToolRunDto {
        id: "bitrate-1".to_owned(),
        tool: ToolKind::Bitrate,
        state: ToolRunState::Completed,
        progress: ToolRunProgressDto::default(),
        outputs: vec![],
        error: None,
        bitrate: Some(ToolBitrateResultDto {
            files: vec![ToolBitrateFileDto {
                index: 0,
                selected: "v:0, a:0".to_owned(),
                available: "v:0, a:0".to_owned(),
                duration: 3.0,
                analysis: Some(summary.clone()),
                error: None,
                error_kind: None,
            }],
        }),
    };
    let value = serde_json::to_value(&run).expect("序列化终态运行");
    let analysis = &value["bitrate"]["files"][0]["analysis"];
    assert_eq!(
        *analysis,
        json!({
            "avg_kbps": 123.5,
            "min_kbps": 0.0,
            "max_kbps": 456.0,
            "duration": 3.0,
            "has_video": true,
            "has_audio": true,
            "point_count": 3,
        }),
        "终态 analysis 字段形状"
    );
    assert!(analysis.get("points").is_none(), "终态 DTO 不得输出 points");
    let roundtrip: ToolRunDto = serde_json::from_value(value).expect("终态运行可反序列化");
    assert_eq!(roundtrip, run);

    // 运行中/非 bitrate 仍省略 bitrate。
    let running = ToolRunDto {
        id: "bitrate-2".to_owned(),
        tool: ToolKind::Bitrate,
        state: ToolRunState::Running,
        progress: ToolRunProgressDto::default(),
        outputs: vec![],
        error: None,
        bitrate: None,
    };
    assert!(
        serde_json::to_value(&running)
            .expect("序列化运行中")
            .get("bitrate")
            .is_none()
    );

    // 摘要派生自完整分析；point_count 与 points 长度一致。
    let core_analysis = BitrateAnalysis {
        points: vec![BitratePoint {
            time: 0.0,
            kbps: 1.0,
            kilobits: 1.0,
            duration: 1.0,
            video_frames: 1,
            audio_packets: 0,
            keyframes: 0,
        }],
        avg_kbps: 1.0,
        min_kbps: 1.0,
        max_kbps: 1.0,
        duration: 1.0,
        has_video: true,
        has_audio: false,
    };
    let derived = ToolBitrateAnalysisSummary::from_analysis(&core_analysis);
    assert_eq!(derived.point_count, 1);
    assert_eq!(derived.avg_kbps, 1.0);
    assert!(derived.has_video && !derived.has_audio);

    // 分页页 DTO 字段形状。
    let page = ToolBitratePointsPageDto {
        offset: 2,
        limit: BITRATE_POINTS_PAGE_SIZE,
        total: 3,
        points: vec![BitratePoint {
            time: 2.0,
            kbps: 3.0,
            kilobits: 3.0,
            duration: 1.0,
            video_frames: 25,
            audio_packets: 48,
            keyframes: 1,
        }],
    };
    let value = serde_json::to_value(&page).expect("序列化点数页");
    assert_eq!(
        value,
        json!({
            "offset": 2,
            "limit": 8192,
            "total": 3,
            "points": [{
                "time": 2.0,
                "kbps": 3.0,
                "kilobits": 3.0,
                "duration": 1.0,
                "video_frames": 25,
                "audio_packets": 48,
                "keyframes": 1,
            }],
        })
    );
    let roundtrip: ToolBitratePointsPageDto =
        serde_json::from_value(value).expect("点数页可反序列化");
    assert_eq!(roundtrip, page);
    assert_eq!(BITRATE_POINTS_PAGE_SIZE, 8_192);
    assert_eq!(BITRATE_POINTS_PAGE_LIMIT_MAX, 8_192);

    // 满页 JSON 预算 < 2 MiB。
    let points: Vec<BitratePoint> = (0..BITRATE_POINTS_PAGE_SIZE)
        .map(|index| BitratePoint {
            time: index as f64,
            kbps: 1234.5678,
            kilobits: 1234.5,
            duration: 1.0,
            video_frames: 25,
            audio_packets: 48,
            keyframes: 1,
        })
        .collect();
    let full_page = ToolBitratePointsPageDto {
        offset: 0,
        limit: BITRATE_POINTS_PAGE_SIZE,
        total: BITRATE_POINTS_PAGE_SIZE,
        points,
    };
    let serialized = serde_json::to_string(&full_page).expect("序列化满页");
    assert!(
        serialized.len() < 2 * 1024 * 1024,
        "8192 点页 JSON 应小于 2 MiB（实际 {} 字节）",
        serialized.len()
    );

    // 新端点路由常量；错误码沿用既有集合（404/409/422）。
    assert_eq!(
        routes::TOOLS_RUN_BITRATE_POINTS,
        "/api/v1/tools/runs/{run_id}/bitrate/files/{index}/points"
    );
    for (code, status) in [
        (ErrorCode::RunNotFound, 404),
        (ErrorCode::NotFound, 404),
        (ErrorCode::Conflict, 409),
        (ErrorCode::InvalidRequest, 422),
    ] {
        assert_eq!(code.http_status(), status, "{code:?}");
    }
}
