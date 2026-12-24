//! 预设域跨文件集成测试：3FUI fixture 导入导出、内置预设、规范化与存储端到端。

#![allow(clippy::field_reassign_with_default)] // 集成测试里逐个设置字段更直观

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use ffmpegfreeui_rs_core::preset::builtin::builtin_presets;
use ffmpegfreeui_rs_core::preset::io::{PresetError, PresetIo, PresetStore};
use ffmpegfreeui_rs_core::preset::normalize::normalize;
use ffmpegfreeui_rs_core::preset::{PRESET_FIELD_KEYS, PresetV6};

fn unique_temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间早于 UNIX_EPOCH")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "ffmpegfreeui-rs-preset-it-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("创建测试临时目录");
    dir
}

#[test]
fn fixtures_import_export_roundtrip_via_public_api() {
    for text in [
        include_str!("fixtures/3fui_minimal.json"),
        include_str!("fixtures/3fui_full_clean.json"),
        include_str!("fixtures/3fui_dirty.json"),
    ] {
        let preset = PresetIo::from_str_3fui(text).expect("3FUI fixture 应能导入");
        // 导入后必须是规范化状态（与 3FUI 初始化空集合 后一致）
        let mut normalized = preset.clone();
        normalize(&mut normalized);
        assert_eq!(normalized, preset, "导入后应已规范化且幂等");
        // 导出 → 再导入应稳定
        let exported = PresetIo::to_json_pretty(&preset);
        let again = PresetIo::from_str_3fui(&exported).expect("导出后再导入");
        assert_eq!(again, preset);
    }

    // dirty fixture：null 归一 + 旧字段迁移 + BOM
    let dirty = include_str!("fixtures/3fui_dirty.json");
    let preset = PresetIo::from_str_3fui(dirty).expect("脏 fixture");
    assert!(preset.custom_video_filters.is_empty());
    assert!(preset.custom_audio_filters.is_empty());
    assert!(!preset.filter_order.is_empty());
    assert!(!preset.extra.is_empty(), "未知字段应保留在 extra");
}

#[test]
fn preset_field_keys_cover_all_3fui_fields() {
    assert_eq!(
        PRESET_FIELD_KEYS.len(),
        191,
        "3FUI 预设根属性共 191 个（新增两分段字段）"
    );
    let minutes_index = PRESET_FIELD_KEYS
        .iter()
        .position(|key| *key == "视频参数_分段分钟")
        .expect("缺少视频参数_分段分钟");
    let min_minutes_index = PRESET_FIELD_KEYS
        .iter()
        .position(|key| *key == "视频参数_分段最低分钟")
        .expect("缺少视频参数_分段最低分钟");
    let encoder_type_index = PRESET_FIELD_KEYS
        .iter()
        .position(|key| *key == "视频参数_编码器_类型")
        .expect("缺少视频参数_编码器_类型");
    assert_eq!(
        (minutes_index, min_minutes_index),
        (encoder_type_index - 2, encoder_type_index - 1),
        "两分段字段应紧邻编码器类型之前（按 VB 声明顺序）"
    );
    let preset = PresetV6::default();
    let value = serde_json::to_value(&preset).expect("序列化默认预设");
    let object = value.as_object().expect("预设根是 JSON 对象");
    // 189 = 191 - 2 个 JsonIgnore 运行时字段
    assert_eq!(object.len(), 189);
    for key in PRESET_FIELD_KEYS {
        let persisted = key != "额外保存输出位置" && key != "运行时使用输出位置";
        assert_eq!(object.contains_key(key), persisted, "字段 {key}");
    }
    assert!(
        !serde_json::to_string(&preset)
            .expect("紧凑 JSON")
            .contains("运行时使用输出位置")
    );
    assert_eq!(object.get("视频参数_分段分钟"), Some(&serde_json::json!(0)));
    assert_eq!(
        object.get("视频参数_分段最低分钟"),
        Some(&serde_json::json!(0))
    );
    assert_eq!(object.get("预设文件版本"), Some(&serde_json::json!(6)));
}

