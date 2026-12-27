//! 预设后端端口（列表/加载/保存/复制/删除/重命名/备注/排序/导入导出）。
//!
//! 原生未安装时 manager 继续直接使用 `core::PresetStore`；wasm 使用
//! `HttpPresetBackend`。原生默认实现 [`LocalPresetBackend`] 包装 `PresetStore`，
//! 操作同步完成并把事件按 FIFO 入队（由 manager 接入）。
//!
//! 提供 `copy` 方法；`copy` 方法与 `Copied` 事件已补齐（`name` 为实际生成的
//! 新用户预设名称），其余方法与端口约定对齐。

use std::sync::{Arc, OnceLock};

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::state::{PresetListEntry, PresetSource};

/// 预设后端 → UI 事件。
///
/// `take_events()` 必须按事件产生顺序（FIFO）返回并清空队列。
#[derive(Debug, Clone, PartialEq)]
pub enum PresetBackendEvent {
    /// 列表已加载（内置/user/community）。
    Listed {
        /// 列表来源。
        source: PresetSource,
        /// 列表项。
        entries: Vec<PresetListEntry>,
    },
    /// 预设已读取。
    Loaded {
        /// 读取来源。
        source: PresetSource,
        /// 请求的名称。
        name: String,
        /// 预设内容（`Box` 避免事件枚举被 3.7 KB 的预设整体撑大）。
        preset: Box<PresetV6>,
    },
    /// “保存新预设”完成（`name` 为服务端/存储避让后的实际名称）。
    SavedNew {
        /// 实际保存名称。
        name: String,
    },
    /// 覆盖保存完成。
    Saved {
        /// 实际保存名称。
        name: String,
    },
    /// 复制完成（`source` 为原预设来源，`name` 为实际生成的新用户预设名称）。
    Copied {
        /// 原预设来源。
        source: PresetSource,
        /// 实际生成的新预设名称。
        name: String,
    },
    /// 删除完成。
    Deleted {
        /// 被删除名称。
        name: String,
    },
    /// 重命名完成。
    Renamed {
        /// 原名称。
        old_name: String,
        /// 实际新名称。
        new_name: String,
    },
    /// 备注更新完成。
    NoteSaved {
        /// 预设名称（实际保存名称）。
        name: String,
        /// 已保存的备注。
        note: String,
    },
    /// 用户预设顺序保存完成。
    OrderSaved {
        /// 顺序来源（通常为用户预设）。
        source: PresetSource,
    },
    /// 导入完成（`name` 为实际导入名称）。
    Imported {
        /// 实际导入名称。
        name: String,
    },
    /// 导出已触发（Web 经 `BrowserOps` 下载）。
    Exported {
        /// 导出来源。
        source: PresetSource,
        /// 导出名称。
        name: String,
    },
    /// 操作失败（`action` 为操作名：`list`/`load`/`save_new`/`overwrite`/`copy`/
    /// `delete`/`rename`/`update_note`/`reorder`/`import`/`export`）。
    Failed {
        /// 失败的操作名。
        action: String,
        /// 中文错误消息。
        message: String,
    },
}

/// 预设读写/管理后端。
pub trait PresetBackend: Send + Sync {
    /// 请求预设列表。
    fn request_list(&self, source: PresetSource);
    /// 请求读取指定预设。
    fn request_load(&self, source: PresetSource, name: &str);
    /// 保存新预设（不覆盖同名文件；`name` 可被避让为实际名称）。
    fn save_new(&self, name: &str, preset: &PresetV6, extra_save_output_location: bool);
    /// 覆盖保存已有用户预设。
    fn overwrite(&self, name: &str, preset: &PresetV6, extra_save_output_location: bool);
    /// 复制指定来源的预设为用户预设（`name` 为源名称；实际新名称见 `Copied{name}`）。
    fn copy(&self, source: PresetSource, name: &str);
    /// 删除预设。
    fn delete(&self, name: &str);
    /// 重命名预设。
    fn rename(&self, old_name: &str, new_name: &str);
    /// 更新预设备注。
    fn update_note(&self, name: &str, note: &str);
    /// 保存用户预设顺序。
    fn reorder(&self, source: PresetSource, names: &[String]);
    /// 开始导入（Web：浏览器 `<input type=file>` 读取 JSON 文本后 POST）。
    fn begin_import(&self);
    /// 开始导出（Web：经 `BrowserOps::download` 下载）。
    fn begin_export(&self, source: PresetSource, name: &str);
    /// 取走全部待处理事件（FIFO）。
    fn take_events(&self) -> Vec<PresetBackendEvent>;
    /// 是否支持浏览器文件输入/下载（Web 为 `true`；原生本地后端为 `false`）。
    fn supports_browser_io(&self) -> bool;
}

