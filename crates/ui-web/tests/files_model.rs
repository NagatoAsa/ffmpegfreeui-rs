//! pure file-browser model tests (native, no wasm) plus `FilePicker`
//! remote behaviour through an installed fake `FileSource`:
//!
//! - `/fs/roots` + `/fs/list` DTO mapping (`roots_and_list_map_entries`);
//! - root-contained path resolution / outside rejection
//!   (`navigate_inside_root_and_reject_outside`);
//! - request de-duplication and stale-result suppression
//!   (`request_dedup_and_stale_result_ignored`);
//! - picker multi-select + folder mode (`multi_select_and_dir_mode`);
//! - local media filtering + hidden toggle without extra requests
//!   (`media_filter_and_hidden_toggle`);
//! - save mode rejected on remote (`save_mode_rejected_on_remote`);
//! - error state rendered and retryable (`error_state_renders_and_retries`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use ffmpegfreeui_rs_ui::file_picker::{
    FileFilter, FilePicker, FilePickerMode, REMOTE_NO_ROOTS_ERROR, REMOTE_SAVE_UNSUPPORTED_MESSAGE,
    SelectModifiers, is_within_media_roots, resolve_remote_target,
};
use ffmpegfreeui_rs_ui::remote::files::{DirEntryData, FileSource, install_file_source};
use ffmpegfreeui_rs_ui::theme::Theme;
use ffmpegfreeui_rs_ui_web::core::files::{
    ListRequests, RootsCache, encode_query_value, list_url, map_list_error, parse_list, parse_roots,
};

// ---------------------------------------------------------------------------
// Fake FileSource
// ---------------------------------------------------------------------------

struct FakeSource {
    roots: Vec<PathBuf>,
    entries: HashMap<PathBuf, Vec<DirEntryData>>,
    /// Paths whose first list request fails (retry then succeeds).
    fail_once: Mutex<HashSet<PathBuf>>,
    /// Paths whose fetch is held open until the test calls `complete_path`
    /// (simulates a slow `/fs/list` fetch; several callers may share it).
    deferred: Mutex<HashSet<PathBuf>>,
    /// The real in-flight de-duplication/stale model used by `HttpFileSource`.
    requests: Mutex<ListRequests>,
    /// Fetch owner id (the id returned by `begin` with `start=true`) per deferred path.
    fetches: Mutex<HashMap<PathBuf, u64>>,
    /// Per-path request counts (to prove filters/hidden toggles do not refetch).
    counts: Mutex<HashMap<PathBuf, u64>>,
}

impl FakeSource {
    fn count_for(&self, path: &str) -> u64 {
        self.counts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(Path::new(path))
            .copied()
            .unwrap_or(0)
    }

    /// Complete a deferred fetch for `path`; every caller waiting on that fetch
    /// (including same-path de-duplicated callers) receives its own result.
    fn complete_path(&self, path: &str) {
        let path = Path::new(path);
        let fetch_id = self
            .fetches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(path)
            .unwrap_or_else(|| panic!("no deferred fetch for {}", path.display()));
        let entries = self.entries.get(path).cloned().unwrap_or_default();
        let accepted = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .complete(fetch_id, Ok(entries));
        assert!(
            accepted,
            "fetch for {} should still be pending",
            path.display()
        );
    }
}

impl FileSource for FakeSource {
    fn roots(&self) -> Vec<PathBuf> {
        self.roots.clone()
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn request_list(&self, path: &Path) -> u64 {
        let (id, start) = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .begin(path);
        if !start {
            // Same-path in-flight request: share the existing fetch, no new network call.
            return id;
        }
        *self
            .counts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(path.to_path_buf())
            .or_insert(0) += 1;
        if self
            .deferred
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(path)
        {
            self.fetches
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(path.to_path_buf(), id);
            return id;
        }
        let result = if self
            .fail_once
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(path)
        {
            Err(format!("无法读取文件夹 {}：服务器内部错误", path.display()))
        } else {
            Ok(self.entries.get(path).cloned().unwrap_or_default())
        };
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .complete(id, result);
        id
    }

    fn poll_list(&self, id: u64) -> Option<Result<Vec<DirEntryData>, String>> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .poll(id)
    }

    fn save_supported(&self) -> bool {
        false
    }
}

