//! 裁剪预览截帧（与桌面裁剪弹窗一致的预览时间戳/图片输入/截帧参数）。
//!
//! - 预览时间戳映射与 UI `crop.rs::timestamp_seconds` 一致：空/「（默认第 10 秒）」→ `10`，
//!   固定选项映射到秒（第一帧/1/2/3/5/10 分钟），其他值 trim 后原样传给 ffmpeg；
//! - 图片输入（扩展名表与 UI 裁剪弹窗 `IMAGE_EXTENSIONS` 一致，大小写不敏感）不带 `-ss`；
//!   视频输入带 `-ss <解析后的时间戳>`；
//! - 截帧参数与 UI 一致：`-nostdin -hide_banner -loglevel error [-ss <ts>] -i <input>
//!   -frames:v 1 -q:v 1 <唯一临时 PNG> -y`（等价于 image2pipe 输出；临时 PNG 读回后
//!   由守卫在成功/失败/超时路径清理，超时 20 秒）；
//! - 启动 ffmpeg 命中 `ETXTBSY`（可执行文件正被写入/并行测试 fork 继承写入 fd）时，
//!   在 2 秒预算内每 10 ms 重试；其它启动错误立即失败；
//! - 输入必须先经 [`MediaRoots::resolve_media_file`]：仅媒体根内存在的普通文件，根外/符号
//!   链接逃逸/缺失/目录一律在校验阶段拒绝，不会启动 ffmpeg。

use std::io;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::media::{MediaRoots, PathError};

/// 可交给 ffmpeg 解码的图片扩展名（与 UI 裁剪弹窗 `IMAGE_EXTENSIONS` 一致；这些输入不带时间戳）。
const PREVIEW_IMAGE_EXTENSIONS: &[&str] = &[
    "apng", "avif", "bmp", "dib", "exr", "gif", "hdr", "heic", "heif", "ico", "jfif", "jpe",
    "jpeg", "jpg", "jxl", "pam", "pbm", "pcx", "pfm", "pgm", "png", "pnm", "ppm", "psd", "qoi",
    "sgi", "tga", "tif", "tiff", "webp", "xbm", "xpm",
];

/// 预览临时文件前缀（与 UI 一致；测试按前缀统计残留）。
const TEMP_PREFIX: &str = "ffmpegfreeui-rs-crop-preview-";
/// ffmpeg 截帧超时（与 UI 一致）。
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(20);
/// 启动 ffmpeg 命中 `ETXTBSY` 时的有限重试预算。
const SPAWN_BUSY_RETRY_BUDGET: Duration = Duration::from_secs(2);
/// 启动重试间隔（与平台版本检测一致的小间隔）。
const SPAWN_BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(10);

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

