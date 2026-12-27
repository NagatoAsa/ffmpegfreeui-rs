//! Web 播放器纯模型测试（原生可单测）。
//!
//! 覆盖 `/api/v1/media?path=` 的 URL 编码、`<video>`/`<audio>` 元素选择、关闭后元素与
//! 状态清理、`ended`/错误（HTTP/媒体错误码）映射、`set_rect` 的 `pixels_per_point`
//! 换算，以及事件代次（迟到错误丢弃）。

use std::path::Path;

use ffmpegfreeui_rs_ui::remote::player::{PlayerState, PlayerStatusView};
use ffmpegfreeui_rs_ui_web::core::player::{
    ErrorSource, MediaElementKind, PlayerEvent, PlayerModel, element_kind, element_style,
    error_message, map_http_error, map_media_error, media_url, percent_encode, place_rect,
    scale_rect,
};

fn open_video(path: &str) -> PlayerModel {
    let mut model = PlayerModel::new();
    model.open(Path::new(path));
    model
}

#[test]
fn open_sets_media_url_with_encoded_path() {
    let path = Path::new("/media/in/测试 片段 #1&?.webm");
    let expected = "/api/v1/media?path=%2Fmedia%2Fin%2F%E6%B5%8B%E8%AF%95%20%E7%89%87%E6%AE%B5%20%231%26%3F.webm";
    assert_eq!(
        media_url(path),
        expected,
        "媒体 URL 应同源且逐字节百分号编码"
    );
    // 额外字符：`+`/`%` 不得被当作空格/转义；`-_.~` 保持原样。
    assert_eq!(percent_encode("a+b%c-d_e.f~g"), "a%2Bb%25c-d_e.f~g");

    let model = open_video(path.to_string_lossy().as_ref());
    assert_eq!(model.media_url(), Some(expected));
    assert_eq!(model.path(), Some(path));
    assert_eq!(model.kind(), Some(MediaElementKind::Video));
    assert!(model.element_active(), "打开后元素应处于挂载状态");
    assert_eq!(
        model.status(),
        PlayerStatusView {
            state: PlayerState::Loading,
            duration: None,
            position: None,
        },
        "打开后为加载中，不自动播放"
    );
    // 不含 `autoplay`/播放调用：模型没有 Playing 状态，只有事件才能进入 Playing。
    assert!(!matches!(model.state(), PlayerState::Playing));
}

#[test]
fn audio_uses_audio_element_video_uses_video() {
    for (path, expected) in [
        ("/media/in/song.mp3", MediaElementKind::Audio),
        ("/media/in/voice.M4A", MediaElementKind::Audio),
        ("/media/in/clip.flac", MediaElementKind::Audio),
        ("/media/in/track.ogg", MediaElementKind::Audio),
        ("/media/in/track.opus", MediaElementKind::Audio),
        ("/media/in/audio-only.mka", MediaElementKind::Audio),
        ("/media/in/clip.webm", MediaElementKind::Video),
        ("/media/in/clip.mp4", MediaElementKind::Video),
        ("/media/in/CLIP.MKV", MediaElementKind::Video),
        ("/media/in/no-extension", MediaElementKind::Video),
    ] {
        let kind = element_kind(Path::new(path));
        assert_eq!(kind, expected, "{path} 的元素类型");
        let model = open_video(path);
        assert_eq!(model.kind(), Some(expected), "模型记录的元素类型：{path}");
        assert_eq!(
            kind.tag(),
            if expected == MediaElementKind::Audio {
                "audio"
            } else {
                "video"
            }
        );
    }
    assert_eq!(MediaElementKind::Video.tag(), "video");
    assert_eq!(MediaElementKind::Audio.tag(), "audio");
}