fn entry(
    parent: &Path,
    name: &str,
    is_dir: bool,
    size: u64,
    modified: Option<u64>,
) -> DirEntryData {
    DirEntryData {
        name: name.to_owned(),
        path: parent.join(name),
        is_dir,
        size_bytes: (!is_dir).then_some(size),
        modified_unix_ms: modified,
    }
}

fn fake() -> Arc<FakeSource> {
    static SOURCE: OnceLock<Arc<FakeSource>> = OnceLock::new();
    SOURCE
        .get_or_init(|| {
            let media = PathBuf::from("/media");
            let sub = media.join("sub");
            let filter = media.join("filter-test");
            let retry = media.join("retry-once");
            let save = media.join("save-test");
            let collector = media.join("collector-dir");
            let concurrent_a = media.join("concurrent-a");
            let concurrent_b = media.join("concurrent-b");
            let shared = media.join("shared");
            let mut entries = HashMap::new();
            entries.insert(
                media.clone(),
                vec![
                    entry(&media, "sub", true, 0, None),
                    entry(&media, ".hidden-dir", true, 0, None),
                    entry(&media, "clip.mp4", false, 2048, Some(1_700_000_000_000)),
                    entry(&media, "readme.txt", false, 7, None),
                    entry(&media, "song.mp3", false, 512, None),
                    entry(&media, ".hidden.mkv", false, 1, None),
                ],
            );
            entries.insert(
                sub.clone(),
                vec![entry(&sub, "nested.mkv", false, 99, None)],
            );
            entries.insert(
                filter.clone(),
                vec![
                    entry(&filter, "folder", true, 0, None),
                    entry(&filter, ".hidden-dir", true, 0, None),
                    entry(&filter, "clip.MP4", false, 10, None),
                    entry(&filter, "notes.txt", false, 30, None),
                    entry(&filter, "song.flac", false, 20, None),
                    entry(&filter, ".secret.mkv", false, 40, None),
                ],
            );
            entries.insert(
                retry.clone(),
                vec![entry(&retry, "ok.mp4", false, 100, None)],
            );
            entries.insert(save.clone(), vec![entry(&save, "out.txt", false, 1, None)]);
            entries.insert(
                collector.clone(),
                vec![entry(&collector, "collected.mkv", false, 1, None)],
            );
            entries.insert(
                concurrent_a.clone(),
                vec![entry(&concurrent_a, "a.mkv", false, 1, None)],
            );
            entries.insert(
                concurrent_b.clone(),
                vec![entry(&concurrent_b, "b.mkv", false, 1, None)],
            );
            entries.insert(
                shared.clone(),
                vec![entry(&shared, "shared.mkv", false, 1, None)],
            );
            let source = Arc::new(FakeSource {
                roots: vec![media],
                entries,
                fail_once: Mutex::new(HashSet::from([retry])),
                deferred: Mutex::new(HashSet::from([
                    collector,
                    concurrent_a,
                    concurrent_b,
                    shared,
                ])),
                requests: Mutex::new(ListRequests::new()),
                fetches: Mutex::new(HashMap::new()),
                counts: Mutex::new(HashMap::new()),
            });
            let _ = install_file_source(source.clone());
            source
        })
        .clone()
}

// ---------------------------------------------------------------------------
// Rendering helpers
// ---------------------------------------------------------------------------

fn names(picker: &FilePicker) -> Vec<String> {
    picker
        .entries()
        .iter()
        .map(|entry| entry.name.clone())
        .collect()
}

fn index_of(picker: &FilePicker, name: &str) -> usize {
    picker
        .entries()
        .iter()
        .position(|entry| entry.name == name)
        .unwrap_or_else(|| panic!("列表里应有 {name}"))
}

fn run_frame(ctx: &egui::Context, picker: &mut FilePicker, theme: &Theme) -> Vec<String> {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::vec2(1000.0, 760.0),
        )),
        ..egui::RawInput::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        let _ = picker.show(ui.ctx(), theme);
    });
    let mut texts = Vec::new();
    fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
            egui::Shape::Vec(shapes) => {
                for shape in shapes {
                    walk(shape, out);
                }
            }
            _ => {}
        }
    }
    for clipped in &output.shapes {
        walk(&clipped.shape, &mut texts);
    }
    output.textures_delta.clear();
    texts
}

