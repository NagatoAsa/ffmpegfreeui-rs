//! 预设服务、参数预览与裁剪预览。
//!
//! - [`PresetService`] 只做名称校验、保存输出位置语义与 store 委托；读写/命名/避让/排序/
//!   安全文件名全部复用 `core::preset::io::{PresetStore, PresetIo}`，不复制 core 逻辑；
//! - 名称合法性：trim 后非空、不以 `.` 开头、不含 `/`、`\`、`..`、NUL；中文名合法；
//! - `save_user`：`extra_save_output_location=false` → `PresetStore::save`（3FUI 默认规则：
//!   预设含输出位置或勾选 extra 时保存），`true` → `PresetStore::save_with_output_location(..., true)`；
//! - `save_new`/`import_json`/`copy_to_user`：沿用 core `save`/`import_file` 的保留规则
//!   `extra_save_output_location || !output_location.trim().is_empty()`，保证导入保留
//!   `output_location`（写入根校验由引擎负责，本模块不校验输出位置）；
//! - 导入：`PresetIo::from_str_3fui` + 本服务 `save_new`，不复制导入/命名逻辑；
//!   [`PresetService::import_json_with_name`] 支持 Web `?name=`（扩展参数），缺省名称由
//!   core `new_preset_name()` 经 `save_new` 避让；
//! - 用户侧写操作（save/delete/rename/copy/export/order）只作用于用户预设；社区与内置预设
//!   只读；`copy_to_user` 可复制内置/用户/社区任一来源到用户目录；
//! - 参数预览 [`preview_from_preset`] 只调用 core 的 `render_overview_document` /
//!   `render_command_template` / `highlight_spans` / `classify_line`（见 [`preview`]）；
//!   裁剪预览见 [`clip_preview`]。

pub mod clip_preview;
pub mod preview;

pub use clip_preview::{ClipPreviewError, ClipPreviewer, parse_preview_timestamp};
pub use preview::preview_from_preset;

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::builtin::builtin_presets;
use ffmpegfreeui_rs_core::preset::io::{
    PresetEntry, PresetError, PresetIo, PresetStore, new_preset_name,
};

use crate::api::presets::{PresetDetailDto, PresetListDto, PresetPreviewDto, PresetSummaryDto};

/// 预设服务：用户/社区/内置预设的列表、读取、保存、导入导出、复制/改名/删除与排序。
#[derive(Debug, Clone)]
pub struct PresetService {
    store: PresetStore,
}

impl PresetService {
    /// 以预设存储（`<data>/Preset_v6`）构造服务。
    #[must_use]
    pub fn new(store: PresetStore) -> Self {
        Self { store }
    }

    /// 列出内置（12 个）+ 用户 + 社区预设与用户排序。
    pub fn list(&self) -> Result<PresetListDto, PresetError> {
        let builtin = builtin_presets()
            .into_iter()
            .map(|(name, preset)| PresetSummaryDto {
                name: name.to_owned(),
                note: preset.preset_note,
            })
            .collect();
        let user = entries_to_summaries(self.store.list_user()?);
        let community = entries_to_summaries(self.store.list_community()?);
        let order = self.store.read_order();
        Ok(PresetListDto {
            builtin,
            user,
            community,
            order,
        })
    }

    /// 读取用户预设（只查用户目录；名称大小写不敏感、容忍 `.json` 后缀）。
    pub fn load_user(&self, name: &str) -> Result<PresetDetailDto, PresetError> {
        validate_preset_name(name)?;
        let entries = self.store.list_user()?;
        let entry =
            find_entry(&entries, name).ok_or_else(|| PresetError::NotFound(name.to_owned()))?;
        load_entry(entry)
    }

    /// 读取社区预设（只查社区目录；名称匹配规则同 [`Self::load_user`]）。
    pub fn load_community(&self, name: &str) -> Result<PresetDetailDto, PresetError> {
        validate_preset_name(name)?;
        let entries = self.store.list_community()?;
        let entry =
            find_entry(&entries, name).ok_or_else(|| PresetError::NotFound(name.to_owned()))?;
        load_entry(entry)
    }

    /// 读取内置预设（名称忽略 ASCII 大小写）。
    pub fn load_builtin(&self, name: &str) -> Result<PresetDetailDto, PresetError> {
        validate_preset_name(name)?;
        let wanted = name.trim();
        let found = builtin_presets()
            .into_iter()
            .find(|(builtin_name, _)| builtin_name.eq_ignore_ascii_case(wanted));
        let Some((builtin_name, preset)) = found else {
            return Err(PresetError::NotFound(name.to_owned()));
        };
        Ok(PresetDetailDto {
            name: builtin_name.to_owned(),
            preset,
        })
    }

