//! 设置集成测试：设置持久化、自定义编码器兼容反序列化、3FUI 设置导入与校验。

#![allow(clippy::field_reassign_with_default)] // 集成测试里逐个设置字段更直观

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use ffmpegfreeui_rs_core::settings::{CustomVideoEncoder, DataPaths, QueueSettings, Settings};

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
fn settings_validation_keeps_missing_program_paths_and_clamps_concurrency() {
    let dir = unique_temp_dir("validate");
    let ffmpeg_file = dir.join("ffmpeg");
    std::fs::write(&ffmpeg_file, b"#!/bin/sh\n").expect("写临时 ffmpeg");

    let missing_ffprobe = if cfg!(windows) {
        r"C:\不存在\ffprobe".to_owned()
    } else {
        "/不存在/ffprobe".to_owned()
    };
    let mut settings = Settings::default();
    settings.queue.concurrency = 0;
    settings.paths.ffmpeg = ffmpeg_file.to_string_lossy().into_owned();
    settings.paths.ffprobe = missing_ffprobe.clone();
    settings.paths.work_dir = dir.to_string_lossy().into_owned();
    let warnings = settings.validate_and_fix();
    assert_eq!(settings.queue.concurrency, 1, "并发下限 clamp 到 1");
    assert_eq!(settings.paths.ffmpeg, ffmpeg_file.to_string_lossy());
    // 缺失的进程路径只提示、保留，避免移动盘暂时不可用时丢用户配置。
    assert_eq!(
        settings.paths.ffprobe, missing_ffprobe,
        "不存在的绝对路径应保留并在保存时提示"
    );
    assert!(
        warnings.iter().any(|warning| warning.contains("已保留")),
        "应给出保留提示：{warnings:?}"
    );
    assert_eq!(settings.paths.work_dir, dir.to_string_lossy());

    settings.queue.concurrency = 11;
    settings.validate_and_fix();
    assert_eq!(settings.queue.concurrency, 10, "并发上限 clamp 到 10");

    // 合法配置不需要修正
    settings.queue.concurrency = 3;
    settings.paths.ffprobe = String::new();
    assert!(settings.validate_and_fix().is_empty());

    std::fs::remove_dir_all(&dir).ok();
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
fn settings_from_3fui_json_migrates_font_and_alt_process_path() {
    // 3FUI 导入会校验路径存在性：用当前可执行文件/临时目录保证跨平台存在；
    // 3FUI 侧使用 `/` 分隔符，这里同样转换后再断言原样保留。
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
    assert_eq!(imported.settings.paths.ffmpeg, ffmpeg_path);
    assert_eq!(imported.settings.paths.work_dir, work_dir);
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