fn pump(ctx: &egui::Context, picker: &mut FilePicker, theme: &Theme, frames: usize) -> Vec<String> {
    let mut last = Vec::new();
    for _ in 0..frames {
        last = run_frame(ctx, picker, theme);
    }
    last
}

fn context() -> (egui::Context, Theme) {
    let ctx = egui::Context::default();
    let theme = Theme::dark();
    theme.apply(&ctx, 1.0);
    (ctx, theme)
}

// ---------------------------------------------------------------------------
// Model tests
// ---------------------------------------------------------------------------

#[test]
fn roots_and_list_map_entries() {
    let roots = parse_roots(r#"{"roots":["/media","/mnt/media","/media","  "]}"#)
        .expect("媒体根响应应可解析");
    assert_eq!(
        roots,
        vec![PathBuf::from("/media"), PathBuf::from("/mnt/media")],
        "保留顺序、去重、忽略空白项"
    );

    let listing = parse_list(
        r#"{
            "path": "/media",
            "entries": [
                {"name":"sub","path":"/media/sub","kind":"dir","is_media":false},
                {"name":"clip & 1.mp4","path":"/media/clip & 1.mp4","kind":"file","is_media":true,"size":2048,"modified_unix_ms":1700000000000},
                {"name":"readme.txt","path":"/media/readme.txt","kind":"file","is_media":false,"size":7}
            ]
        }"#,
    )
    .expect("目录列表响应应可解析");
    assert_eq!(listing.path, Some(PathBuf::from("/media")));
    assert_eq!(listing.entries.len(), 3);

    let sub = &listing.entries[0];
    assert_eq!(sub.data.name, "sub");
    assert_eq!(sub.data.path, PathBuf::from("/media/sub"));
    assert!(sub.data.is_dir);
    assert_eq!(sub.data.size_bytes, None, "目录不携带大小");
    assert!(!sub.is_media, "is_media 应映射到模型（目录恒为 false）");

    let clip = &listing.entries[1];
    assert_eq!(clip.data.name, "clip & 1.mp4");
    assert!(!clip.data.is_dir);
    assert_eq!(clip.data.size_bytes, Some(2048));
    assert_eq!(clip.data.modified_unix_ms, Some(1_700_000_000_000));
    assert!(clip.is_media);

    let readme = &listing.entries[2];
    assert_eq!(readme.data.size_bytes, Some(7));
    assert_eq!(readme.data.modified_unix_ms, None);
    assert!(!readme.is_media);

    // 省略 path = 根列表响应（path 为 None）也能映射。
    let roots_listing = parse_list(
        r#"{"entries":[{"name":"media","path":"/media","kind":"dir","is_media":false}]}"#,
    )
    .expect("根列表响应应可解析");
    assert_eq!(roots_listing.path, None);
    assert_eq!(roots_listing.entries[0].data.path, PathBuf::from("/media"));

    // URL 编码：路径整体作为查询值（含 `/`、空格、中文、`&`）。
    assert_eq!(
        encode_query_value("/media/中文 目录/a&b.mp4"),
        "%2Fmedia%2F%E4%B8%AD%E6%96%87%20%E7%9B%AE%E5%BD%95%2Fa%26b.mp4"
    );
    assert_eq!(
        list_url(Path::new("/media/中文 目录/clip & 1.mp4")),
        "/api/v1/fs/list?path=%2Fmedia%2F%E4%B8%AD%E6%96%87%20%E7%9B%AE%E5%BD%95%2Fclip%20%26%201.mp4"
    );

    // API 错误 → 中文提示（401 统一为重新登录；越界/无效/缺失保持中文原因）。
    let body_outside =
        r#"{"error":{"code":"path_outside_root","message":"路径不在允许的媒体根内"}}"#;
    let mapped = map_list_error(400, body_outside, Path::new("/media/escape"));
    assert!(
        mapped.contains("路径不在允许的媒体根内"),
        "越界错误应为中文：{mapped}"
    );
    let body_invalid = r#"{"error":{"code":"invalid_path","message":"路径无效"}}"#;
    assert!(map_list_error(400, body_invalid, Path::new("/media/../x")).contains("无效路径"));
    let body_missing = r#"{"error":{"code":"not_found","message":"资源不存在"}}"#;
    assert!(
        map_list_error(404, body_missing, Path::new("/media/missing")).contains("文件夹不存在")
    );
    let body_401 = r#"{"error":{"code":"unauthenticated","message":"未登录或会话已失效"}}"#;
    assert_eq!(
        map_list_error(401, body_401, Path::new("/media")),
        "登录已过期，请重新登录"
    );
    let body_500 = r#"{"error":{"code":"internal","message":"服务器内部错误"}}"#;
    let mapped = map_list_error(500, body_500, Path::new("/media"));
    assert!(
        mapped.contains("无法读取文件夹") && mapped.contains("服务器内部错误"),
        "服务端错误应与桌面文案风格一致：{mapped}"
    );
}

