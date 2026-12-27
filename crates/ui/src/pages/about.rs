//! 关于页：产品信息、版本、许可、第三方依赖、运行环境与快捷键。
//! 不展示全局 ffmpeg 就绪状态/单一版本；FFmpeg 版本与功能分配指向「设置 → FFmpeg 版本管理」。

use std::sync::mpsc::Sender;

use eframe::egui;

use crate::events::UiCommand;
use crate::state::AppState;
use crate::widgets;

/// 「版本与运行环境」字段行；Web 端无本机数据目录（桌面专属项静默隐藏，不显示占位路径）。
fn environment_rows(state: &AppState, include_data_dir: bool) -> Vec<(&'static str, String)> {
    let mut rows = vec![
        ("产品", ffmpegfreeui_rs_core::PRODUCT_NAME.to_owned()),
        ("版本", ffmpegfreeui_rs_core::VERSION.to_owned()),
        (
            "构建",
            if cfg!(debug_assertions) {
                "debug（开发构建）"
            } else {
                "release"
            }
            .to_owned(),
        ),
        ("开发者", "NagatoAsa".to_owned()),
        (
            "项目主页",
            "https://github.com/NagatoAsa/ffmpegfreeui-rs".to_owned(),
        ),
        (
            "FFmpeg 版本管理",
            "请在「设置 → FFmpeg 版本管理」中按功能配置".to_owned(),
        ),
    ];
    if include_data_dir {
        rows.push(("数据目录", state.data.root.display().to_string()));
    }
    rows
}

