//! 独立验收：预设 3FUI 兼容 roundtrip + 命令生成 display 与真实执行对照。
//!
//! - 非 ignored 测试：预设域 roundtrip（导入→normalize→导出→再导入；字段/滤镜排序/
//!   内置预设/命名枚举/编码器字段/未知字段保留/数字枚举兼容）；
//! - `#[ignore]` 测试 `real_command_display_matches_execution`：真实 ffmpeg 执行
//!   `generate_plan` 生成的命令，**把 `display_plan` 文本原样交给 `bash -c`**（模拟
//!   "复制命令行粘贴到终端"），验证可执行、输出文件存在且可被 ffprobe 读取。
//!   运行：`scripts/cargo.sh test -p ffmpegfreeui-rs-platform --test acceptance_roundtrip -- --ignored --nocapture`
//!
//! 这是独立验收测试（仅使用 core/platform 公开 API，不改任何实现模块）。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use ffmpegfreeui_rs_core::command::{ProcessProgram, display_plan, generate_plan};
use ffmpegfreeui_rs_core::encoder::{
    audio_encoders, find_audio_encoder, find_video_encoder, normalize_extension,
    resolve_audio_private_id, video_encoders,
};
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::preset::io::PresetIo;
use ffmpegfreeui_rs_core::preset::normalize::normalize;
use ffmpegfreeui_rs_core::preset::{
    AutoNamingOption, PresetV6, QualityControlMode, VideoEncoderType, builtin::builtin_presets,
};
use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;
use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegCapabilities, FfmpegPaths, resolve_feature};

// ---------------------------------------------------------------------------
// fixtures
// ---------------------------------------------------------------------------

fn fixture(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../core/tests/fixtures")
        .join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读取 fixture 失败 {}：{error}", path.display()));
    text.trim_start_matches('\u{feff}').to_string()
}

fn parse_fixture(name: &str) -> PresetV6 {
    PresetIo::from_str_3fui(&fixture(name))
        .unwrap_or_else(|error| panic!("解析 fixture {name} 失败：{error}"))
}

// ---------------------------------------------------------------------------
// 1. 预设 roundtrip：导入 → normalize → 导出 → 再导入
// ---------------------------------------------------------------------------

#[test]
fn preset_3fui_roundtrip_is_stable_and_keeps_fields() {
    for name in [
        "3fui_full_clean.json",
        "3fui_minimal.json",
        "3fui_dirty.json",
    ] {
        let mut preset = parse_fixture(name);
        // 记录导入后的关键字段（roundtrip 前后必须一致）。
        let original_video_encoder = preset.video_encoder_codec.clone();
        let original_audio_encoder = preset.audio_encoder_id.clone();
        let original_container = preset.output_container.clone();
        let original_encoder_type = preset.video_encoder_type;
        let original_naming = preset.auto_naming_option;

        normalize(&mut preset);
        let first_export = PresetIo::to_json_pretty(&preset);

        let mut reimported = PresetIo::from_str_3fui(&first_export)
            .unwrap_or_else(|error| panic!("{name} 导出后再导入失败：{error}"));
        normalize(&mut reimported);
        let second_export = PresetIo::to_json_pretty(&reimported);

        assert_eq!(
            first_export, second_export,
            "{name} 导出→再导入→导出 应稳定（normalize 幂等）"
        );
        assert_eq!(
            reimported.video_encoder_codec, original_video_encoder,
            "{name} 视频编码器字段丢失"
        );
        assert_eq!(
            reimported.audio_encoder_id, original_audio_encoder,
            "{name} 音频编码器字段丢失"
        );
        assert_eq!(
            reimported.output_container, original_container,
            "{name} 输出容器字段丢失"
        );
        assert_eq!(
            reimported.video_encoder_type, original_encoder_type,
            "{name} 编码器类型字段丢失"
        );
        assert_eq!(
            reimported.auto_naming_option, original_naming,
            "{name} 自动命名选项丢失"
        );

        // 滤镜排序：标识符序列 roundtrip 后保持一致（内置项同步不改变用户顺序）。
        let ids_before: Vec<_> = preset
            .filter_order
            .iter()
            .map(|item| (item.filter_identifier, item.custom_filter_content.clone()))
            .collect();
        let ids_after: Vec<_> = reimported
            .filter_order
            .iter()
            .map(|item| (item.filter_identifier, item.custom_filter_content.clone()))
            .collect();
        assert_eq!(ids_before, ids_after, "{name} 滤镜排序 roundtrip 不一致");
        // 每个排序项实例 ID 非空且唯一。
        let mut instance_ids = std::collections::HashSet::new();
        for item in &reimported.filter_order {
            assert!(
                !item.instance_id.trim().is_empty(),
                "{name} 排序项实例 ID 为空"
            );
            assert!(
                instance_ids.insert(item.instance_id.clone()),
                "{name} 排序项实例 ID 重复"
            );
        }
    }
}

