//! 共享通知/错误文本与提示常量。
//!
//! 同一用户可见文案只在此处保留一份字面量；页面与 `ui-web` 通过常量/构造函数
//! 复用，避免重复字符串漂移。文案逐字保持迁移前内容。

/// 工具命令未提交（工具运行器不可用）的页面状态。
pub const TOOL_RUNNER_UNAVAILABLE: &str = "工具运行器不可用：命令未提交";

/// 可视化流选择器的操作提示（比特率/混流页共用）。
pub const VISUAL_SELECTOR_HINT: &str = "操作同理，双击使用可视化选择器";

/// 帧率滤镜弹窗的目标帧率提示（fruc/interp 共用）。
pub const FRAME_RATE_HINT: &str = "然后就不要在其他地方设置帧率了";

/// 候选列表输入框悬停提示（widgets 下拉与预设字段共用）。
pub const CANDIDATE_LIST_HOVER_HINT: &str =
    "从候选列表选择（第一项为空，可清空后自行输入）；也可直接在左侧输入";

/// 保存编码队列自恢复设置失败（`ui-web` 队列桥/壳共用）。
pub const SAVE_QUEUE_RECOVERY_FAILED: &str = "保存编码队列自恢复设置失败";

/// 复制成功提示（预设面板两处复制按钮共用）。
#[must_use]
pub fn copied_to_clipboard(label: &str) -> String {
    format!("已复制{label}到剪贴板")
}

/// 探测媒体信息响应解析失败（`ui-web` core probe/tools 共用）。
#[must_use]
pub fn probe_parse_failure(error: &str) -> String {
    format!("探测媒体信息响应解析失败：{error}")
}

/// 网络错误（`ui-web` api/probe 共用）。
#[must_use]
pub fn network_error(path: &str, detail: &str) -> String {
    format!("网络错误（{path}）：{detail}")
}

/// 设置值无效（`ui-web` core settings/ffmpeg 共用）。
#[must_use]
pub fn invalid_setting_value(field: &str, reason: &str) -> String {
    format!("设置值无效（{field}）：{reason}")
}

/// 设置字段校验失败（`ui-web` core settings/ffmpeg 共用）。
#[must_use]
pub fn setting_validation_failed(field: &str) -> String {
    format!("设置字段校验失败（{field}）")
}

/// 保存 FFmpeg 版本设置失败（`ui-web` core ffmpeg 与后端共用）。
#[must_use]
pub fn ffmpeg_save_failure(message: &str) -> String {
    format!("保存 FFmpeg 版本设置失败：{message}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_notice_helpers_keep_native_wording() {
        assert_eq!(copied_to_clipboard("参数总览"), "已复制参数总览到剪贴板");
        assert_eq!(
            probe_parse_failure("bad json"),
            "探测媒体信息响应解析失败：bad json"
        );
        assert_eq!(
            network_error("/api/v1/fs", "超时"),
            "网络错误（/api/v1/fs）：超时"
        );
        assert_eq!(
            invalid_setting_value("theme", "非法值"),
            "设置值无效（theme）：非法值"
        );
        assert_eq!(
            setting_validation_failed("theme"),
            "设置字段校验失败（theme）"
        );
        assert_eq!(
            ffmpeg_save_failure("冲突"),
            "保存 FFmpeg 版本设置失败：冲突"
        );
        assert_eq!(TOOL_RUNNER_UNAVAILABLE, "工具运行器不可用：命令未提交");
        assert_eq!(SAVE_QUEUE_RECOVERY_FAILED, "保存编码队列自恢复设置失败");
    }
}
