//! 设置集成测试：设置持久化、自定义编码器兼容反序列化、3FUI 设置导入与校验。

#![allow(clippy::field_reassign_with_default)] // 集成测试里逐个设置字段更直观

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::settings::{
    CustomVideoEncoder, DataPaths, FfmpegVersionSettings, QueueSettings, SETTINGS_VERSION, Settings,
};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间早于 UNIX_EPOCH")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "ffmpegfreeui-rs-settings-it-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("创建测试临时目录");
    dir
}

#[test]
fn custom_encoders_accept_legacy_string_array() {
    // 3FUI Settings.json 的自定义视频编码器是纯字符串数组（无 UI 编辑器）
    let settings = Settings::from_json(
        r#"{
            "version": 1,
            "custom_video_encoders": ["libx264", "libx265"]
        }"#,
    )
    .expect("读取 3FUI 风格自定义编码器");
    assert_eq!(settings.custom_video_encoders.len(), 2);
    assert_eq!(
        settings.custom_video_encoders[0],
        CustomVideoEncoder::new("libx264", "libx264")
    );
    assert!(settings.custom_video_encoders[0].params.is_empty());

    // 新格式（对象数组）与混合数组都能读
    let settings = Settings::from_json(
        r#"{
            "custom_video_encoders": [
                {"display_name": "自定义 x264", "command_name": "libx264", "params": ["-preset", "medium"]},
                "libsvtav1"
            ]
        }"#,
    )
    .expect("混合数组");
    assert_eq!(settings.custom_video_encoders.len(), 2);
    assert_eq!(
        settings.custom_video_encoders[0].display_name,
        "自定义 x264"
    );
    assert_eq!(
        settings.custom_video_encoders[0].params,
        vec!["-preset".to_owned(), "medium".to_owned()]
    );
    assert_eq!(settings.custom_video_encoders[1].command_name, "libsvtav1");
}

#[test]
fn settings_validation_clamps_concurrency() {
    let mut settings = Settings::default();
    settings.queue.concurrency = 0;
    let _ = settings.validate_and_fix();
    assert_eq!(settings.queue.concurrency, 1, "并发下限 clamp 到 1");

    settings.queue.concurrency = 11;
    settings.validate_and_fix();
    assert_eq!(settings.queue.concurrency, 10, "并发上限 clamp 到 10");

    // 合法配置不需要修正
    settings.queue.concurrency = 3;
    assert!(settings.validate_and_fix().is_empty());
}

