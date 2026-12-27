//! port contract tests.
//!
//! Each integration test binary is its own process: installed-port tests live
//! here, while the all-uninstalled tests live in `remote_ports_uninstalled.rs`
//! because the ports are process-global `OnceLock` values.

mod remote_ports {
    use std::collections::{BTreeMap, VecDeque};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};

    use egui::Rect;
    use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
    use ffmpegfreeui_rs_core::preset::PresetV6;
    use ffmpegfreeui_rs_core::probe::MediaInfo;
    use ffmpegfreeui_rs_core::settings::{FfmpegVersionSettings, Settings, ThemeMode};
    use ffmpegfreeui_rs_platform::monitor::SystemSample;

    use ffmpegfreeui_rs_ui::remote::benchmark::{
        BenchmarkBackend, BenchmarkEvent, BenchmarkProgress, BenchmarkRunData, benchmark_backend,
        install_benchmark_backend,
    };
    use ffmpegfreeui_rs_ui::remote::browser::{
        BrowserOps, FileInputData, browser_ops, install_browser_ops,
    };
    use ffmpegfreeui_rs_ui::remote::ffmpeg::{
        FfmpegBackend, FfmpegEvent, FfmpegStateData, ffmpeg_backend, install_ffmpeg_backend,
    };
    use ffmpegfreeui_rs_ui::remote::files::{
        DirEntryData, FileSource, file_source, install_file_source,
    };
    use ffmpegfreeui_rs_ui::remote::monitor::{
        MonitorBackend, install_monitor_backend, monitor_backend,
    };
    use ffmpegfreeui_rs_ui::remote::player::{
        HtmlPlayer, PlayerState, PlayerStatusView, html_player, install_html_player,
    };
    use ffmpegfreeui_rs_ui::remote::presets::{
        PresetBackend, PresetBackendEvent, install_preset_backend, preset_backend,
    };
    use ffmpegfreeui_rs_ui::remote::probe::{ProbeBackend, install_probe_backend, probe_backend};
    use ffmpegfreeui_rs_ui::remote::settings::{
        SettingsBackend, SettingsEvent, UiSettings, install_settings_backend, settings_backend,
    };
    use ffmpegfreeui_rs_ui::state::{PresetListEntry, PresetSource};

    #[derive(Debug, Default)]
    struct FakeFileSource {
        remote: bool,
    }

    impl FileSource for FakeFileSource {
        fn roots(&self) -> Vec<PathBuf> {
            Vec::new()
        }

        fn is_remote(&self) -> bool {
            self.remote
        }

        fn request_list(&self, _path: &Path) -> u64 {
            1
        }

        fn poll_list(&self, _request_id: u64) -> Option<Result<Vec<DirEntryData>, String>> {
            None
        }

        fn save_supported(&self) -> bool {
            false
        }
    }

    #[derive(Debug, Default)]
    struct FakePresetBackend {
        events: Mutex<VecDeque<PresetBackendEvent>>,
    }

    impl FakePresetBackend {
        fn push(&self, event: PresetBackendEvent) {
            self.events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push_back(event);
        }
    }

    impl PresetBackend for FakePresetBackend {
        fn request_list(&self, source: PresetSource) {
            self.push(PresetBackendEvent::Listed {
                source,
                entries: Vec::new(),
            });
        }

        fn request_load(&self, source: PresetSource, name: &str) {
            self.push(PresetBackendEvent::Loaded {
                source,
                name: name.to_owned(),
                preset: Box::new(PresetV6::default()),
            });
        }

        fn save_new(&self, name: &str, _preset: &PresetV6, _extra_save_output_location: bool) {
            self.push(PresetBackendEvent::SavedNew {
                name: name.to_owned(),
            });
        }

        fn overwrite(&self, name: &str, _preset: &PresetV6, _extra_save_output_location: bool) {
            self.push(PresetBackendEvent::Saved {
                name: name.to_owned(),
            });
        }

        fn delete(&self, name: &str) {
            self.push(PresetBackendEvent::Deleted {
                name: name.to_owned(),
            });
        }

        fn rename(&self, old_name: &str, new_name: &str) {
            self.push(PresetBackendEvent::Renamed {
                old_name: old_name.to_owned(),
                new_name: new_name.to_owned(),
            });
        }

        fn update_note(&self, name: &str, note: &str) {
            self.push(PresetBackendEvent::NoteSaved {
                name: name.to_owned(),
                note: note.to_owned(),
            });
        }

        fn reorder(&self, source: PresetSource, _names: &[String]) {
            self.push(PresetBackendEvent::OrderSaved { source });
        }

        fn copy(&self, source: PresetSource, name: &str) {
            self.push(PresetBackendEvent::Copied {
                source,
                name: format!("{name}-2"),
            });
        }

        fn begin_import(&self) {
            self.push(PresetBackendEvent::Imported {
                name: "导入".to_owned(),
            });
        }

        fn begin_export(&self, source: PresetSource, name: &str) {
            self.push(PresetBackendEvent::Exported {
                source,
                name: name.to_owned(),
            });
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

    #[derive(Debug, Default)]
    struct FakeSettingsBackend {
        revision: Option<String>,
    }

    impl SettingsBackend for FakeSettingsBackend {
        fn request_initial(&self) {}

        fn save_queue_and_behavior(&self, _settings: &Settings) {}

        fn set_self_recovery(&self, _enabled: bool) {}

        fn take_events(&self) -> Vec<SettingsEvent> {
            Vec::new()
        }

        fn revision(&self) -> Option<String> {
            self.revision.clone()
        }

        fn load_local_ui(&self) -> Option<UiSettings> {
            None
        }

        fn save_local_ui(&self, _settings: &UiSettings) {}
    }

    #[derive(Debug, Default)]
    struct FakeFfmpegBackend {
        state: Option<FfmpegStateData>,
    }

    impl FfmpegBackend for FakeFfmpegBackend {
        fn request_state(&self) {}

        fn scan(&self, _generation: u64, _dirs: &[String]) {}

        fn save_versions(&self, _settings: &FfmpegVersionSettings) {}

        fn request_capabilities(&self, _feature: FfmpegFeature, _generation: u64) {}

        fn state(&self) -> Option<FfmpegStateData> {
            self.state.clone()
        }

        fn take_events(&self) -> Vec<FfmpegEvent> {
            Vec::new()
        }
    }

    #[derive(Debug, Default)]
    struct FakeProbeBackend {
        probe_id: u64,
        clip_id: u64,
    }

    impl ProbeBackend for FakeProbeBackend {
        fn probe(&self, _path: String) -> u64 {
            self.probe_id
        }

        fn poll(&self, _request_id: u64) -> Option<Result<MediaInfo, String>> {
            None
        }

        fn clip_preview(&self, _input: String, _timestamp: String) -> u64 {
            self.clip_id
        }

        fn poll_clip_preview(&self, _request_id: u64) -> Option<Result<Vec<u8>, String>> {
            None
        }
    }

    #[derive(Debug, Default)]
    struct FakeMonitorBackend {
        activated: Arc<AtomicBool>,
    }

    impl MonitorBackend for FakeMonitorBackend {
        fn request_sample(&self) {}

        fn latest_sample(&self) -> Option<SystemSample> {
            None
        }

        fn set_active(&self, active: bool) {
            self.activated.store(active, Ordering::SeqCst);
        }
    }

    #[derive(Debug, Default)]
    struct FakeBenchmarkBackend {
        run_id: &'static str,
    }

    impl BenchmarkBackend for FakeBenchmarkBackend {
        fn start(&self, _preset: PresetV6, _resolution_index: usize) -> Result<String, String> {
            Ok(self.run_id.to_owned())
        }

        fn poll(&self, _run_id: &str) -> Option<Result<BenchmarkRunData, String>> {
            None
        }

        fn cancel(&self, _run_id: &str) {}

        fn take_events(&self) -> Vec<BenchmarkEvent> {
            Vec::new()
        }
    }

    #[derive(Debug, Default)]
    struct FakeHtmlPlayer {
        state: PlayerState,
    }

    impl HtmlPlayer for FakeHtmlPlayer {
        fn open(&self, _path: &Path) -> Result<(), String> {
            Ok(())
        }

        fn close(&self) {}

        fn set_rect(&self, _rect: Rect, _ppp: f32) {}

        fn status(&self) -> PlayerStatusView {
            PlayerStatusView {
                state: self.state.clone(),
                ..PlayerStatusView::default()
            }
        }

        fn seek(&self, _position: f64) {}

        fn play(&self) {}

        fn pause(&self) {}
    }

    #[derive(Debug, Default)]
    struct FakeBrowserOps {
        copy_result: bool,
    }

    impl BrowserOps for FakeBrowserOps {
        fn download(&self, _url: &str, _filename: &str) {}

        fn copy_text(&self, _text: &str) -> bool {
            self.copy_result
        }

        fn set_dirty_guard(&self, _enabled: bool) {}

        fn open_file_input(&self, _accept: &str, _callback_id: u64) {}

        fn poll_file_input(&self, _callback_id: u64) -> Option<Result<FileInputData, String>> {
            None
        }
    }

    /// Install once asserts: first Ok, accessor points to first, second install is
    /// rejected with the passed-in `Arc`, and the originally installed `Arc` stays.
    /// Returns the still-installed accessor so callers can exercise behaviour
    /// through the real global installer/accessor path.
    fn assert_install_once<T: ?Sized>(
        install: fn(Arc<T>) -> Result<(), Arc<T>>,
        accessor: fn() -> Option<Arc<T>>,
        first: Arc<T>,
        second: Arc<T>,
    ) -> Arc<T> {
        assert!(
            accessor().is_none(),
            "port must start uninstalled in this test process"
        );
        assert!(install(first.clone()).is_ok(), "first install must succeed");
        let installed = accessor().expect("port must be installed");
        assert!(
            Arc::ptr_eq(&installed, &first),
            "accessor must return the installed Arc"
        );
        let rejected = install(second.clone()).expect_err("duplicate install must be rejected");
        assert!(
            Arc::ptr_eq(&rejected, &second),
            "duplicate install Err must carry the rejected Arc"
        );
        let still = accessor().expect("port must stay installed");
        assert!(
            Arc::ptr_eq(&still, &first),
            "duplicate install must keep the original Arc installed"
        );
        still
    }

    #[test]
    fn ports_install_once_and_reject_duplicate() {
        let installed = assert_install_once(
            install_file_source,
            file_source,
            Arc::new(FakeFileSource { remote: true }),
            Arc::new(FakeFileSource { remote: false }),
        );
        assert!(
            installed.is_remote(),
            "first FileSource behaviour stays active"
        );
        assert_eq!(installed.request_list(Path::new("/")), 1);
        assert!(installed.poll_list(1).is_none());
        assert!(!installed.save_supported());
        assert!(installed.roots().is_empty());

        let installed = assert_install_once(
            install_preset_backend,
            preset_backend,
            Arc::new(FakePresetBackend::default()),
            Arc::new(FakePresetBackend::default()),
        );
        installed.request_list(PresetSource::User);
        assert_eq!(
            installed.take_events(),
            vec![PresetBackendEvent::Listed {
                source: PresetSource::User,
                entries: Vec::new(),
            }]
        );

        let installed = assert_install_once(
            install_settings_backend,
            settings_backend,
            Arc::new(FakeSettingsBackend {
                revision: Some("rev-1".to_owned()),
            }),
            Arc::new(FakeSettingsBackend {
                revision: Some("rev-2".to_owned()),
            }),
        );
        assert_eq!(installed.revision().as_deref(), Some("rev-1"));

        let ffmpeg_state = FfmpegStateData {
            resolved: FeatureProgramsTable::all_same("ffmpeg", "ffprobe"),
            custom_dirs: vec!["/opt/ffmpeg".to_owned()],
            feature_assignments: BTreeMap::new(),
        };
        let installed = assert_install_once(
            install_ffmpeg_backend,
            ffmpeg_backend,
            Arc::new(FakeFfmpegBackend {
                state: Some(ffmpeg_state.clone()),
            }),
            Arc::new(FakeFfmpegBackend { state: None }),
        );
        assert_eq!(installed.state(), Some(ffmpeg_state));

        let installed = assert_install_once(
            install_probe_backend,
            probe_backend,
            Arc::new(FakeProbeBackend {
                probe_id: 11,
                clip_id: 12,
            }),
            Arc::new(FakeProbeBackend {
                probe_id: 21,
                clip_id: 22,
            }),
        );
        assert_eq!(installed.probe("/media/a.mp4".to_owned()), 11);
        assert_eq!(
            installed.clip_preview("/media/a.mp4".to_owned(), "10".to_owned()),
            12
        );

        let first_flag = Arc::new(AtomicBool::new(false));
        let second_flag = Arc::new(AtomicBool::new(false));
        let installed = assert_install_once(
            install_monitor_backend,
            monitor_backend,
            Arc::new(FakeMonitorBackend {
                activated: Arc::clone(&first_flag),
            }),
            Arc::new(FakeMonitorBackend {
                activated: Arc::clone(&second_flag),
            }),
        );
        installed.set_active(true);
        assert!(first_flag.load(Ordering::SeqCst));
        assert!(!second_flag.load(Ordering::SeqCst));
        assert!(installed.latest_sample().is_none());

        let installed = assert_install_once(
            install_benchmark_backend,
            benchmark_backend,
            Arc::new(FakeBenchmarkBackend { run_id: "run-1" }),
            Arc::new(FakeBenchmarkBackend { run_id: "run-2" }),
        );
        assert_eq!(
            installed.start(PresetV6::default(), 2),
            Ok("run-1".to_owned())
        );

        let installed = assert_install_once(
            install_html_player,
            html_player,
            Arc::new(FakeHtmlPlayer {
                state: PlayerState::Ready,
            }),
            Arc::new(FakeHtmlPlayer {
                state: PlayerState::Closed,
            }),
        );
        assert_eq!(installed.status().state, PlayerState::Ready);

        let installed = assert_install_once(
            install_browser_ops,
            browser_ops,
            Arc::new(FakeBrowserOps { copy_result: true }),
            Arc::new(FakeBrowserOps { copy_result: false }),
        );
        assert!(installed.copy_text("复制文本"));
        assert!(installed.poll_file_input(1).is_none());
    }

    #[test]
    fn preset_backend_events_are_ordered() {
        let backend = FakePresetBackend::default();
        backend.request_list(PresetSource::User);
        backend.request_load(PresetSource::User, "a");
        backend.overwrite("a", &PresetV6::default(), false);
        backend.copy(PresetSource::User, "a");
        backend.delete("a");
        backend.rename("a", "b");
        backend.reorder(PresetSource::User, &["b".to_owned()]);
        assert_eq!(
            backend.take_events(),
            vec![
                PresetBackendEvent::Listed {
                    source: PresetSource::User,
                    entries: Vec::<PresetListEntry>::new(),
                },
                PresetBackendEvent::Loaded {
                    source: PresetSource::User,
                    name: "a".to_owned(),
                    preset: Box::new(PresetV6::default()),
                },
                PresetBackendEvent::Saved {
                    name: "a".to_owned(),
                },
                PresetBackendEvent::Copied {
                    source: PresetSource::User,
                    name: "a-2".to_owned(),
                },
                PresetBackendEvent::Deleted {
                    name: "a".to_owned(),
                },
                PresetBackendEvent::Renamed {
                    old_name: "a".to_owned(),
                    new_name: "b".to_owned(),
                },
                PresetBackendEvent::OrderSaved {
                    source: PresetSource::User,
                },
            ],
            "events must be returned in FIFO production order"
        );
        assert!(
            backend.take_events().is_empty(),
            "take_events must drain the FIFO"
        );
    }

    #[test]
    fn settings_event_conflict_carries_revision() {
        let event = SettingsEvent::Conflict {
            current_revision: "rev-2".to_owned(),
        };
        match &event {
            SettingsEvent::Conflict { current_revision } => {
                assert_eq!(current_revision, "rev-2");
            }
            other => panic!("unexpected settings event: {other:?}"),
        }
        assert_eq!(
            event,
            SettingsEvent::Conflict {
                current_revision: "rev-2".to_owned()
            }
        );
    }

    #[test]
    fn port_data_defaults_are_stable() {
        let view = PlayerStatusView::default();
        assert_eq!(view.state, PlayerState::Closed);
        assert_eq!(view.duration, None);
        assert_eq!(view.position, None);

        let progress = BenchmarkProgress::default();
        assert_eq!(progress.seconds, 0.0);
        assert!(!progress.first_frame_seen);

        assert_eq!(
            UiSettings::default(),
            UiSettings {
                theme: ThemeMode::Dark,
                scale: 1.0,
                font: String::new(),
                animations: true,
            }
        );
    }

    #[test]
    fn local_ui_settings_json_roundtrip() {
        let settings = UiSettings {
            theme: ThemeMode::Light,
            scale: 1.25,
            font: "Noto Sans CJK SC".to_owned(),
            animations: false,
        };
        let text = settings.to_json();
        assert_eq!(UiSettings::from_json(&text), Some(settings));
        assert!(
            !text.contains("titlebar_status")
                && !text.contains("window_chrome")
                && !text.contains("linux_backend")
                && !text.contains("language"),
            "local UI preferences must not carry desktop/window fields: {text}"
        );
        assert_eq!(UiSettings::from_json("{}"), Some(UiSettings::default()));
        assert_eq!(UiSettings::from_json("not json"), None);
        assert_eq!(UiSettings::from_json("[]"), None);
    }
}