/// 裁剪预览错误（输入路径错误或 ffmpeg 启动/超时/失败/输出读取错误）。
#[derive(Debug, thiserror::Error)]
pub enum ClipPreviewError {
    /// 输入路径校验失败（根外/缺失/非普通文件/无效路径）。
    #[error(transparent)]
    Path(#[from] PathError),
    /// 无法创建预览临时目录。
    #[error("无法创建预览临时目录 {}：{source}", .path.display())]
    TempDir {
        /// 临时目录。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
    /// 无法启动 ffmpeg（路径不存在/不可执行）。
    #[error("无法启动 ffmpeg（{}）：{source}", .ffmpeg.display())]
    Spawn {
        /// 配置的 ffmpeg 路径。
        ffmpeg: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
    /// ffmpeg 截帧超时（已终止子进程）。
    #[error("无法读取媒体画面：ffmpeg 超时（{seconds} 秒）")]
    Timeout {
        /// 超时秒数。
        seconds: u64,
    },
    /// ffmpeg 以非零退出码结束（`detail` 含最后一条非空 stderr，带前导全角冒号）。
    #[error("无法读取媒体画面（ffmpeg 退出码 {code}）{detail}")]
    FfmpegFailed {
        /// 退出码文本（取不到时为「未知」）。
        code: String,
        /// 最后一条非空 stderr 详情（为空串或 `：详情`）。
        detail: String,
    },
    /// 等待子进程状态失败。
    #[error("无法读取媒体画面：等待 ffmpeg 失败（{0}）")]
    Wait(String),
    /// 读取 ffmpeg 输出的临时 PNG 失败。
    #[error("无法读取 ffmpeg 截帧结果 {}：{source}", .path.display())]
    ReadOutput {
        /// 临时 PNG 路径。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
    /// ffmpeg 成功退出但未生成非空预览图。
    #[error("无法读取媒体画面：ffmpeg 未生成预览图")]
    MissingOutput,
}

/// 裁剪预览截帧器：持有 ffmpeg 路径、媒体根与临时目录。
#[derive(Debug, Clone)]
pub struct ClipPreviewer {
    ffmpeg: PathBuf,
    roots: Arc<MediaRoots>,
    tmp_dir: PathBuf,
}

impl ClipPreviewer {
    /// 以解析后的 ffmpeg 路径、媒体根与临时目录构造截帧器。
    #[must_use]
    pub fn new(ffmpeg: PathBuf, roots: Arc<MediaRoots>, tmp_dir: PathBuf) -> Self {
        Self {
            ffmpeg,
            roots,
            tmp_dir,
        }
    }

    /// 截取 `input` 在 `timestamp` 处的一帧 PNG 字节。
    ///
    /// `input` 必须位于媒体根内且为普通文件；`timestamp` 按 [`parse_preview_timestamp`] 映射
    /// （图片输入忽略时间戳，不传 `-ss`）。
    pub fn render(&self, input: &Path, timestamp: &str) -> Result<Vec<u8>, ClipPreviewError> {
        let canonical_input = self.roots.resolve_media_file(input)?;
        std::fs::create_dir_all(&self.tmp_dir).map_err(|source| ClipPreviewError::TempDir {
            path: self.tmp_dir.clone(),
            source,
        })?;
        let temp = TempFrame::new(&self.tmp_dir);

        let mut command = ffmpegfreeui_rs_platform::command::new(&self.ffmpeg);
        command
            .arg("-nostdin")
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error");
        if !is_preview_image_path(&canonical_input) {
            command.arg("-ss").arg(parse_preview_timestamp(timestamp));
        }
        command
            .arg("-i")
            .arg(&canonical_input)
            .arg("-frames:v")
            .arg("1")
            .arg("-q:v")
            .arg("1")
            .arg(temp.path())
            .arg("-y");
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let spawn_deadline = Instant::now() + SPAWN_BUSY_RETRY_BUDGET;
        let mut child = loop {
            match command.spawn() {
                Ok(child) => break child,
                Err(source) => {
                    if ffmpegfreeui_rs_platform::command::spawn_is_transiently_busy(&source)
                        && Instant::now() < spawn_deadline
                    {
                        std::thread::sleep(SPAWN_BUSY_RETRY_INTERVAL);
                        continue;
                    }
                    return Err(ClipPreviewError::Spawn {
                        ffmpeg: self.ffmpeg.clone(),
                        source,
                    });
                }
            }
        };

        let deadline = Instant::now() + FFMPEG_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(ClipPreviewError::Timeout {
                            seconds: FFMPEG_TIMEOUT.as_secs(),
                        });
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(ClipPreviewError::Wait(error.to_string()));
                }
            }
        };
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        if !status.success() {
            let code = status
                .code()
                .map_or_else(|| "未知".to_owned(), |code| code.to_string());
            let last = stderr
                .lines()
                .rev()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .unwrap_or_default();
            let detail = if last.is_empty() {
                String::new()
            } else {
                format!("：{last}")
            };
            return Err(ClipPreviewError::FfmpegFailed { code, detail });
        }
        let bytes = std::fs::read(temp.path()).map_err(|source| ClipPreviewError::ReadOutput {
            path: temp.path().to_path_buf(),
            source,
        })?;
        if bytes.is_empty() {
            return Err(ClipPreviewError::MissingOutput);
        }
        Ok(bytes)
    }
}

/// 3FUI `解析预览时间戳`：空/默认 → 10 秒；固定选项映射到秒；其他值 trim 后原样返回。
#[must_use]
pub fn parse_preview_timestamp(text: &str) -> String {
    match text.trim() {
        "" | "（默认第 10 秒）" => "10".to_owned(),
        "第一帧" => "0".to_owned(),
        "1 分钟" => "60".to_owned(),
        "2 分钟" => "120".to_owned(),
        "3 分钟" => "180".to_owned(),
        "5 分钟" => "300".to_owned(),
        "10 分钟" => "600".to_owned(),
        other => other.to_owned(),
    }
}

/// 图片扩展名判定（时间戳参数只对视频生效，与 UI `is_image_path` 一致）。
fn is_preview_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            PREVIEW_IMAGE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        })
}