#[test]
fn settings_old_paths_are_ignored_without_reset() {
    let dir = unique_temp_dir("legacy-paths");
    let paths = DataPaths::from_root(&dir);
    // 旧 Settings.json：包含已移除的 paths（含工作目录），以及新模型字段。
    let json = r#"{
        "version": 1,
        "ui": {"font": "Noto Sans CJK SC"},
        "paths": {
            "ffmpeg": "/legacy/ffmpeg",
            "ffprobe": "/legacy/ffprobe",
            "ffplay": "/legacy/ffplay",
            "work_dir": "/legacy/work"
        },
        "ffmpeg_versions": {
            "custom_dirs": ["/opt/ffmpeg"],
            "feature_assignments": {"mux": "/opt/ffmpeg"}
        },
        "queue": {"concurrency": 7}
    }"#;
    std::fs::write(&paths.settings_file, json).expect("写旧设置文件");
    let mut loaded = paths.load_or_default();
    assert_eq!(
        loaded.queue.concurrency, 7,
        "旧 paths 不应使整份设置回退默认"
    );
    assert_eq!(loaded.ui.font, "Noto Sans CJK SC");
    assert_eq!(
        loaded.ffmpeg_versions.custom_dirs,
        vec!["/opt/ffmpeg".to_owned()]
    );
    assert_eq!(
        loaded.ffmpeg_versions.assigned_dir(FfmpegFeature::Mux),
        Some("/opt/ffmpeg")
    );
    loaded.validate_and_fix();
    assert_eq!(loaded.queue.concurrency, 7);
    // 旧 paths 不迁移、不回写。
    let text = loaded.to_json_pretty().expect("序列化设置");
    assert!(
        !text.contains("\"paths\""),
        "旧 paths 字段不应迁移/写回：{text}"
    );
    assert!(!text.contains("/legacy/ffmpeg"));

    // 旧 paths 类型损坏也只是未知字段被忽略，不影响其它字段解析。
    let tolerant = Settings::from_json(r#"{"paths":"broken","queue":{"concurrency":3}}"#)
        .expect("未知旧 paths 字段不应导致整份设置解析失败");
    assert_eq!(tolerant.queue.concurrency, 3);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn legacy_path_symbols_removed() {
    let settings_src = include_str!("../src/settings/mod.rs");
    for needle in [
        ["Path", "Settings"].concat(),
        ["pub ", "paths", ":"].concat(),
        ["reset_program", "_paths"].concat(),
        ["program_paths", "_are_empty"].concat(),
    ] {
        assert!(
            !settings_src.contains(&needle),
            "设置模块不应残留旧路径符号：{needle}"
        );
    }
    let ffmpeg_src = include_str!("../../platform/src/ffmpeg.rs");
    for needle in [
        [
            "pub use ",
            "ffmpegfreeui_rs_core::settings::Path",
            "Settings",
        ]
        .concat(),
        ["pub fn ", "resolve", "("].concat(),
        ["FfmpegError::", "NotFound"].concat(),
        ["FfmpegError::", "NotExecutable"].concat(),
        ["FfmpegError::", "FfprobeNotFound"].concat(),
    ] {
        assert!(
            !ffmpeg_src.contains(&needle),
            "平台 ffmpeg 模块不应残留旧路径解析：{needle}"
        );
    }
    let state_src = include_str!("../../ui/src/state.rs");
    for needle in [
        ["FfmpegPath", "Overrides"].concat(),
        ["ffmpeg_path", "_overrides"].concat(),
        ["session", "_paths"].concat(),
        ["session", "_settings"].concat(),
        ["with_ffmpeg_path", "_overrides"].concat(),
        ["Path", "Settings"].concat(),
    ] {
        assert!(
            !state_src.contains(&needle),
            "UI 状态不应残留旧路径/会话覆盖 shim：{needle}"
        );
    }
    assert!(
        state_src.contains("pub ffmpeg_paths: Option<FfmpegPaths>"),
        "AppState.ffmpeg_paths 必须保留为 Primary 解析结果"
    );
    let app_src = include_str!("../../ui/src/app.rs");
    for needle in [
        ["FfmpegPath", "Overrides"].concat(),
        ["path", "_overrides"].concat(),
        ["run_app_with_", "session_options"].concat(),
        ["run_app_with_prepared_", "session_options"].concat(),
    ] {
        assert!(
            !app_src.contains(&needle),
            "UI app 不应残留旧路径覆盖入口：{needle}"
        );
    }
    let lib_src = include_str!("../../ui/src/lib.rs");
    for needle in [
        ["FfmpegPath", "Overrides"].concat(),
        ["run_app_with_", "session_options"].concat(),
        ["run_app_with_prepared_", "session_options"].concat(),
    ] {
        assert!(
            !lib_src.contains(&needle),
            "UI lib 不应导出旧路径覆盖入口：{needle}"
        );
    }
    let main_src = include_str!("../../app/src/main.rs");
    for needle in [
        ["ffmpeg_path", "_overrides"].concat(),
        ["settings_with_path", "_overrides"].concat(),
        ["resolve_ffmpeg", "("].concat(),
    ] {
        assert!(
            !main_src.contains(&needle),
            "main 不应残留旧路径覆盖/旧解析：{needle}"
        );
    }
    for (name, src) in [
        (
            "service queue_wiring",
            include_str!("../../service/src/queue/wiring.rs"),
        ),
        (
            "service runtime",
            include_str!("../../service/src/runtime.rs"),
        ),
        (
            "ui_queue_bridge",
            include_str!("../../app/src/ui_queue_bridge.rs"),
        ),
        (
            "service queue_bridge",
            include_str!("../../service/src/queue/bridge.rs"),
        ),
    ] {
        assert!(
            !src.contains(&["settings.", "paths"].concat()),
            "{name} 不应残留旧设置路径引用"
        );
    }
}

#[test]
fn settings_persistence_roundtrips_custom_encoders_and_font() {
    let dir = unique_temp_dir("persist");
    let paths = DataPaths::from_root(&dir);
    let mut settings = Settings::default();
    settings.ui.font = "Noto Sans CJK SC".to_owned();
    settings.queue = QueueSettings {
        concurrency: 3,
        ..QueueSettings::default()
    };
    settings.custom_video_encoders = vec![
        CustomVideoEncoder::new("x264 自定义", "libx264"),
        CustomVideoEncoder {
            display_name: "SVT 自定义".to_owned(),
            command_name: "libsvtav1".to_owned(),
            params: vec!["-preset".to_owned(), "6".to_owned()],
        },
    ];

    paths.save_atomic(&settings).expect("原子保存设置");
    let loaded = paths.load_or_default();
    assert_eq!(loaded, settings);
    assert_eq!(loaded.ui.font, "Noto Sans CJK SC");
    assert_eq!(loaded.custom_video_encoders, settings.custom_video_encoders);

    // 3FUI 旧格式文件也能直接 load_or_default
    std::fs::write(
        &paths.settings_file,
        br#"{"custom_video_encoders": ["libx264"]}"#,
    )
    .expect("写 3FUI 风格设置文件");
    let legacy = paths.load_or_default();
    assert_eq!(legacy.custom_video_encoders.len(), 1);
    assert_eq!(legacy.custom_video_encoders[0].command_name, "libx264");
    assert!(legacy.ui.font.is_empty(), "缺失字段使用默认值");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn settings_from_3fui_json_migrates_font_and_warns_removed_path_keys() {
    // 3FUI 旧字段「替代进程文件名」「工作目录」不再导入为旧路径/工作目录；
    // 只需给出移除警告，其它已迁移/未知字段行为保持不变。
    let ffmpeg_path = std::env::current_exe()
        .expect("当前可执行文件")
        .to_string_lossy()
        .replace('\\', "/");
    let work_dir = std::env::temp_dir().to_string_lossy().replace('\\', "/");
    let text = format!(
        "\u{feff}{{\"字体\":\"Microsoft YaHei UI\",\"替代进程文件名\":\"{ffmpeg_path}\",\"工作目录\":\"{work_dir}\",\"图形DX抗锯齿\":1,\"窗口样式\":2}}"
    );
    let imported = Settings::from_3fui_settings_json(&text).expect("导入 3FUI 设置");
    assert_eq!(imported.settings.ui.font, "Microsoft YaHei UI");
    assert!(
        imported
            .warnings
            .iter()
            .any(|warning| warning.contains("替代进程文件名") && warning.contains("已移除")),
        "应警告替代进程文件名已移除：{:?}",
        imported.warnings
    );
    assert!(
        imported
            .warnings
            .iter()
            .any(|warning| warning.contains("工作目录") && warning.contains("已移除")),
        "应警告工作目录已移除：{:?}",
        imported.warnings
    );
    assert!(
        imported
            .warnings
            .iter()
            .any(|warning| warning.contains("FFmpeg 版本管理")),
        "应提示到 FFmpeg 版本管理配置：{:?}",
        imported.warnings
    );
    assert!(
        imported
            .warnings
            .iter()
            .any(|warning| warning.contains("图形DX抗锯齿"))
    );
    assert!(
        imported
            .warnings
            .iter()
            .any(|warning| warning.contains("窗口样式"))
    );
    assert!(Settings::from_3fui_settings_json("{ 坏 JSON").is_err());
}

#[test]
fn ffmpeg_version_settings_assignment_fallback_and_reset() {
    let mut settings = FfmpegVersionSettings::default();
    assert!(settings.custom_dirs.is_empty());
    assert!(settings.feature_assignments.is_empty());
    assert_eq!(settings.assigned_dir(FfmpegFeature::PrimaryEncode), None);
    assert_eq!(
        settings.assigned_dir_with_fallback(FfmpegFeature::MediaInfo),
        None
    );

    settings.set_feature_dir(FfmpegFeature::Quality, Some("/opt/vmaf"));
    assert_eq!(
        settings.assigned_dir(FfmpegFeature::Quality),
        Some("/opt/vmaf")
    );
    assert_eq!(
        settings.assigned_dir_with_fallback(FfmpegFeature::Quality),
        Some("/opt/vmaf")
    );
    assert_eq!(
        settings.assigned_dir_with_fallback(FfmpegFeature::Mux),
        None
    );

    settings.set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/opt/ffmpeg-8"));
    // assigned_dir 只查显式绑定；非主要编码功能未显式绑定时回退主要编码任务目录。
    assert_eq!(settings.assigned_dir(FfmpegFeature::MediaInfo), None);
    assert_eq!(
        settings.assigned_dir_with_fallback(FfmpegFeature::MediaInfo),
        Some("/opt/ffmpeg-8")
    );
    assert_eq!(
        settings.assigned_dir_with_fallback(FfmpegFeature::DebugPlayer),
        Some("/opt/ffmpeg-8")
    );
    assert_eq!(
        settings.assigned_dir_with_fallback(FfmpegFeature::PrimaryEncode),
        Some("/opt/ffmpeg-8")
    );
    // 显式分配优先于回退。
    assert_eq!(
        settings.assigned_dir_with_fallback(FfmpegFeature::Quality),
        Some("/opt/vmaf")
    );

    // 空白/None 解除分配；不校验目录存在性。
    settings.set_feature_dir(FfmpegFeature::Quality, Some("   "));
    assert_eq!(settings.assigned_dir(FfmpegFeature::Quality), None);
    assert_eq!(
        settings.assigned_dir_with_fallback(FfmpegFeature::Quality),
        Some("/opt/ffmpeg-8")
    );
    settings.set_feature_dir(FfmpegFeature::MediaInfo, Some("/does/not/exist"));
    assert_eq!(
        settings.assigned_dir(FfmpegFeature::MediaInfo),
        Some("/does/not/exist")
    );
    settings.set_feature_dir(FfmpegFeature::MediaInfo, None);
    assert_eq!(settings.assigned_dir(FfmpegFeature::MediaInfo), None);
    assert_eq!(
        settings.feature_assignments.len(),
        1,
        "只有主要编码任务仍有显式分配"
    );

    // 自定义目录：空白忽略、按路径相等规则去重（含末尾分隔符）。
    settings.add_custom_dir("   ");
    assert!(settings.custom_dirs.is_empty());
    settings.add_custom_dir("/opt/ffmpeg-8");
    settings.add_custom_dir("/opt/ffmpeg-8/");
    assert_eq!(settings.custom_dirs, vec!["/opt/ffmpeg-8".to_owned()]);
    settings.add_custom_dir("/opt/vmaf");
    assert_eq!(
        settings.custom_dirs,
        vec!["/opt/ffmpeg-8".to_owned(), "/opt/vmaf".to_owned()]
    );

    // 设置顺序：传入顺序为前缀，剩余既有项按原顺序追加；无变化返回 false。
    assert!(!settings.set_custom_order(&["/opt/ffmpeg-8".to_owned(), "/opt/vmaf".to_owned()]));
    assert!(settings.set_custom_order(&["/opt/vmaf".to_owned()]));
    assert_eq!(
        settings.custom_dirs,
        vec!["/opt/vmaf".to_owned(), "/opt/ffmpeg-8".to_owned()]
    );
    assert!(!settings.set_custom_order(&["/opt/vmaf".to_owned(), "/opt/ffmpeg-8".to_owned()]));
    assert!(settings.set_custom_order(&["/opt/other".to_owned(), "/opt/vmaf".to_owned()]));
    assert_eq!(
        settings.custom_dirs,
        vec![
            "/opt/other".to_owned(),
            "/opt/vmaf".to_owned(),
            "/opt/ffmpeg-8".to_owned()
        ]
    );

    // 重置单个目录的功能分配：只清绑定，不动自定义目录列表；无变化返回 false。
    settings.set_feature_dir(FfmpegFeature::Mux, Some("/opt/ffmpeg-8/"));
    assert!(settings.reset_dir_features("/opt/ffmpeg-8"));
    assert_eq!(settings.assigned_dir(FfmpegFeature::PrimaryEncode), None);
    assert_eq!(settings.assigned_dir(FfmpegFeature::Mux), None);
    assert!(!settings.reset_dir_features("/opt/ffmpeg-8"));
    assert_eq!(settings.custom_dirs.len(), 3, "重置功能不应移除自定义目录");

    // 移除自定义目录：同时清理指向该目录的全部功能分配，不删除其它目录的分配。
    settings.set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/opt/other"));
    settings.set_feature_dir(FfmpegFeature::Quality, Some("/opt/vmaf"));
    settings.remove_custom_dir("/opt/other/");
    assert!(settings.custom_dirs.iter().all(|dir| dir != "/opt/other"));
    assert_eq!(settings.assigned_dir(FfmpegFeature::PrimaryEncode), None);
    assert_eq!(
        settings.assigned_dir(FfmpegFeature::Quality),
        Some("/opt/vmaf")
    );
    assert_eq!(
        settings.custom_dirs,
        vec!["/opt/vmaf".to_owned(), "/opt/ffmpeg-8".to_owned()]
    );

    // 平台路径相等规则：Unix 大小写敏感；Windows 忽略大小写。
    settings.add_custom_dir("/opt/Case");
    if cfg!(windows) {
        settings.add_custom_dir("/opt/case");
        assert_eq!(
            settings
                .custom_dirs
                .iter()
                .filter(|dir| dir.eq_ignore_ascii_case("/opt/case"))
                .count(),
            1
        );
    } else {
        settings.add_custom_dir("/opt/case");
        assert!(settings.custom_dirs.iter().any(|dir| dir == "/opt/Case"));
        assert!(settings.custom_dirs.iter().any(|dir| dir == "/opt/case"));
    }
}

#[test]
fn settings_field_tolerance_does_not_reset_whole_file() {
    // ffmpeg_versions 缺失/非法（非对象、null、数组或内部字段类型错误）都不应让整份设置回退默认。
    for bad in [
        r#""ffmpeg_versions": "not-an-object""#,
        r#""ffmpeg_versions": 42"#,
        r#""ffmpeg_versions": null"#,
        r#""ffmpeg_versions": ["/opt/ffmpeg"]"#,
        r#""ffmpeg_versions": {"custom_dirs": "bad", "feature_assignments": ["bad"]}"#,
        r#""ffmpeg_versions": {"custom_dirs": null, "feature_assignments": null}"#,
    ] {
        let json = format!(
            r#"{{"version":1,"ui":{{"font":"保留字体"}},"queue":{{"concurrency":4,"self_recovery_enabled":false}},{bad}}}"#
        );
        let settings = Settings::from_json(&json).expect("字段级容错不应使整份设置解析失败");
        assert_eq!(settings.version, 1, "加载时不改写版本：{bad}");
        assert_eq!(settings.ui.font, "保留字体", "{bad}");
        assert_eq!(settings.queue.concurrency, 4, "{bad}");
        assert!(!settings.queue.self_recovery_enabled, "{bad}");
        assert_eq!(
            settings.ffmpeg_versions,
            FfmpegVersionSettings::default(),
            "{bad}"
        );
    }

    // 内部字段逐项容错：非字符串/空项跳过并保持原顺序；非字符串分配值跳过；未知键保留。
    let json = r#"{
        "ui": {"font": "保留字体"},
        "queue": {"concurrency": 4},
        "ffmpeg_versions": {
            "custom_dirs": ["/opt/ffmpeg-8", 123, "", "  ", null, "/opt/vmaf"],
            "feature_assignments": {
                "primary_encode": "/opt/ffmpeg-8",
                "quality": "   ",
                "unknown_feature": "/opt/future",
                "media_info": 7,
                "concat": null
            }
        }
    }"#;
    let settings = Settings::from_json(json).expect("字段级容错");
    assert_eq!(settings.ui.font, "保留字体");
    assert_eq!(settings.queue.concurrency, 4);
    assert_eq!(
        settings.ffmpeg_versions.custom_dirs,
        vec!["/opt/ffmpeg-8".to_owned(), "/opt/vmaf".to_owned()],
        "跳过非字符串/空项并保持原顺序"
    );
    assert_eq!(
        settings
            .ffmpeg_versions
            .assigned_dir(FfmpegFeature::PrimaryEncode),
        Some("/opt/ffmpeg-8")
    );
    assert_eq!(
        settings
            .ffmpeg_versions
            .assigned_dir(FfmpegFeature::Quality),
        None,
        "空白值视为未分配"
    );
    assert_eq!(
        settings
            .ffmpeg_versions
            .feature_assignments
            .get("unknown_feature")
            .map(String::as_str),
        Some("/opt/future"),
        "未知键保留"
    );
    assert!(
        !settings
            .ffmpeg_versions
            .feature_assignments
            .contains_key("media_info")
    );
    assert!(
        !settings
            .ffmpeg_versions
            .feature_assignments
            .contains_key("concat")
    );

    // validate_and_fix：写版本 2；移除空白已知功能键；保留未知键与自定义目录原顺序；不产生旧路径警告。
    let mut settings = Settings::from_json(
        r#"{
            "version": 1,
            "ffmpeg_versions": {
                "custom_dirs": ["/opt/b", "/opt/a"],
                "feature_assignments": {
                    "primary_encode": "/opt/a",
                    "quality": "  ",
                    "unknown_feature": "/opt/x",
                    "mux": ""
                }
            }
        }"#,
    )
    .expect("旧版本设置");
    let warnings = settings.validate_and_fix();
    assert_eq!(SETTINGS_VERSION, 2);
    assert_eq!(settings.version, SETTINGS_VERSION);
    assert_eq!(
        settings.ffmpeg_versions.custom_dirs,
        vec!["/opt/b".to_owned(), "/opt/a".to_owned()],
        "保持原顺序原值"
    );
    assert_eq!(
        settings
            .ffmpeg_versions
            .assigned_dir(FfmpegFeature::PrimaryEncode),
        Some("/opt/a")
    );
    assert_eq!(
        settings
            .ffmpeg_versions
            .feature_assignments
            .get("unknown_feature")
            .map(String::as_str),
        Some("/opt/x"),
        "未知键保留"
    );
    assert!(
        !settings
            .ffmpeg_versions
            .feature_assignments
            .contains_key("quality")
    );
    assert!(
        !settings
            .ffmpeg_versions
            .feature_assignments
            .contains_key("mux")
    );
    assert!(
        warnings.is_empty(),
        "新字段/managed 设置不产生存在性或旧路径警告：{warnings:?}"
    );

    // 经 DataPaths 真实读取：坏字段只影响自己，其余字段保留（整份文件不回退默认）。
    let dir = unique_temp_dir("field-tolerance");
    let paths = DataPaths::from_root(&dir);
    std::fs::write(
        &paths.settings_file,
        r#"{"ui":{"font":"保留字体"},"queue":{"concurrency":4},"ffmpeg_versions":"bad"}"#
            .as_bytes(),
    )
    .expect("写坏字段设置文件");
    let loaded = paths.load_or_default();
    assert_eq!(loaded.ui.font, "保留字体");
    assert_eq!(loaded.queue.concurrency, 4);
    assert_eq!(loaded.ffmpeg_versions, FfmpegVersionSettings::default());
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn import_3fui_maps_ffmpeg_versions_and_warns_removed_keys() {
    let json = r#"{
        "FFmpeg自定义目录": [" /opt/ffmpeg-8 ", 7, "", "  ", null, "/opt/vmaf"],
        "FFmpeg功能分配": {
            "主要编码任务": "/opt/ffmpeg-8",
            "质量评测": " /opt/vmaf ",
            "媒体信息": "   ",
            "bitrate": "/opt/ffmpeg-8",
            "未知功能": "/opt/x",
            "调试播放器": 9
        },
        "替代进程文件名": "/old/ffmpeg",
        "工作目录": "/old/work",
        "启用编码队列自恢复": false
    }"#;
    let imported = Settings::from_3fui_settings_json(json).expect("导入 3FUI 设置");
    let settings = &imported.settings;
    assert_eq!(
        settings.ffmpeg_versions.custom_dirs,
        vec!["/opt/ffmpeg-8".to_owned(), "/opt/vmaf".to_owned()],
        "仅取字符串项、按原顺序；不检查存在性"
    );
    assert_eq!(
        settings
            .ffmpeg_versions
            .assigned_dir(FfmpegFeature::PrimaryEncode),
        Some("/opt/ffmpeg-8")
    );
    assert_eq!(
        settings
            .ffmpeg_versions
            .assigned_dir(FfmpegFeature::Quality),
        Some("/opt/vmaf"),
        "目录值 trim 后保存"
    );
    assert_eq!(
        settings
            .ffmpeg_versions
            .assigned_dir(FfmpegFeature::Bitrate),
        Some("/opt/ffmpeg-8"),
        "功能分配也接受本项目稳定 id 作为宽容输入"
    );
    assert_eq!(
        settings
            .ffmpeg_versions
            .assigned_dir(FfmpegFeature::MediaInfo),
        None,
        "空白值视为未分配"
    );
    assert!(
        !settings
            .ffmpeg_versions
            .feature_assignments
            .contains_key("debug_player"),
        "非字符串分配值忽略"
    );
    assert!(
        !settings
            .ffmpeg_versions
            .feature_assignments
            .keys()
            .any(|key| key == "未知功能"),
        "未知功能名忽略且不写入"
    );
    assert!(!settings.queue.self_recovery_enabled);

    let has = |needle: &str| imported.warnings.iter().any(|w| w.contains(needle));
    assert!(
        has("替代进程文件名") && has("已移除") && has("FFmpeg 版本管理"),
        "应提示替代进程文件名已移除并指向版本管理：{:?}",
        imported.warnings
    );
    assert!(
        has("工作目录") && has("已移除"),
        "应提示工作目录已移除：{:?}",
        imported.warnings
    );
    assert!(has("未知功能"), "未知功能名应警告：{:?}", imported.warnings);
    assert!(
        has("调试播放器") || has("不是字符串"),
        "非字符串功能目录应警告：{:?}",
        imported.warnings
    );
    assert!(
        has("FFmpeg自定义目录"),
        "非字符串自定义目录项应警告：{:?}",
        imported.warnings
    );
    for key in [
        "FFmpeg自定义目录",
        "FFmpeg功能分配",
        "替代进程文件名",
        "工作目录",
        "启用编码队列自恢复",
    ] {
        assert!(
            !imported
                .warnings
                .iter()
                .any(|warning| warning.contains("没有对应项") && warning.contains(key)),
            "已识别键不应报「没有对应项」：{key}：{:?}",
            imported.warnings
        );
    }

    // 类型错误：给警告并保持默认，不中断导入。
    let imported = Settings::from_3fui_settings_json(
        r#"{"FFmpeg自定义目录":"not-array","FFmpeg功能分配":42,"启用编码队列自恢复":"关闭","字体":"保留字体"}"#,
    )
    .expect("容忍类型错误");
    assert!(imported.settings.ffmpeg_versions.custom_dirs.is_empty());
    assert!(
        imported
            .settings
            .ffmpeg_versions
            .feature_assignments
            .is_empty()
    );
    assert_eq!(imported.settings.ui.font, "保留字体");
    assert!(imported.settings.queue.self_recovery_enabled);
    for key in ["FFmpeg自定义目录", "FFmpeg功能分配", "启用编码队列自恢复"] {
        assert!(
            imported
                .warnings
                .iter()
                .any(|warning| warning.contains(key)),
            "类型错误应警告：{key}：{:?}",
            imported.warnings
        );
    }

    // 没有新字段的旧 3FUI 配置：新字段保持默认，不产生缺失/未知警告。
    let imported =
        Settings::from_3fui_settings_json(r#"{"字体":"Microsoft YaHei UI"}"#).expect("旧配置");
    assert!(imported.settings.ffmpeg_versions.custom_dirs.is_empty());
    assert!(
        imported
            .settings
            .ffmpeg_versions
            .feature_assignments
            .is_empty()
    );
    assert!(imported.settings.queue.self_recovery_enabled);
    assert!(
        imported.warnings.is_empty(),
        "旧配置无新字段不应告警：{:?}",
        imported.warnings
    );
}

#[test]
fn queue_self_recovery_defaults_true_and_imports() {
    assert!(Settings::default().queue.self_recovery_enabled);
    assert!(QueueSettings::default().self_recovery_enabled);
    // 旧配置缺字段 → 默认 true。
    let legacy =
        Settings::from_json(r#"{"version":1,"queue":{"concurrency":2}}"#).expect("旧设置应可加载");
    assert!(legacy.queue.self_recovery_enabled);
    assert_eq!(legacy.queue.concurrency, 2);
    // 显式关闭/开启可读写并往返。
    let disabled =
        Settings::from_json(r#"{"queue":{"self_recovery_enabled":false}}"#).expect("关闭开关");
    assert!(!disabled.queue.self_recovery_enabled);
    let json = disabled.to_json_pretty().expect("序列化设置");
    let value: serde_json::Value = serde_json::from_str(&json).expect("设置 JSON");
    assert_eq!(value["queue"]["self_recovery_enabled"], false);
    assert!(
        !Settings::from_json(&json)
            .expect("往返")
            .queue
            .self_recovery_enabled
    );
    assert!(
        Settings::from_json("{}")
            .expect("空设置")
            .queue
            .self_recovery_enabled
    );

    // 3FUI 导入：`启用编码队列自恢复` → 同字段；不报「没有对应项」。
    let imported =
        Settings::from_3fui_settings_json(r#"{"启用编码队列自恢复": false}"#).expect("导入开关");
    assert!(!imported.settings.queue.self_recovery_enabled);
    assert!(
        imported.warnings.is_empty(),
        "已识别字段不应告警：{:?}",
        imported.warnings
    );
    let imported =
        Settings::from_3fui_settings_json(r#"{"启用编码队列自恢复": true}"#).expect("导入开关");
    assert!(imported.settings.queue.self_recovery_enabled);
    assert!(imported.warnings.is_empty());
    // 类型错误：警告并保持默认 true，不丢其它设置。
    let imported = Settings::from_3fui_settings_json(
        r#"{"启用编码队列自恢复":"关闭","字体":"保留字体","queue":{"concurrency":3}}"#,
    )
    .expect("容忍类型错误");
    assert!(imported.settings.queue.self_recovery_enabled);
    assert_eq!(imported.settings.ui.font, "保留字体");
    assert!(
        imported
            .warnings
            .iter()
            .any(|warning| warning.contains("启用编码队列自恢复")),
        "类型错误应警告：{:?}",
        imported.warnings
    );
    // null/缺失视为未设置，保持默认 true 且不告警。
    for text in [
        r#"{"启用编码队列自恢复": null}"#,
        r#"{"FFmpeg自定义目录": null, "FFmpeg功能分配": null}"#,
    ] {
        let imported = Settings::from_3fui_settings_json(text).expect("null 容错");
        assert!(imported.settings.queue.self_recovery_enabled);
        assert!(
            imported.warnings.is_empty(),
            "null 新字段不应告警：{text}：{:?}",
            imported.warnings
        );
    }
}