    /// 保存/覆盖用户预设。
    ///
    /// 按 `extra_save_output_location`：`false` → `PresetStore::save`（核心默认规则），
    /// `true` → `PresetStore::save_with_output_location(name, preset, true)`。
    pub fn save_user(&self, name: &str, preset: &PresetV6) -> Result<String, PresetError> {
        validate_preset_name(name)?;
        if preset.extra_save_output_location {
            self.store.save_with_output_location(name, preset, true)
        } else {
            self.store.save(name, preset)
        }
    }

    /// 另存为新的用户预设（绝不覆盖；重名自动避让；空名由 core 生成时间戳名）。
    ///
    /// 输出位置保留规则与 core `save`/`import_file` 一致：
    /// `extra_save_output_location || !output_location.trim().is_empty()`。
    pub fn save_new(&self, name: &str, preset: &PresetV6) -> Result<String, PresetError> {
        let trimmed = name.trim();
        let effective = if trimmed.is_empty() {
            new_preset_name()
        } else {
            validate_preset_name(trimmed)?;
            trimmed.to_owned()
        };
        // 统一交给 store 做安全文件名/重名避让/排他落位/追加排序（不复制命名逻辑）。
        self.store.save_new(
            &effective,
            preset,
            keep_output_location_for_save_new(preset),
        )
    }

    /// 导入 3FUI 预设 JSON 文本到用户目录（缺省名称由 core 生成并避让；保留输出位置）。
    ///
    /// 导入不会覆盖同名用户预设；解析失败保留 [`PresetError::Json`] 类别。
    pub fn import_json(&self, text: &str) -> Result<String, PresetError> {
        self.import_json_with_name(text, None)
    }

    /// 导入 3FUI 预设 JSON 文本并指定名称（Web `POST /presets/import?name=`；扩展参数）。
    ///
    /// `name` 为 `None` 时由 core 生成时间戳名；`Some` 时先按名称规则校验（空/非法 →
    /// [`PresetError::InvalidName`]），再经 `save_new` 避让。解析与命名逻辑仍全部复用 core。
    pub fn import_json_with_name(
        &self,
        text: &str,
        name: Option<&str>,
    ) -> Result<String, PresetError> {
        let target = match name {
            Some(name) => {
                validate_preset_name(name)?;
                name.trim().to_owned()
            }
            None => new_preset_name(),
        };
        let preset = PresetIo::from_str_3fui(text)?;
        self.save_new(&target, &preset)
    }

    /// 删除用户预设并返回被删除的规范名称。
    ///
    /// 社区/内置预设只读；名称不属于用户预设时返回 [`PresetError::NotFound`]。
    pub fn delete_user(&self, name: &str) -> Result<String, PresetError> {
        validate_preset_name(name)?;
        let entries = self.store.list_user()?;
        let deleted = find_entry(&entries, name)
            .ok_or_else(|| PresetError::NotFound(name.to_owned()))?
            .name
            .clone();
        self.store.delete(name)?;
        Ok(deleted)
    }

    /// 重命名用户预设（新名非法 → [`PresetError::InvalidName`]；社区/内置不可重命名）。
    pub fn rename_user(&self, old_name: &str, new_name: &str) -> Result<String, PresetError> {
        validate_preset_name(old_name)?;
        validate_preset_name(new_name)?;
        let entries = self.store.list_user()?;
        if find_entry(&entries, old_name).is_none() {
            return Err(PresetError::NotFound(old_name.to_owned()));
        }
        self.store.rename(old_name, new_name)
    }

    /// 复制内置/用户/社区预设为用户预设（`new_name` 缺省沿用源名；同名自动避让）。
    pub fn copy_to_user(&self, name: &str, new_name: Option<&str>) -> Result<String, PresetError> {
        validate_preset_name(name)?;
        if let Some(new_name) = new_name {
            validate_preset_name(new_name)?;
        }
        let source = self.load_any(name)?;
        let target = new_name.unwrap_or(name).trim().to_owned();
        self.save_new(&target, &source.preset)
    }