#[test]
fn close_removes_element_and_state() {
    let mut model = open_video("/media/in/clip.webm");
    model.apply_event(PlayerEvent::LoadedMetadata {
        duration: Some(5.0),
    });
    model.apply_event(PlayerEvent::Play);
    model.apply_event(PlayerEvent::TimeUpdate { position: 2.0 });
    assert_eq!(model.state(), PlayerState::Playing);
    let generation = model.generation();

    model.close();
    assert_eq!(
        model.status(),
        PlayerStatusView::default(),
        "关闭后状态归零"
    );
    assert_eq!(model.state(), PlayerState::Closed);
    assert_eq!(model.media_url(), None, "关闭后清掉媒体 URL");
    assert_eq!(model.kind(), None, "关闭后清掉元素类型");
    assert_eq!(model.path(), None, "关闭后清掉路径");
    assert!(!model.element_active(), "关闭后不再挂载元素");
    assert!(
        model.generation() > generation,
        "关闭递增代次以丢弃迟到事件"
    );

    // 关闭后的迟到事件不得重新激活状态（元素已移除）。
    for event in [
        PlayerEvent::LoadedMetadata {
            duration: Some(5.0),
        },
        PlayerEvent::Play,
        PlayerEvent::TimeUpdate { position: 3.0 },
        PlayerEvent::Ended,
        PlayerEvent::Error { code: Some(4) },
    ] {
        model.apply_event(event);
    }
    assert_eq!(model.status(), PlayerStatusView::default());
    assert!(!model.element_active());

    // 错误态也会被关闭完全清除。
    let mut errored = open_video("/media/in/bad.webm");
    errored.apply_event(PlayerEvent::Error { code: Some(4) });
    assert!(matches!(errored.state(), PlayerState::Error(_)));
    errored.close();
    assert_eq!(errored.status(), PlayerStatusView::default());
    assert!(!errored.element_active());
}

#[test]
fn error_and_ended_states_map() {
    // 正常播放生命周期：Ready → Playing → Paused → Ended。
    let mut model = open_video("/media/in/clip.webm");
    model.apply_event(PlayerEvent::LoadedMetadata {
        duration: Some(5.0),
    });
    assert_eq!(model.state(), PlayerState::Ready);
    assert_eq!(model.status().duration, Some(5.0));
    model.apply_event(PlayerEvent::Play);
    assert_eq!(model.state(), PlayerState::Playing);
    model.apply_event(PlayerEvent::TimeUpdate { position: 2.5 });
    assert_eq!(model.status().position, Some(2.5));
    model.apply_event(PlayerEvent::Pause);
    assert_eq!(model.state(), PlayerState::Paused);
    model.apply_event(PlayerEvent::Ended);
    assert_eq!(model.state(), PlayerState::Ended);
    assert_eq!(model.status().position, Some(5.0), "结束后位置停在总时长");
    assert!(model.element_active(), "ended 保留元素以显示最后一帧");
    // 结束后再次播放（浏览器原生控件重播）可回到 Playing。
    model.apply_event(PlayerEvent::Play);
    assert_eq!(model.state(), PlayerState::Playing);

    // 未知时长（直播/损坏容器）按 None 处理，不伪造 0 秒。
    let mut stream = open_video("/media/in/live.webm");
    stream.apply_event(PlayerEvent::LoadedMetadata { duration: None });
    assert_eq!(stream.status().duration, None);
    stream.apply_event(PlayerEvent::DurationChanged {
        duration: Some(f64::NAN),
    });
    assert_eq!(stream.status().duration, None);

    // 媒体错误码 → 中文错误；错误后元素移除且迟到事件被忽略。
    for (code, expected) in [
        (Some(1), "媒体加载已中止"),
        (Some(2), "网络错误：无法加载媒体"),
        (Some(3), "媒体解码失败"),
        (Some(4), "不支持的媒体格式"),
        (None, "媒体播放失败"),
        (Some(99), "媒体播放失败"),
    ] {
        assert_eq!(map_media_error(code), expected, "媒体错误码 {code:?}");
        assert_eq!(error_message(ErrorSource::Media(code)), expected);
        let mut model = open_video("/media/in/bad.webm");
        model.apply_event(PlayerEvent::Error { code });
        assert_eq!(model.state(), PlayerState::Error(expected.to_owned()));
        assert!(!model.element_active(), "错误后隐藏/移除元素：{code:?}");
        model.apply_event(PlayerEvent::Ended);
        model.apply_event(PlayerEvent::Play);
        assert_eq!(
            model.state(),
            PlayerState::Error(expected.to_owned()),
            "错误后的迟到事件不得覆盖错误"
        );
    }

    // HTTP 预检映射：404/根外、400、403、5xx、网络。
    assert_eq!(map_http_error(404), "文件不存在或不在媒体根内");
    assert_eq!(map_http_error(400), "媒体路径无效");
    assert_eq!(map_http_error(403), "没有权限访问该媒体文件");
    assert_eq!(map_http_error(416), "媒体范围请求无效");
    assert_eq!(map_http_error(503), "服务器读取媒体文件失败");
    assert_eq!(map_http_error(418), "媒体加载失败（HTTP 418）");
    assert_eq!(
        error_message(ErrorSource::Http(404)),
        "文件不存在或不在媒体根内"
    );
    assert_eq!(
        error_message(ErrorSource::Network),
        "网络错误：无法加载媒体"
    );
}