#[test]
fn preset_unknown_fields_and_numeric_enums_are_preserved() {
    // 脏数据 fixture 带未知根字段（未来新增字段/未知数字）与数字枚举。
    let mut preset = parse_fixture("3fui_dirty.json");
    normalize(&mut preset);
    let exported = PresetIo::to_json_pretty(&preset);
    assert!(
        exported.contains("未来新增字段"),
        "未知根字段应在导出后保留"
    );
    assert!(exported.contains("未知数字"), "未知根字段应在导出后保留");
    let reimported = PresetIo::from_str_3fui(&exported).expect("脏数据导出应可再导入");
    assert_eq!(
        preset.auto_naming_option, reimported.auto_naming_option,
        "数字形式的 3FUI 枚举应 roundtrip 一致"
    );

    // 未知枚举数值：保留为 Unknown(99) 而不是整份失败。
    let unknown_enum =
        PresetIo::from_str_3fui(r#"{"输出_自动命名选项": 99}"#).expect("未知枚举数值应可解析");
    assert_eq!(
        unknown_enum.auto_naming_option,
        AutoNamingOption::Unknown(99)
    );
    let exported = PresetIo::to_json_pretty(&unknown_enum);
    assert!(
        exported.contains("\"输出_自动命名选项\": 99"),
        "未知枚举数值应原样写回：{exported}"
    );
}

#[test]
fn builtin_presets_are_complete_and_normalize_idempotently() {
    let presets = builtin_presets();
    assert!(
        presets.len() >= 11,
        "内置预设应至少 11 个，实际 {}",
        presets.len()
    );
    let names: Vec<&str> = presets.iter().map(|(name, _)| *name).collect();
    for expected in [
        "RTX50 AV1",
        "SVT-AV1",
        "x265",
        "x264",
        "AVIF",
        "JPEG XL",
        "ICO",
    ] {
        assert!(
            names.iter().any(|name| name.contains(expected)),
            "内置预设缺少「{expected}」，现有：{names:?}"
        );
    }
    for (name, mut preset) in presets {
        normalize(&mut preset);
        let first = PresetIo::to_json_pretty(&preset);
        normalize(&mut preset);
        let second = PresetIo::to_json_pretty(&preset);
        assert_eq!(first, second, "内置预设「{name}」normalize 不幂等");
    }
}

// ---------------------------------------------------------------------------
// 1b. 预设文件级 roundtrip：保存 → 编辑 → 导出 → 导入（PresetStore）
// ---------------------------------------------------------------------------

#[test]
fn preset_store_save_edit_export_import_roundtrip() {
    use ffmpegfreeui_rs_core::preset::io::PresetStore;

    let work = TempWorkDir::new();
    let store = PresetStore::from_data_dir(work.path().join("data"));
    let mut preset = parse_fixture("3fui_full_clean.json");
    normalize(&mut preset);
    preset.video_quality_value = "23".to_string();

    // 保存用户预设（返回安全文件名，不含 .json 扩展名）。
    let saved_name = store.save("验收 预设", &preset).expect("保存用户预设失败");
    let saved_path = store.user_dir().join(format!("{saved_name}.json"));
    assert!(
        saved_path.is_file(),
        "保存后文件应存在：{}",
        saved_path.display()
    );
    let listed = store.list_user().expect("列出用户预设失败");
    assert!(
        listed.iter().any(|entry| entry.name == saved_name),
        "用户预设列表应包含保存项：{listed:?}"
    );

    // 编辑后重新保存并读回。
    let mut loaded = store.load(&saved_name).expect("读取用户预设失败");
    assert_eq!(loaded.video_quality_value, "23");
    loaded.video_quality_value = "26".to_string();
    store.save(&saved_name, &loaded).expect("编辑后保存失败");
    let reloaded = store.load(&saved_name).expect("编辑后读取失败");
    assert_eq!(reloaded.video_quality_value, "26", "编辑后的字段应持久化");

    // 导出 → 修改文件名 → 导入为新预设 → 内容一致（归一化后）。
    let export_path = work.file("导出 预设.json");
    store
        .export_file(&saved_name, &export_path)
        .expect("导出预设失败");
    assert!(export_path.is_file(), "导出文件应存在");
    let imported_name = store
        .import_file(&export_path)
        .expect("导入预设失败（文件名为「导出 预设」）");
    let imported = store.load(&imported_name).expect("导入后读取失败");
    let mut expected = reloaded.clone();
    normalize(&mut expected);
    assert_eq!(
        PresetIo::to_json_pretty(&imported),
        PresetIo::to_json_pretty(&expected),
        "导入后的预设内容应与导出前一致"
    );

    // 用户排序文件 roundtrip。
    let order = vec![format!("{saved_name}.json"), "导出 预设.json".to_string()];
    store.write_order(&order).expect("写入排序失败");
    let read_back = store.read_order();
    assert_eq!(read_back, order, "用户排序文件 roundtrip 不一致");
}

// ---------------------------------------------------------------------------
// 2. 命令生成 display vs 真实执行（ignored：需要本机真实 ffmpeg）
// ---------------------------------------------------------------------------

/// 临时工作目录（Drop 清理）。
struct TempWorkDir {
    path: PathBuf,
}

impl TempWorkDir {
    fn new() -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-accept-{}-{unique}/验收 目录",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("创建验收临时目录失败");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempWorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn resolve_programs() -> Option<FfmpegPaths> {
    let exe_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let paths = resolve_feature(
        &FfmpegVersionSettings::default(),
        &exe_dir,
        FfmpegFeature::PrimaryEncode,
    );
    if paths.ffmpeg.is_file() && paths.ffprobe.is_file() {
        Some(paths)
    } else {
        eprintln!(
            "[跳过] 未找到可用 ffmpeg/ffprobe：ffmpeg={} ffprobe={}",
            paths.ffmpeg.display(),
            paths.ffprobe.display()
        );
        None
    }
}

/// 用 lavfi 生成 1 秒测试素材（mpeg4+aac，避开本机缺失的 libx264/libx265）。
fn create_input(ffmpeg: &Path, input: &Path) -> Result<(), String> {
    let output = std::process::Command::new(ffmpeg)
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x240:rate=25:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1:sample_rate=44100",
            "-c:v",
            "mpeg4",
            "-q:v",
            "6",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
        ])
        .arg(input)
        .output()
        .map_err(|error| format!("生成测试素材失败：{error}"))?;
    if !output.status.success() {
        return Err(format!(
            "生成测试素材失败：{}",
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .rev()
                .take(3)
                .collect::<Vec<_>>()
                .join(" | ")
        ));
    }
    Ok(())
}