/// 关于页：跨平台重实现项目的版本、许可、依赖与快捷键说明。
pub fn render(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    widgets::page_scroll(ui, "about-page", |ui| {
        widgets::page_header(
            ui,
            "关于",
            "ffmpegfreeui-rs 是 FFmpegFreeUI（3FUI）的跨平台重实现：用 Rust + egui 重写，非官方、非原作者项目。",
        );

        let _overview_card = widgets::card(ui, |ui| {
            ui.horizontal(|ui| {
                let (icon_rect, _) =
                    ui.allocate_exact_size(egui::vec2(72.0, 72.0), egui::Sense::hover());
                widgets::paint_app_icon(ui.painter(), icon_rect);
                ui.add_space(16.0);
                ui.vertical(|ui| {
                    ui.label(
                        egui::RichText::new(ffmpegfreeui_rs_core::PRODUCT_NAME)
                            .size(28.0)
                            .strong()
                            .color(theme.text_strong),
                    );
                    ui.label(
                        egui::RichText::new(crate::PRODUCT_SUBTITLE)
                            .size(theme.font_body)
                            .color(theme.text_secondary),
                    );
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        widgets::chip(
                            ui,
                            &format!("版本 {}", ffmpegfreeui_rs_core::VERSION),
                            theme.accent,
                        );
                        widgets::chip(ui, "MIT 许可", theme.success);
                        widgets::chip(ui, "Rust + egui / eframe", theme.text_secondary);
                    });
                });
            });
            ui.add_space(8.0);
            widgets::wrapped_label(
                ui,
                "ffmpegfreeui-rs 通过调用外部 ffmpeg / ffprobe / ffplay 完成转码、探测与预览；界面使用 egui / eframe 渲染，\
                 支持 Linux、Windows 与 macOS 桌面运行。原项目 FFmpegFreeUI 仅面向 Windows + .NET WinForms，本项目参考其公开源码与\
                 界面/交互行为，用 Rust + egui 独立重写：不直接使用原项目代码，也不使用其 UI 架构（LakeUI）。\
                 本项目不捆绑 FFmpeg，也不包含原项目的界面框架或资源。",
                theme.text,
                theme.font_body,
            );
        });
        #[cfg(feature = "e2e")]
        crate::e2e::record_control("about.overview", _overview_card.response.rect);
        ui.add_space(10.0);

        let _environment_card = widgets::card(ui, |ui| {
            widgets::section_title(ui, "版本与运行环境");
            for (label, value) in environment_rows(state, cfg!(not(target_arch = "wasm32"))) {
                widgets::labeled_row(ui, widgets::RowLabel::new(label), |ui| {
                    widgets::wrapped_label(ui, value.clone(), theme.text, theme.font_small);
                });
            }
        });
        #[cfg(feature = "e2e")]
        crate::e2e::record_control("about.environment", _environment_card.response.rect);
        ui.add_space(10.0);

        let _license_card = widgets::card(ui, |ui| {
            widgets::section_title(ui, "许可");
            for (title, body) in [
                (
                    "本程序许可",
                    "ffmpegfreeui-rs 以 MIT 许可发布。Copyright (c) 2026 NagatoAsa。\
                     完整许可文本见仓库根目录 LICENSE。",
                ),
                (
                    "捆绑字体",
                    "HarmonyOS Sans SC Regular 用于简体中文渲染，按其原始字体许可分发；\
                     字体文件位于 assets/fonts/。",
                ),
                (
                    "参考项目",
                    "FFmpegFreeUI（3FUI，MIT License，Copyright (c) 1059 Studio）：本项目参考其公开源码与界面/\
                     交互行为独立重写，未直接使用其代码；使用 Rust + egui 实现，不使用其 UI 架构（LakeUI，GPL-3.0）。",
                ),
                (
                    "外部 FFmpeg 程序",
                    "ffmpeg / ffprobe / ffplay 由用户自行提供，本程序仅通过命令行调用，\
                     不捆绑、不修改；其许可与分发条件以用户安装的构建为准（LGPL/GPL）。",
                ),
            ] {
                widgets::section_title(ui, title);
                widgets::wrapped_label(ui, body, theme.text_secondary, theme.font_small);
                ui.add_space(6.0);
            }
        });
        #[cfg(feature = "e2e")]
        crate::e2e::record_control("about.license", _license_card.response.rect);
        ui.add_space(10.0);

        let _dependencies_card = widgets::card(ui, |ui| {
            widgets::section_title(ui, "第三方依赖");
            for line in [
                "GUI：egui / eframe / egui_extras 0.37，wgpu 渲染后端（MIT / Apache-2.0）。",
                "Rust crates：serde / serde_json、regex、thiserror、sha2、image、libc、crossbeam-channel。",
                "字体：HarmonyOS Sans SC Regular（华为，随应用捆绑）。",
                "运行环境：Linux / Windows / macOS（跨平台）；当前主要在 Linux（X11/Wayland）实机验证，Windows 为一等支持目标，macOS 为实验性支持。",
            ] {
                widgets::wrapped_label(
                    ui,
                    format!("• {line}"),
                    theme.text_secondary,
                    theme.font_small,
                );
                ui.add_space(2.0);
            }
        });
        #[cfg(feature = "e2e")]
        crate::e2e::record_control("about.dependencies", _dependencies_card.response.rect);
        ui.add_space(10.0);

        let _shortcuts_card = widgets::card(ui, |ui| {
            widgets::section_title(ui, "快捷键");
            // Web 端去掉桌面退出/退出确认语义；原生文案不变。
            let shortcuts = crate::shell::nav::about_shortcuts(cfg!(target_arch = "wasm32"));
            for (key, action) in shortcuts {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(*key)
                            .size(theme.font_small)
                            .monospace()
                            .color(theme.accent),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(*action)
                            .size(theme.font_small)
                            .color(theme.text_secondary),
                    );
                });
            }
            ui.add_space(4.0);
            widgets::wrapped_label(
                ui,
                "提示：快捷键可能随页面实现进度调整，以各页面提示为准。",
                theme.text_weak,
                theme.font_small,
            );
        });
        #[cfg(feature = "e2e")]
        crate::e2e::record_control("about.shortcuts", _shortcuts_card.response.rect);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};

    fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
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
        let mut texts = Vec::new();
        for shape in &output.shapes {
            walk(&shape.shape, &mut texts);
        }
        texts
    }

    #[test]
    fn web_about_environment_rows_hide_local_data_directory() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-about-rows-test-{}",
            std::process::id()
        ));
        let state = AppState::new(DataPaths::from_root(root), Settings::default());
        let native = environment_rows(&state, true);
        assert!(
            native.iter().any(|(label, _)| *label == "数据目录"),
            "native about page keeps the local data directory row"
        );
        let web = environment_rows(&state, false);
        assert!(
            !web.iter().any(|(label, _)| *label == "数据目录"),
            "web about page silently hides the desktop-local data directory: {web:?}"
        );
        for label in [
            "产品",
            "版本",
            "构建",
            "开发者",
            "项目主页",
            "FFmpeg 版本管理",
        ] {
            assert!(
                web.iter().any(|(name, _)| *name == label),
                "web about page keeps the native field {label}: {web:?}"
            );
        }
    }

    #[test]
    fn about_page_states_cross_platform_reimplementation_and_licenses() {
        let root =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-about-test-{}", std::process::id()));
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        // 即使全局能力探测有结果，关于页也不得再展示全局 ffmpeg 已就绪/单一版本/路径。
        state.capabilities = Some(ffmpegfreeui_rs_platform::ffmpeg::FfmpegCapabilities {
            version: ffmpegfreeui_rs_platform::ffmpeg::FfmpegVersion::new(9, 9, 9),
            raw_version: "ffmpeg version 9.9.9".to_owned(),
            encoders: Default::default(),
            filters: Default::default(),
            hwaccels: Default::default(),
            formats: Default::default(),
            probed_at: 1,
            executable: std::path::PathBuf::from("/global/ffmpeg"),
        });
        state.ffmpeg_paths = Some(ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths {
            ffmpeg: std::path::PathBuf::from("/global/ffmpeg"),
            ffprobe: std::path::PathBuf::from("/global/ffprobe"),
            ffplay: None,
        });
        state.capabilities_error = Some("全局探测错误".to_owned());
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = std::sync::mpsc::channel::<UiCommand>();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400.0, 2000.0),
                )),
                ..egui::RawInput::default()
            };
            let output = ctx.run_ui(input, |ui| {
                render(&mut state, ui, &cmd_tx);
            });
            texts = collect_texts(&output);
            output.drop_without_applying_deltas();
        }
        for needle in [
            "关于",
            "ffmpegfreeui-rs",
            "FFmpeg 图形界面（Rust + egui）",
            "FFmpegFreeUI",
            "跨平台重实现",
            "非官方",
            "MIT 许可",
            "egui / eframe",
            "HarmonyOS Sans",
            "ffmpeg / ffprobe / ffplay",
            "快捷键",
            "数据目录",
            "FFmpeg 版本管理",
        ] {
            assert!(
                texts.iter().any(|text| text.contains(needle)),
                "关于页应渲染「{needle}」，实际：{texts:#?}"
            );
        }
        for forbidden in [
            "ffmpeg 状态",
            "已就绪",
            "未就绪",
            "正在探测",
            "9.9.9",
            "/global/ffmpeg",
            "全局探测错误",
        ] {
            assert!(
                !texts.iter().any(|text| text.contains(forbidden)),
                "关于页不应出现全局 ffmpeg 状态/单一版本/路径「{forbidden}」：{texts:#?}"
            );
        }
        // 不得展示全仓未实现的快捷键（旧「F5 重新探测 ffmpeg 能力」已删除）。
        assert!(
            !texts.iter().any(|text| text.contains("F5")),
            "关于页不应列出未实现的 F5 快捷键：{texts:#?}"
        );
        // 不得冒充官方/原作者，也不得出现授权名单、支持者等无关内容。
        for legacy in [
            "官方项目",
            "原作者维护",
            "支持者",
            "湖边的稻草",
            "SP 支持者包",
        ] {
            assert!(
                !texts.iter().any(|text| text.contains(legacy)),
                "关于页不应出现冒充/无关文案「{legacy}」：{texts:#?}"
            );
        }
    }
}
