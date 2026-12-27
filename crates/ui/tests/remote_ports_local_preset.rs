//! Real native preset backend / installer contract tests.
//!
//! `LocalPresetBackend` is the native `PresetStore` adapter: these tests exercise
//! real filesystem-backed events (FIFO), copy, failure mapping and the real
//! `install_preset_backend` / `preset_backend` global path.

mod remote_ports {
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use ffmpegfreeui_rs_core::preset::PresetV6;
    use ffmpegfreeui_rs_core::preset::io::{PresetIo, PresetStore};
    use ffmpegfreeui_rs_core::settings::Settings;
    use ffmpegfreeui_rs_ui::remote::presets::{
        LocalPresetBackend, PresetBackend, PresetBackendEvent, install_preset_backend,
        preset_backend,
    };
    use ffmpegfreeui_rs_ui::remote::settings::{
        SettingsBackend, SettingsEvent, UiSettings, install_settings_backend, settings_backend,
    };
    use ffmpegfreeui_rs_ui::state::{PresetListEntry, PresetSource};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempStore {
        root: PathBuf,
        preset_dir: PathBuf,
    }

    impl TempStore {
        fn new(tag: &str) -> Self {
            let sequence = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-t2-{tag}-{}-{sequence}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).expect("create temp root");
            let preset_dir = root.join("Preset_v6");
            Self { root, preset_dir }
        }

        fn backend(&self) -> LocalPresetBackend {
            LocalPresetBackend::new(PresetStore::new(self.preset_dir.clone()))
        }

        fn store(&self) -> PresetStore {
            PresetStore::new(self.preset_dir.clone())
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn local_preset_backend_real_installer_and_duplicate_keep_original() {
        let temp = TempStore::new("install");
        let first: Arc<dyn PresetBackend> = Arc::new(temp.backend());
        let second: Arc<dyn PresetBackend> = Arc::new(temp.backend());
        assert!(preset_backend().is_none());
        assert!(install_preset_backend(first.clone()).is_ok());
        let rejected =
            install_preset_backend(second.clone()).expect_err("duplicate install must be rejected");
        assert!(Arc::ptr_eq(&rejected, &second));
        let installed = preset_backend().expect("preset backend must be installed");
        assert!(Arc::ptr_eq(&installed, &first));

        installed.request_list(PresetSource::User);
        installed.save_new("真实预设", &PresetV6::default(), false);
        assert_eq!(
            installed.take_events(),
            vec![
                PresetBackendEvent::Listed {
                    source: PresetSource::User,
                    entries: Vec::<PresetListEntry>::new(),
                },
                PresetBackendEvent::SavedNew {
                    name: "真实预设".to_owned(),
                },
            ],
            "events from the installed real backend are FIFO"
        );
        assert!(installed.take_events().is_empty());
        assert_eq!(
            temp.store()
                .list_user()
                .expect("list user presets")
                .into_iter()
                .map(|entry| entry.name)
                .collect::<Vec<_>>(),
            vec!["真实预设".to_owned()]
        );
    }

    #[test]
    fn local_preset_backend_events_are_fifo_and_copy_creates_new_preset() {
        let temp = TempStore::new("fifo");
        let backend = temp.backend();
        let preset = PresetV6 {
            preset_note: "原备注".to_owned(),
            ..PresetV6::default()
        };

        backend.request_list(PresetSource::User);
        backend.save_new("base", &preset, false);
        backend.request_load(PresetSource::User, "base");
        backend.copy(PresetSource::User, "base");
        backend.rename("base-2", "renamed");
        backend.update_note("renamed", "新备注");
        backend.reorder(
            PresetSource::User,
            &["renamed".to_owned(), "base".to_owned()],
        );
        backend.delete("base");

        let events = backend.take_events();
        assert_eq!(events.len(), 8, "one event per operation, in order");
        assert!(matches!(
            &events[0],
            PresetBackendEvent::Listed {
                source: PresetSource::User,
                entries,
            } if entries.is_empty()
        ));
        assert_eq!(
            events[1],
            PresetBackendEvent::SavedNew {
                name: "base".to_owned(),
            }
        );
        match &events[2] {
            PresetBackendEvent::Loaded {
                source,
                name,
                preset,
            } => {
                assert_eq!(*source, PresetSource::User);
                assert_eq!(name, "base");
                assert_eq!(preset.preset_note, "原备注");
            }
            other => panic!("unexpected load event: {other:?}"),
        }
        assert_eq!(
            events[3],
            PresetBackendEvent::Copied {
                source: PresetSource::User,
                name: "base-2".to_owned(),
            }
        );
        assert_eq!(
            events[4],
            PresetBackendEvent::Renamed {
                old_name: "base-2".to_owned(),
                new_name: "renamed".to_owned(),
            }
        );
        assert_eq!(
            events[5],
            PresetBackendEvent::NoteSaved {
                name: "renamed".to_owned(),
                note: "新备注".to_owned(),
            }
        );
        assert_eq!(
            events[6],
            PresetBackendEvent::OrderSaved {
                source: PresetSource::User,
            }
        );
        assert_eq!(
            events[7],
            PresetBackendEvent::Deleted {
                name: "base".to_owned(),
            }
        );
        assert!(backend.take_events().is_empty());

        let entries = temp.store().list_user().expect("list user presets");
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["renamed"]
        );
        assert_eq!(entries[0].note, "新备注");
    }

