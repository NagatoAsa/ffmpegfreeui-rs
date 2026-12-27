//! 纯 Rust 的 Web 壳模型（不依赖 wasm32，原生可单测）。
//!
//! 只建立骨架与首个纯函数（查询串读取，原在 `lib.rs`）；在此目录
//! 填充会话/队列/映射状态机（如 `core/session.rs`、`core/queue.rs`）。本模块只能
//! 使用 `std` 与纯 Rust 依赖，不得引用 `web_sys`/`wasm_bindgen`/`eframe`。

pub mod benchmark;
pub mod browser;
pub mod ffmpeg;
pub mod files;
pub mod monitor;
pub mod player;
pub mod presets;
pub mod preview;
pub mod probe;
pub mod queue;
pub mod route;
pub mod session;
pub mod settings;
pub mod tools;

/// 从查询串中读取指定键的值（首次出现的非空值；不做百分号解码）。
///
/// `search` 可带或不带前导 `?`（如 `?page=queue` / `page=queue`）。页面 id 与
/// `status=1` 均为纯 ASCII，当前无需解码；后续需要时由调用方处理。
#[must_use]
pub fn query_value(search: &str, key: &str) -> Option<String> {
    let query = search.strip_prefix('?').unwrap_or(search);
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key && !value.is_empty()).then(|| value.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::query_value;

    #[test]
    fn query_value_reads_first_non_empty_match() {
        assert_eq!(query_value("?page=queue", "page").as_deref(), Some("queue"));
        assert_eq!(query_value("page=queue", "page").as_deref(), Some("queue"));
        assert_eq!(
            query_value("?page=prepare&status=1", "status").as_deref(),
            Some("1")
        );
        assert_eq!(
            query_value("?page=&page=queue", "page").as_deref(),
            Some("queue")
        );
    }

    #[test]
    fn query_value_returns_none_for_missing_or_empty_values() {
        assert_eq!(query_value("", "page"), None);
        assert_eq!(query_value("?page=", "page"), None);
        assert_eq!(query_value("?page=queue", "status"), None);
        assert_eq!(query_value("?page=queue&flag", "flag"), None);
    }
}
