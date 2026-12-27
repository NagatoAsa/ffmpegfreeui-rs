//! port contract tests with no port installed (fresh process).

mod remote_ports {
    use ffmpegfreeui_rs_ui::remote::benchmark::benchmark_backend;
    use ffmpegfreeui_rs_ui::remote::browser::browser_ops;
    use ffmpegfreeui_rs_ui::remote::ffmpeg::ffmpeg_backend;
    use ffmpegfreeui_rs_ui::remote::files::file_source;
    use ffmpegfreeui_rs_ui::remote::monitor::monitor_backend;
    use ffmpegfreeui_rs_ui::remote::player::html_player;
    use ffmpegfreeui_rs_ui::remote::presets::preset_backend;
    use ffmpegfreeui_rs_ui::remote::probe::probe_backend;
    use ffmpegfreeui_rs_ui::remote::settings::settings_backend;

    #[test]
    fn uninstalled_ports_return_none_and_do_not_enable_remote_paths() {
        assert!(file_source().is_none(), "file_source must default to None");
        assert!(preset_backend().is_none());
        assert!(settings_backend().is_none());
        assert!(ffmpeg_backend().is_none());
        assert!(probe_backend().is_none());
        assert!(monitor_backend().is_none());
        assert!(benchmark_backend().is_none());
        assert!(html_player().is_none());
        assert!(browser_ops().is_none());
        assert!(
            !file_source().is_some_and(|source| source.is_remote()),
            "without a FileSource the file picker must stay on the local path"
        );
    }

    #[test]
    fn monitor_backend_defaults_none() {
        assert!(
            monitor_backend().is_none(),
            "monitor port defaults to None (native app thread writes samples instead)"
        );
    }
}