#[test]
fn navigate_inside_root_and_reject_outside() {
    let roots = vec![PathBuf::from("/media"), PathBuf::from("/mnt/media")];

    // 根内相对/绝对路径 + `.` 规范化。
    assert_eq!(
        resolve_remote_target(&roots, Path::new("/media"), Path::new("sub/clip.mp4"))
            .expect("根内相对路径应允许"),
        PathBuf::from("/media/sub/clip.mp4")
    );
    assert_eq!(
        resolve_remote_target(&roots, Path::new("/media"), Path::new("/media/./sub"))
            .expect("`.` 应被规范化"),
        PathBuf::from("/media/sub")
    );
    assert_eq!(
        resolve_remote_target(&roots, Path::new("/media"), Path::new("/mnt/media/other"))
            .expect("第二个媒体根内绝对路径应允许"),
        PathBuf::from("/mnt/media/other")
    );
    assert_eq!(
        resolve_remote_target(&roots, Path::new("/media"), Path::new("/media"))
            .expect("媒体根本身应允许"),
        PathBuf::from("/media")
    );

    // 越界（包括前缀相似但不同根：`/media2` 不属于 `/media`）。
    for outside in ["/etc", "/media2/x", "/mnt/media2"] {
        let error = resolve_remote_target(&roots, Path::new("/media"), Path::new(outside))
            .expect_err("根外路径应拒绝");
        assert!(
            error.contains("路径不在允许的媒体根内"),
            "越界错误应明确中文：{outside} -> {error}"
        );
    }
    // `..`/NUL 一律非法（即使解析后可能仍在根内）。
    for invalid in ["../etc", "/media/../etc", "/media/sub/../sub"] {
        let error = resolve_remote_target(&roots, Path::new("/media"), Path::new(invalid))
            .expect_err("含 .. 的路径应拒绝");
        assert!(error.contains("无效路径"), "{invalid} -> {error}");
    }
    let nul = format!("/media/{}", '\0');
    assert!(
        resolve_remote_target(&roots, Path::new("/media"), Path::new(&nul))
            .expect_err("NUL 路径应拒绝")
            .contains("无效路径")
    );
    // 空输入 / 无媒体根。
    assert!(
        resolve_remote_target(&roots, Path::new("/media"), Path::new(""))
            .expect_err("空路径应拒绝")
            .contains("请输入文件夹路径")
    );
    assert_eq!(
        resolve_remote_target(&[], Path::new("/"), Path::new("/media"))
            .expect_err("无媒体根应拒绝"),
        REMOTE_NO_ROOTS_ERROR
    );
    assert_eq!(
        REMOTE_NO_ROOTS_ERROR,
        "未配置媒体根（至少需要一个已存在的绝对目录）"
    );

    assert!(is_within_media_roots(&roots, Path::new("/media")));
    assert!(is_within_media_roots(&roots, Path::new("/mnt/media/a/b")));
    assert!(!is_within_media_roots(&roots, Path::new("/mnt/media2")));
    assert!(!is_within_media_roots(&roots, Path::new("/")));
}

