//! E2E anchor recording is compiled only with `--features e2e`.
//!
//! With the default feature set this integration test binary exposes zero tests
//! and `ffmpegfreeui_rs_ui::e2e` does not exist (cfg-gated in `lib.rs`).

#![cfg(feature = "e2e")]

mod remote_e2e {
    use egui::Rect;
    use ffmpegfreeui_rs_ui::e2e::{clear, controls, record_control};

    fn rect(x: f32, y: f32, width: f32, height: f32) -> Rect {
        Rect::from_min_size(egui::pos2(x, y), egui::vec2(width, height))
    }

    #[test]
    fn e2e_controls_record_and_clear_only_with_feature() {
        clear();
        assert!(controls().is_empty());
        record_control("login.submit", rect(10.0, 20.0, 100.0, 30.0));
        record_control("nav.queue", rect(0.0, 0.0, 80.0, 24.0));
        record_control("login.submit", rect(12.0, 22.0, 100.0, 30.0));
        assert_eq!(
            controls(),
            vec![
                ("login.submit".to_owned(), [12.0, 22.0, 112.0, 52.0]),
                ("nav.queue".to_owned(), [0.0, 0.0, 80.0, 24.0]),
            ],
            "controls are [min.x, min.y, max.x, max.y] in egui points; latest rect per name"
        );
        clear();
        assert!(controls().is_empty());
    }
}
