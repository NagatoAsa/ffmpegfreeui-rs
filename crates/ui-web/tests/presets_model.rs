//! pure preset-backend model tests (native, no wasm) plus the `ui`
//! preset manager's `PresetBackendEvent` application and request planning:
//!
//! - `/presets` list + detail DTO mapping and event-driven state updates
//!   (`list_and_load_events_update_state`);
//! - save-new uses the returned actual name and refreshes the list
//!   (`save_new_uses_returned_name_and_refreshes`);
//! - overwrite bodies carry the explicit `extra_save_output_location` flag
//!   (`overwrite_carries_extra_save_output_location`);
//! - rename/delete/note/order event state transitions
//!   (`rename_delete_note_order_events`);
//! - browser import reads the selected file text and posts it
//!   (`import_reads_file_text_and_posts`);
//! - export triggers `BrowserOps::download` (`export_triggers_download`);
//! - 404/409/413/422 map to Chinese messages that reach the UI
//!   (`error_events_map_to_chinese_messages`);
//! - duplicate in-flight operations are blocked (`pending_operation_blocks_duplicate`);
//! - request path/body builders (`request_builders_encode_names_and_paths`).

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_ui::pages::preset_panel::manager;
use ffmpegfreeui_rs_ui::remote::browser::{BrowserOps, FileInputData};
use ffmpegfreeui_rs_ui::remote::presets::{PresetBackend, PresetBackendEvent};
use ffmpegfreeui_rs_ui::state::{AppState, PresetListEntry, PresetSource};
use ffmpegfreeui_rs_ui_web::core::presets::{
    ImportFlow, PendingOps, PresetRequest, copy_request, delete_request, download_export,
    import_name_from_file_name, import_request, list_request, load_request, map_http_error,
    order_request, overwrite_request, parse_detail, parse_list, parse_name, rename_request,
    save_new_request,
};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Fake PresetBackend
// ---------------------------------------------------------------------------

/// Calls recorded by the fake backend.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Call {
    List(PresetSource),
    Load(PresetSource, String),
    SaveNew(String, bool),
    Overwrite(String, bool),
    Copy(PresetSource, String),
    Delete(String),
    Rename(String, String),
    Note(String, String),
    Reorder(PresetSource, Vec<String>),
    BeginImport,
    BeginExport(PresetSource, String),
}

#[derive(Default)]
struct FakeBackend {
    events: Mutex<VecDeque<PresetBackendEvent>>,
    calls: Mutex<Vec<Call>>,
    /// `request_load` answers for `(source, name)`.
    load_responses: Mutex<Vec<(PresetSource, String, PresetV6)>>,
    /// One queued `Listed` answer per `request_list` call.
    list_responses: Mutex<VecDeque<Vec<PresetListEntry>>>,
}

impl FakeBackend {
    fn new() -> Self {
        Self::default()
    }