#[test]
fn request_dedup_and_stale_result_ignored() {
    let entry_a = DirEntryData {
        name: "a.mp4".to_owned(),
        path: PathBuf::from("/media/a.mp4"),
        is_dir: false,
        size_bytes: Some(1),
        modified_unix_ms: None,
    };
    let entry_b = DirEntryData {
        name: "b.mp4".to_owned(),
        path: PathBuf::from("/media/b.mp4"),
        is_dir: false,
        size_bytes: Some(2),
        modified_unix_ms: None,
    };

    let mut requests = ListRequests::new();
    let path_a = Path::new("/media/a");
    let path_b = Path::new("/media/b");

    // Concurrent contexts (e.g. a file picker and the prepare-page folder
    // collector) own independent request ids; neither may invalidate the other.
    let (id_a, start_a) = requests.begin(path_a);
    assert!(start_a, "首次请求应启动获取");
    let (id_b, start_b) = requests.begin(path_b);
    assert!(start_b, "不同路径应各自启动获取");
    assert_ne!(id_a, id_b);
    assert!(requests.is_pending(id_a));
    assert!(requests.is_pending(id_b));
    assert_eq!(requests.poll(id_a), None, "进行中不可取结果");
    assert_eq!(requests.poll(id_b), None);

    // 逆序完成也必须各自交付（旧实现会让新请求顶掉旧 pending）。
    assert!(requests.complete(id_b, Ok(vec![entry_b.clone()])));
    assert!(
        requests.complete(id_a, Ok(vec![entry_a.clone()])),
        "并发请求的结果不得被丢弃"
    );
    assert_eq!(
        requests
            .poll(id_a)
            .expect("A 结果应可取")
            .expect("应为成功")[0]
            .name,
        "a.mp4"
    );
    assert_eq!(
        requests
            .poll(id_b)
            .expect("B 结果应可取")
            .expect("应为成功")[0]
            .name,
        "b.mp4"
    );
    assert_eq!(requests.poll(id_a), None, "结果取走后不再返回");
    assert_eq!(requests.poll(id_b), None);

    // 同一路径在途：幂等去重共享一次 fetch，但每个调用方拿到独立 id 与独立结果。
    let (owner, start_owner) = requests.begin(path_a);
    assert!(start_owner);
    let (waiter, start_waiter) = requests.begin(path_a);
    assert_ne!(owner, waiter, "同一路径的并发调用方各有独立请求号");
    assert!(!start_waiter, "并发去重：同一路径不得重复请求");
    assert!(requests.is_pending(owner));
    assert!(requests.is_pending(waiter));
    assert_eq!(requests.poll(owner), None, "进行中不可取结果");
    assert!(requests.complete(owner, Ok(vec![entry_a.clone()])));
    assert_eq!(
        requests
            .poll(owner)
            .expect("owner 结果应可取")
            .expect("应为成功")[0]
            .name,
        "a.mp4"
    );
    assert_eq!(
        requests
            .poll(waiter)
            .expect("共享同一 fetch 的 waiter 也应取得结果")
            .expect("应为成功")[0]
            .name,
        "a.mp4"
    );
    assert_eq!(requests.poll(waiter), None);

    // 错误结果同样共享给等待同一路径的所有调用方。
    let (err_owner, _) = requests.begin(path_b);
    let (err_waiter, _) = requests.begin(path_b);
    assert!(requests.complete(
        err_owner,
        Err("无法读取文件夹 /media/b：服务器内部错误".to_owned())
    ));
    assert!(requests.poll(err_owner).expect("错误结果应可取").is_err());
    assert!(
        requests
            .poll(err_waiter)
            .expect("共享 fetch 的错误也应交付")
            .is_err()
    );

    // 迟到/重复完成：旧请求已完成后再 complete 必须忽略；旧结果不会泄露给新请求。
    let (old_id, start_old) = requests.begin(path_a);
    assert!(start_old);
    assert!(requests.complete(old_id, Ok(vec![entry_a.clone()])));
    assert!(
        !requests.complete(old_id, Ok(vec![entry_a.clone()])),
        "重复/迟到的完成结果应被忽略"
    );
    let (new_id, start_new) = requests.begin(path_a);
    assert!(start_new, "已完成的结果不得满足新的请求，必须重新获取");
    assert_ne!(old_id, new_id);
    assert_eq!(
        requests.poll(new_id),
        None,
        "新请求不得拿到旧请求的过期结果"
    );
    assert_eq!(
        requests
            .poll(old_id)
            .expect("旧结果仍属于旧请求")
            .expect("应为成功")[0]
            .name,
        "a.mp4"
    );
    assert!(requests.complete(new_id, Ok(vec![entry_b.clone()])));
    assert_eq!(
        requests
            .poll(new_id)
            .expect("新请求结果应可取")
            .expect("应为成功")[0]
            .name,
        "b.mp4"
    );
    assert!(
        !requests.complete(999_999, Ok(Vec::new())),
        "未知请求号应忽略"
    );
}

