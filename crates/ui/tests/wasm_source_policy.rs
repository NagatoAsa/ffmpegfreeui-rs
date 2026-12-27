//! 浏览器端系统文件选择器不可用的行为契约。
//!
//! 浏览器构建下 `PickerPolicyEnv::from_process()` 返回 `browser=true`；这里用同一策略输入
//! 在原生测试目标上验证真实行为（不是源码字符串断言）：后端恒 Internal、系统选择器不可用、
//! 错误文案明确。完整错误路径（`NativePicker::open_with_env` / `pick_paths_with_env`）在
//! `crates/ui/src/native_picker.rs` 的单测 `native_picker_unavailable_on_wasm` 中覆盖；
//! wasm 编译路径残留由 `scripts/check-webui-constraints.py --wasm-source` 审计。

use ffmpegfreeui_rs_ui::native_picker::{
    PickerBackend, PickerPolicyEnv, picker_unavailable_error, resolve_picker_backend,
    system_picker_available_for,
};

#[test]
fn native_picker_unavailable_on_wasm() {
    let browser = PickerPolicyEnv::browser();
    assert!(browser.browser);
    assert_eq!(resolve_picker_backend(&browser), PickerBackend::Internal);
    assert!(!system_picker_available_for(&browser));
    assert_eq!(
        picker_unavailable_error(&browser).as_deref(),
        Some("无法打开系统文件选择器")
    );
    // 浏览器策略优先于显式 `native` 覆盖：不能通过环境/参数绕过不可用。
    let forced = PickerPolicyEnv {
        picker_mode: Some("native".to_owned()),
        is_unix: true,
        has_display: true,
        in_container: true,
        ..browser.clone()
    };
    assert_eq!(resolve_picker_backend(&forced), PickerBackend::Internal);
    assert!(!system_picker_available_for(&forced));
    // 非浏览器环境仍按原策略工作（避免为了测试把原生禁掉）。
    let mut desktop = PickerPolicyEnv {
        is_unix: true,
        has_display: true,
        ..PickerPolicyEnv::default()
    };
    assert_eq!(resolve_picker_backend(&desktop), PickerBackend::System);
    assert!(!system_picker_available_for(&desktop));
    desktop.has_dbus_session = true;
    assert!(system_picker_available_for(&desktop));
}