    #[test]
    fn local_preset_backend_reports_failures_and_native_io_helpers() {
        let temp = TempStore::new("errors");
        let backend = temp.backend();
        backend.request_load(PresetSource::User, "missing");
        backend.overwrite("missing", &PresetV6::default(), false);
        backend.copy(PresetSource::User, "missing");
        backend.reorder(PresetSource::Builtin, &[]);
        backend.begin_import();
        backend.begin_export(PresetSource::User, "missing");
        let events = backend.take_events();
        assert_eq!(events.len(), 6);
        assert!(matches!(
            &events[0],
            PresetBackendEvent::Failed { action, message }
                if action == "load" && message.contains("找不到预设")
        ));
        assert!(matches!(
            &events[1],
            PresetBackendEvent::Failed { action, .. } if action == "overwrite"
        ));
        assert!(matches!(
            &events[2],
            PresetBackendEvent::Failed { action, .. } if action == "copy"
        ));
        assert!(matches!(
            &events[3],
            PresetBackendEvent::Failed { action, .. } if action == "reorder"
        ));
        assert!(matches!(
            &events[4],
            PresetBackendEvent::Failed { action, .. } if action == "import"
        ));
        assert!(matches!(
            &events[5],
            PresetBackendEvent::Failed { action, .. } if action == "export"
        ));
        assert!(
            temp.store()
                .list_user()
                .expect("list user presets")
                .is_empty(),
            "failed overwrite must not create a preset file"
        );

        let import_source = temp.root.join("import.json");
        let preset = PresetV6 {
            preset_note: "导入".to_owned(),
            ..PresetV6::default()
        };
        std::fs::write(&import_source, PresetIo::to_json_pretty(&preset))
            .expect("write import json");
        backend.import_paths(&[import_source]);
        let export_dest = temp.root.join("exported.json");
        backend.export_to(PresetSource::User, "import", &export_dest);
        let events = backend.take_events();
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            PresetBackendEvent::Imported { name } if name == "import"
        ));
        assert!(matches!(
            &events[1],
            PresetBackendEvent::Exported {
                source: PresetSource::User,
                name,
            } if name == "import"
        ));
        assert!(export_dest.is_file());
    }

    /// 同名预设跨来源（User/Community）时，加载/复制必须按请求的来源读取，
    /// 不能因为 `PresetStore::load` 先查用户目录而串读用户预设。
    #[test]
    fn local_preset_backend_load_and_copy_respect_the_requested_source() {
        let temp = TempStore::new("source");
        let store = temp.store();
        let user = PresetV6 {
            preset_note: "用户同名".to_owned(),
            ..PresetV6::default()
        };
        store.save("同名", &user).expect("save user preset");
        let community = PresetV6 {
            preset_note: "社区同名".to_owned(),
            ..PresetV6::default()
        };
        std::fs::create_dir_all(store.community_dir()).expect("create community dir");
        std::fs::write(
            store.community_dir().join("同名.json"),
            PresetIo::to_json_pretty(&community),
        )
        .expect("write community preset");

        let backend = temp.backend();
        backend.request_load(PresetSource::Community, "同名");
        match backend.take_events().as_slice() {
            [
                PresetBackendEvent::Loaded {
                    source: PresetSource::Community,
                    name,
                    preset,
                },
            ] => {
                assert_eq!(name, "同名");
                assert_eq!(
                    preset.preset_note, "社区同名",
                    "Community 来源必须读取社区文件，而不是同名用户预设"
                );
            }
            other => panic!("unexpected load events: {other:?}"),
        }

        // 复制社区同名预设：副本内容来自社区，而不是同名用户预设。
        backend.copy(PresetSource::Community, "同名");
        match backend.take_events().as_slice() {
            [
                PresetBackendEvent::Copied {
                    source: PresetSource::Community,
                    name,
                },
            ] => assert_eq!(name, "同名-2"),
            other => panic!("unexpected community copy events: {other:?}"),
        }
        assert_eq!(
            store
                .load("同名-2")
                .expect("read community copy")
                .preset_note,
            "社区同名"
        );

        // 复制用户同名预设：副本内容来自用户文件。
        backend.copy(PresetSource::User, "同名");
        match backend.take_events().as_slice() {
            [
                PresetBackendEvent::Copied {
                    source: PresetSource::User,
                    name,
                },
            ] => assert_eq!(name, "同名-3"),
            other => panic!("unexpected user copy events: {other:?}"),
        }
        assert_eq!(
            store.load("同名-3").expect("read user copy").preset_note,
            "用户同名"
        );
    }

    #[derive(Debug)]
    struct ConflictSettingsBackend {
        events: Mutex<VecDeque<SettingsEvent>>,
        revision: Option<String>,
    }

    impl SettingsBackend for ConflictSettingsBackend {
        fn request_initial(&self) {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_back(SettingsEvent::Conflict {
                    current_revision: "rev-2".to_owned(),
                });
        }

        fn save_queue_and_behavior(&self, _settings: &Settings) {}

        fn set_self_recovery(&self, _enabled: bool) {}

        fn take_events(&self) -> Vec<SettingsEvent> {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .drain(..)
                .collect()
        }

        fn revision(&self) -> Option<String> {
            self.revision.clone()
        }

        fn load_local_ui(&self) -> Option<UiSettings> {
            None
        }

        fn save_local_ui(&self, _settings: &UiSettings) {}
    }

    #[test]
    fn settings_backend_conflict_travels_through_real_installer() {
        let backend = Arc::new(ConflictSettingsBackend {
            events: Mutex::new(VecDeque::new()),
            revision: Some("rev-2".to_owned()),
        });
        assert!(settings_backend().is_none());
        assert!(install_settings_backend(backend.clone()).is_ok());
        let installed = settings_backend().expect("settings backend must be installed");
        installed.request_initial();
        assert_eq!(
            installed.take_events(),
            vec![SettingsEvent::Conflict {
                current_revision: "rev-2".to_owned(),
            }]
        );
        assert_eq!(installed.revision().as_deref(), Some("rev-2"));
        assert!(installed.take_events().is_empty());
    }
}