#[test]
fn roots_cache_retries_after_failure_and_empty_response() {
    let mut cache = RootsCache::new();
    assert!(cache.roots().is_empty());
    assert!(cache.begin_auto(), "首次 roots() 触发自动 /fs/roots 获取");
    assert!(cache.is_in_flight());
    assert!(!cache.begin_auto(), "在途/已尝试后自动路径不得重发");
    assert!(!cache.begin_retry(), "在途时显式重试也不得并发重复获取");
    cache.fail();
    assert!(!cache.is_in_flight());
    assert!(cache.roots().is_empty());
    assert!(
        !cache.begin_auto(),
        "自动路径失败后不得每帧重试（防请求轰炸）"
    );
    assert!(cache.begin_retry(), "显式重试必须能重新获取 roots");
    assert!(cache.is_in_flight());
    assert!(!cache.complete(Vec::new()), "空 roots 响应应按失败处理");
    assert!(!cache.is_in_flight());
    assert!(cache.roots().is_empty());
    assert!(!cache.begin_auto());
    assert!(cache.begin_retry());
    assert!(cache.complete(vec![PathBuf::from("/media")]));
    assert_eq!(cache.roots(), &[PathBuf::from("/media")]);
    assert!(!cache.is_in_flight());
    assert!(!cache.begin_auto(), "已有缓存不应再自动获取");
    assert!(!cache.begin_retry(), "已有缓存时无根重试不适用");

    // shell 已取到的 /fs/roots 可种子化缓存，避免额外请求。
    let mut seeded = RootsCache::new();
    seeded.seed(vec![PathBuf::from("/media")]);
    assert_eq!(seeded.roots(), &[PathBuf::from("/media")]);
    assert!(!seeded.begin_auto());
    assert!(!seeded.begin_retry());
    // 空种子忽略。
    let mut empty = RootsCache::new();
    empty.seed(Vec::new());
    assert!(empty.roots().is_empty());
    assert!(empty.begin_auto());
}

#[test]
fn concurrent_picker_and_collector_requests_are_isolated() {
    let fake = fake();
    let (ctx, theme) = context();

    // Prepare-page folder collector owns a deferred /fs/list request while a
    // picker opens and requests the media root.
    let collector_id = fake.request_list(Path::new("/media/collector-dir"));
    let mut picker = FilePicker::new(FilePickerMode::OpenFiles, "/media");
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert_eq!(
        names(&picker),
        vec!["sub", "clip.mp4", "readme.txt", "song.mp3"]
    );
    assert!(picker.error().is_none());
    // Opening the picker must not invalidate the collector's pending request.
    fake.complete_path("/media/collector-dir");
    let collected = fake
        .poll_list(collector_id)
        .expect("collector callback must still be delivered after picker opens");
    assert_eq!(
        collected.expect("collector result ok")[0].name,
        "collected.mkv"
    );

    // Two pickers with deferred fetches: completing B first must not lose A.
    let mut picker_a = FilePicker::new(FilePickerMode::OpenFiles, "/media/concurrent-a");
    let mut picker_b = FilePicker::new(FilePickerMode::OpenFiles, "/media/concurrent-b");
    assert!(picker_a.is_loading() && picker_b.is_loading());
    let _ = pump(&ctx, &mut picker_a, &theme, 2);
    let _ = pump(&ctx, &mut picker_b, &theme, 2);
    assert!(
        picker_a.is_loading() && picker_b.is_loading(),
        "deferred fetches stay pending"
    );
    fake.complete_path("/media/concurrent-b");
    let _ = pump(&ctx, &mut picker_b, &theme, 2);
    assert_eq!(names(&picker_b), vec!["b.mkv"]);
    assert!(
        picker_a.is_loading(),
        "picker A must still wait for its own result"
    );
    fake.complete_path("/media/concurrent-a");
    let _ = pump(&ctx, &mut picker_a, &theme, 2);
    assert_eq!(names(&picker_a), vec!["a.mkv"]);
    assert!(picker_a.error().is_none() && picker_b.error().is_none());

    // Same-path in-flight requests share one fetch and each caller gets a result.
    let mut shared_c = FilePicker::new(FilePickerMode::OpenFiles, "/media/shared");
    let mut shared_d = FilePicker::new(FilePickerMode::OpenFiles, "/media/shared");
    let _ = pump(&ctx, &mut shared_c, &theme, 2);
    let _ = pump(&ctx, &mut shared_d, &theme, 2);
    assert_eq!(
        fake.count_for("/media/shared"),
        1,
        "same-path in-flight requests share one fetch"
    );
    fake.complete_path("/media/shared");
    let _ = pump(&ctx, &mut shared_c, &theme, 2);
    let _ = pump(&ctx, &mut shared_d, &theme, 2);
    assert_eq!(names(&shared_c), vec!["shared.mkv"]);
    assert_eq!(names(&shared_d), vec!["shared.mkv"]);
    assert!(shared_c.error().is_none() && shared_d.error().is_none());
}