static PRESET_BACKEND: OnceLock<Arc<dyn PresetBackend>> = OnceLock::new();

/// 安装预设后端（全局一次）；已安装时返回传入的 `Arc`。
pub fn install_preset_backend(
    backend: Arc<dyn PresetBackend>,
) -> Result<(), Arc<dyn PresetBackend>> {
    PRESET_BACKEND.set(backend)
}

/// 当前预设后端（未安装 = `None`）。
#[must_use]
pub fn preset_backend() -> Option<Arc<dyn PresetBackend>> {
    PRESET_BACKEND.get().cloned()
}

#[cfg(not(target_arch = "wasm32"))]
mod local {
    use std::collections::VecDeque;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    use ffmpegfreeui_rs_core::preset::PresetV6;
    use ffmpegfreeui_rs_core::preset::builtin::builtin_presets;
    use ffmpegfreeui_rs_core::preset::io::{PresetEntry, PresetIo, PresetStore};

    use super::{PresetBackend, PresetBackendEvent};
    use crate::state::{PresetListEntry, PresetSource};

    /// 原生默认预设后端：包装 `PresetStore`，操作同步完成并把事件按 FIFO 入队。
    ///
    /// 原生导入/导出需要系统文件选择器：manager 通过 [`Self::import_paths`]/
    /// [`Self::export_to`] 传入选择结果；trait 的 `begin_import`/`begin_export`
    /// 在该后端发出带说明的 `Failed` 事件（Web 后端由浏览器 `<input>`/下载完成）。
    #[derive(Debug)]
    pub struct LocalPresetBackend {
        store: PresetStore,
        events: Mutex<VecDeque<PresetBackendEvent>>,
    }

    impl LocalPresetBackend {
        /// 以预设存储（`Preset_v6/` 根）创建。
        #[must_use]
        pub fn new(store: PresetStore) -> Self {
            Self {
                store,
                events: Mutex::new(VecDeque::new()),
            }
        }

        /// 由数据目录（`data/`，其下 `Preset_v6/`）创建。
        #[must_use]
        pub fn from_data_dir(data_dir: impl Into<PathBuf>) -> Self {
            Self::new(PresetStore::from_data_dir(data_dir))
        }

        /// 底层预设存储（只读访问，便于原生调用方/测试检查）。
        #[must_use]
        pub fn store(&self) -> &PresetStore {
            &self.store
        }

        /// “保存新预设”预计使用的唯一名称（不写盘；供 manager 确认框显示最终名称）。
        ///
        /// 与 `PresetStore::save_new` 同一避让规则（`基名`、`基名-2`…）；失败消息为中文。
        pub fn unique_user_name(&self, name: &str) -> Result<String, String> {
            self.store
                .unique_user_name(name)
                .map_err(|error| error.to_string())
        }

        fn push(&self, event: PresetBackendEvent) {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_back(event);
        }

        fn fail(&self, action: &str, message: impl Into<String>) {
            self.push(PresetBackendEvent::Failed {
                action: action.to_owned(),
                message: message.into(),
            });
        }