/// 唯一临时 PNG 路径守卫：离开作用域即删除（成功/失败/超时均清理）。
struct TempFrame {
    path: PathBuf,
}

impl TempFrame {
    fn new(dir: &Path) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        Self {
            path: dir.join(format!("{TEMP_PREFIX}{}-{id}.png", std::process::id())),
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFrame {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{MediaRoots, PathError};
    use std::ffi::OsStr;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

    struct TempTree {
        root: PathBuf,
    }

    impl TempTree {
        fn new(tag: &str) -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("系统时间")
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-service-clip-{tag}-{}-{nanos}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&root).expect("创建临时目录");
            Self { root }
        }

        fn path(&self) -> &Path {
            &self.root
        }

        fn dir(&self, relative: &str) -> PathBuf {
            let path = self.root.join(relative);
            fs::create_dir_all(&path).expect("创建临时子目录");
            path
        }

        fn file(&self, relative: &str, bytes: &[u8]) -> PathBuf {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("创建文件父目录");
            }
            fs::write(&path, bytes).expect("写测试文件");
            path
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn clip_previewer(tree: &TempTree, ffmpeg: &Path) -> (ClipPreviewer, PathBuf, PathBuf) {
        let data = tree.dir("data");
        let media = tree.dir("media");
        let tmp = tree.dir("data/tmp-preview");
        let roots =
            MediaRoots::from_roots(std::slice::from_ref(&media), &data).expect("构造媒体根");
        (
            ClipPreviewer::new(ffmpeg.to_path_buf(), Arc::new(roots), tmp.clone()),
            media,
            tmp,
        )
    }

    fn temp_entries(dir: &Path) -> Vec<PathBuf> {
        let Ok(read_dir) = fs::read_dir(dir) else {
            return Vec::new();
        };
        read_dir
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .collect()
    }

    #[cfg(unix)]
    fn read_args(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("读取假 ffmpeg 参数失败（{}）：{error}", path.display()))
            .lines()
            .map(str::to_owned)
            .collect()
    }

