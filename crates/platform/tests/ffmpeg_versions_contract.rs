//! FFmpeg 多版本扫描、检测与按功能解析契约测试。
//!
//! 扫描/检测相关测试用临时目录与临时 shell 脚本作 fixture（不写死本机路径），
//! 仅在 Unix 运行；候选顺序、目录识别与按功能解析测试全平台可编译运行。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::sync::Arc;
#[cfg(unix)]
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::atomic::AtomicBool;
#[cfg(unix)]
use std::time::Instant;

use ffmpegfreeui_rs_core::ffmpeg::{
    ALL_FFMPEG_FEATURES, FeatureProgramsTable, FfmpegComponent, FfmpegFeature,
};
use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;
use ffmpegfreeui_rs_platform::ffmpeg::{
    FfmpegPaths, SystemSearchDirs, resolve_feature as ffmpeg_resolve_feature,
};
use ffmpegfreeui_rs_platform::ffmpeg_versions::{
    MAX_SCAN_CONCURRENCY, VERSION_TIMEOUT, identify_custom_dirs, normalize_folder_path,
    resolve_feature, resolve_feature_with_search, resolve_queue_programs,
    resolve_queue_programs_with_search,
};
#[cfg(unix)]
use ffmpegfreeui_rs_platform::ffmpeg_versions::{
    ScanCandidate, ScanContext, ScanError, VersionGroup, detect_directory, scan, scan_candidates,
    scan_with_timeout,
};

// ---------------------------------------------------------------------------
// 工具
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
            "ffmpegfreeui-rs-platform-{tag}-{}-{unique}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建临时目录失败");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 同一测试二进制内「写可执行夹具 + 运行被测子进程」的串行锁（仅 Unix 测试使用）。
///
/// 根因：`std::fs::write` 写夹具脚本时会短暂持有可写 fd；若另一个测试线程此时
/// fork/exec 自己的脚本，子进程在 exec 之前会继承该可写 fd，导致本测试随后 exec
/// 自己刚写完的脚本时命中 `ETXTBSY`（Text file busy，偶发失败）。把写夹具与
/// 运行被测扫描/检测的测试串行化，可确定性地消除该跨测试 fd 继承竞态；
/// 断言强度与并行检测（`scan_concurrency_at_most_four` 内部并发）均不改变。
#[cfg(unix)]
static FIXTURE_PROCESS_LOCK: Mutex<()> = Mutex::new(());

/// 获取夹具进程锁；单个测试失败后不因锁中毒而连带其它测试失败。
#[cfg(unix)]
fn lock_fixture_processes() -> std::sync::MutexGuard<'static, ()> {
    FIXTURE_PROCESS_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn settings_with(
    custom_dirs: &[&Path],
    assignments: &[(FfmpegFeature, &Path)],
) -> FfmpegVersionSettings {
    let mut settings = FfmpegVersionSettings::default();
    for dir in custom_dirs {
        settings.add_custom_dir(&path_text(dir));
    }
    for (feature, dir) in assignments {
        settings.set_feature_dir(*feature, Some(&path_text(dir)));
    }
    settings
}

/// 写一个带执行位的假组件（Unix 设置 0o755；Windows 普通文件即视为可执行）。
fn write_executable(dir: &Path, component: FfmpegComponent, body: &str) -> PathBuf {
    std::fs::create_dir_all(dir).expect("创建组件目录失败");
    let path = dir.join(component.file_name());
    std::fs::write(&path, body).expect("写假组件失败");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&path)
            .expect("读元数据失败")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("设置执行权限失败");
    }
    path
}

/// 写一个 `#!/bin/sh` 假组件脚本（仅 Unix）。
#[cfg(unix)]
fn write_script(dir: &Path, component: FfmpegComponent, body: &str) -> PathBuf {
    write_executable(dir, component, &format!("#!/bin/sh\n{body}\n"))
}

#[cfg(unix)]
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(unix)]
fn version_script(component: FfmpegComponent, version: &str, shared: bool) -> String {
    let configuration = if shared {
        "configuration: --enable-shared --disable-static"
    } else {
        "configuration: --disable-shared"
    };
    format!(
        "echo '{name} version {version} Copyright (c) 2000-2026 the FFmpeg developers'\n\
         echo '{configuration}'",
        name = component.base_name()
    )
}

#[cfg(unix)]
fn wait_for_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if path.exists() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn read_pid(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .expect("读取 pid 文件失败")
        .trim()
        .parse()
        .expect("pid 应为数字")
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => {
                let after = stat
                    .rsplit_once(')')
                    .map(|(_, rest)| rest.trim_start())
                    .unwrap_or_default();
                !after.starts_with('Z')
            }
            Err(_) => false,
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }
}

