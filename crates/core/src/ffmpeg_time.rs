//! FFmpeg 时间语义（纯数字秒 / `mm:ss` / `hh:mm:ss`）的共享解析入口。
//!
//! 剪辑参数、ffprobe 时长与进度共用同一套解析规则：先按浮点数解析为秒，
//! 失败再匹配时钟形式。`command::filters` 与 `queue::progress` 只委托本模块，
//! 不得各自维护另一套时间解析。

use std::sync::LazyLock;

use regex::Regex;

/// 上游 `TimeSpan.MaxValue.TotalSeconds`；有效秒数必须严格小于该值。
pub const MAX_TIMESPAN_SECONDS: f64 = 922_337_203_685.477_5;

/// 时钟形式：`[小时:]分钟:秒[.小数]`。
///
/// 只有存在小时段时才要求分钟 < 60（无小时段的 `90:00` 合法 = 5400 秒）；
/// 秒位始终两位且为 00–59，分钟为 1–2 位，小时段为纯数字。
static CLOCK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?<hours>[0-9]+):)?(?<minutes>[0-9]{1,2}):(?<seconds>[0-5][0-9](?:\.[0-9]+)?)$",
    )
    .expect("时钟正则必须有效")
});

fn valid_seconds(seconds: f64) -> Option<f64> {
    (0.0..MAX_TIMESPAN_SECONDS)
        .contains(&seconds)
        .then_some(seconds)
}

/// 按 FFmpeg 语义把时间文本解析为秒。
///
/// 去除首尾空白后先尝试浮点秒（`10`、`10.5`、`.5`、`+5`、`1e2`）；浮点解析成功但
/// 非法（负数、非有限、达到上限）时直接返回 `None`，不回退时钟形式。
/// 浮点解析失败时匹配时钟形式 `[小时:]分钟:秒[.小数]`；结果仍须在有效范围内。
pub fn parse_time_seconds(text: &str) -> Option<f64> {
    let raw = text.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(seconds) = raw.parse::<f64>() {
        return valid_seconds(seconds);
    }
    let captures = CLOCK_RE.captures(raw)?;
    let hours = match captures.name("hours") {
        Some(hours) => hours.as_str().parse::<f64>().ok()?,
        None => 0.0,
    };
    let minutes = captures.name("minutes")?.as_str().parse::<u32>().ok()?;
    if captures.name("hours").is_some() && minutes >= 60 {
        return None;
    }
    let seconds = captures.name("seconds")?.as_str().parse::<f64>().ok()?;
    let total = hours * 3600.0 + f64::from(minutes) * 60.0 + seconds;
    valid_seconds(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_time_seconds_accepts_seconds_and_clock_forms() {
        assert_eq!(parse_time_seconds("10"), Some(10.0));
        assert_eq!(parse_time_seconds("10.5"), Some(10.5));
        assert_eq!(parse_time_seconds(".5"), Some(0.5));
        assert_eq!(parse_time_seconds("+5"), Some(5.0));
        assert_eq!(parse_time_seconds("1e2"), Some(100.0));
        assert_eq!(parse_time_seconds("1:30"), Some(90.0));
        assert_eq!(parse_time_seconds("1:30.5"), Some(90.5));
        assert_eq!(parse_time_seconds("01:02:03"), Some(3723.0));
        assert_eq!(parse_time_seconds("0:00:00.500"), Some(0.5));
        assert_eq!(parse_time_seconds("00:00:10"), Some(10.0));
        assert_eq!(parse_time_seconds(" 1:30 "), Some(90.0));

        // 无小时段时分钟允许 >= 60（90:00 = 5400 秒）；秒位仍须 00–59。
        assert_eq!(parse_time_seconds("90:00"), Some(5400.0));
        assert_eq!(parse_time_seconds("60:00"), Some(3600.0));
        // 小时段为纯数字：90:00:00 = 90 小时。
        assert_eq!(parse_time_seconds("90:00:00"), Some(324_000.0));
    }

    #[test]
    fn parse_time_seconds_rejects_invalid_values() {
        for value in [
            "1:60:00",
            "1:60",
            "1:2",
            "1:90",
            "1:2:3",
            "1:30:60",
            "-5",
            "-0.1",
            "NaN",
            "inf",
            "Infinity",
            "1e400",
            "922337203685.4775",
            "",
            "   ",
            "abc",
            "1:2:3:4",
            "1::30",
            "1:30.",
            "999999999999999999999999:00:00",
        ] {
            assert_eq!(parse_time_seconds(value), None, "输入：{value:?}");
        }
        assert_eq!(
            parse_time_seconds("922337203685.477"),
            Some(922_337_203_685.477)
        );
        assert_eq!(MAX_TIMESPAN_SECONDS, 922_337_203_685.477_5);
    }
}