    fn push(&self, event: PresetBackendEvent) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back(event);
    }

    fn auto_load(&self, source: PresetSource, name: &str, preset: PresetV6) {
        self.load_responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((source, name.to_owned(), preset));
    }

    fn queue_list(&self, entries: Vec<PresetListEntry>) {
        self.list_responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back(entries);
    }

    fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl PresetBackend for FakeBackend {
    fn request_list(&self, source: PresetSource) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Call::List(source));
        let response = self
            .list_responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        if let Some(entries) = response {
            self.push(PresetBackendEvent::Listed { source, entries });
        }
    }

    fn request_load(&self, source: PresetSource, name: &str) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Call::Load(source, name.to_owned()));
        let preset = self
            .load_responses
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|(candidate_source, candidate_name, _)| {
                *candidate_source == source && candidate_name.eq_ignore_ascii_case(name)
            })
            .map(|(_, _, preset)| preset.clone());
        if let Some(preset) = preset {
            self.push(PresetBackendEvent::Loaded {
                source,
                name: name.to_owned(),
                preset: Box::new(preset),
            });
        }
    }

    fn save_new(&self, name: &str, _preset: &PresetV6, extra_save_output_location: bool) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Call::SaveNew(name.to_owned(), extra_save_output_location));
    }

    fn overwrite(&self, name: &str, _preset: &PresetV6, extra_save_output_location: bool) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Call::Overwrite(name.to_owned(), extra_save_output_location));
    }

    fn copy(&self, source: PresetSource, name: &str) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Call::Copy(source, name.to_owned()));
    }

    fn delete(&self, name: &str) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Call::Delete(name.to_owned()));
    }

    fn rename(&self, old_name: &str, new_name: &str) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Call::Rename(old_name.to_owned(), new_name.to_owned()));
    }

    fn update_note(&self, name: &str, note: &str) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Call::Note(name.to_owned(), note.to_owned()));
    }

    fn reorder(&self, source: PresetSource, names: &[String]) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Call::Reorder(source, names.to_vec()));
    }

    fn begin_import(&self) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Call::BeginImport);
    }

    fn begin_export(&self, source: PresetSource, name: &str) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Call::BeginExport(source, name.to_owned()));
    }

    fn take_events(&self) -> Vec<PresetBackendEvent> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain(..)
            .collect()
    }

    fn supports_browser_io(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// Fake BrowserOps
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeBrowserOps {
    opened: Mutex<Vec<(String, u64)>>,
    results: Mutex<HashMap<u64, Result<FileInputData, String>>>,
    downloads: Mutex<Vec<(String, String)>>,
    /// Result delivered for the next opened file input.
    auto_result: Mutex<Option<Result<FileInputData, String>>>,
}

impl FakeBrowserOps {
    fn new() -> Self {
        Self::default()
    }

    fn set_auto_result(&self, result: Result<FileInputData, String>) {
        *self
            .auto_result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(result);
    }

    fn opened(&self) -> Vec<(String, u64)> {
        self.opened
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn downloads(&self) -> Vec<(String, String)> {
        self.downloads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl BrowserOps for FakeBrowserOps {
    fn download(&self, url: &str, filename: &str) {
        self.downloads
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((url.to_owned(), filename.to_owned()));
    }

    fn copy_text(&self, _text: &str) -> bool {
        false
    }

    fn set_dirty_guard(&self, _enabled: bool) {}

    fn open_file_input(&self, accept: &str, callback_id: u64) {
        self.opened
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((accept.to_owned(), callback_id));
        if let Some(result) = self
            .auto_result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            self.results
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(callback_id, result);
        }
    }

    fn poll_file_input(&self, callback_id: u64) -> Option<Result<FileInputData, String>> {
        self.results
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&callback_id)
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn test_state() -> AppState {
    AppState::new(
        DataPaths::from_root("/tmp/ffmpegfreeui-rs-presets-model"),
        Settings::default(),
    )
}

fn entry(name: &str, source: PresetSource) -> PresetListEntry {
    PresetListEntry {
        name: name.to_owned(),
        note: String::new(),
        source,
    }
}

fn names(entries: &[PresetListEntry]) -> Vec<&str> {
    entries.iter().map(|entry| entry.name.as_str()).collect()
}

fn last_notice(state: &AppState) -> &str {
    state
        .notifications
        .back()
        .map_or("", |notice| notice.text.as_str())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn list_and_load_events_update_state() {
    let backend = FakeBackend::new();
    let mut state = test_state();
    state.preset_list_dirty = true;
    let ctx = egui::Context::default();

    backend.push(PresetBackendEvent::Listed {
        source: PresetSource::User,
        entries: vec![
            entry("甲", PresetSource::User),
            entry("乙", PresetSource::User),
        ],
    });
    manager::apply_preset_events(&mut state, &ctx, &backend);
    assert_eq!(names(&state.preset_list), vec!["甲", "乙"]);
    assert!(!state.preset_list_dirty, "Listed 事件应清除列表脏标记");
    assert!(
        state.selected_preset_name.is_none(),
        "列表刷新不自动选中首项"
    );

    let preset = PresetV6 {
        preset_note: "乙备注".to_owned(),
        output_container: ".mp4".to_owned(),
        ..PresetV6::default()
    };
    backend.auto_load(PresetSource::User, "乙", preset.clone());
    manager::request_preset_load(&ctx, &mut state, &backend, PresetSource::User, "乙");

    assert!(
        backend
            .calls()
            .contains(&Call::Load(PresetSource::User, "乙".to_owned())),
        "加载必须经 PresetBackend::request_load"
    );
    assert_eq!(state.preset, preset, "Loaded 事件应更新当前预设");
    assert_eq!(state.selected_preset_name.as_deref(), Some("乙"));
    assert_eq!(state.preset_name_input, "乙");
    assert!(!state.preset_modified);
    assert_eq!(state.preset_source, PresetSource::User);
    assert!(
        last_notice(&state).contains("已读取预设：乙"),
        "提示：{}",
        last_notice(&state)
    );
}

#[test]
fn save_new_uses_returned_name_and_refreshes() {
    let backend = FakeBackend::new();
    let mut state = test_state();
    state.preset_name_input = "甲".to_owned();
    state.preset_modified = true;
    backend.queue_list(vec![
        entry("甲", PresetSource::User),
        entry("甲-2", PresetSource::User),
    ]);
    backend.auto_load(
        PresetSource::User,
        "甲-2",
        PresetV6 {
            preset_note: "新内容".to_owned(),
            ..PresetV6::default()
        },
    );
    backend.push(PresetBackendEvent::SavedNew {
        name: "甲-2".to_owned(),
    });
    let ctx = egui::Context::default();
    manager::apply_preset_events(&mut state, &ctx, &backend);

    assert_eq!(
        state.preset_source,
        PresetSource::User,
        "保存新预设后切到用户来源"
    );
    assert_eq!(
        state.selected_preset_name.as_deref(),
        Some("甲-2"),
        "必须使用服务端返回的实际名称"
    );
    assert_eq!(state.preset_name_input, "甲-2");
    assert!(!state.preset_modified);
    assert!(
        backend.calls().contains(&Call::List(PresetSource::User)),
        "保存新预设后应刷新用户列表：{:?}",
        backend.calls()
    );
    assert!(
        backend
            .calls()
            .contains(&Call::Load(PresetSource::User, "甲-2".to_owned())),
        "保存新预设后应刷新预览：{:?}",
        backend.calls()
    );
    assert_eq!(names(&state.preset_list), vec!["甲", "甲-2"]);
    assert!(
        last_notice(&state).contains("已新建预设：甲-2"),
        "提示：{}",
        last_notice(&state)
    );
}

#[test]
fn overwrite_carries_extra_save_output_location() {
    let preset = PresetV6 {
        output_location: "/out".to_owned(),
        extra_save_output_location: true,
        ..PresetV6::default()
    };
    for (extra, expected) in [(false, false), (true, true)] {
        let request = overwrite_request("甲", &preset, extra).expect("overwrite request");
        assert_eq!(request.method, "PUT");
        assert_eq!(request.path, "/api/v1/presets/user/%E7%94%B2");
        let body: Value = serde_json::from_str(request.body.as_deref().expect("overwrite body"))
            .expect("overwrite body JSON");
        assert_eq!(
            body["extra_save_output_location"], expected,
            "显式 extra_save_output_location 必须写入请求体（不读 preset 内的跳过字段）"
        );
        assert!(
            body["preset"].get("extra_save_output_location").is_none(),
            "PresetV6 的运行时字段不随 preset JSON 传输"
        );
        assert_eq!(body["preset"]["输出位置"], "/out");
    }

    let request = save_new_request("甲", &preset, false).expect("save-new request");
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/v1/presets/user");
    let body: Value = serde_json::from_str(request.body.as_deref().expect("save-new body"))
        .expect("save-new body JSON");
    assert_eq!(body["name"], "甲");
    assert_eq!(body["extra_save_output_location"], false);
    assert_eq!(body["preset"]["输出位置"], "/out");

    // The manager passes the checkbox value through to the backend.
    let backend = FakeBackend::new();
    let mut state = test_state();
    state.preset.extra_save_output_location = true;
    let ctx = egui::Context::default();
    manager::perform_save_new(&ctx, &mut state, &backend, "甲");
    assert!(
        backend
            .calls()
            .contains(&Call::SaveNew("甲".to_owned(), true)),
        "保存新预设必须把当前的额外保存输出位置传给后端：{:?}",
        backend.calls()
    );
    manager::perform_overwrite(&ctx, &mut state, &backend, "甲");
    assert!(
        backend
            .calls()
            .contains(&Call::Overwrite("甲".to_owned(), true)),
        "覆盖保存必须把当前的额外保存输出位置传给后端：{:?}",
        backend.calls()
    );
}

#[test]
fn rename_delete_note_order_events() {
    let backend = FakeBackend::new();
    let mut state = test_state();
    let ctx = egui::Context::default();
    state.preset_source = PresetSource::User;
    state.preset_list = vec![
        entry("甲", PresetSource::User),
        entry("乙", PresetSource::User),
        entry("丙", PresetSource::User),
    ];
    state.selected_preset_name = Some("乙".to_owned());
    state.preset_name_input = "乙".to_owned();

    backend.push(PresetBackendEvent::Renamed {
        old_name: "乙".to_owned(),
        new_name: "新乙".to_owned(),
    });
    manager::apply_preset_events(&mut state, &ctx, &backend);
    assert_eq!(state.selected_preset_name.as_deref(), Some("新乙"));
    assert_eq!(state.preset_name_input, "新乙");
    assert_eq!(state.preset_source, PresetSource::User);
    assert!(
        backend.calls().contains(&Call::List(PresetSource::User)),
        "重命名后应刷新列表：{:?}",
        backend.calls()
    );
    assert!(last_notice(&state).contains("已变更预设名称：新乙"));

    backend.push(PresetBackendEvent::NoteSaved {
        name: "新乙".to_owned(),
        note: "新备注".to_owned(),
    });
    manager::apply_preset_events(&mut state, &ctx, &backend);
    assert_eq!(state.preset.preset_note, "新备注");
    assert_eq!(state.selected_preset_name.as_deref(), Some("新乙"));
    assert_eq!(state.preset_source, PresetSource::User);
    assert!(last_notice(&state).contains("已更新预设备注"));

    backend.push(PresetBackendEvent::OrderSaved {
        source: PresetSource::User,
    });
    manager::apply_preset_events(&mut state, &ctx, &backend);
    assert!(last_notice(&state).contains("已更新用户预设排序"));

    // Delete: refresh the list and select the entry at the deleted index.
    state.preset_list = vec![
        entry("甲", PresetSource::User),
        entry("乙", PresetSource::User),
        entry("丙", PresetSource::User),
    ];
    state.selected_preset_name = Some("乙".to_owned());
    state.preset_name_input = "乙".to_owned();
    backend.queue_list(vec![
        entry("甲", PresetSource::User),
        entry("丙", PresetSource::User),
    ]);
    backend.push(PresetBackendEvent::Deleted {
        name: "乙".to_owned(),
    });
    manager::apply_preset_events(&mut state, &ctx, &backend);
    assert_eq!(names(&state.preset_list), vec!["甲", "丙"]);
    assert_eq!(
        state.selected_preset_name.as_deref(),
        Some("丙"),
        "删除原标题下标处的下一项（旧下标 1）"
    );
    assert_eq!(state.preset_name_input, "丙");
    assert!(last_notice(&state).contains("已删除预设：乙"));
}

#[test]
fn import_reads_file_text_and_posts() {
    let file_text = r#"{"预设备注":"导入备注","输出容器":".mkv"}"#.to_owned();
    let ops = FakeBrowserOps::new();
    ops.set_auto_result(Ok(FileInputData {
        name: "我的预设.json".to_owned(),
        text: file_text.clone(),
    }));
    let mut flow = ImportFlow::new();
    flow.begin(&ops).expect("begin import");
    assert_eq!(
        ops.opened(),
        vec![(".json".to_owned(), 1)],
        "导入应打开 accept=.json 的隐藏文件输入"
    );
    assert!(flow.is_pending());
    let request = flow
        .poll(&ops)
        .expect("file input result should be ready")
        .expect("import request");
    assert_eq!(request.method, "POST");
    assert_eq!(
        request.path,
        "/api/v1/presets/import?name=%E6%88%91%E7%9A%84%E9%A2%84%E8%AE%BE"
    );
    assert_eq!(
        request.body.as_deref(),
        Some(file_text.as_str()),
        "必须把浏览器读取到的原始 JSON 文本作为请求体 POST，不重新编码"
    );
    assert!(!flow.is_pending());
    assert!(flow.poll(&ops).is_none(), "结果只取一次");

    // A blank/`.json`-only name omits the query and lets the server generate one.
    let request = import_request(".json", "{}");
    assert_eq!(request.path, "/api/v1/presets/import");

    // Cancelling the picker surfaces the picker message (the backend treats it as cancel).
    let ops = FakeBrowserOps::new();
    ops.set_auto_result(Err("未选择文件".to_owned()));
    let mut flow = ImportFlow::new();
    flow.begin(&ops).expect("begin second import");
    assert_eq!(
        flow.poll(&ops),
        Some(Err("未选择文件".to_owned())),
        "取消选择应返回明确结果并清除 pending"
    );
    assert!(!flow.is_pending());
}

#[test]
fn import_cancel_releases_pending_and_allows_reopen() {
    // Closing the file picker without a file (cancel) must release the pending
    // import state so the next import click opens a fresh picker instead of
    // being silently dropped by `PendingOps("import")`.
    let ops = FakeBrowserOps::new();
    let mut flow = ImportFlow::new();
    flow.begin(&ops).expect("open first picker");
    assert!(flow.is_pending());
    flow.cancel();
    assert!(!flow.is_pending(), "cancel releases the pending file input");
    assert!(
        flow.poll(&ops).is_none(),
        "cancelled flow has no pending result"
    );

    ops.set_auto_result(Ok(FileInputData {
        name: "after-cancel.json".to_owned(),
        text: "{}".to_owned(),
    }));
    flow.begin(&ops).expect("reopen after cancel");
    let request = flow
        .poll(&ops)
        .expect("selection should be ready")
        .expect("request");
    assert_eq!(request.path, "/api/v1/presets/import?name=after-cancel");
    assert_eq!(request.body.as_deref(), Some("{}"));
    assert_eq!(
        ops.opened().len(),
        2,
        "a second picker is opened after cancellation"
    );

    // A cancelled picker result (`未选择文件`) also ends the flow and allows reopening.
    ops.set_auto_result(Err("未选择文件".to_owned()));
    flow.begin(&ops).expect("open third picker");
    assert_eq!(
        flow.poll(&ops),
        Some(Err("未选择文件".to_owned())),
        "cancel result reaches the caller"
    );
    assert!(!flow.is_pending());
    ops.set_auto_result(Ok(FileInputData {
        name: "reopened.json".to_owned(),
        text: "{}".to_owned(),
    }));
    flow.begin(&ops).expect("reopen after cancelled result");
    assert!(
        flow.poll(&ops).is_some(),
        "new selection after cancel is read"
    );
    assert_eq!(ops.opened().len(), 4);
}

#[test]
fn export_triggers_download() {
    let ops = FakeBrowserOps::new();
    download_export(&ops, PresetSource::User, "我的预设").expect("user preset export");
    assert_eq!(
        ops.downloads(),
        vec![(
            "/api/v1/presets/user/%E6%88%91%E7%9A%84%E9%A2%84%E8%AE%BE/export".to_owned(),
            "我的预设.json".to_owned()
        )],
        "导出必须经 BrowserOps::download 触发浏览器下载"
    );

    let error = download_export(&ops, PresetSource::Community, "社区预设")
        .expect_err("community presets are read-only on the web");
    assert!(error.contains("用户自定义"), "提示：{error}");
    assert!(error.contains("只读"), "提示：{error}");
    assert_eq!(ops.downloads().len(), 1, "被拒绝的导出不触发下载");

    // The manager shows the Exported event as a confirmation notice.
    let backend = FakeBackend::new();
    let mut state = test_state();
    let ctx = egui::Context::default();
    backend.push(PresetBackendEvent::Exported {
        source: PresetSource::User,
        name: "我的预设".to_owned(),
    });
    manager::apply_preset_events(&mut state, &ctx, &backend);
    assert!(last_notice(&state).contains("已导出预设"));
}

#[test]
fn error_events_map_to_chinese_messages() {
    let not_found = map_http_error(
        "load",
        404,
        r#"{"error":{"code":"preset_not_found","message":"找不到预设：甲"}}"#,
    );
    assert_eq!(not_found, "找不到预设：甲");

    let overwrite_missing = map_http_error(
        "overwrite",
        404,
        r#"{"error":{"code":"preset_not_found","message":"找不到预设：甲"}}"#,
    );
    assert_eq!(
        overwrite_missing, "选中的预设文件已不存在，列表已刷新",
        "覆盖保存 404 应与桌面的“文件已不存在”提示一致"
    );

    let conflict = map_http_error(
        "save_new",
        409,
        r#"{"error":{"code":"preset_exists","message":"预设名称冲突：甲"}}"#,
    );
    assert!(conflict.contains("预设名称冲突：甲"), "提示：{conflict}");
    assert!(conflict.contains("请更换名称"), "提示：{conflict}");

    let too_large = map_http_error(
        "import",
        413,
        r#"{"error":{"code":"json_too_large","message":"请求体过大"}}"#,
    );
    assert!(too_large.contains("过大"), "提示：{too_large}");
    assert!(too_large.contains("1 MiB"), "提示：{too_large}");

    let invalid_preset = map_http_error(
        "import",
        422,
        r#"{"error":{"code":"invalid_preset","message":"预设 JSON 解析失败：expected value"}}"#,
    );
    assert!(
        invalid_preset.contains("预设 JSON 解析失败"),
        "提示：{invalid_preset}"
    );

    let invalid_name = map_http_error(
        "rename",
        422,
        r#"{"error":{"code":"invalid_request","message":"预设名称无效：.."}}"#,
    );
    assert!(
        invalid_name.contains("预设名称无效"),
        "提示：{invalid_name}"
    );

    assert_eq!(map_http_error("load", 401, "{}"), "登录已过期，请重新登录");
    assert_eq!(
        map_http_error(
            "load",
            500,
            r#"{"error":{"code":"internal","message":"内部错误"}}"#
        ),
        "内部错误"
    );
    assert!(
        map_http_error("list", 500, "oops").contains("HTTP 500"),
        "无错误信封时保留状态码"
    );

    // The manager prefixes action context and shows the Chinese message.
    let backend = FakeBackend::new();
    let mut state = test_state();
    let ctx = egui::Context::default();
    backend.push(PresetBackendEvent::Failed {
        action: "rename".to_owned(),
        message: invalid_name,
    });
    manager::apply_preset_events(&mut state, &ctx, &backend);
    assert!(
        last_notice(&state).starts_with("重命名失败："),
        "提示：{}",
        last_notice(&state)
    );
    assert!(last_notice(&state).contains("预设名称无效"));

    // Overwrite 404 refreshes the list and keeps the exact missing-file message.
    state.preset_list_dirty = true;
    backend.queue_list(vec![]);
    backend.push(PresetBackendEvent::Failed {
        action: "overwrite".to_owned(),
        message: overwrite_missing,
    });
    manager::apply_preset_events(&mut state, &ctx, &backend);
    assert!(
        !state.preset_list_dirty,
        "覆盖 404 后应刷新列表并清除脏标记"
    );
    assert!(last_notice(&state).contains("已不存在"));
    assert!(backend.calls().contains(&Call::List(PresetSource::User)));
}

#[test]
fn pending_operation_blocks_duplicate() {
    let mut pending = PendingOps::new();
    assert!(pending.is_empty());
    assert!(!pending.is_pending("save_new"));
    assert!(pending.try_begin("save_new"));
    assert!(
        !pending.try_begin("save_new"),
        "同一操作未完成时重复请求必须被阻止"
    );
    assert!(
        pending.try_begin("delete"),
        "不同操作互相独立（例如可同时进行删除）"
    );
    assert!(pending.is_pending("save_new"));
    assert!(pending.is_pending("delete"));
    assert!(!pending.try_begin("delete"));
    assert!(!pending.is_empty());
    assert!(pending.finish("save_new"));
    assert!(!pending.finish("save_new"), "重复结束不改变状态");
    assert!(!pending.is_pending("save_new"));
    assert!(pending.try_begin("save_new"), "完成后可再次开始");
    assert_eq!(pending.active().len(), 2);

    // The browser import flow refuses a second picker while one is open.
    let ops = FakeBrowserOps::new();
    let mut flow = ImportFlow::new();
    flow.begin(&ops).expect("first import opens the picker");
    assert!(flow.begin(&ops).is_err(), "已打开文件输入时不再重复打开");
    assert_eq!(ops.opened().len(), 1);
}

#[test]
fn request_builders_encode_names_and_paths() {
    let list = list_request();
    assert_eq!(list.method, "GET");
    assert_eq!(list.path, "/api/v1/presets");
    assert!(list.body.is_none());

    let load = load_request(PresetSource::Builtin, "预设 A/1");
    assert_eq!(load.method, "GET");
    assert_eq!(
        load.path,
        "/api/v1/presets/builtin/%E9%A2%84%E8%AE%BE%20A%2F1"
    );
    assert_eq!(
        load_request(PresetSource::User, "甲").path,
        "/api/v1/presets/user/%E7%94%B2"
    );
    assert_eq!(
        load_request(PresetSource::Community, "社区").path,
        "/api/v1/presets/community/%E7%A4%BE%E5%8C%BA"
    );

    let copy = copy_request("a b");
    assert_eq!(copy.method, "POST");
    assert_eq!(copy.path, "/api/v1/presets/user/a%20b/copy");
    assert_eq!(copy.body.as_deref(), Some("{}"));

    let delete = delete_request("甲");
    assert_eq!(delete.method, "DELETE");
    assert_eq!(delete.path, "/api/v1/presets/user/%E7%94%B2");
    assert!(delete.body.is_none());

    let rename = rename_request("旧", "新");
    assert_eq!(rename.method, "POST");
    assert_eq!(rename.path, "/api/v1/presets/user/%E6%97%A7/rename");
    let body: Value =
        serde_json::from_str(rename.body.as_deref().expect("rename body")).expect("rename JSON");
    assert_eq!(body["new_name"], "新");

    let order = order_request(&["甲.json".to_owned(), "乙.json".to_owned()]);
    assert_eq!(order.method, "PUT");
    assert_eq!(order.path, "/api/v1/presets/order");
    let body: Value =
        serde_json::from_str(order.body.as_deref().expect("order body")).expect("order JSON");
    assert_eq!(body["names"], serde_json::json!(["甲.json", "乙.json"]));

    assert_eq!(
        import_name_from_file_name("我的预设.JSON").as_deref(),
        Some("我的预设")
    );
    assert_eq!(import_name_from_file_name(" .json "), None);
    assert_eq!(import_name_from_file_name("预设").as_deref(), Some("预设"));

    // No request type is emitted by accident without a body.
    let _: Option<PresetRequest> = None;
}

#[test]
fn list_and_detail_dto_mapping() {
    let listing = parse_list(
        r#"{
            "builtin":[{"name":"内置一","note":"内置备注"}],
            "user":[{"name":"甲","note":"甲备注"},{"name":"乙"}],
            "community":[{"name":"社区一","note":"社区备注"}],
            "order":["乙.json","甲.json"]
        }"#,
    )
    .expect("preset list JSON");
    assert_eq!(listing.order, vec!["乙.json", "甲.json"]);
    let builtin = listing.entries_for(PresetSource::Builtin);
    assert_eq!(builtin.len(), 1);
    assert_eq!(builtin[0].name, "内置一");
    assert_eq!(builtin[0].note, "内置备注");
    assert_eq!(builtin[0].source, PresetSource::Builtin);
    let user = listing.entries_for(PresetSource::User);
    assert_eq!(names(&user), vec!["甲", "乙"]);
    assert_eq!(user[0].note, "甲备注");
    assert_eq!(user[1].note, "");
    let community = listing.entries_for(PresetSource::Community);
    assert_eq!(community[0].source, PresetSource::Community);

    let detail = parse_detail(r#"{"name":"甲","preset":{"预设备注":"备注","输出容器":".mp4"}}"#)
        .expect("preset detail JSON");
    assert_eq!(detail.name, "甲");
    assert_eq!(detail.preset.preset_note, "备注");
    assert_eq!(detail.preset.output_container, ".mp4");

    assert_eq!(parse_name(r#"{"name":"甲-2"}"#).as_deref(), Ok("甲-2"));

    let bad = parse_list("not json").expect_err("bad list JSON");
    assert!(bad.contains("预设列表响应解析失败"), "提示：{bad}");
    let bad = parse_detail("{}").expect_err("missing preset");
    assert!(bad.contains("预设详情响应解析失败"), "提示：{bad}");
    let bad = parse_name("{}").expect_err("missing name");
    assert!(bad.contains("预设名称响应解析失败"), "提示：{bad}");
}