#[cfg(unix)]
fn wait_until_dead(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !process_alive(pid) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

// ---------------------------------------------------------------------------
// 路径规范化
// ---------------------------------------------------------------------------

#[test]
fn normalize_folder_path_trims_quotes_relative_trailing_and_preserves_missing() {
    assert_eq!(normalize_folder_path(""), "");
    assert_eq!(normalize_folder_path("   \t "), "");
    assert_eq!(normalize_folder_path("\"\""), "");
    assert_eq!(normalize_folder_path(" \" \" "), "");

    let root = TempDir::new("normalize");
    let dir = root.join("some dir");
    std::fs::create_dir_all(&dir).unwrap();
    let dir_text = path_text(&dir);
    assert_eq!(
        normalize_folder_path(&format!("  \"{dir_text}\"  ")),
        dir_text,
        "首尾空白与成对双引号应去除"
    );
    assert_eq!(
        normalize_folder_path(&format!("{dir_text}{}", std::path::MAIN_SEPARATOR)),
        dir_text,
        "末尾目录分隔符应去除"
    );
    assert_eq!(
        normalize_folder_path(&format!("{dir_text}{0}{0}", std::path::MAIN_SEPARATOR)),
        dir_text,
        "多个末尾分隔符也应去除"
    );

    // 相对路径转为绝对路径；不要求路径存在；不展开 `~`。
    let relative = "relative-missing-dir/sub";
    let expected = std::path::absolute(relative).expect("相对路径应可绝对化");
    assert_eq!(
        normalize_folder_path(&format!("{relative}{}", std::path::MAIN_SEPARATOR)),
        path_text(&expected)
    );
    let missing = root.join("does-not-exist");
    assert_eq!(
        normalize_folder_path(&path_text(&missing)),
        path_text(&missing)
    );
    let tilde = path_text(&std::path::absolute("~").unwrap());
    assert_eq!(normalize_folder_path("~"), tilde, "不得把 ~ 展开为家目录");
    assert_eq!(
        normalize_folder_path("'single-quoted'"),
        path_text(&std::path::absolute("'single-quoted'").unwrap()),
        "单引号不视为引号剥离"
    );

    #[cfg(unix)]
    {
        assert_eq!(normalize_folder_path("/"), "/", "根目录保持");
    }
}

#[cfg(unix)]
#[test]
fn normalize_folder_path_does_not_canonicalize_symlink() {
    use std::os::unix::fs::symlink;

    let root = TempDir::new("normalize-symlink");
    let real = root.join("real-dir");
    std::fs::create_dir_all(&real).unwrap();
    let link = root.join("link-dir");
    symlink(&real, &link).unwrap();
    assert_eq!(
        normalize_folder_path(&path_text(&link)),
        path_text(&link),
        "显示/保存路径不得被 canonicalize"
    );
}

// ---------------------------------------------------------------------------
// 自定义目录识别
// ---------------------------------------------------------------------------

#[test]
fn identify_custom_dirs_accepts_dir_and_bin() {
    let root = TempDir::new("identify");

    let dir_root = root.join("dir-root");
    write_executable(&dir_root, FfmpegComponent::Ffmpeg, "#!/bin/sh\n");

    let dir_bin = root.join("dir-bin");
    std::fs::create_dir_all(&dir_bin).unwrap();
    write_executable(
        &dir_bin.join("bin"),
        FfmpegComponent::Ffprobe,
        "#!/bin/sh\n",
    );

    let dir_both = root.join("dir-both");
    write_executable(&dir_both, FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
    write_executable(
        &dir_both.join("bin"),
        FfmpegComponent::Ffplay,
        "#!/bin/sh\n",
    );

    let dir_file = root.join("dir-file");
    let file_component = write_executable(&dir_file, FfmpegComponent::Ffmpeg, "#!/bin/sh\n");

    let dir_quoted = root.join("dir quoted");
    write_executable(&dir_quoted, FfmpegComponent::Ffprobe, "#!/bin/sh\n");

    let empty = root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let no_component = root.join("no-component");
    std::fs::create_dir_all(&no_component).unwrap();
    std::fs::write(no_component.join("readme.txt"), "not a component").unwrap();
    let missing = root.join("missing");

    let inputs = vec![
        path_text(&dir_bin),
        path_text(&dir_root),
        format!("  \"{}\"  ", path_text(&dir_quoted)),
        path_text(&dir_both),
        path_text(&dir_both.join("bin")),
        path_text(&dir_root),
        path_text(&file_component),
        path_text(&missing),
        path_text(&empty),
        path_text(&no_component),
    ];
    let identified = identify_custom_dirs(&inputs);
    assert_eq!(
        identified,
        vec![
            path_text(&dir_bin.join("bin")),
            path_text(&dir_root),
            path_text(&dir_quoted),
            path_text(&dir_both),
            path_text(&dir_both.join("bin")),
            path_text(&dir_file),
        ],
        "应识别 dir 与 dir/bin、文件取父目录、去重并保持输入顺序"
    );
}

// ---------------------------------------------------------------------------
// 按功能解析
// ---------------------------------------------------------------------------

#[test]
fn resolve_feature_explicit_no_fallback() {
    let explicit = TempDir::new("explicit");
    let primary = TempDir::new("primary");
    let system = TempDir::new("system");

    // 显式目录只有 ffmpeg；主要编码目录与系统目录都有完整组件。
    write_executable(explicit.path(), FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
    for component in [
        FfmpegComponent::Ffmpeg,
        FfmpegComponent::Ffprobe,
        FfmpegComponent::Ffplay,
    ] {
        write_executable(primary.path(), component, "#!/bin/sh\n");
        write_executable(system.path(), component, "#!/bin/sh\n");
    }

    let settings = settings_with(
        &[],
        &[
            (FfmpegFeature::PrimaryEncode, primary.path()),
            (FfmpegFeature::MediaInfo, explicit.path()),
        ],
    );
    let search = SystemSearchDirs::default();
    let paths =
        resolve_feature_with_search(&settings, system.path(), FfmpegFeature::MediaInfo, &search);

    assert_eq!(
        paths.ffmpeg,
        explicit.path().join(FfmpegComponent::Ffmpeg.file_name())
    );
    assert_eq!(
        paths.ffprobe,
        explicit.path().join(FfmpegComponent::Ffprobe.file_name()),
        "显式目录的 ffprobe 即使不存在也保留真实路径，不回退主要目录或系统"
    );
    assert_eq!(
        paths.ffplay,
        Some(explicit.path().join(FfmpegComponent::Ffplay.file_name()))
    );
    assert_ne!(
        paths.ffprobe,
        primary.path().join(FfmpegComponent::Ffprobe.file_name())
    );
    assert_ne!(
        paths.ffprobe,
        system.path().join(FfmpegComponent::Ffprobe.file_name())
    );
    assert!(!paths.ffprobe.is_file());

    // 主要编码任务显式绑定只有 ffmpeg 的目录时，ffprobe 同样不回退。
    let primary_only = TempDir::new("primary-only");
    write_executable(primary_only.path(), FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
    let settings = settings_with(&[], &[(FfmpegFeature::PrimaryEncode, primary_only.path())]);
    let paths = resolve_feature_with_search(
        &settings,
        system.path(),
        FfmpegFeature::PrimaryEncode,
        &search,
    );
    assert_eq!(
        paths.ffprobe,
        primary_only
            .path()
            .join(FfmpegComponent::Ffprobe.file_name()),
        "主要编码任务的显式目录缺 ffprobe 时不得回退系统"
    );
    assert_eq!(
        paths.ffplay,
        Some(
            primary_only
                .path()
                .join(FfmpegComponent::Ffplay.file_name())
        )
    );
}

#[test]
fn resolve_feature_falls_back_to_primary() {
    let primary = TempDir::new("fallback-primary");
    let system = TempDir::new("fallback-system");
    for component in [
        FfmpegComponent::Ffmpeg,
        FfmpegComponent::Ffprobe,
        FfmpegComponent::Ffplay,
    ] {
        write_executable(primary.path(), component, "#!/bin/sh\n");
    }
    let settings = settings_with(&[], &[(FfmpegFeature::PrimaryEncode, primary.path())]);
    let search = SystemSearchDirs::default();

    for (feature, component) in [
        (FfmpegFeature::MediaInfo, FfmpegComponent::Ffprobe),
        (FfmpegFeature::Bitrate, FfmpegComponent::Ffprobe),
        (FfmpegFeature::DebugPlayer, FfmpegComponent::Ffplay),
        (FfmpegFeature::Concat, FfmpegComponent::Ffmpeg),
        (FfmpegFeature::Mux, FfmpegComponent::Ffmpeg),
        (FfmpegFeature::Mux, FfmpegComponent::Ffprobe),
        (FfmpegFeature::Extract, FfmpegComponent::Ffprobe),
        (FfmpegFeature::Quality, FfmpegComponent::Ffprobe),
    ] {
        let paths = resolve_feature_with_search(&settings, system.path(), feature, &search);
        let expected = primary.path().join(component.file_name());
        let actual = match component {
            FfmpegComponent::Ffmpeg => paths.ffmpeg,
            FfmpegComponent::Ffprobe => paths.ffprobe,
            FfmpegComponent::Ffplay => paths.ffplay.expect("ffplay 始终 Some"),
        };
        assert_eq!(
            actual, expected,
            "功能 {feature:?} 的 {component:?} 应复用主要目录"
        );
    }

    // 主要目录缺对应组件 → 该组件走系统查找，其余组件仍复用主要目录。
    let primary_partial = TempDir::new("fallback-partial");
    write_executable(
        primary_partial.path(),
        FfmpegComponent::Ffmpeg,
        "#!/bin/sh\n",
    );
    write_executable(system.path(), FfmpegComponent::Ffprobe, "#!/bin/sh\n");
    write_executable(system.path(), FfmpegComponent::Ffplay, "#!/bin/sh\n");
    let settings = settings_with(
        &[],
        &[(FfmpegFeature::PrimaryEncode, primary_partial.path())],
    );

    let media =
        resolve_feature_with_search(&settings, system.path(), FfmpegFeature::MediaInfo, &search);
    assert_eq!(
        media.ffprobe,
        system.path().join(FfmpegComponent::Ffprobe.file_name()),
        "主要目录缺 ffprobe 时应走系统查找"
    );
    assert_eq!(
        media.ffmpeg,
        primary_partial
            .path()
            .join(FfmpegComponent::Ffmpeg.file_name()),
        "主要目录存在的 ffmpeg 仍被复用"
    );
    let debug = resolve_feature_with_search(
        &settings,
        system.path(),
        FfmpegFeature::DebugPlayer,
        &search,
    );
    assert_eq!(
        debug.ffplay,
        Some(system.path().join(FfmpegComponent::Ffplay.file_name()))
    );
    let primary_paths = resolve_feature_with_search(
        &settings,
        system.path(),
        FfmpegFeature::PrimaryEncode,
        &search,
    );
    assert_eq!(
        primary_paths.ffprobe,
        primary_partial
            .path()
            .join(FfmpegComponent::Ffprobe.file_name()),
        "主要编码任务自身仍返回显式目录路径（缺组件也不回退）"
    );
}

#[test]
fn resolve_feature_system_lookup() {
    let bare_ffmpeg = PathBuf::from(FfmpegComponent::Ffmpeg.file_name());
    let bare_ffprobe = PathBuf::from(FfmpegComponent::Ffprobe.file_name());
    let bare_ffplay = PathBuf::from(FfmpegComponent::Ffplay.file_name());
    let empty_settings = FfmpegVersionSettings::default();

    // exe_dir/ffmpeg 子目录最优先。
    {
        let exe = TempDir::new("sys-subdir-exe");
        let sub = exe.join("ffmpeg");
        let path_dir = TempDir::new("sys-subdir-path");
        let common_dir = TempDir::new("sys-subdir-common");
        write_executable(&sub, FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
        write_executable(exe.path(), FfmpegComponent::Ffprobe, "#!/bin/sh\n");
        write_executable(path_dir.path(), FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
        write_executable(common_dir.path(), FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
        let search = SystemSearchDirs {
            path_dirs: vec![path_dir.path().to_path_buf()],
            common_dirs: vec![common_dir.path().to_path_buf()],
        };
        let paths = resolve_feature_with_search(
            &empty_settings,
            exe.path(),
            FfmpegFeature::PrimaryEncode,
            &search,
        );
        assert_eq!(paths.ffmpeg, sub.join(FfmpegComponent::Ffmpeg.file_name()));
        assert_eq!(
            paths.ffprobe,
            exe.path().join(FfmpegComponent::Ffprobe.file_name()),
            "exe_dir 优先于 PATH 与常见路径"
        );
        assert_eq!(
            paths.ffplay,
            Some(bare_ffplay.clone()),
            "ffplay 始终解析为 Some"
        );
    }

    // exe_dir 优先于 PATH 与常见路径。
    {
        let exe = TempDir::new("sys-exe");
        let path_dir = TempDir::new("sys-exe-path");
        let common_dir = TempDir::new("sys-exe-common");
        for component in [
            FfmpegComponent::Ffmpeg,
            FfmpegComponent::Ffprobe,
            FfmpegComponent::Ffplay,
        ] {
            write_executable(exe.path(), component, "#!/bin/sh\n");
            write_executable(path_dir.path(), component, "#!/bin/sh\n");
            write_executable(common_dir.path(), component, "#!/bin/sh\n");
        }
        let search = SystemSearchDirs {
            path_dirs: vec![path_dir.path().to_path_buf()],
            common_dirs: vec![common_dir.path().to_path_buf()],
        };
        let paths = resolve_feature_with_search(
            &empty_settings,
            exe.path(),
            FfmpegFeature::PrimaryEncode,
            &search,
        );
        assert_eq!(
            paths.ffmpeg,
            exe.path().join(FfmpegComponent::Ffmpeg.file_name())
        );
        assert_eq!(
            paths.ffprobe,
            exe.path().join(FfmpegComponent::Ffprobe.file_name())
        );
        assert_eq!(
            paths.ffplay,
            Some(exe.path().join(FfmpegComponent::Ffplay.file_name()))
        );
    }

    // PATH 按顺序优先于常见路径。
    {
        let exe = TempDir::new("sys-path-exe");
        let path_first = TempDir::new("sys-path-first");
        let path_second = TempDir::new("sys-path-second");
        let common_dir = TempDir::new("sys-path-common");
        write_executable(path_first.path(), FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
        write_executable(path_second.path(), FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
        write_executable(common_dir.path(), FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
        let search = SystemSearchDirs {
            path_dirs: vec![
                path_first.path().to_path_buf(),
                path_second.path().to_path_buf(),
            ],
            common_dirs: vec![common_dir.path().to_path_buf()],
        };
        let paths = resolve_feature_with_search(
            &empty_settings,
            exe.path(),
            FfmpegFeature::PrimaryEncode,
            &search,
        );
        assert_eq!(
            paths.ffmpeg,
            path_first.path().join(FfmpegComponent::Ffmpeg.file_name())
        );
        assert_eq!(paths.ffprobe, bare_ffprobe);
    }

    // 常见系统路径最后兜底。
    {
        let exe = TempDir::new("sys-common-exe");
        let path_dir = TempDir::new("sys-common-path");
        let common_dir = TempDir::new("sys-common-dir");
        write_executable(common_dir.path(), FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
        let search = SystemSearchDirs {
            path_dirs: vec![path_dir.path().to_path_buf()],
            common_dirs: vec![common_dir.path().to_path_buf()],
        };
        let paths = resolve_feature_with_search(
            &empty_settings,
            exe.path(),
            FfmpegFeature::PrimaryEncode,
            &search,
        );
        assert_eq!(
            paths.ffmpeg,
            common_dir.path().join(FfmpegComponent::Ffmpeg.file_name())
        );
        assert_eq!(paths.ffprobe, bare_ffprobe);
    }

    // 全部找不到 → 裸组件名（交给操作系统查找）。
    {
        let exe = TempDir::new("sys-none-exe");
        let search = SystemSearchDirs::default();
        let paths = resolve_feature_with_search(
            &empty_settings,
            exe.path(),
            FfmpegFeature::PrimaryEncode,
            &search,
        );
        assert_eq!(paths.ffmpeg, bare_ffmpeg);
        assert_eq!(paths.ffprobe, bare_ffprobe);
        assert_eq!(paths.ffplay, Some(bare_ffplay.clone()));
    }

    // 非主要功能未分配且主要目录未分配 → 同样走系统查找。
    {
        let exe = TempDir::new("sys-feature-exe");
        let path_dir = TempDir::new("sys-feature-path");
        write_executable(path_dir.path(), FfmpegComponent::Ffprobe, "#!/bin/sh\n");
        write_executable(path_dir.path(), FfmpegComponent::Ffplay, "#!/bin/sh\n");
        let search = SystemSearchDirs {
            path_dirs: vec![path_dir.path().to_path_buf()],
            common_dirs: Vec::new(),
        };
        let media = resolve_feature_with_search(
            &empty_settings,
            exe.path(),
            FfmpegFeature::MediaInfo,
            &search,
        );
        assert_eq!(
            media.ffprobe,
            path_dir.path().join(FfmpegComponent::Ffprobe.file_name())
        );
        let debug = resolve_feature_with_search(
            &empty_settings,
            exe.path(),
            FfmpegFeature::DebugPlayer,
            &search,
        );
        assert_eq!(
            debug.ffplay,
            Some(path_dir.path().join(FfmpegComponent::Ffplay.file_name()))
        );
    }
}

#[test]
fn resolve_queue_programs_maps_all_features() {
    let primary = TempDir::new("queue-primary");
    let media_dir = TempDir::new("queue-media");
    let system = TempDir::new("queue-system");
    write_executable(primary.path(), FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
    write_executable(primary.path(), FfmpegComponent::Ffprobe, "#!/bin/sh\n");
    write_executable(media_dir.path(), FfmpegComponent::Ffprobe, "#!/bin/sh\n");
    write_executable(system.path(), FfmpegComponent::Ffmpeg, "#!/bin/sh\n");
    write_executable(system.path(), FfmpegComponent::Ffprobe, "#!/bin/sh\n");

    let settings = settings_with(
        &[],
        &[
            (FfmpegFeature::PrimaryEncode, primary.path()),
            (FfmpegFeature::MediaInfo, media_dir.path()),
        ],
    );
    let search = SystemSearchDirs::default();
    let table: FeatureProgramsTable =
        resolve_queue_programs_with_search(&settings, system.path(), &search);

    let primary_ffmpeg = primary.path().join(FfmpegComponent::Ffmpeg.file_name());
    let primary_ffprobe = primary.path().join(FfmpegComponent::Ffprobe.file_name());
    let media_ffmpeg = media_dir.path().join(FfmpegComponent::Ffmpeg.file_name());
    let media_ffprobe = media_dir.path().join(FfmpegComponent::Ffprobe.file_name());

    for feature in ALL_FFMPEG_FEATURES {
        let programs = table.get(feature);
        let (expected_ffmpeg, expected_ffprobe) = match feature {
            FfmpegFeature::PrimaryEncode => (&primary_ffmpeg, &primary_ffprobe),
            FfmpegFeature::MediaInfo => (&media_ffmpeg, &media_ffprobe),
            _ => (&primary_ffmpeg, &primary_ffprobe),
        };
        assert_eq!(
            &programs.ffmpeg, expected_ffmpeg,
            "功能 {feature:?} 的 ffmpeg"
        );
        assert_eq!(
            &programs.ffprobe, expected_ffprobe,
            "功能 {feature:?} 的 ffprobe"
        );

        let resolved = resolve_feature_with_search(&settings, system.path(), feature, &search);
        assert_eq!(programs.ffmpeg, resolved.ffmpeg);
        assert_eq!(programs.ffprobe, resolved.ffprobe);
    }

    // 公开入口与按功能解析（真实 PATH）保持一致。
    let public_table = resolve_queue_programs(&settings, system.path());
    for feature in ALL_FFMPEG_FEATURES {
        let programs = public_table.get(feature);
        let resolved = resolve_feature(&settings, system.path(), feature);
        assert_eq!(programs.ffmpeg, resolved.ffmpeg);
        assert_eq!(programs.ffprobe, resolved.ffprobe);
    }
    let via_ffmpeg_api: FfmpegPaths =
        ffmpeg_resolve_feature(&settings, system.path(), FfmpegFeature::PrimaryEncode);
    assert_eq!(
        via_ffmpeg_api.ffmpeg,
        public_table.get(FfmpegFeature::PrimaryEncode).ffmpeg,
        "ffmpeg.rs 的过渡/便捷入口应与 ffmpeg_versions 一致"
    );
}

// ---------------------------------------------------------------------------
// 扫描候选与扫描顺序（Unix 临时脚本 fixture）
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn scan_groups_and_order() {
    let _guard = lock_fixture_processes();
    let root = TempDir::new("scan-groups");
    let cwd_dir = root.join("cwd");
    let exe_dir = root.join("exe");
    let exe_sub = exe_dir.join("ffmpeg");
    let path_a = root.join("path-a");
    let path_b = root.join("path-b");
    let custom_a = root.join("custom-a");
    let custom_b = root.join("custom-b");
    let orphan = root.join("orphan");

    write_script(
        &cwd_dir,
        FfmpegComponent::Ffmpeg,
        &version_script(FfmpegComponent::Ffmpeg, "6.1.0", false),
    );
    write_script(
        &exe_dir,
        FfmpegComponent::Ffprobe,
        &version_script(FfmpegComponent::Ffprobe, "6.1.0", false),
    );
    write_script(
        &exe_sub,
        FfmpegComponent::Ffplay,
        &version_script(FfmpegComponent::Ffplay, "6.1.0", false),
    );
    write_script(
        &path_a,
        FfmpegComponent::Ffmpeg,
        &version_script(FfmpegComponent::Ffmpeg, "6.1.0", false),
    );
    write_script(
        &path_b,
        FfmpegComponent::Ffmpeg,
        &version_script(FfmpegComponent::Ffmpeg, "6.1.0", false),
    );
    std::fs::create_dir_all(&custom_a).unwrap();
    write_script(
        &custom_b,
        FfmpegComponent::Ffmpeg,
        &version_script(FfmpegComponent::Ffmpeg, "6.1.0", false),
    );
    write_script(
        &orphan,
        FfmpegComponent::Ffprobe,
        &version_script(FfmpegComponent::Ffprobe, "6.1.0", false),
    );

    let settings = settings_with(
        &[&custom_a, &custom_b, &cwd_dir, &path_a, &exe_dir],
        &[
            (FfmpegFeature::MediaInfo, &orphan),
            (FfmpegFeature::DebugPlayer, &custom_b),
        ],
    );
    let env_path: OsString =
        std::env::join_paths([path_a.as_os_str(), path_b.as_os_str()]).expect("join PATH");
    let context = ScanContext {
        env_path: Some(env_path),
        cwd: cwd_dir.clone(),
        exe_dir: exe_dir.clone(),
    };

    let candidates = scan_candidates(&settings, &context);
    let actual: Vec<(String, VersionGroup)> = candidates
        .iter()
        .map(|candidate| (candidate.dir.clone(), candidate.group))
        .collect();
    let expected = vec![
        (path_text(&exe_sub), VersionGroup::CurrentDir),
        (path_text(&path_b), VersionGroup::Environment),
        (path_text(&custom_a), VersionGroup::Custom),
        (path_text(&custom_b), VersionGroup::Custom),
        (path_text(&cwd_dir), VersionGroup::Custom),
        (path_text(&path_a), VersionGroup::Custom),
        (path_text(&exe_dir), VersionGroup::Custom),
        (path_text(&orphan), VersionGroup::Custom),
    ];
    assert_eq!(
        actual, expected,
        "顺序：非自定义（当前目录/环境变量）在前，自定义按 custom_dirs 顺序、孤儿分配在后；\
         上游 添加候选目录（覆盖分组=True）：cwd/程序目录/PATH+自定义都升级为自定义，\
         仅孤儿分配（覆盖分组=False）不改变已有分组"
    );

    let entries = scan(&settings, &context, None).expect("扫描应成功");
    let scanned: Vec<(String, VersionGroup)> = entries
        .iter()
        .map(|entry| (entry.folder.clone(), entry.group))
        .collect();
    assert_eq!(scanned, expected, "扫描结果顺序应与候选顺序一致");

    let by_folder = |folder: &Path| {
        entries
            .iter()
            .find(|entry| entry.folder == path_text(folder))
            .expect("应存在对应条目")
    };
    assert_eq!(by_folder(&cwd_dir).version.as_deref(), Some("6.1.0"));
    assert!(by_folder(&cwd_dir).available);
    assert_eq!(
        by_folder(&exe_sub).components,
        vec![FfmpegComponent::Ffplay]
    );
    let empty = by_folder(&custom_a);
    assert!(empty.components.is_empty());
    assert!(!empty.available);
    assert_eq!(empty.version_text(), "未找到组件");
    assert_eq!(entries.len(), expected.len(), "同一目录不得重复出现");
    assert_eq!(
        by_folder(&orphan).components,
        vec![FfmpegComponent::Ffprobe]
    );
}

#[cfg(unix)]
#[test]
fn scan_candidates_skips_componentless_dirs_and_empty_context() {
    let root = TempDir::new("scan-skip");
    let cwd = root.join("cwd-empty");
    let exe = root.join("exe-empty");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&exe).unwrap();
    let env_dir = root.join("env-empty");
    std::fs::create_dir_all(&env_dir).unwrap();
    let env_path = std::env::join_paths([env_dir.as_os_str()]).unwrap();
    let context = ScanContext {
        env_path: Some(env_path),
        cwd,
        exe_dir: exe,
    };
    let settings = FfmpegVersionSettings::default();
    assert!(
        scan_candidates(&settings, &context).is_empty(),
        "无组件的 cwd/exe_dir/PATH 目录应跳过"
    );

    let empty_context = ScanContext {
        env_path: None,
        cwd: PathBuf::new(),
        exe_dir: PathBuf::new(),
    };
    assert!(scan_candidates(&settings, &empty_context).is_empty());
}

// ---------------------------------------------------------------------------
// 检测、超时、取消与并发
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn candidate(dir: &Path) -> ScanCandidate {
    ScanCandidate {
        dir: normalize_folder_path(&path_text(dir)),
        group: VersionGroup::Custom,
    }
}

#[cfg(unix)]
#[test]
fn detect_directory_version_components_and_shared() {
    let _guard = lock_fixture_processes();
    let root = TempDir::new("detect");
    let dir = root.join("versioned");
    write_script(
        &dir,
        FfmpegComponent::Ffmpeg,
        &version_script(FfmpegComponent::Ffmpeg, "8.1.3", true),
    );
    write_script(
        &dir,
        FfmpegComponent::Ffprobe,
        &version_script(FfmpegComponent::Ffprobe, "9.9.9", false),
    );
    write_script(
        &dir,
        FfmpegComponent::Ffplay,
        &version_script(FfmpegComponent::Ffplay, "7.7.7", true),
    );

    let entry = detect_directory(&candidate(&dir), None, VERSION_TIMEOUT);
    assert_eq!(entry.folder, path_text(&dir));
    assert_eq!(entry.group, VersionGroup::Custom);
    assert_eq!(
        entry.version.as_deref(),
        Some("8.1.3"),
        "版本取首个成功组件 ffmpeg"
    );
    assert_eq!(
        entry.components,
        vec![
            FfmpegComponent::Ffmpeg,
            FfmpegComponent::Ffprobe,
            FfmpegComponent::Ffplay
        ]
    );
    assert!(entry.shared, "--enable-shared 应识别为共享构建");
    assert!(entry.available);
    assert_eq!(entry.version_text(), "8.1.3");

    // 独立构建 + stderr 中的版本行也可解析。
    let independent = root.join("independent");
    write_executable(
        &independent,
        FfmpegComponent::Ffmpeg,
        "#!/bin/sh\necho 'ffmpeg version 8.0.1 Copyright' >&2\nexit 0\n",
    );
    let entry = detect_directory(&candidate(&independent), None, VERSION_TIMEOUT);
    assert_eq!(entry.version.as_deref(), Some("8.0.1"));
    assert!(!entry.shared);
    assert!(entry.available);

    // 无组件：版本文本「未找到组件」。
    let empty = root.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let entry = detect_directory(&candidate(&empty), None, VERSION_TIMEOUT);
    assert!(entry.components.is_empty());
    assert_eq!(entry.version, None);
    assert!(!entry.shared);
    assert!(!entry.available);
    assert_eq!(entry.version_text(), "未找到组件");
}

/// 回归：可执行夹具仍被写入（持有可写句柄）时 exec 会得到 `ETXTBSY`；
/// 检测应在超时预算内等待/重试短暂忙，而不是把该组件直接判为不可用。
#[cfg(unix)]
#[test]
fn detect_directory_retries_while_executable_is_being_written() {
    let _guard = lock_fixture_processes();
    let root = TempDir::new("detect-busy");
    let dir = root.join("busy");
    let script = write_script(
        &dir,
        FfmpegComponent::Ffmpeg,
        &version_script(FfmpegComponent::Ffmpeg, "8.0.1", false),
    );

    // 持有可写句柄：此时 exec 该脚本会返回 ETXTBSY；稍后释放，模拟并行测试 fork
    // 时继承写入 fd / 外部安装器正在替换二进制。
    let busy = std::fs::OpenOptions::new()
        .write(true)
        .open(&script)
        .expect("打开夹具写句柄失败");
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(80));
        drop(busy);
    });

    let entry = detect_directory(&candidate(&dir), None, VERSION_TIMEOUT);
    release.join().expect("释放写句柄线程不应 panic");
    assert_eq!(
        entry.version.as_deref(),
        Some("8.0.1"),
        "短暂 ETXTBSY 应在超时内重试成功"
    );
    assert!(entry.available);
    assert!(!entry.shared);
}

#[cfg(unix)]
#[test]
fn detect_directory_falls_back_to_next_component_and_requires_exit_zero() {
    let _guard = lock_fixture_processes();
    let root = TempDir::new("detect-fallback");
    let dir = root.join("fallback");
    // ffmpeg 输出了版本行但退出码非 0 → 不算成功。
    write_executable(
        &dir,
        FfmpegComponent::Ffmpeg,
        "#!/bin/sh\necho 'ffmpeg version 9.9.9 Copyright'\nexit 1\n",
    );
    // ffprobe 退出 0，大小写不敏感的 --enable-shared。
    write_executable(
        &dir,
        FfmpegComponent::Ffprobe,
        "#!/bin/sh\necho 'ffprobe version 7.1.2-static Copyright'\necho 'configuration: --ENABLE-SHARED'\nexit 0\n",
    );
    // ffplay 存在但输出无版本行：不应被调用（ffprobe 已成功）。
    write_executable(
        &dir,
        FfmpegComponent::Ffplay,
        "#!/bin/sh\necho 'ffplay version 1.0.0 Copyright'\n",
    );

    let entry = detect_directory(&candidate(&dir), None, VERSION_TIMEOUT);
    assert_eq!(entry.version.as_deref(), Some("7.1.2-static"));
    assert!(entry.shared);
    assert!(entry.available);
    assert_eq!(
        entry.components,
        vec![
            FfmpegComponent::Ffmpeg,
            FfmpegComponent::Ffprobe,
            FfmpegComponent::Ffplay
        ]
    );

    // 所有组件都失败（退出非 0 / 无匹配）→ 无法读取版本。
    let bad = root.join("unreadable");
    write_executable(
        &bad,
        FfmpegComponent::Ffmpeg,
        "#!/bin/sh\necho 'not ffmpeg output'\nexit 0\n",
    );
    write_executable(
        &bad,
        FfmpegComponent::Ffprobe,
        "#!/bin/sh\necho 'ffprobe version 8.0.0 Copyright'\nexit 3\n",
    );
    let entry = detect_directory(&candidate(&bad), None, VERSION_TIMEOUT);
    assert_eq!(entry.version, None);
    assert!(!entry.available);
    assert_eq!(entry.version_text(), "无法读取版本");
}

#[cfg(unix)]
#[test]
fn detect_directory_timeout_continues_with_next_component() {
    let _guard = lock_fixture_processes();
    let root = TempDir::new("detect-timeout");
    let dir = root.join("slow-ffmpeg");
    write_executable(&dir, FfmpegComponent::Ffmpeg, "#!/bin/sh\nsleep 30\n");
    write_script(
        &dir,
        FfmpegComponent::Ffprobe,
        &version_script(FfmpegComponent::Ffprobe, "8.2.0", false),
    );
    let started = Instant::now();
    let entry = detect_directory(&candidate(&dir), None, Duration::from_millis(150));
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "超时只放弃当前组件，不应等待脚本自然结束"
    );
    assert_eq!(
        entry.version.as_deref(),
        Some("8.2.0"),
        "ffmpeg 超时后应继续检测 ffprobe"
    );
    assert!(entry.available);
}

#[cfg(unix)]
fn spawn_child_script(dir: &Path, component: FfmpegComponent) -> (PathBuf, PathBuf) {
    let root_pid = dir.join("root.pid");
    let child_pid = dir.join("child.pid");
    let body = format!(
        "echo $$ > {root_pid}\nsleep 30 &\necho $! > {child_pid}\nsleep 30",
        root_pid = sh_quote(&path_text(&root_pid)),
        child_pid = sh_quote(&path_text(&child_pid)),
    );
    write_script(dir, component, &body);
    (root_pid, child_pid)
}

#[cfg(unix)]
#[test]
fn scan_timeout_and_cancel_kills_children() {
    let _guard = lock_fixture_processes();
    // 超时：进程树（脚本 + 后台 sleep 子进程）都应被终止。
    let root = TempDir::new("scan-timeout");
    let timeout_dir = root.join("timeout");
    let (timeout_root_pid, timeout_child_pid) =
        spawn_child_script(&timeout_dir, FfmpegComponent::Ffmpeg);
    let empty_cwd = root.join("empty-cwd");
    let empty_exe = root.join("empty-exe");
    std::fs::create_dir_all(&empty_cwd).unwrap();
    std::fs::create_dir_all(&empty_exe).unwrap();
    let timeout_settings = FfmpegVersionSettings::default();
    let timeout_context = ScanContext {
        env_path: None,
        cwd: timeout_dir.clone(),
        exe_dir: empty_exe.clone(),
    };
    let started = Instant::now();
    let entries = scan_with_timeout(
        &timeout_settings,
        &timeout_context,
        None,
        Duration::from_millis(500),
    )
    .expect("超时不应让扫描整体失败");
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "应按注入的短超时返回，而不是等待 5 秒或脚本自然结束"
    );
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].available);
    assert_eq!(entries[0].version_text(), "无法读取版本");
    assert!(wait_for_file(&timeout_child_pid, Duration::from_secs(1)));
    assert!(
        wait_until_dead(read_pid(&timeout_root_pid), Duration::from_secs(2)),
        "超时后脚本根进程应被终止并回收"
    );
    assert!(
        wait_until_dead(read_pid(&timeout_child_pid), Duration::from_secs(2)),
        "超时后后台子进程（进程树）应被终止"
    );

    // 取消：等待子进程启动后取消，应快速返回 Cancelled 并终止整棵进程树。
    let cancel_dir = root.join("cancel");
    let (cancel_root_pid, cancel_child_pid) =
        spawn_child_script(&cancel_dir, FfmpegComponent::Ffmpeg);
    let cancel_settings = FfmpegVersionSettings::default();
    let cancel_context = ScanContext {
        env_path: None,
        cwd: cancel_dir.clone(),
        exe_dir: empty_exe,
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_for_thread = Arc::clone(&cancel);
    let scan_thread = std::thread::spawn(move || {
        scan_with_timeout(
            &cancel_settings,
            &cancel_context,
            Some(cancel_for_thread.as_ref()),
            Duration::from_secs(5),
        )
    });
    let child_ready = wait_for_file(&cancel_child_pid, Duration::from_secs(3));
    if !child_ready {
        cancel.store(true, Ordering::SeqCst);
    }
    let cancel_started = Instant::now();
    cancel.store(true, Ordering::SeqCst);
    let result = scan_thread.join().expect("扫描线程不应 panic");
    assert!(child_ready, "取消前脚本应已启动并写出子进程 pid");
    assert!(
        matches!(result, Err(ScanError::Cancelled)),
        "取消应返回 ScanError::Cancelled，实际：{result:?}"
    );
    assert!(
        cancel_started.elapsed() < Duration::from_secs(3),
        "取消后应快速结束"
    );
    assert!(
        wait_until_dead(read_pid(&cancel_root_pid), Duration::from_secs(2)),
        "取消后脚本根进程应被终止"
    );
    assert!(
        wait_until_dead(read_pid(&cancel_child_pid), Duration::from_secs(2)),
        "取消后后台子进程（进程树）应被终止"
    );

    // 已取消的令牌：立即返回 Cancelled，不启动任何检测。
    let already_cancelled = AtomicBool::new(true);
    let untouched = root.join("untouched");
    let untouched_pid = untouched.join("child.pid");
    spawn_child_script(&untouched, FfmpegComponent::Ffmpeg);
    let contexts = ScanContext {
        env_path: None,
        cwd: untouched,
        exe_dir: PathBuf::new(),
    };
    let result = scan_with_timeout(
        &FfmpegVersionSettings::default(),
        &contexts,
        Some(&already_cancelled),
        Duration::from_secs(5),
    );
    assert!(matches!(result, Err(ScanError::Cancelled)));
    assert!(!untouched_pid.exists(), "已取消时不应启动检测子进程");
}

#[cfg(unix)]
#[test]
fn scan_concurrency_at_most_four() {
    let _guard = lock_fixture_processes();
    let root = TempDir::new("scan-concurrency");
    let mut dirs = Vec::new();
    let mut custom_refs = Vec::new();
    for index in 0..6 {
        let dir = root.join(&format!("dir-{index}"));
        std::fs::create_dir_all(&dir).unwrap();
        let started = dir.join("started");
        let release = dir.join("release");
        let body = format!(
            "printf '%s\\n' \"$$\" > {started}\n\
             i=0\n\
             while [ ! -f {release} ] && [ \"$i\" -lt 100 ]; do\n\
               i=$((i + 1))\n\
               sleep 0.05\n\
             done\n\
             printf '%s\\n' 'ffmpeg version 8.1.3 Copyright'",
            started = sh_quote(&path_text(&started)),
            release = sh_quote(&path_text(&release)),
        );
        write_script(&dir, FfmpegComponent::Ffmpeg, &body);
        dirs.push(dir);
    }
    for dir in &dirs {
        custom_refs.push(dir.as_path());
    }
    let settings = settings_with(&custom_refs, &[]);
    let context = ScanContext {
        env_path: None,
        cwd: root.join("cwd-empty"),
        exe_dir: root.join("exe-empty"),
    };
    let scan_thread = std::thread::spawn(move || scan(&settings, &context, None));

    let started_count = |dirs: &[PathBuf]| {
        dirs.iter()
            .filter(|dir| dir.join("started").exists())
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(3);
    while started_count(&dirs) < MAX_SCAN_CONCURRENCY && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let running_before_release = started_count(&dirs);
    std::thread::sleep(Duration::from_millis(150));
    let still_blocked = started_count(&dirs);

    // 释放所有脚本（包括尚未启动的目录，启动后立即完成）。
    for dir in &dirs {
        std::fs::write(dir.join("release"), "").unwrap();
    }
    let entries = scan_thread
        .join()
        .expect("扫描线程不应 panic")
        .expect("扫描应成功");

    assert_eq!(
        running_before_release, MAX_SCAN_CONCURRENCY,
        "6 个候选应有 4 个并发检测同时阻塞"
    );
    assert_eq!(
        still_blocked, MAX_SCAN_CONCURRENCY,
        "阻塞期间并行检测数不得超过上限 4"
    );
    assert_eq!(entries.len(), 6, "全部候选最终都应被检测");
    for entry in &entries {
        assert_eq!(entry.version.as_deref(), Some("8.1.3"));
        assert!(entry.available);
    }
    assert_eq!(started_count(&dirs), 6, "所有候选的脚本最终都应运行过");
}

// ---------------------------------------------------------------------------
// 常量
// ---------------------------------------------------------------------------

#[test]
fn version_timeout_and_concurrency_constants() {
    assert_eq!(VERSION_TIMEOUT, Duration::from_secs(5));
    assert_eq!(MAX_SCAN_CONCURRENCY, 4);
}