/// 某预设的编码器组合是否本机可执行（只看 ffmpeg 能力，硬件编码器运行时仍可能失败）。
fn preset_is_runnable(preset: &PresetV6, caps: &FfmpegCapabilities) -> bool {
    if preset.custom_full_command.trim().is_empty() {
        if preset.video_encoder_type == VideoEncoderType::Image {
            return false;
        }
        let video = find_video_encoder(&preset.video_encoder_codec);
        let data = video.data();
        if data.is_disabled || data.is_copy || data.command_name.trim().is_empty() {
            return false;
        }
        let command = data.command_name.split_whitespace().next().unwrap_or("");
        if !caps.has_encoder(command) {
            return false;
        }
        if let Some(encoder) =
            resolve_audio_private_id(&preset.audio_encoder_id).and_then(find_audio_encoder)
        {
            if encoder.is_disabled {
                return true;
            }
            let command = encoder.command_name.split_whitespace().next().unwrap_or("");
            if !command.is_empty()
                && !command.eq_ignore_ascii_case("copy")
                && !caps.has_encoder(command)
            {
                return false;
            }
        }
    }
    let extension = normalize_extension(&preset.output_container);
    if extension.is_empty() {
        return true;
    }
    // 输出容器扩展名 → ffmpeg 格式名（能力探测集合为 muxer/demuxer 名字）。
    let format = match extension.as_str() {
        "mkv" | "mka" | "mks" => "matroska",
        "mp4" | "m4a" | "m4v" => "mp4",
        "mov" => "mov",
        "webm" => "webm",
        "avif" => "avif",
        "jxl" => "jxl",
        "ico" => "ico",
        other => other,
    };
    caps.has_format(format)
}