    #[cfg(unix)]
    fn write_fake_ffmpeg(tree: &TempTree, name: &str, args_file: &Path, exit_code: i32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = tree.path().join("bin").join(name);
        fs::create_dir_all(script.parent().expect("脚本父目录")).expect("创建 bin 目录");
        // 假 ffmpeg：记录全部参数；按调用方约定把最后第二个参数当作 PNG 输出并写入固定字节；
        // 成功/失败都会先写输出文件，用于验证失败路径同样清理临时文件。
        let body = format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > '{}'\n\
             count=$#\n\
             i=1\n\
             out=\"\"\n\
             for arg in \"$@\"; do\n\
               if [ \"$i\" -eq $((count - 1)) ]; then out=\"$arg\"; fi\n\
               i=$((i + 1))\n\
             done\n\
             if [ -n \"$out\" ]; then printf 'FAKE-PNG-BYTES' > \"$out\"; fi\n\
             exit {exit_code}\n",
            args_file.display()
        );
        fs::write(&script, body).expect("写假 ffmpeg 脚本");
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("设置脚本可执行");
        script
    }

    #[test]
    fn preview_timestamp_table_matches_ui_parse_preview_timestamp() {
        // 与桌面 `crop.rs::timestamp_seconds` 的映射表逐项一致（边界复制，等价测试钉住）。
        let ui_options = [
            "",
            "第一帧",
            "1 分钟",
            "2 分钟",
            "3 分钟",
            "5 分钟",
            "10 分钟",
        ];
        let expected_seconds = ["10", "0", "60", "120", "180", "300", "600"];
        for (option, seconds) in ui_options.iter().zip(expected_seconds) {
            assert_eq!(
                parse_preview_timestamp(option),
                seconds,
                "UI 时间戳选项 {option:?} 应映射到 {seconds} 秒"
            );
        }
        assert_eq!(parse_preview_timestamp("   "), "10");
        assert_eq!(parse_preview_timestamp("（默认第 10 秒）"), "10");
        // 其他值 trim 后原样传给 ffmpeg。
        assert_eq!(parse_preview_timestamp(" 00:00:07.5 "), "00:00:07.5");
        assert_eq!(parse_preview_timestamp("第 3 秒"), "第 3 秒");

        // 图片扩展名表与桌面裁剪弹窗 `IMAGE_EXTENSIONS` 一致（32 项，小写）。
        #[rustfmt::skip]
        let expected: &[&str] = &[
            "apng", "avif", "bmp", "dib", "exr", "gif", "hdr", "heic", "heif", "ico",
            "jfif", "jpe", "jpeg", "jpg", "jxl", "pam", "pbm", "pcx", "pfm", "pgm",
            "png", "pnm", "ppm", "psd", "qoi", "sgi", "tga", "tif", "tiff", "webp",
            "xbm", "xpm",
        ];
        assert_eq!(PREVIEW_IMAGE_EXTENSIONS, expected);
        assert_eq!(PREVIEW_IMAGE_EXTENSIONS.len(), 32);
        assert!(is_preview_image_path(Path::new("A.PNG")));
        assert!(is_preview_image_path(Path::new("photo.jpeg")));
        assert!(!is_preview_image_path(Path::new("clip.mp4")));
        assert!(!is_preview_image_path(Path::new("noext")));
    }

    #[cfg(unix)]
    #[test]
    fn clip_preview_renders_png_with_fake_ffmpeg_script() {
        let tree = TempTree::new("fake-png");
        let args_file = tree.path().join("args-video.txt");
        let script = write_fake_ffmpeg(&tree, "fake-ffmpeg", &args_file, 0);
        let (previewer, media, tmp) = clip_previewer(&tree, &script);
        let video = tree.file("media/clip.mp4", b"not-a-real-video");

        // 视频输入：默认时间戳（空 → 10 秒）+ 与 UI 相同的截帧参数顺序。
        let bytes = previewer.render(&video, "").expect("假 ffmpeg 截帧");
        assert_eq!(bytes, b"FAKE-PNG-BYTES");
        let args = read_args(&args_file);
        assert_eq!(args.len(), 14, "参数个数：{args:?}");
        assert_eq!(
            &args[..6],
            [
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                "10"
            ]
        );
        assert_eq!(args[6], "-i");
        assert_eq!(
            args[7],
            fs::canonicalize(&video)
                .expect("规范化视频路径")
                .to_string_lossy()
        );
        assert_eq!(&args[8..12], ["-frames:v", "1", "-q:v", "1"]);
        let output = PathBuf::from(&args[12]);
        assert_eq!(
            output.parent(),
            Some(tmp.as_path()),
            "临时 PNG 位于 tmp_dir"
        );
        assert!(
            output
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(TEMP_PREFIX)),
            "临时文件名应以预览前缀命名：{}",
            output.display()
        );
        assert_eq!(args[13], "-y");
        assert!(temp_entries(&tmp).is_empty(), "成功截帧后不得残留临时文件");

        // 固定选项与自定义时间戳：空 → 10；第一帧 → 0；其他原样。
        let _ = previewer.render(&video, "第一帧").expect("第一帧截帧");
        assert_eq!(read_args(&args_file)[5], "0");
        let _ = previewer.render(&video, "10 分钟").expect("10 分钟截帧");
        assert_eq!(read_args(&args_file)[5], "600");
        let _ = previewer
            .render(&video, " 00:00:07.5 ")
            .expect("自定义时间戳截帧");
        assert_eq!(read_args(&args_file)[5], "00:00:07.5");

        // 图片输入按 UI 行为：不带 `-ss` 时间戳参数。
        let image = tree.file("media/poster.PNG", b"fake-image");
        let bytes = previewer.render(&image, "1 分钟").expect("图片输入截帧");
        assert_eq!(bytes, b"FAKE-PNG-BYTES");
        let args = read_args(&args_file);
        assert!(
            !args.iter().any(|arg| arg == "-ss"),
            "图片输入不带 -ss：{args:?}"
        );
        assert_eq!(args.len(), 12, "图片输入参数个数：{args:?}");
        assert_eq!(args[4], "-i");
        assert_eq!(
            args[5],
            fs::canonicalize(&image)
                .expect("规范化图片路径")
                .to_string_lossy()
        );
        assert_eq!(args[6], "-frames:v");
        assert!(temp_entries(&tmp).is_empty(), "图片截帧后不得残留临时文件");
        assert!(media.is_dir());
    }

    #[test]
    fn clip_preview_rejects_outside_root_input() {
        let tree = TempTree::new("outside");
        let missing_ffmpeg = tree.path().join("bin/does-not-exist-ffmpeg");
        let (previewer, media, tmp) = clip_previewer(&tree, &missing_ffmpeg);
        let outside = tree.file("outside/secret.mp4", b"secret");

        let error = previewer
            .render(&outside, "第一帧")
            .expect_err("根外输入必须拒绝");
        assert!(
            matches!(error, ClipPreviewError::Path(PathError::OutsideRoot(_))),
            "{error}"
        );
        assert!(
            temp_entries(&tmp).is_empty(),
            "被拒绝的输入不得留下临时文件"
        );

        let missing = media.join("missing.mp4");
        let error = previewer
            .render(&missing, "")
            .expect_err("缺失输入必须拒绝");
        assert!(
            matches!(error, ClipPreviewError::Path(PathError::NotFound(_))),
            "{error}"
        );

        let dir = tree.dir("media/sub");
        let error = previewer.render(&dir, "").expect_err("目录不是媒体文件");
        assert!(
            matches!(error, ClipPreviewError::Path(PathError::NotAFile(_))),
            "{error}"
        );

        // 根内普通文件在进入 ffmpeg 阶段前通过解析（此处 ffmpeg 缺失 → Spawn 错误，而非 Path 错误）。
        let valid = tree.file("media/valid.mp4", b"x");
        let error = previewer.render(&valid, "").expect_err("缺失 ffmpeg");
        assert!(
            matches!(error, ClipPreviewError::Spawn { .. }),
            "有效输入应进入 ffmpeg 启动阶段：{error}"
        );
        assert!(temp_entries(&tmp).is_empty());

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let escape = media.join("escape.mp4");
            symlink(&outside, &escape).expect("创建逃逸符号链接");
            let error = previewer
                .render(&escape, "第一帧")
                .expect_err("符号链接逃逸输入必须拒绝");
            assert!(
                matches!(error, ClipPreviewError::Path(PathError::OutsideRoot(_))),
                "{error}"
            );
            assert!(
                temp_entries(&tmp).is_empty(),
                "符号链接逃逸不得留下临时文件"
            );
        }
    }

    /// 回归：假 ffmpeg 仍被写入（持有可写句柄，等价于并行测试 fork 时继承写入 fd，
    /// 或外部安装器正在替换二进制）时 exec 会得到 `ETXTBSY`；截帧应在有限预算内
    /// 小间隔重试，而不是把该次启动直接判为失败。
    #[cfg(unix)]
    #[test]
    fn clip_preview_retries_while_fake_ffmpeg_is_being_written() {
        let tree = TempTree::new("busy");
        let args_file = tree.path().join("args-busy.txt");
        let script = write_fake_ffmpeg(&tree, "fake-ffmpeg-busy", &args_file, 0);
        let (previewer, _media, tmp) = clip_previewer(&tree, &script);
        let video = tree.file("media/clip.mp4", b"x");

        // 持有可写句柄：此时 exec 该脚本会返回 ETXTBSY；稍后释放，模拟并行测试
        // fork 时继承写入 fd / 外部安装器正在替换二进制。
        let busy = fs::OpenOptions::new()
            .write(true)
            .open(&script)
            .expect("打开夹具写句柄");
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            drop(busy);
        });

        let bytes = previewer
            .render(&video, "第一帧")
            .expect("短暂 ETXTBSY 应在预算内重试成功");
        release.join().expect("释放写句柄线程不应 panic");
        assert_eq!(bytes, b"FAKE-PNG-BYTES");
        assert_eq!(read_args(&args_file)[0], "-nostdin");
        assert!(
            temp_entries(&tmp).is_empty(),
            "重试成功后不得残留临时文件：{:?}",
            temp_entries(&tmp)
        );
    }

    #[cfg(unix)]
    #[test]
    fn clip_preview_cleans_temp_files() {
        let tree = TempTree::new("cleanup");
        let args_file = tree.path().join("args-ok.txt");
        let script = write_fake_ffmpeg(&tree, "fake-ffmpeg-ok", &args_file, 0);
        let (previewer, media, tmp) = clip_previewer(&tree, &script);
        let video = tree.file("media/clip.mp4", b"x");

        let bytes = previewer.render(&video, "第一帧").expect("成功截帧");
        assert_eq!(bytes, b"FAKE-PNG-BYTES");
        assert!(
            temp_entries(&tmp).is_empty(),
            "成功截帧后 tmp_dir 不得残留任何临时文件：{:?}",
            temp_entries(&tmp)
        );
        let args = read_args(&args_file);
        let output = PathBuf::from(&args[12]);
        assert!(!output.exists(), "临时 PNG 应已删除：{}", output.display());

        // 失败路径：假 ffmpeg 已创建输出文件后以退出码 3 失败 → 仍必须清理临时文件。
        let fail_args = tree.path().join("args-fail.txt");
        let fail_script = write_fake_ffmpeg(&tree, "fake-ffmpeg-fail", &fail_args, 3);
        let data = tree.dir("data");
        let roots = MediaRoots::from_roots(std::slice::from_ref(&media), &data).expect("媒体根");
        let failing = ClipPreviewer::new(fail_script, Arc::new(roots), tmp.clone());
        let error = failing
            .render(&video, "第一帧")
            .expect_err("失败脚本必须报错");
        assert!(
            matches!(error, ClipPreviewError::FfmpegFailed { .. }),
            "应映射为 ffmpeg 失败：{error}"
        );
        assert!(error.to_string().contains('3'), "错误应含退出码：{error}");
        let fail_args_values = read_args(&fail_args);
        let fail_output = PathBuf::from(&fail_args_values[12]);
        assert!(
            fail_args_values.len() == 14,
            "失败脚本仍应收到完整参数：{fail_args_values:?}"
        );
        assert!(
            !fail_output.exists(),
            "失败后临时 PNG 也应删除：{}",
            fail_output.display()
        );
        assert!(
            temp_entries(&tmp).is_empty(),
            "失败截帧后 tmp_dir 不得残留任何临时文件：{:?}",
            temp_entries(&tmp)
        );

        // 连续截帧使用互不冲突的临时文件名（唯一名）。
        let first = previewer.render(&video, "0").expect("第一次");
        let first_output = PathBuf::from(&read_args(&args_file)[12]);
        let second = previewer.render(&video, "1").expect("第二次");
        let second_output = PathBuf::from(&read_args(&args_file)[12]);
        assert_eq!(first, b"FAKE-PNG-BYTES");
        assert_eq!(second, b"FAKE-PNG-BYTES");
        assert_ne!(first_output, second_output, "每次截帧应使用唯一临时文件名");
        assert!(temp_entries(&tmp).is_empty());
    }

    #[test]
    fn clip_preview_missing_ffmpeg_returns_error() {
        let tree = TempTree::new("missing-ffmpeg");
        let missing_ffmpeg = tree.path().join("bin/missing-ffmpeg");
        let (previewer, media, tmp) = clip_previewer(&tree, &missing_ffmpeg);
        let video = tree.file("media/clip.mp4", b"x");

        let error = previewer
            .render(&video, "第一帧")
            .expect_err("缺失 ffmpeg 必须返回错误");
        assert!(
            matches!(error, ClipPreviewError::Spawn { .. }),
            "缺失 ffmpeg 应映射为启动失败：{error}"
        );
        let message = error.to_string();
        assert!(message.contains("ffmpeg"), "{message}");
        assert!(
            message.contains("missing-ffmpeg")
                || message.contains(&missing_ffmpeg.display().to_string()),
            "错误消息应包含 ffmpeg 路径：{message}"
        );
        assert!(temp_entries(&tmp).is_empty(), "启动失败后不得残留临时文件");
        let _ = media;
    }

    fn configured_real_ffmpeg() -> Option<PathBuf> {
        let value = std::env::var_os("FFMPEGFREEUI_RS_TEST_FFMPEG")?;
        if value.is_empty() {
            return None;
        }
        if value == OsStr::new("1") {
            let bin = std::env::var_os("FFMPEGFREEUI_RS_TEST_FFMPEG_BIN")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("ffmpeg"));
            return Some(bin);
        }
        Some(PathBuf::from(value))
    }

    #[test]
    fn clip_preview_real_ffmpeg_extracts_frame_if_configured() {
        let Some(ffmpeg) = configured_real_ffmpeg() else {
            eprintln!(
                "跳过真实 ffmpeg 截帧测试：未设置 FFMPEGFREEUI_RS_TEST_FFMPEG（可设为 ffmpeg 路径或 1）"
            );
            return;
        };
        let tree = TempTree::new("real-ffmpeg");
        let media = tree.dir("media");
        let data = tree.dir("data");
        let tmp = tree.dir("data/tmp-preview");
        let video = media.join("source.mp4");

        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=160x120:rate=10",
                "-t",
                "0.5",
                "-pix_fmt",
                "yuv420p",
                "-y",
            ])
            .arg(&video)
            .status()
            .expect("启动真实 ffmpeg 生成测试视频");
        assert!(status.success(), "生成测试视频失败：{ffmpeg:?}");

        let roots = MediaRoots::from_roots(std::slice::from_ref(&media), &data).expect("媒体根");
        let previewer = ClipPreviewer::new(ffmpeg.clone(), Arc::new(roots), tmp.clone());
        let png = previewer
            .render(&video, "第一帧")
            .expect("真实 ffmpeg 截帧应返回 PNG");
        assert!(
            png.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
            "应返回 PNG 字节（实际 {} 字节，开头 {:?}）",
            png.len(),
            &png[..png.len().min(8)]
        );
        assert!(png.len() > 8, "PNG 应包含更多字节：{}", png.len());
        assert!(
            temp_entries(&tmp).is_empty(),
            "真实截帧后 tmp_dir 不得残留临时文件：{:?}",
            temp_entries(&tmp)
        );

        if let Some(output) = std::env::var_os("FFMPEGFREEUI_RS_TEST_CLIP_PREVIEW_OUTPUT") {
            fs::write(&output, &png).expect("写出 PNG 产物");
        }
    }
}