// ---------------------------------------------------------------------------
// FilePicker through the installed fake FileSource
// ---------------------------------------------------------------------------

#[test]
fn multi_select_and_dir_mode() {
    let _ = fake();
    let (ctx, theme) = context();

    let mut picker = FilePicker::new(FilePickerMode::OpenFiles, "/media");
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert_eq!(picker.current_dir(), Path::new("/media"));
    assert_eq!(
        names(&picker),
        vec!["sub", "clip.mp4", "readme.txt", "song.mp3"],
        "目录在前、文件在后，隐藏项默认不显示"
    );

    let clip = index_of(&picker, "clip.mp4");
    let song = index_of(&picker, "song.mp3");
    picker.select(clip, SelectModifiers::NONE);
    picker.select(song, SelectModifiers::CTRL);
    assert_eq!(picker.selected_count(), 2);
    let outcome = picker.confirm().expect("多选后应可确认");
    assert_eq!(outcome.mode, FilePickerMode::OpenFiles);
    assert_eq!(
        outcome.paths,
        vec![
            PathBuf::from("/media/clip.mp4"),
            PathBuf::from("/media/song.mp3")
        ]
    );

    // 文件夹模式：只列目录、确认当前目录、可进入子目录后确认。
    let mut folder = FilePicker::new(FilePickerMode::OpenFolder, "/media");
    assert!(!folder.confirm_enabled(), "加载完成前不得确认");
    let _ = pump(&ctx, &mut folder, &theme, 3);
    assert_eq!(folder.current_dir(), Path::new("/media"));
    assert_eq!(
        names(&folder),
        vec!["sub"],
        "文件夹模式仅列目录（隐藏目录默认不显示）"
    );
    assert!(folder.confirm_enabled());
    let outcome = folder.confirm().expect("文件夹模式应可确认");
    assert_eq!(outcome.mode, FilePickerMode::OpenFolder);
    assert_eq!(outcome.paths, vec![PathBuf::from("/media")]);

    let sub = index_of(&folder, "sub");
    assert!(folder.activate(sub).is_none());
    assert_eq!(
        folder.current_dir(),
        Path::new("/media"),
        "加载完成前保持原目录"
    );
    let _ = pump(&ctx, &mut folder, &theme, 3);
    assert_eq!(folder.current_dir(), Path::new("/media/sub"));
    assert!(folder.entries().is_empty(), "子目录内没有目录项");
    let outcome = folder.confirm().expect("进入子目录后仍可确认当前目录");
    assert_eq!(outcome.paths, vec![PathBuf::from("/media/sub")]);
}

#[test]
fn media_filter_and_hidden_toggle() {
    let fake = fake();
    let (ctx, theme) = context();

    let mut picker = FilePicker::new(FilePickerMode::OpenFiles, "/media/filter-test");
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert_eq!(
        names(&picker),
        vec!["folder", "clip.MP4", "notes.txt", "song.flac"]
    );
    assert_eq!(fake.count_for("/media/filter-test"), 1);

    picker.set_filter(FileFilter::Video);
    assert_eq!(names(&picker), vec!["folder", "clip.MP4"]);
    picker.set_filter(FileFilter::Audio);
    assert_eq!(names(&picker), vec!["folder", "song.flac"]);

    picker.select(index_of(&picker, "song.flac"), SelectModifiers::NONE);
    assert_eq!(picker.selected_count(), 1);
    picker.set_filter(FileFilter::CommonMedia);
    assert_eq!(names(&picker), vec!["folder", "clip.MP4", "song.flac"]);
    assert_eq!(picker.selected_count(), 1, "仍可见的选中项应保留");

    picker.set_filter(FileFilter::All);
    picker.set_show_hidden(true);
    assert!(picker.show_hidden());
    let shown = names(&picker);
    assert!(shown.contains(&".hidden-dir".to_owned()), "{shown:?}");
    assert!(shown.contains(&".secret.mkv".to_owned()), "{shown:?}");
    assert_eq!(shown[0], ".hidden-dir", "目录按名称排序（. 开头在前）");

    let hidden_file = index_of(&picker, ".secret.mkv");
    picker.select(hidden_file, SelectModifiers::CTRL);
    assert_eq!(picker.selected_count(), 2);

    picker.set_show_hidden(false);
    assert!(!picker.show_hidden());
    assert_eq!(picker.selected_count(), 1, "隐藏项的选中应被清理");
    assert!(!names(&picker).iter().any(|name| name.starts_with('.')));

    // 筛选/隐藏切换只做本地过滤，不重新请求 /fs/list。
    let _ = pump(&ctx, &mut picker, &theme, 3);
    assert_eq!(
        fake.count_for("/media/filter-test"),
        1,
        "筛选/隐藏切换不得重新请求目录列表"
    );
}