#[test]
fn rect_scaling_uses_pixels_per_point() {
    // (20, 60) - (820, 660) at 2x → CSS 像素 (40, 120) 800×1200。
    let rect = scale_rect(20.0, 60.0, 820.0, 660.0, 2.0);
    assert!((rect.left - 40.0).abs() < 1e-6);
    assert!((rect.top - 120.0).abs() < 1e-6);
    assert!((rect.width - 1600.0).abs() < 1e-6);
    assert!((rect.height - 1200.0).abs() < 1e-6);

    // 1.25x 缩放与小数坐标。
    let fractional = scale_rect(10.5, 20.5, 110.5, 220.5, 1.25);
    assert!((fractional.left - 13.125).abs() < 1e-4);
    assert!((fractional.top - 25.625).abs() < 1e-4);
    assert!((fractional.width - 125.0).abs() < 1e-4);
    assert!((fractional.height - 250.0).abs() < 1e-4);

    // 非法 ppp 回退 1x；反向矩形宽度/高度夹到 0。
    let fallback = scale_rect(1.0, 2.0, 11.0, 22.0, 0.0);
    assert!((fallback.left - 1.0).abs() < 1e-6);
    assert!((fallback.width - 10.0).abs() < 1e-6);
    let inverted = scale_rect(100.0, 100.0, 50.0, 40.0, 1.0);
    assert_eq!(inverted.width, 0.0);
    assert_eq!(inverted.height, 0.0);

    // 画布物理像素 → CSS 像素（HiDPI 回退）与画布原点偏移。
    let css = place_rect(rect, 0.5, 0.5, 0.0, 0.0);
    assert!((css.left - 20.0).abs() < 1e-6);
    assert!((css.top - 60.0).abs() < 1e-6);
    assert!((css.width - 800.0).abs() < 1e-6);
    assert!((css.height - 600.0).abs() < 1e-6);
    let offset = place_rect(rect, 1.0, 1.0, 8.0, 12.0);
    assert!((offset.left - 48.0).abs() < 1e-6);
    assert!((offset.top - 132.0).abs() < 1e-6);

    // CSS 覆盖层：fixed 定位于画布之上，错误时 display:none。
    let style = element_style(&rect, true);
    assert!(style.contains("position:fixed;"));
    assert!(style.contains("left:40.00px;"));
    assert!(style.contains("top:120.00px;"));
    assert!(style.contains("width:1600.00px;"));
    assert!(style.contains("height:1200.00px;"));
    assert!(style.contains("z-index:1;"));
    assert!(style.contains("display:block;"));
    let hidden = element_style(&rect, false);
    assert!(hidden.contains("display:none;"));
}

#[test]
fn late_media_error_is_dropped_after_close_or_reopen() {
    let mut model = open_video("/media/in/clip.webm");
    let first = model.generation();
    // 同一路径重开后旧代次的 HEAD 预检结果必须丢弃。
    model.open(Path::new("/media/in/clip.webm"));
    let second = model.generation();
    assert_ne!(first, second);
    assert!(!model.fail_if_current(first, "旧错误".to_owned()));
    assert_eq!(model.state(), PlayerState::Loading);
    assert!(model.element_active());
    assert!(model.fail_if_current(second, "文件不存在或不在媒体根内".to_owned()));
    assert_eq!(
        model.state(),
        PlayerState::Error("文件不存在或不在媒体根内".to_owned())
    );
    assert!(!model.element_active());
    assert!(!model.fail_if_current(second, "重复错误".to_owned()));
}