        fn load_builtin(name: &str) -> Result<PresetV6, String> {
            builtin_presets()
                .into_iter()
                .find(|(builtin_name, _)| builtin_name.eq_ignore_ascii_case(name))
                .map(|(_, preset)| preset)
                .ok_or_else(|| format!("找不到内置预设：{name}"))
        }

        /// 与 core `PresetStore` 的按名匹配规则一致：去空白、去 `.json` 后缀、忽略大小写。
        fn normalized_stem(name: &str) -> String {
            let trimmed = name.trim();
            let trimmed = trimmed
                .strip_suffix(".json")
                .or_else(|| trimmed.strip_suffix(".JSON"))
                .unwrap_or(trimmed);
            trimmed.trim().to_lowercase()
        }

        /// 只在指定来源的条目中按名查找并读取（不同来源同名互不串读）。
        fn load_from_entries(entries: Vec<PresetEntry>, name: &str) -> Result<PresetV6, String> {
            let wanted = Self::normalized_stem(name);
            if wanted.is_empty() {
                return Err(format!("找不到预设：{name}（请确认名称或来源目录）"));
            }
            let entry = entries
                .into_iter()
                .find(|entry| entry.name.to_lowercase() == wanted)
                .ok_or_else(|| format!("找不到预设：{name}（请确认名称或来源目录）"))?;
            PresetIo::load_file(&entry.path).map_err(|error| error.to_string())
        }

        fn load_source(&self, source: PresetSource, name: &str) -> Result<PresetV6, String> {
            match source {
                PresetSource::Builtin => Self::load_builtin(name),
                PresetSource::User => {
                    let entries = self.store.list_user().map_err(|error| error.to_string())?;
                    Self::load_from_entries(entries, name)
                }
                PresetSource::Community => {
                    let entries = self
                        .store
                        .list_community()
                        .map_err(|error| error.to_string())?;
                    Self::load_from_entries(entries, name)
                }
            }
        }

        /// 原生文件选择器返回的导入路径：逐个导入并各产生 `Imported`/`Failed` 事件。
        pub fn import_paths(&self, paths: &[PathBuf]) {
            for path in paths {
                match self.store.import_file(path) {
                    Ok(name) => self.push(PresetBackendEvent::Imported { name }),
                    Err(error) => self.fail(
                        "import",
                        format!("导入预设失败（{}）：{error}", path.display()),
                    ),
                }
            }
        }

        /// 导出到原生文件选择器返回的目标路径。
        pub fn export_to(&self, source: PresetSource, name: &str, dest: &Path) {
            if source == PresetSource::Builtin {
                self.fail("export", "内置预设只能读取");
                return;
            }
            match self.store.export_file(name, dest) {
                Ok(()) => self.push(PresetBackendEvent::Exported {
                    source,
                    name: name.to_owned(),
                }),
                Err(error) => self.fail("export", format!("导出预设失败：{error}")),
            }
        }
    }

    impl PresetBackend for LocalPresetBackend {
        fn request_list(&self, source: PresetSource) {
            let mut entries = Vec::new();
            let result = match source {
                PresetSource::Builtin => {
                    for (name, preset) in builtin_presets() {
                        entries.push(PresetListEntry {
                            name: name.to_owned(),
                            note: preset.preset_note.clone(),
                            source: PresetSource::Builtin,
                        });
                    }
                    Ok(())
                }
                PresetSource::User => match self.store.list_user() {
                    Ok(list) => {
                        entries.extend(list.into_iter().map(|entry| PresetListEntry {
                            name: entry.name,
                            note: entry.note,
                            source: PresetSource::User,
                        }));
                        Ok(())
                    }
                    Err(error) => Err(error.to_string()),
                },
                PresetSource::Community => match self.store.list_community() {
                    Ok(list) => {
                        entries.extend(list.into_iter().map(|entry| PresetListEntry {
                            name: entry.name,
                            note: entry.note,
                            source: PresetSource::Community,
                        }));
                        Ok(())
                    }
                    Err(error) => Err(error.to_string()),
                },
            };
            match result {
                Ok(()) => self.push(PresetBackendEvent::Listed { source, entries }),
                Err(message) => self.fail("list", message),
            }
        }

