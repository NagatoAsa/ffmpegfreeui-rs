//! 诊断建议文案与动态模板。
//!
//! 全部文案为独立重写；四个 NVENC 动态建议按 [`AdviceKind`] 标识
//! 判断，不按文本相等比较。驱动版本与 API 版本均从日志原文提取，不在代码中硬编码。

/// 无任何规则命中（或只有警告/被排除行）时的通用排查建议。
pub const UNKNOWN_ADVICE: &str = "未能判断具体原因。建议先查看任务日志中失败前的输出，再用默认预设试转同一素材的短片段，检查问题是否来自自定义参数。";

/// 建议类型标识。
///
/// 四个 NVENC 动态建议必须按标识分派（`R093`/`R094`/`R095`/`R103`），其余规则使用基础文案。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdviceKind {
    /// 普通规则：直接使用规则表的基础文案。
    Generic,
    /// `R093`：NVENC API 版本过旧（可按日志拼接驱动目标与 API 版本详情）。
    NvencApiObsolete,
    /// `R094`：NVENC 要求最低驱动版本（可前置驱动版本要求）。
    NvencDriverRequired,
    /// `R095`：NVENC 驱动库缺失（可前置驱动版本要求）。
    NvencLibMissing,
    /// `R103`：找不到可用 NVENC 设备（可在命中阶段被设备能力限制替换）。
    NvencDeviceUnavailable,
}

/// 按建议标识组装最终文案。
///
/// - `base_advice`：规则表里的基础文案；
/// - `driver_version`：与当前关键行属于同一编码器时可采用的最低驱动版本；
/// - `api_versions`：关键行上的 `(FFmpeg 要求版本, 当前驱动支持版本)`。
pub fn resolve_advice(
    kind: AdviceKind,
    base_advice: &str,
    driver_version: Option<&str>,
    api_versions: Option<(&str, &str)>,
) -> String {
    match kind {
        AdviceKind::NvencApiObsolete => {
            if api_versions.is_none() && driver_version.is_none() {
                return base_advice.to_owned();
            }
            build_api_obsolete_advice(driver_version, api_versions)
        }
        AdviceKind::NvencDriverRequired | AdviceKind::NvencLibMissing => match driver_version {
            Some(version) => {
                format!("本次 NVENC 编码要求 NVIDIA 驱动 {version} 或更高版本。{base_advice}")
            }
            None => base_advice.to_owned(),
        },
        AdviceKind::Generic | AdviceKind::NvencDeviceUnavailable => base_advice.to_owned(),
    }
}

/// 组装 `R093` 的动态建议：驱动目标 +（可选）API 版本详情 + 结尾替代方案。
fn build_api_obsolete_advice(
    driver_version: Option<&str>,
    api_versions: Option<(&str, &str)>,
) -> String {
    let mut advice = String::from("NVIDIA 驱动偏旧。");
    match driver_version {
        Some(version) => {
            advice.push_str(&format!(
                "请安装 {version} 或更高版本的 NVIDIA 驱动并重启电脑。"
            ));
        }
        None => advice.push_str("请安装适配这块显卡的新版 NVIDIA 驱动并重启电脑。"),
    }
    if let Some((required, found)) = api_versions {
        advice.push_str(&format!(
            "实测该驱动可用的 NVENC API 版本是 {found}，而 FFmpeg 要求 {required}。"
        ));
    }
    advice.push_str(
        "若这块显卡已经停止驱动更新，可改用能兼容旧驱动的 FFmpeg 构建，或者切换到软件编码。",
    );
    advice
}