#[test]
fn segment_fields_are_optional_and_illegal_values_survive_roundtrip() {
    // 旧预设缺少两个分段字段 → 0 / 关闭，且不改变版本号。
    let legacy =
        PresetIo::from_str_3fui(r#"{"预设备注":"旧预设","视频参数_编码器_具体编码":"libx264"}"#)
            .expect("旧预设应能导入");
    assert_eq!(legacy.video_segment_minutes, 0);
    assert_eq!(legacy.video_segment_min_minutes, 0);
    assert_eq!(legacy.preset_file_version, 6);

    // null 归一为 0。
    let nulls =
        PresetIo::from_str_3fui(r#"{"视频参数_分段分钟":null,"视频参数_分段最低分钟":null}"#)
            .expect("null 归一");
    assert_eq!(nulls.video_segment_minutes, 0);
    assert_eq!(nulls.video_segment_min_minutes, 0);

    // 非法数值（负/4/15）保留，导出后仍写出；normalize 不改值。
    let invalid = PresetIo::from_str_3fui(
        r#"{"视频参数_分段分钟":4,"视频参数_分段最低分钟":15,"未来字段":"保留"}"#,
    )
    .expect("非法数值保留");
    assert_eq!(invalid.video_segment_minutes, 4);
    assert_eq!(invalid.video_segment_min_minutes, 15);
    let exported = PresetIo::to_json_pretty(&invalid);
    assert!(exported.contains("\"视频参数_分段分钟\": 4"));
    assert!(exported.contains("\"视频参数_分段最低分钟\": 15"));
    assert!(exported.contains("\"未来字段\": \"保留\""));
    let back = PresetIo::from_str_3fui(&exported).expect("导出后再导入");
    assert_eq!(back.video_segment_minutes, 4);
    assert_eq!(back.video_segment_min_minutes, 15);
    assert_eq!(back.extra.get("未来字段"), Some(&serde_json::json!("保留")));
}

#[test]
fn builtin_presets_are_twelve_and_normalized() {
    let presets = builtin_presets();
    assert_eq!(presets.len(), 12);
    let names: Vec<&str> = presets.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        names,
        vec![
            "RTX50 AV1",
            "RTX50 AV1 UHQ 超压 V2",
            "NV SDK 13.1 AV1 层次化B帧树",
            "RTX50 HEVC UHQ",
            "SVT-AV1-HDR 适用平衡点",
            "x265 默认推荐最终压制方案",
            "x264 最终压制 8bit 兼容",
            "x264 最终压制 10bit",
            "FDK AAC 压制音频到 M4A",
            "AVIF 高压缩图片 AOM AV1",
            "JPEG XL 高压缩图片",
            "Windows 标准多尺寸 ICO 图标",
        ]
    );
    for (name, preset) in &presets {
        assert!(!preset.preset_note.trim().is_empty(), "{name} 缺少备注");
        assert_eq!(preset.preset_file_version, 6, "{name} 预设版本应为 6");
        assert_eq!(
            (
                preset.video_segment_minutes,
                preset.video_segment_min_minutes
            ),
            (0, 0),
            "{name} 内置预设不得启用分段编码"
        );
    }
    // 内置预设可完整导出为 3FUI JSON 再导入
    for (_name, preset) in &presets {
        let json = PresetIo::to_json_pretty(preset);
        let back = PresetIo::from_str_3fui(&json).expect("内置预设导出后导入");
        assert_eq!(&back, preset);
    }
}

#[test]
fn legacy_removed_encoder_choices_are_preserved_on_load() {
    // 3FUI 6.6.x 移除了 NVENC `lossless/losslesshp` preset、SVT-AV1 的 high/professional
    // profile；旧用户预设仍可能保存这些值。加载/规范化/导出必须原样保留（不报错、不丢数据），
    // 因为命令生成按字符串直出，不依赖下拉候选表校验。
    let json = r#"{
        "预设备注": "旧版 NVENC 预设",
        "视频参数_编码器_类型": 1,
        "视频参数_编码器_分类名称": "H.265/HEVC",
        "视频参数_编码器_具体编码": "hevc_nvenc",
        "视频参数_编码器_编码预设": "lossless",
        "视频参数_编码器_配置文件": "mv",
        "视频参数_编码器_场景优化": "lossless",
        "视频参数_色彩管理_像素格式": "p010le"
    }"#;
    let preset = PresetIo::from_str_3fui(json).expect("含已移除候选值的旧预设应能加载");
    assert_eq!(preset.video_encoder_preset, "lossless");
    assert_eq!(preset.video_encoder_profile, "mv");
    assert_eq!(preset.video_encoder_tune, "lossless");

    let mut normalized = preset.clone();
    normalize(&mut normalized);
    assert_eq!(
        normalized.video_encoder_preset, "lossless",
        "normalize 不得清理未知/已移除的编码器候选值"
    );

    let exported = PresetIo::to_json_pretty(&preset);
    assert!(exported.contains("\"视频参数_编码器_编码预设\": \"lossless\""));
    let back = PresetIo::from_str_3fui(&exported).expect("导出后再导入");
    assert_eq!(back.video_encoder_preset, "lossless");
    assert_eq!(back.video_encoder_profile, "mv");
    assert_eq!(back.video_encoder_tune, "lossless");

    // 数据层确实已移除无效候选（NVENC 严格 p7~p1；HEVC 增加 mv）。
    let hevc_nvenc = ffmpegfreeui_rs_core::encoder::find_video_encoder("hevc_nvenc");
    let hevc_data = hevc_nvenc.data();
    assert!(
        !hevc_data
            .preset
            .values
            .iter()
            .any(|value| value == "lossless")
    );
    assert!(hevc_data.profile.values.iter().any(|value| value == "mv"));

    // 同类旧值：libsvtav1 profile high（SVT-AV1 只保留 main）。
    let svt = PresetIo::from_str_3fui(
        r#"{"视频参数_编码器_具体编码": "libsvtav1", "视频参数_编码器_配置文件": "high"}"#,
    )
    .expect("libsvtav1 high 旧预设应能加载");
    assert_eq!(svt.video_encoder_profile, "high");
    let svt_exported = PresetIo::to_json_pretty(&svt);
    assert_eq!(
        PresetIo::from_str_3fui(&svt_exported)
            .expect("导出后再导入")
            .video_encoder_profile,
        "high"
    );
    assert!(
        !ffmpegfreeui_rs_core::encoder::find_video_encoder("libsvtav1")
            .data()
            .profile
            .values
            .iter()
            .any(|value| value == "high"),
        "SVT-AV1 候选表应只剩 main"
    );
}

#[test]
fn preset_store_end_to_end() {
    let root = unique_temp_dir("store");
    let store = PresetStore::new(&root);

    let mut preset = PresetV6::default();
    preset.preset_note = "端到端测试预设".to_owned();
    preset.video_resolution = "1280:720".to_owned();
    let name = store
        .save_with_output_location("端到端", &preset, false)
        .expect("保存");
    assert_eq!(name, "端到端");
    assert!(store.order_file().is_file());

    let loaded = store.load("端到端").expect("读取");
    assert_eq!(loaded.preset_note, "端到端测试预设");
    // 保存时运行了规范化：缩放项进入排序系统
    assert!(loaded.filter_order.iter().any(
        |item| item.filter_identifier == ffmpegfreeui_rs_core::preset::FilterIdentifier::Scale
    ));

    store.rename("端到端", "重命名后").expect("重命名");
    assert!(store.load("端到端").is_err());
    assert_eq!(
        store.load("重命名后").expect("读取重命名").preset_note,
        "端到端测试预设"
    );
    store.delete("重命名后").expect("删除");
    assert!(matches!(
        store.load("重命名后"),
        Err(PresetError::NotFound(_))
    ));

    std::fs::remove_dir_all(&root).ok();
}