        fn request_load(&self, source: PresetSource, name: &str) {
            match self.load_source(source, name) {
                Ok(preset) => self.push(PresetBackendEvent::Loaded {
                    source,
                    name: name.to_owned(),
                    preset: Box::new(preset),
                }),
                Err(message) => self.fail("load", message),
            }
        }

        fn save_new(&self, name: &str, preset: &PresetV6, extra_save_output_location: bool) {
            match self
                .store
                .save_new(name, preset, extra_save_output_location)
            {
                Ok(saved) => self.push(PresetBackendEvent::SavedNew { name: saved }),
                Err(error) => self.fail("save_new", error.to_string()),
            }
        }

        fn overwrite(&self, name: &str, preset: &PresetV6, extra_save_output_location: bool) {
            if !self.store.user_preset_path(name).is_file() {
                self.fail("overwrite", "选中的预设文件已不存在，列表已刷新");
                return;
            }
            match self
                .store
                .save_with_output_location(name, preset, extra_save_output_location)
            {
                Ok(saved) => self.push(PresetBackendEvent::Saved { name: saved }),
                Err(error) => self.fail("overwrite", error.to_string()),
            }
        }

        fn copy(&self, source: PresetSource, name: &str) {
            let preset = match self.load_source(source, name) {
                Ok(preset) => preset,
                Err(message) => {
                    self.fail("copy", message);
                    return;
                }
            };
            let keep_output_location =
                preset.extra_save_output_location || !preset.output_location.trim().is_empty();
            match self.store.save_new(name, &preset, keep_output_location) {
                Ok(saved) => self.push(PresetBackendEvent::Copied {
                    source,
                    name: saved,
                }),
                Err(error) => self.fail("copy", error.to_string()),
            }
        }

        fn delete(&self, name: &str) {
            match self.store.delete(name) {
                Ok(()) => self.push(PresetBackendEvent::Deleted {
                    name: name.to_owned(),
                }),
                Err(error) => self.fail("delete", error.to_string()),
            }
        }

        fn rename(&self, old_name: &str, new_name: &str) {
            match self.store.rename(old_name, new_name) {
                Ok(saved) => self.push(PresetBackendEvent::Renamed {
                    old_name: old_name.to_owned(),
                    new_name: saved,
                }),
                Err(error) => self.fail("rename", error.to_string()),
            }
        }

        fn update_note(&self, name: &str, note: &str) {
            let mut preset = match self.store.load(name) {
                Ok(preset) => preset,
                Err(error) => {
                    self.fail("update_note", error.to_string());
                    return;
                }
            };
            let note = note.trim().to_owned();
            preset.preset_note = note.clone();
            match self.store.save(name, &preset) {
                Ok(saved) => self.push(PresetBackendEvent::NoteSaved { name: saved, note }),
                Err(error) => self.fail("update_note", error.to_string()),
            }
        }

        fn reorder(&self, source: PresetSource, names: &[String]) {
            if source != PresetSource::User {
                self.fail("reorder", "只有用户预设可以调整顺序；内置/社区预设只读");
                return;
            }
            match self.store.write_order(names) {
                Ok(()) => self.push(PresetBackendEvent::OrderSaved { source }),
                Err(error) => self.fail("reorder", error.to_string()),
            }
        }

        fn begin_import(&self) {
            self.fail(
                "import",
                "原生导入需通过系统文件选择器选择 JSON 文件（由 manager 传入 import_paths）",
            );
        }

        fn begin_export(&self, _source: PresetSource, _name: &str) {
            self.fail(
                "export",
                "原生导出需通过系统文件选择器选择目标路径（由 manager 传入 export_to）",
            );
        }

        fn take_events(&self) -> Vec<PresetBackendEvent> {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .drain(..)
                .collect()
        }

        fn supports_browser_io(&self) -> bool {
            false
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use local::LocalPresetBackend;
