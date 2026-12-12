#![cfg(unix)]

//! ffmpeg 定位契约测试：ffmpeg 定位、版本与能力解析、磁盘缓存。
//!
//! 这些测试只依赖公共 API；不启动真实 ffmpeg 的部分在任何机器上都能跑，
//! 真实 ffmpeg 部分在找不到时跳过（`#[ignore]` 的手动测试见 `probe_real_ffmpeg`）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ffmpegfreeui_rs_core::settings::PathSettings;
use ffmpegfreeui_rs_platform::ffmpeg::{
    parse_encoders_output, parse_filters_output, parse_formats_output, parse_hwaccels_output,
    resolve, CapabilitiesCache, FfmpegCapabilities, FfmpegError, FfmpegVersion,
};

// ---------------------------------------------------------------------------
// 工具：临时目录与伪造的可执行文件
// ---------------------------------------------------------------------------

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ffmpegfreeui-rs-platform-test-{tag}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时目录失败");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(unix)]
fn write_fake_exe(dir: &Path, name: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join(name);
    std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("写伪造可执行文件失败");
    let mut permissions = std::fs::metadata(&path)
        .expect("读元数据失败")
        .permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&path, permissions).expect("设置执行权限失败");
    path
}

/// 生成一份可人工构造的能力集合（缓存测试用，不启动真实 ffmpeg）。
fn sample_capabilities(executable: PathBuf) -> FfmpegCapabilities {
    FfmpegCapabilities {
        version: FfmpegVersion::new(8, 1, 3),
        raw_version: "ffmpeg version 8.1.3 Copyright (c) 2000-2026 the FFmpeg developers".into(),
        encoders: ["libsvtav1", "aac", "mjpeg"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        filters: ["scale", "libvmaf", "trim"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        hwaccels: ["vaapi", "vulkan"].iter().map(|s| s.to_string()).collect(),
        formats: ["matroska", "mp4", "null"]
            .iter()
            .map(|s| s.to_string())
            .collect(),
        probed_at: 1_700_000_000,
        executable,
    }
}

// ---------------------------------------------------------------------------
// 版本解析
// ---------------------------------------------------------------------------

#[test]
fn parse_version_from_version_output() {
    let release = FfmpegVersion::parse(
        "ffmpeg version 8.1.3 Copyright (c) 2000-2026 the FFmpeg developers\nbuilt with gcc 16",
    )
    .expect("应解析出 8.1.3");
    assert_eq!(release, FfmpegVersion::new(8, 1, 3));
    assert_eq!(release.major, 8);
    assert_eq!(release.to_string(), "8.1.3");
    assert!(!release.is_legacy());

    // 发行版后缀 / git 版本前缀 n / 只有大版本号。
    assert_eq!(
        FfmpegVersion::parse("ffmpeg version 6.0.1-1.fc38 Copyright"),
        Some(FfmpegVersion::new(6, 0, 1))
    );
    assert_eq!(
        FfmpegVersion::parse("ffmpeg version n7.1 Copyright (c) 2000-2024"),
        Some(FfmpegVersion::new(7, 1, 0))
    );
    assert_eq!(
        FfmpegVersion::parse("ffmpeg version 9 Copyright"),
        Some(FfmpegVersion::new(9, 0, 0))
    );
    assert!(FfmpegVersion::new(7, 1, 1).is_legacy());
    assert!(!FfmpegVersion::new(8, 0, 0).is_legacy());
    assert!(!FfmpegVersion::new(9, 0, 0).is_legacy());

    // git/nightly 构建也应能解析（用户反馈夜间构建被误报“无法解析版本号”）。
    let nightly = FfmpegVersion::parse("ffmpeg version N-101234-g1234567 Copyright")
        .expect("nightly 构建应能解析");
    assert!(nightly.is_nightly());
    assert!(nightly.to_string().contains("N-101234"));
    assert_eq!(FfmpegVersion::parse("这不是 ffmpeg"), None);
    assert_eq!(FfmpegVersion::parse(""), None);
}

// ---------------------------------------------------------------------------
// 能力输出解析（真实 ffmpeg 输出的片段，含 legend 行）
// ---------------------------------------------------------------------------

#[test]
fn parse_encoders_output_ignores_legends() {
    let output = "\
Encoders:
 V..... = Video
 A..... = Audio
 S..... = Subtitle
 .F.... = Frame-level multithreading
 ..S... = Slice-level multithreading
 ...X.. = Codec is experimental
 ....B. = Supports draw_horiz_band
 .....D = Supports direct rendering method 1
 ------
 V....D a64multi             Multicolor charset for Commodore 64 (codec a64_multi)
 V....D libsvtav1            SVT-AV1(Scalable Video Technology for AV1) encoder (codec av1)
 A....D aac                  AAC (Advanced Audio Coding)
 S..... srt                  SubRip subtitle
";
    let encoders = parse_encoders_output(output);
    assert!(encoders.contains("a64multi"));
    assert!(encoders.contains("libsvtav1"));
    assert!(encoders.contains("aac"));
    assert!(encoders.contains("srt"));
    assert!(!encoders.iter().any(|name| name.starts_with('=')));
    assert!(!encoders.contains("Video"));
    assert_eq!(encoders.len(), 4);
}

#[test]
fn parse_filters_output_handles_two_and_three_char_flags() {
    // ffmpeg 8.x 的 flags 列宽是 2；旧版本是 3。两种都要吃。
    let output = "\
Filters:
  T.. = Timeline support
  .S. = Slice threading
  A = Audio input/output
  V = Video input/output
  N = Dynamic number and/or type of input/output
  | = Source or sink filter
  ------
 TS aap               AA->A      Apply Affine Projection algorithm to first audio stream.
 .. abench            A->A       Benchmark part of a filtergraph.
 .. acompressor       A->A       Audio compressor.
 TSC afade            A->A       Fade in/out input audio.
 .. movie             |->N       Read from a movie source.
 .. abuffersink       A->|       Buffer audio frames, and make them available to the end of the filter graph.
 .. buffersink        V->|       Buffer video frames, and make them available to the end of the filter graph.
";
    let filters = parse_filters_output(output);
    assert!(filters.contains("aap"));
    assert!(filters.contains("abench"));
    assert!(filters.contains("acompressor"));
    assert!(filters.contains("afade"));
    assert!(filters.contains("movie"));
    assert!(filters.contains("abuffersink"));
    assert!(filters.contains("buffersink"));
    // legend 行不能被当成滤镜。
    assert!(!filters.contains("Timeline"));
    assert!(!filters.contains("="));
    assert_eq!(filters.len(), 7);
}

#[test]
fn parse_hwaccels_output_skips_header() {
    let output = "\
Hardware acceleration methods:
vdpau
cuda
vaapi
qsv
vulkan
";
    let hwaccels = parse_hwaccels_output(output);
    assert_eq!(
        hwaccels,
        ["vdpau", "cuda", "vaapi", "qsv", "vulkan"]
            .iter()
            .map(|s| s.to_string())
            .collect::<HashSet<_>>()
    );
    assert!(parse_hwaccels_output("").is_empty());
}

#[test]
fn parse_formats_output_splits_comma_names() {
    // ffmpeg 8.x 表头是 `Formats:`；flags 可能是 1 列（D/E）也可能是 3 列（D.. / .E. / ..d）。
    let output = "\
Formats:
 D.. = Demuxing supported
 .E. = Muxing supported
 ..d = Is a device
 ---
 D   3dostr          3DO STR
  E  3g2             3GP2 (3GPP2 file format)
 DE matroska,webm    Matroska / WebM
  E  mp4             MP4 (MPEG-4 Part 14)
 DE null            null video format
";
    let formats = parse_formats_output(output);
    assert!(formats.contains("3dostr"));
    assert!(formats.contains("3g2"));
    assert!(formats.contains("matroska"));
    assert!(formats.contains("webm"));
    assert!(formats.contains("mp4"));
    assert!(formats.contains("null"));
    assert!(!formats.contains("D"));
    assert!(!formats.contains("Formats:"));
}

// ---------------------------------------------------------------------------
// 定位优先级
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn resolve_prefers_program_dir_over_path() {
    let exe_dir = TempDir::new("exe-dir");
    let fake_ffmpeg = write_fake_exe(exe_dir.path(), "ffmpeg");
    let fake_ffprobe = write_fake_exe(exe_dir.path(), "ffprobe");
    let settings = PathSettings::default();

    let paths =
        resolve(&settings, exe_dir.path()).expect("程序目录里有伪造 ffmpeg/ffprobe，应能解析");
    assert_eq!(paths.ffmpeg, fake_ffmpeg);
    assert_eq!(paths.ffprobe, fake_ffprobe);
    // 程序目录优先级高于 PATH（本机 PATH 通常含 /usr/bin/ffmpeg）。
    if let Ok(from_path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&from_path) {
            let candidate = dir.join("ffmpeg");
            if candidate.is_file() {
                assert_ne!(paths.ffmpeg, candidate, "程序目录应优先于 PATH");
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn resolve_prefers_ffmpeg_subdir_and_companion_ffprobe() {
    let exe_dir = TempDir::new("exe-subdir");
    let sub = exe_dir.path().join("ffmpeg");
    std::fs::create_dir_all(&sub).unwrap();
    let fake_ffmpeg = write_fake_exe(&sub, "ffmpeg");
    let fake_ffprobe = write_fake_exe(&sub, "ffprobe");
    let paths =
        resolve(&PathSettings::default(), exe_dir.path()).expect("应优先使用 ffmpeg/ 子目录");
    assert_eq!(paths.ffmpeg, fake_ffmpeg);
    // ffprobe 先取 ffmpeg 同目录。
    assert_eq!(paths.ffprobe, fake_ffprobe);
}

#[cfg(unix)]
#[test]
fn resolve_uses_explicit_settings_paths_first() {
    let settings_dir = TempDir::new("settings");
    let exe_dir = TempDir::new("exe-dir");
    let explicit_ffmpeg = write_fake_exe(settings_dir.path(), "my-ffmpeg");
    let explicit_ffprobe = write_fake_exe(settings_dir.path(), "my-ffprobe");
    // 程序目录里也放了（优先级更低）。
    let _ = write_fake_exe(exe_dir.path(), "ffmpeg");
    let _ = write_fake_exe(exe_dir.path(), "ffprobe");

    let settings = PathSettings {
        ffmpeg: explicit_ffmpeg.to_string_lossy().into_owned(),
        ffprobe: explicit_ffprobe.to_string_lossy().into_owned(),
        ffplay: String::new(),
        work_dir: String::new(),
    };
    let paths = resolve(&settings, exe_dir.path()).expect("设置里的显式路径应优先");
    assert_eq!(paths.ffmpeg, explicit_ffmpeg);
    assert_eq!(paths.ffprobe, explicit_ffprobe);
}

#[cfg(unix)]
#[test]
fn resolve_invalid_explicit_settings_reports_readable_error() {
    let exe_dir = TempDir::new("exe-dir");
    let settings = PathSettings {
        ffmpeg: "/不存在的目录/ffmpeg".to_string(),
        ffprobe: String::new(),
        ffplay: String::new(),
        work_dir: String::new(),
    };
    let err = resolve(&settings, exe_dir.path()).expect_err("显式路径不存在时应报错");
    assert!(
        matches!(err, FfmpegError::NotExecutable { .. }),
        "错误类型: {err:?}"
    );
    let message = err.to_string();
    assert!(
        message.contains("ffmpeg") || message.contains("可执行"),
        "错误应为中文可读: {message}"
    );
}

// ---------------------------------------------------------------------------
// 能力缓存
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn capabilities_cache_roundtrip_and_invalidation() {
    let dir = TempDir::new("cache");
    let exe = write_fake_exe(dir.path(), "ffmpeg");
    let cache_path = dir.path().join("capabilities.json");
    let cache = CapabilitiesCache::new(&cache_path);

    assert!(cache.load(&exe).is_none(), "空缓存应返回 None");

    let caps = sample_capabilities(exe.clone());
    cache.store(&caps).expect("写缓存应成功");
    assert!(cache_path.is_file(), "缓存文件应写入磁盘");
    let loaded = cache.load(&exe).expect("同路径+mtime+大小应命中缓存");
    assert_eq!(loaded.version, caps.version);
    assert_eq!(loaded.raw_version, caps.raw_version);
    assert_eq!(loaded.encoders, caps.encoders);
    assert_eq!(loaded.filters, caps.filters);
    assert_eq!(loaded.hwaccels, caps.hwaccels);
    assert_eq!(loaded.formats, caps.formats);
    assert_eq!(loaded.executable, caps.executable);

    // 可执行文件变化（mtime/大小改变）后缓存失效。
    std::thread::sleep(std::time::Duration::from_millis(20));
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&exe)
        .expect("追加打开失败");
    use std::io::Write as _;
    file.write_all(b"# changed\n").unwrap();
    drop(file);
    assert!(cache.load(&exe).is_none(), "可执行文件变化后缓存应失效");

    // 路径不同也不应命中。
    let other = write_fake_exe(dir.path(), "ffmpeg2");
    assert!(cache.load(&other).is_none());
}

#[cfg(unix)]
#[test]
fn legacy_notice_for_old_ffmpeg() {
    let dir = TempDir::new("legacy");
    let exe = write_fake_exe(dir.path(), "ffmpeg");
    let mut caps = sample_capabilities(exe);
    caps.version = FfmpegVersion::new(7, 1, 1);
    assert!(caps.is_legacy());
    let notice = caps.legacy_notice().expect("旧版本应给出提示");
    assert!(
        notice.contains("7.1.1") || notice.contains("8"),
        "提示内容: {notice}"
    );

    caps.version = FfmpegVersion::new(8, 0, 0);
    assert!(!caps.is_legacy());
    assert!(caps.legacy_notice().is_none());
}

// ---------------------------------------------------------------------------
// 真实环境
// ---------------------------------------------------------------------------

#[test]
fn resolve_system_ffmpeg_if_available() {
    let empty = TempDir::new("empty-exe-dir");
    match resolve(&PathSettings::default(), empty.path()) {
        Ok(paths) => {
            assert!(paths.ffmpeg.is_file(), "解析出的 ffmpeg 应是文件");
            assert!(paths.ffprobe.is_file(), "解析出的 ffprobe 应是文件");
            eprintln!(
                "[真实环境] ffmpeg={:?} ffprobe={:?}",
                paths.ffmpeg, paths.ffprobe
            );
        }
        Err(err) => eprintln!("[跳过] 本机未找到可用 ffmpeg：{err}"),
    }
}

/// 手动运行：`scripts/cargo.sh test -p ffmpegfreeui-rs-platform -- --ignored probe_real_ffmpeg`
#[test]
#[ignore = "需要本机真实 ffmpeg（手动运行 --ignored 验证能力探测）"]
fn probe_real_ffmpeg() {
    let empty = TempDir::new("real-probe");
    let paths = resolve(&PathSettings::default(), empty.path()).expect("本机应能找到 ffmpeg");
    let caps = ffmpegfreeui_rs_platform::ffmpeg::probe(&paths).expect("真实能力探测应成功");
    assert_eq!(caps.executable, paths.ffmpeg);
    assert!(
        caps.version.major >= 8,
        "目标机应为 ffmpeg 8.x，实际 {}",
        caps.version
    );
    assert!(!caps.encoders.is_empty());
    assert!(!caps.filters.is_empty());
    assert!(!caps.hwaccels.is_empty());
    assert!(!caps.formats.is_empty());
    assert!(caps.raw_version.contains("ffmpeg version"));
    assert!(caps.encoders.contains("aac"), "本机 ffmpeg 应有 aac 编码器");
    eprintln!(
        "[真实探测] ffmpeg {}：encoders={} filters={} hwaccels={} formats={} legacy={}",
        caps.version,
        caps.encoders.len(),
        caps.filters.len(),
        caps.hwaccels.len(),
        caps.formats.len(),
        caps.is_legacy()
    );
}