    /// 导出用户预设原始 JSON 文本（与 `PresetStore::export_file` 一样复制原始文件内容）。
    ///
    /// 仅用户预设可导出；社区/内置预设返回 [`PresetError::NotFound`]。
    pub fn export_json(&self, name: &str) -> Result<String, PresetError> {
        validate_preset_name(name)?;
        let entries = self.store.list_user()?;
        let entry =
            find_entry(&entries, name).ok_or_else(|| PresetError::NotFound(name.to_owned()))?;
        let bytes = std::fs::read(&entry.path).map_err(|source| PresetError::Read {
            path: entry.path.clone(),
            source,
        })?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// 写入用户预设排序（名称先按规则校验；非法名称零写入）。
    pub fn write_order(&self, names: &[String]) -> Result<(), PresetError> {
        for name in names {
            validate_preset_name(name)?;
        }
        self.store.write_order(names)
    }

    /// 解析当前预设参数预览（总览 + 命令行 + 警告；只调用 core）。
    #[must_use]
    pub fn preview(&self, preset: &PresetV6) -> PresetPreviewDto {
        preview_from_preset(preset)
    }

    /// 按顺序（内置 → 用户 → 社区）解析预设并读取（供 `/queue/files` 预设名解析等使用）。
    pub fn load_any(&self, name: &str) -> Result<PresetDetailDto, PresetError> {
        match self.load_builtin(name) {
            Ok(detail) => return Ok(detail),
            Err(PresetError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        match self.load_user(name) {
            Ok(detail) => return Ok(detail),
            Err(PresetError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        match self.load_community(name) {
            Ok(detail) => return Ok(detail),
            Err(PresetError::NotFound(_)) => {}
            Err(error) => return Err(error),
        }
        Err(PresetError::NotFound(name.to_owned()))
    }
}

/// 保存新预设/导入/复制时的输出位置保留规则（复用 core `save`/`import_file` 语义）。
fn keep_output_location_for_save_new(preset: &PresetV6) -> bool {
    preset.extra_save_output_location || !preset.output_location.trim().is_empty()
}

/// 预设名称校验：trim 后非空、不以 `.` 开头、不含 `/`、`\`、`..`、NUL。
fn validate_preset_name(name: &str) -> Result<(), PresetError> {
    let trimmed = name.trim();
    let invalid = trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0');
    if invalid {
        Err(PresetError::InvalidName(name.to_owned()))
    } else {
        Ok(())
    }
}

/// 名称匹配键（与 core `PresetStore` 一致：trim、剥 `.json`、大小写不敏感）。
fn normalized_name(name: &str) -> String {
    let trimmed = name.trim();
    let trimmed = trimmed
        .strip_suffix(".json")
        .or_else(|| trimmed.strip_suffix(".JSON"))
        .unwrap_or(trimmed);
    trimmed.trim().to_lowercase()
}

fn find_entry<'a>(entries: &'a [PresetEntry], name: &str) -> Option<&'a PresetEntry> {
    let wanted = normalized_name(name);
    entries
        .iter()
        .find(|entry| entry.name.to_lowercase() == wanted)
}

fn load_entry(entry: &PresetEntry) -> Result<PresetDetailDto, PresetError> {
    let preset = PresetIo::load_file(&entry.path)?;
    Ok(PresetDetailDto {
        name: entry.name.clone(),
        preset,
    })
}

fn entries_to_summaries(entries: Vec<PresetEntry>) -> Vec<PresetSummaryDto> {
    entries
        .into_iter()
        .map(|entry| PresetSummaryDto {
            name: entry.name,
            note: entry.note,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use ffmpegfreeui_rs_core::preset::PresetV6;
    use ffmpegfreeui_rs_core::preset::builtin::builtin_presets;
    use ffmpegfreeui_rs_core::preset::io::{PresetError, PresetIo, PresetStore};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

    struct TempRoot {
        root: PathBuf,
    }

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("系统时间")
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-service-presets-{tag}-{}-{nanos}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&root).expect("创建临时目录");
            Self { root }
        }

        fn store(&self) -> PresetStore {
            PresetStore::new(self.root.join("Preset_v6"))
        }

        fn service(&self) -> PresetService {
            PresetService::new(self.store())
        }

        fn community(&self, store: &PresetStore, name: &str, preset: &PresetV6) {
            fs::create_dir_all(store.community_dir()).expect("创建社区目录");
            PresetIo::save_atomic(&store.community_dir().join(format!("{name}.json")), preset)
                .expect("写社区预设");
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn preset(note: &str) -> PresetV6 {
        PresetV6 {
            preset_note: note.to_owned(),
            ..PresetV6::default()
        }
    }

    #[test]
    fn list_includes_12_builtin_and_user_community_order() {
        let temp = TempRoot::new("list");
        let store = temp.store();
        let service = temp.service();
        store.save("乙", &preset("乙备注")).expect("保存乙");
        store.save("甲", &preset("甲备注")).expect("保存甲");
        temp.community(&store, "社区一", &preset("社区备注"));
        temp.community(&store, "社区二", &preset("社区二备注"));
        store
            .write_order(&["甲.json".to_owned(), "乙.json".to_owned()])
            .expect("写排序");

        let list = service.list().expect("列出预设");
        let builtin = builtin_presets();
        assert_eq!(builtin.len(), 12);
        assert_eq!(list.builtin.len(), 12, "内置预设应为 12 个");
        for ((name, source), dto) in builtin.iter().zip(&list.builtin) {
            assert_eq!(dto.name, *name);
            assert_eq!(dto.note, source.preset_note);
        }
        assert_eq!(
            list.user
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["甲", "乙"],
            "用户预设按 .preset-order.txt 排序"
        );
        assert_eq!(list.user[0].note, "甲备注");
        assert_eq!(list.user[1].note, "乙备注");
        assert_eq!(list.community.len(), 2, "社区预设列表应包含全部社区预设");
        let mut community_names: Vec<&str> = list
            .community
            .iter()
            .map(|item| item.name.as_str())
            .collect();
        community_names.sort_unstable();
        assert_eq!(community_names, ["社区一", "社区二"]);
        assert!(
            list.community
                .iter()
                .any(|item| item.name == "社区一" && item.note == "社区备注")
        );
        assert_eq!(list.order, ["甲.json", "乙.json"]);
    }

    #[test]
    fn save_new_avoids_overwrite_and_returns_name() {
        let temp = TempRoot::new("save-new");
        let service = temp.service();

        let first = service
            .save_new("同名", &preset("第一版"))
            .expect("首次保存新预设");
        assert_eq!(first, "同名");
        let second = service
            .save_new("同名", &preset("第二版"))
            .expect("重名保存新预设");
        assert_eq!(second, "同名-2");
        assert_eq!(
            service
                .load_user("同名")
                .expect("读取既有预设")
                .preset
                .preset_note,
            "第一版",
            "既有预设不得被覆盖"
        );
        let detail = service.load_user("同名-2").expect("读取新预设");
        assert_eq!(detail.name, "同名-2");
        assert_eq!(detail.preset.preset_note, "第二版");

        // 空名/空白名由 store 生成时间戳名并避让。
        let auto_first = service.save_new("", &preset("自动一")).expect("空名保存");
        let auto_second = service
            .save_new("   ", &preset("自动二"))
            .expect("空白名保存");
        assert!(auto_first.starts_with("预设-"), "{auto_first}");
        assert!(auto_second.starts_with("预设-"), "{auto_second}");
        assert_ne!(auto_first, auto_second, "同秒空名保存也必须避让");
        assert!(service.load_user(&auto_first).is_ok());
        assert!(service.load_user(&auto_second).is_ok());

        // 覆盖保存（save_user）不产生新文件。
        let before = service.list().expect("列表").user.len();
        service
            .save_user("同名", &preset("覆盖版"))
            .expect("覆盖保存");
        let after = service.list().expect("列表");
        assert_eq!(after.user.len(), before, "覆盖保存不得新增文件");
        assert_eq!(
            service
                .load_user("同名")
                .expect("读取覆盖后的预设")
                .preset
                .preset_note,
            "覆盖版"
        );
    }

    #[test]
    fn save_respects_extra_save_output_location() {
        let temp = TempRoot::new("extra-output");
        let service = temp.service();

        // extra=true → save_with_output_location(..., true)：输出位置/机器名/起始点都保留。
        let mut keep = preset("保留输出");
        keep.extra_save_output_location = true;
        keep.output_location = "/media/out".to_owned();
        keep.machine_name = "HOST".to_owned();
        keep.output_location_structure_root = "/media/src".to_owned();
        service.save_user("保留输出", &keep).expect("保存保留输出");
        let loaded = service.load_user("保留输出").expect("读取").preset;
        assert_eq!(loaded.output_location, "/media/out");
        assert_eq!(loaded.machine_name, "HOST");
        assert_eq!(loaded.output_location_structure_root, "/media/src");

        // extra=false → core `save`：输出位置为空时清空机器名/起始点（extra 语义生效）。
        let mut clear = preset("不保留输出");
        clear.extra_save_output_location = false;
        clear.machine_name = "HOST".to_owned();
        clear.output_location_structure_root = "/media/src".to_owned();
        service
            .save_user("不保留输出", &clear)
            .expect("保存不保留输出");
        let loaded = service.load_user("不保留输出").expect("读取").preset;
        assert_eq!(loaded.output_location, "");
        assert_eq!(loaded.machine_name, "");
        assert_eq!(loaded.output_location_structure_root, "");

        // extra=false 且输出位置非空：core `save` 的 3FUI 默认规则（预设含输出位置时保存）。
        let mut retain = preset("默认规则");
        retain.extra_save_output_location = false;
        retain.output_location = "/media/out".to_owned();
        retain.machine_name = "HOST".to_owned();
        service
            .save_user("默认保留", &retain)
            .expect("保存默认规则");
        let loaded = service.load_user("默认保留").expect("读取").preset;
        assert_eq!(loaded.output_location, "/media/out");
        assert_eq!(loaded.machine_name, "HOST");
    }

    #[test]
    fn import_retains_output_location() {
        let temp = TempRoot::new("import");
        let service = temp.service();
        let mut imported = preset("导入备注");
        // 故意选择根外输出位置：导入保留字段，写根校验归引擎（此处不拒绝、不改写）。
        imported.output_location = "/outside/output".to_owned();
        imported.machine_name = "OTHER".to_owned();
        imported.output_location_structure_root = "/outside/src".to_owned();
        let text = PresetIo::to_json_pretty(&imported);
        assert!(text.contains("输出位置"), "夹具应包含输出位置字段");

        let name = service.import_json(&text).expect("导入预设 JSON");
        assert!(
            name.starts_with("预设-"),
            "缺省导入名应使用时间戳名：{name}"
        );
        let detail = service.load_user(&name).expect("读取导入预设");
        assert_eq!(detail.name, name);
        assert_eq!(detail.preset.preset_note, "导入备注");
        assert_eq!(
            detail.preset.output_location, "/outside/output",
            "导入必须保留 output_location（越界写校验不在本服务）"
        );
        assert_eq!(detail.preset.machine_name, "OTHER");
        assert_eq!(detail.preset.output_location_structure_root, "/outside/src");

        // 再次导入不覆盖：自动避让。
        let second = service.import_json(&text).expect("再次导入");
        assert_ne!(second, name);
        assert_eq!(
            service
                .load_user(&name)
                .expect("读取首个导入")
                .preset
                .preset_note,
            "导入备注"
        );
        assert_eq!(
            service
                .load_user(&second)
                .expect("读取第二个导入")
                .preset
                .output_location,
            "/outside/output"
        );

        // 指定名称（Web `?name=`）与重名避让。
        let named = service
            .import_json_with_name(&text, Some("导入名"))
            .expect("指定名称导入");
        assert_eq!(named, "导入名");
        let named_again = service
            .import_json_with_name(&text, Some("导入名"))
            .expect("指定名称重名导入");
        assert_eq!(named_again, "导入名-2");

        // `PresetIo::from_str_3fui` + `save_new` 路径同样保留输出位置。
        let parsed = PresetIo::from_str_3fui(&text).expect("解析预设 JSON");
        let via_save_new = service.save_new("另存导入", &parsed).expect("另存导入");
        assert_eq!(via_save_new, "另存导入");
        assert_eq!(
            service
                .load_user("另存导入")
                .expect("读取另存导入")
                .preset
                .output_location,
            "/outside/output"
        );

        // 非法 JSON 保留 Json 错误类别；非法名称保留 InvalidName 类别。
        let error = service.import_json("{ not json").expect_err("非法 JSON");
        assert!(matches!(error, PresetError::Json(_)), "{error}");
        let error = service
            .import_json_with_name(&text, Some("../坏"))
            .expect_err("非法导入名称");
        assert!(matches!(error, PresetError::InvalidName(_)), "{error}");
    }

    #[test]
    fn name_with_separator_or_dotdot_is_rejected() {
        let temp = TempRoot::new("names");
        let service = temp.service();
        let good = preset("中文");

        // 中文名与常见安全字符必须接受。
        assert_eq!(
            service.save_new("中文预设", &good).expect("中文名保存"),
            "中文预设"
        );
        assert_eq!(
            service.load_user("中文预设").expect("中文名读取").name,
            "中文预设"
        );
        service
            .save_user("中文 预设-2", &good)
            .expect("含空格与连字符的中文名应接受");

        let invalid_with_separator = [
            "a/b",
            "a\\b",
            "..",
            "a..b",
            "../逃逸",
            ".hidden",
            ".",
            "a\0b",
        ];
        for name in invalid_with_separator {
            assert!(
                matches!(
                    service.save_user(name, &good),
                    Err(PresetError::InvalidName(_))
                ),
                "save_user 应拒绝 {name:?}"
            );
            assert!(
                matches!(
                    service.save_new(name, &good),
                    Err(PresetError::InvalidName(_))
                ),
                "save_new 应拒绝 {name:?}"
            );
            assert!(
                matches!(service.load_user(name), Err(PresetError::InvalidName(_))),
                "load_user 应拒绝 {name:?}"
            );
            assert!(
                matches!(
                    service.load_community(name),
                    Err(PresetError::InvalidName(_))
                ),
                "load_community 应拒绝 {name:?}"
            );
            assert!(
                matches!(service.load_builtin(name), Err(PresetError::InvalidName(_))),
                "load_builtin 应拒绝 {name:?}"
            );
            assert!(
                matches!(service.delete_user(name), Err(PresetError::InvalidName(_))),
                "delete_user 应拒绝 {name:?}"
            );
            assert!(
                matches!(
                    service.rename_user(name, "合法名称"),
                    Err(PresetError::InvalidName(_))
                ),
                "rename_user 源名应拒绝 {name:?}"
            );
            assert!(
                matches!(
                    service.rename_user("中文预设", name),
                    Err(PresetError::InvalidName(_))
                ),
                "rename_user 新名应拒绝 {name:?}"
            );
            assert!(
                matches!(service.export_json(name), Err(PresetError::InvalidName(_))),
                "export_json 应拒绝 {name:?}"
            );
            assert!(
                matches!(
                    service.copy_to_user(name, None),
                    Err(PresetError::InvalidName(_))
                ),
                "copy_to_user 源名应拒绝 {name:?}"
            );
            assert!(
                matches!(
                    service.copy_to_user("中文预设", Some(name)),
                    Err(PresetError::InvalidName(_))
                ),
                "copy_to_user 目标名应拒绝 {name:?}"
            );
            assert!(
                matches!(
                    service.import_json_with_name("{}", Some(name)),
                    Err(PresetError::InvalidName(_))
                ),
                "import_json_with_name 应拒绝 {name:?}"
            );
            assert!(
                matches!(
                    service.write_order(&[name.to_owned()]),
                    Err(PresetError::InvalidName(_))
                ),
                "write_order 应拒绝 {name:?}"
            );
        }

        // 空名/空白名：save_new 允许（自动生成），其余写操作拒绝。
        for empty in ["", "   "] {
            assert!(
                matches!(
                    service.save_user(empty, &good),
                    Err(PresetError::InvalidName(_))
                ),
                "save_user 应拒绝空名 {empty:?}"
            );
            assert!(
                matches!(service.load_user(empty), Err(PresetError::InvalidName(_))),
                "load_user 应拒绝空名 {empty:?}"
            );
            assert!(
                matches!(service.delete_user(empty), Err(PresetError::InvalidName(_))),
                "delete_user 应拒绝空名 {empty:?}"
            );
            assert!(
                matches!(
                    service.import_json_with_name("{}", Some(empty)),
                    Err(PresetError::InvalidName(_))
                ),
                "显式空导入名应拒绝 {empty:?}"
            );
        }
    }

    #[test]
    fn load_resolves_sources_and_missing() {
        let temp = TempRoot::new("sources");
        let store = temp.store();
        let service = temp.service();
        service
            .save_new("用户预设", &preset("用户备注"))
            .expect("保存用户预设");
        temp.community(&store, "社区预设", &preset("社区备注"));

        assert_eq!(
            service
                .load_user("用户预设")
                .expect("读取用户预设")
                .preset
                .preset_note,
            "用户备注"
        );
        assert!(
            matches!(service.load_user("社区预设"), Err(PresetError::NotFound(_))),
            "load_user 不得跨来源读取社区预设"
        );
        assert_eq!(
            service
                .load_community("社区预设")
                .expect("读取社区预设")
                .preset
                .preset_note,
            "社区备注"
        );
        assert!(
            matches!(
                service.load_community("用户预设"),
                Err(PresetError::NotFound(_))
            ),
            "load_community 不得读取用户预设"
        );

        // 用户/社区名称匹配大小写不敏感且容忍 `.json` 后缀（与 store 一致）。
        assert_eq!(
            service.load_user("用户预设.json").expect("带后缀读取").name,
            "用户预设"
        );
        assert_eq!(
            service
                .load_community("社区预设.json")
                .expect("社区带后缀读取")
                .name,
            "社区预设"
        );

        // 12 个内置预设均可按名称读取。
        for (name, expected) in builtin_presets() {
            let detail = service.load_builtin(name).expect("读取内置预设");
            assert_eq!(detail.name, name);
            assert_eq!(detail.preset, expected);
        }
        assert!(matches!(
            service.load_builtin("不存在内置"),
            Err(PresetError::NotFound(_))
        ));
        assert!(matches!(
            service.load_user("不存在用户"),
            Err(PresetError::NotFound(_))
        ));
        assert!(matches!(
            service.load_community("不存在社区"),
            Err(PresetError::NotFound(_))
        ));

        // load_any 按顺序解析：内置 → 用户 → 社区。
        let (builtin_name, _) = &builtin_presets()[0];
        assert_eq!(
            service.load_any(builtin_name).expect("按名解析内置").name,
            *builtin_name
        );
        assert_eq!(
            service
                .load_any("用户预设")
                .expect("按名解析用户")
                .preset
                .preset_note,
            "用户备注"
        );
        assert_eq!(
            service
                .load_any("社区预设")
                .expect("按名解析社区")
                .preset
                .preset_note,
            "社区备注"
        );
        // 同名用户/社区：用户优先于社区；同名用户/内置：内置优先于用户。
        service
            .save_new("同名项", &preset("用户版"))
            .expect("保存同名用户预设");
        temp.community(&store, "同名项", &preset("社区版"));
        assert_eq!(
            service
                .load_any("同名项")
                .expect("解析同名项")
                .preset
                .preset_note,
            "用户版"
        );
        let builtin_note = service
            .load_builtin(builtin_name)
            .expect("读取内置备注")
            .preset
            .preset_note;
        service
            .save_new(builtin_name, &preset("用户覆盖内置名"))
            .expect("保存与内置同名的用户预设");
        assert_eq!(
            service
                .load_any(builtin_name)
                .expect("解析内置名")
                .preset
                .preset_note,
            builtin_note,
            "内置预设优先于同名用户预设"
        );
        assert!(matches!(
            service.load_any("完全不存在"),
            Err(PresetError::NotFound(_))
        ));
    }

    #[test]
    fn rename_delete_copy_order_semantics_match_store() {
        let temp = TempRoot::new("crud");
        let store = temp.store();
        let service = temp.service();
        service
            .save_new("原件", &preset("原件备注"))
            .expect("保存原件");
        service.save_new("甲", &preset("甲")).expect("保存甲");
        service.save_new("乙", &preset("乙")).expect("保存乙");
        assert_eq!(
            store.read_order(),
            ["原件.json", "甲.json", "乙.json"],
            "save_new 追加排序"
        );

        // rename：写新文件、删旧文件、排序文件替换对应行（store.rename 语义）。
        let renamed = service.rename_user("原件", "改名").expect("重命名");
        assert_eq!(renamed, "改名");
        assert!(
            matches!(service.load_user("原件"), Err(PresetError::NotFound(_))),
            "旧名称不再存在"
        );
        assert_eq!(
            service
                .load_user("改名")
                .expect("读取改名后预设")
                .preset
                .preset_note,
            "原件备注"
        );
        assert_eq!(
            store.read_order(),
            ["改名.json", "甲.json", "乙.json"],
            "排序文件替换对应行"
        );

        // 排序：service.write_order 写入 store 并影响 list().user 顺序；非法名称零写入。
        service
            .write_order(&[
                "乙.json".to_owned(),
                "甲.json".to_owned(),
                "改名.json".to_owned(),
            ])
            .expect("写排序");
        let list = service.list().expect("列表");
        assert_eq!(list.order, ["乙.json", "甲.json", "改名.json"]);
        assert_eq!(
            list.user
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["乙", "甲", "改名"]
        );
        let error = service
            .write_order(&["乙.json".to_owned(), "../坏.json".to_owned()])
            .expect_err("非法排序名称");
        assert!(matches!(error, PresetError::InvalidName(_)), "{error}");
        assert_eq!(
            service.list().expect("列表").order,
            ["乙.json", "甲.json", "改名.json"],
            "非法排序不得部分写入"
        );

        // copy：内置 → 用户；目标名缺省沿用源名；同名自动避让；源只读不变。
        let copied = service
            .copy_to_user("RTX50 AV1", Some("我的副本"))
            .expect("复制内置预设");
        assert_eq!(copied, "我的副本");
        assert_eq!(
            service.load_user("我的副本").expect("读取副本").preset,
            service.load_builtin("RTX50 AV1").expect("读取内置").preset
        );
        assert_eq!(
            service
                .copy_to_user("RTX50 AV1", Some("我的副本"))
                .expect("再次复制"),
            "我的副本-2"
        );

        temp.community(&store, "社区件", &preset("社区备注"));
        // 社区预设只读：复制到用户之前，用户侧 rename/delete 必须以 NotFound 拒绝且不改动社区文件。
        assert!(
            matches!(
                service.rename_user("社区件", "改社区"),
                Err(PresetError::NotFound(_))
            ),
            "rename_user 不得改写社区预设"
        );
        assert!(
            matches!(service.delete_user("社区件"), Err(PresetError::NotFound(_))),
            "delete_user 不得删除社区预设"
        );
        assert!(
            store.community_dir().join("社区件.json").is_file(),
            "社区源文件必须保留"
        );
        assert!(
            matches!(
                service.delete_user("RTX50 AV1"),
                Err(PresetError::NotFound(_))
            ),
            "delete_user 不得把内置预设当作用户预设"
        );

        let copied_community = service.copy_to_user("社区件", None).expect("复制社区预设");
        assert_eq!(copied_community, "社区件", "缺省目标名沿用源名");
        assert!(
            store.community_dir().join("社区件.json").is_file(),
            "社区原文件保留（只读）"
        );
        assert_eq!(
            service
                .load_community("社区件")
                .expect("社区预设仍可读")
                .preset
                .preset_note,
            "社区备注"
        );
        assert_eq!(
            service
                .load_user("社区件")
                .expect("复制后的用户预设")
                .preset
                .preset_note,
            "社区备注"
        );

        // delete：用户预设删除；`.preset-order.txt` 不清理（与 store.delete 一致）。
        assert_eq!(
            service.delete_user("改名").expect("删除用户预设"),
            "改名",
            "delete_user 返回被删除的规范名称"
        );
        assert!(
            matches!(service.load_user("改名"), Err(PresetError::NotFound(_))),
            "删除后不再可读"
        );
        assert!(
            !store.user_dir().join("改名.json").exists(),
            "用户预设文件应删除"
        );
        assert!(
            store.read_order().iter().any(|name| name == "改名.json"),
            "store.delete 不清理排序文件（语义与 store 一致）"
        );
    }

    #[test]
    fn export_json_reads_user_preset_raw_and_rejects_non_user() {
        let temp = TempRoot::new("export");
        let store = temp.store();
        let service = temp.service();
        service
            .save_new("导出项", &preset("导出备注"))
            .expect("保存导出项");
        let raw = fs::read_to_string(store.user_dir().join("导出项.json")).expect("读原始文件");
        let exported = service.export_json("导出项").expect("导出用户预设");
        assert_eq!(
            exported, raw,
            "导出应复制用户预设原始 JSON（与 store.export_file 行为一致）"
        );
        assert_eq!(
            PresetIo::from_str_3fui(&exported)
                .expect("导出 JSON 可解析")
                .preset_note,
            "导出备注"
        );
        assert_eq!(
            service.export_json("导出项.json").expect("带后缀导出"),
            raw,
            "名称匹配与 store 一致（容忍 .json 后缀）"
        );

        temp.community(&store, "社区件", &preset("社区备注"));
        assert!(
            matches!(service.export_json("社区件"), Err(PresetError::NotFound(_))),
            "export_json 仅导出用户预设"
        );
        assert!(
            matches!(
                service.export_json("RTX50 AV1"),
                Err(PresetError::NotFound(_))
            ),
            "内置预设不在用户导出范围"
        );
        assert!(matches!(
            service.export_json("不存在"),
            Err(PresetError::NotFound(_))
        ));
    }

    #[test]
    fn preview_matches_preview_from_preset() {
        let temp = TempRoot::new("preview-delegate");
        let service = temp.service();
        let preset = preset("预览委托");
        assert_eq!(
            service.preview(&preset),
            preview_from_preset(&preset),
            "PresetService::preview 应委托 core 预览纯函数"
        );
        assert!(
            !service.preview(&preset).warnings.is_empty(),
            "默认预设缺少输出容器的警告应出现在预览 warnings"
        );
    }
}