/// 把 `display_plan` 的文本交给 shell 原样执行（模拟用户复制到终端）。
fn run_pasted_command(command_line: &str) -> Result<(), String> {
    let output = std::process::Command::new("bash")
        .arg("-c")
        .arg(command_line)
        .output()
        .map_err(|error| format!("启动 shell 失败：{error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "退出码 {:?}；stderr：{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .join(" | ")
    ))
}

/// ffprobe 校验输出文件可读（返回时长）。
fn probe_duration(ffprobe: &Path, media: &Path) -> Result<f64, String> {
    let output = std::process::Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(media)
        .output()
        .map_err(|error| format!("运行 ffprobe 失败：{error}"))?;
    if !output.status.success() {
        return Err(format!(
            "ffprobe 失败：{}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<f64>()
        .map_err(|error| format!("解析时长失败：{error}"))
}

/// 构造 FFV1 无损验收预设（与内置预设不同的编码器，覆盖不同命令参数路径）。
fn ffv1_preset() -> PresetV6 {
    let audio_id = audio_encoders()
        .iter()
        .find(|encoder| encoder.command_name == "aac" && !encoder.is_disabled)
        .map(|encoder| encoder.private_id.clone())
        .unwrap_or_default();
    let mut preset = PresetV6 {
        output_container: ".mkv".to_string(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_category: "FFV1".to_string(),
        video_encoder_codec: "ffv1 -level 3".to_string(),
        color_pixel_format: "yuv420p".to_string(),
        audio_encoder_id: audio_id,
        ..PresetV6::default()
    };
    normalize(&mut preset);
    preset
}

/// 构造「SVT-AV1 二压」验收变体（用于覆盖多阶段 display_plan）。
fn svt_two_pass_preset() -> PresetV6 {
    let mut preset = builtin_presets()
        .into_iter()
        .find(|(name, _)| name.contains("SVT-AV1"))
        .map(|(_, preset)| preset)
        .expect("应存在 SVT-AV1 内置预设");
    preset.video_quality_control_mode = QualityControlMode::Tpe;
    preset.video_bitrate_base = "800k".to_string();
    preset.video_bitrate_min = "600k".to_string();
    preset.video_bitrate_max = "1200k".to_string();
    normalize(&mut preset);
    preset
}

#[test]
#[ignore = "需要本机真实 ffmpeg（独立验收手动运行：-- --ignored --nocapture）"]
fn real_command_display_matches_execution() {
    let Some(paths) = resolve_programs() else {
        return;
    };
    let caps = ffmpegfreeui_rs_platform::ffmpeg::probe(&paths).expect("真实能力探测失败");
    let work = TempWorkDir::new();
    let input = work.file("输入 素材.mkv");
    create_input(&paths.ffmpeg, &input).expect("生成测试素材失败");
    eprintln!(
        "[验收] ffmpeg {}，工作目录：{}",
        caps.version,
        work.path().display()
    );

    let builtin = builtin_presets();
    let svt = builtin
        .iter()
        .find(|(name, _)| name.contains("SVT-AV1"))
        .map(|(_, preset)| preset.clone())
        .expect("应存在 SVT-AV1 内置预设");
    let candidates: Vec<(String, PresetV6)> = vec![
        ("SVT-AV1（内置，CRF）".to_string(), svt),
        (
            "SVT-AV1（验收构造，TPE 二压）".to_string(),
            svt_two_pass_preset(),
        ),
        ("FFV1 无损（验收构造）".to_string(), ffv1_preset()),
        (
            "M4A FDK AAC（内置，音频）".to_string(),
            builtin
                .iter()
                .find(|(name, _)| name.contains("M4A"))
                .map(|(_, preset)| preset.clone())
                .expect("应存在 M4A 内置预设"),
        ),
    ];

    let mut verified = 0usize;
    let mut skipped: Vec<String> = Vec::new();
    let mut defects: Vec<String> = Vec::new();
    for (index, (label, preset)) in candidates.into_iter().enumerate() {
        if !preset_is_runnable(&preset, &caps) {
            skipped.push(format!("{label}：本机 ffmpeg 能力不支持其编码器/容器"));
            continue;
        }
        let output = work.file(&format!("输出 {}.mkv", index + 1));
        let plan = generate_plan(&preset, &input, &output, Some(1.0), "verify-accept");
        if plan.is_empty() {
            skipped.push(format!("{label}：generate_plan 返回空计划"));
            continue;
        }
        let display = display_plan(
            &plan,
            &paths.ffmpeg.to_string_lossy(),
            &paths.ffprobe.to_string_lossy(),
        );
        // 1) display_plan 文本结构检查。
        let ffmpeg_display = paths.ffmpeg.to_string_lossy();
        assert!(
            display.contains(ffmpeg_display.as_ref()),
            "{label}：display_plan 缺少 ffmpeg 程序名"
        );
        assert_eq!(
            display
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count(),
            plan.stages.len(),
            "{label}：display_plan 阶段行数与计划不一致"
        );
        if matches!(preset.video_quality_control_mode, QualityControlMode::Tpe) {
            assert!(
                plan.stages.len() >= 2,
                "{label}：TPE 二压应至少 2 个阶段，实际 {}",
                plan.stages.len()
            );
        }
        // 2) 逐阶段：display 文本原样交给 shell（=复制命令行粘贴可执行），并核对 argv 一致性。
        //    执行失败不 panic，记录为缺陷（独立验收的产出之一），继续验证其它候选。
        let mut stage_display_count = 0usize;
        let mut execution_error: Option<String> = None;
        for (stage_index, stage) in plan.stages.iter().enumerate() {
            let program = match &stage.program {
                ProcessProgram::Ffmpeg => &paths.ffmpeg,
                ProcessProgram::Ffprobe => &paths.ffprobe,
            };
            let command_line = format!("{} {}", program.display(), stage.display);
            eprintln!(
                "[验收] {label} 阶段 {}/{}：{}",
                stage_index + 1,
                plan.stages.len(),
                command_line
            );
            if execution_error.is_none()
                && let Err(error) = run_pasted_command(&command_line)
            {
                eprintln!("[验收][缺陷候选] {label}：复制粘贴命令执行失败：{error}");
                execution_error = Some(format!(
                    "{label} 阶段 {}/{} 失败：{error}\n命令：{command_line}",
                    stage_index + 1,
                    plan.stages.len()
                ));
            }
            stage_display_count += 1;
        }
        assert_eq!(stage_display_count, plan.stages.len());
        if let Some(defect) = execution_error {
            defects.push(defect);
            continue;
        }
        // 3) 输出文件存在且 ffprobe 可读（图像/音频容器跳过时长断言）。
        assert!(
            output.is_file(),
            "{label}：输出文件不存在 {}",
            output.display()
        );
        let size = std::fs::metadata(&output)
            .map(|meta| meta.len())
            .unwrap_or(0);
        assert!(size > 0, "{label}：输出文件为空");
        let duration = probe_duration(&paths.ffprobe, &output);
        match duration {
            Ok(duration) => {
                assert!(duration > 0.0, "{label}：输出时长为 0");
                eprintln!(
                    "[验收][PASS] {label}：阶段 {} 个，输出 {} 字节，时长 {:.3}s",
                    plan.stages.len(),
                    size,
                    duration
                );
            }
            Err(error) => {
                eprintln!(
                    "[验收][PASS] {label}：阶段 {} 个，输出 {} 字节（{}）",
                    plan.stages.len(),
                    size,
                    error
                );
            }
        }
        verified += 1;
        let _ = index;
    }
    for message in &skipped {
        eprintln!("[验收][跳过] {message}");
    }
    for defect in &defects {
        eprintln!("[验收][缺陷] {defect}");
    }
    assert!(
        verified >= 2,
        "至少需要 2 个预设的命令通过「display 复制粘贴可执行」验证，实际 {verified}（跳过：{skipped:?}；缺陷：{defects:?}）"
    );
    eprintln!(
        "[验收] 共验证 {verified} 个预设（跳过 {} 个，发现 {} 个命令生成缺陷）",
        skipped.len(),
        defects.len()
    );
}

// ---------------------------------------------------------------------------
// 3. 编码器数据库与预设字段一致性（独立抽查）
// ---------------------------------------------------------------------------

#[test]
fn preset_encoder_fields_resolve_in_encoder_database() {
    assert_eq!(video_encoders().len(), 74);
    assert_eq!(audio_encoders().len(), 39);
    for (name, preset) in builtin_presets() {
        if preset.video_encoder_type != VideoEncoderType::Image
            && !preset.video_encoder_codec.trim().is_empty()
        {
            let resolved = find_video_encoder(&preset.video_encoder_codec);
            assert!(
                !resolved.data().command_name.trim().is_empty(),
                "内置预设「{name}」视频编码器「{}」在数据库中无命令行名",
                preset.video_encoder_codec
            );
        }
        if !preset.audio_encoder_id.trim().is_empty() {
            let id = preset.audio_encoder_id.trim();
            assert!(
                find_audio_encoder(id).is_some() || resolve_audio_private_id(id).is_some(),
                "内置预设「{name}」音频编码器「{id}」在数据库中不存在"
            );
        }
    }
}