#[test]
fn save_mode_rejected_on_remote() {
    let fake = fake();
    assert!(!fake.save_supported(), "Web 文件数据源不支持保存对话框");
    let (ctx, theme) = context();

    let mut picker = FilePicker::new_save("/media/save-test", "日志.txt");
    assert!(picker.is_remote());
    assert!(picker.is_save_mode());
    assert_eq!(picker.save_file_name(), Some("日志.txt"));
    assert_eq!(picker.error(), Some(REMOTE_SAVE_UNSUPPORTED_MESSAGE));
    assert!(REMOTE_SAVE_UNSUPPORTED_MESSAGE.contains("无法保存到本机"));
    assert!(!REMOTE_SAVE_UNSUPPORTED_MESSAGE.contains("Web"));
    assert!(!picker.confirm_enabled(), "远程保存模式确认应禁用");
    assert!(picker.confirm().is_none());
    assert!(!picker.retry(), "保存模式不得触发目录加载/重试");
    assert_eq!(
        fake.count_for("/media/save-test"),
        0,
        "保存模式不得发起 /fs/list 请求"
    );

    let texts = pump(&ctx, &mut picker, &theme, 2);
    assert!(
        texts.concat().contains("无法保存到本机"),
        "保存不可用提示应渲染：{texts:?}"
    );
    assert!(picker.error().is_some(), "保存不可用错误应保持可见");
    assert!(!picker.confirm_enabled());
}

#[test]
fn error_state_renders_and_retries() {
    let fake = fake();
    let (ctx, theme) = context();

    let mut picker = FilePicker::new(FilePickerMode::OpenFiles, "/media/retry-once");
    assert!(picker.is_loading());
    assert_eq!(picker.current_dir(), Path::new("/media/retry-once"));
    let texts = pump(&ctx, &mut picker, &theme, 3);
    assert!(!picker.is_loading());
    let error = picker.error().expect("首次请求失败应显示错误").to_owned();
    assert!(
        error.contains("无法读取文件夹 /media/retry-once") && error.contains("服务器内部错误"),
        "应保留中文错误：{error}"
    );
    assert!(
        texts.concat().contains("无法读取文件夹"),
        "错误文案应渲染在选择器内：{texts:?}"
    );
    assert!(picker.entries().is_empty());
    assert!(!picker.confirm_enabled(), "错误状态不得确认");
    assert_eq!(fake.count_for("/media/retry-once"), 1);

    // 重试：发起第二次请求，成功后清除错误并显示目录。
    assert!(picker.retry(), "错误状态应可重试");
    assert!(picker.is_loading());
    assert!(picker.error().is_none(), "重新加载期间清除旧错误");
    let texts = pump(&ctx, &mut picker, &theme, 3);
    assert!(!picker.is_loading());
    assert!(picker.error().is_none(), "{:?}", picker.error());
    assert_eq!(names(&picker), vec!["ok.mp4"]);
    assert_eq!(picker.current_dir(), Path::new("/media/retry-once"));
    assert_eq!(fake.count_for("/media/retry-once"), 2);
    assert!(!texts.concat().contains("无法读取文件夹"));
    assert!(!picker.is_loading());
    // 无错误时重试不再发请求。
    assert!(!picker.retry());
    assert_eq!(fake.count_for("/media/retry-once"), 2);
}
