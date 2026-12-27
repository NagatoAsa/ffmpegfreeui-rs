//! Deep-link route helpers (pure): `?page=<route>` where secondary pages use
//! `<page>/<subpage>` (e.g. `settings/ffmpeg-versions`, `preset-panel/output`,
//! `tools/quality`). `AppState::apply_page_id` parses these same strings.

use super::query_value;

/// Query parameter holding the current page route.
pub const PAGE_PARAM: &str = "page";

/// Pages whose URL route should include the active secondary page id.
const SUBPAGE_PARENTS: [&str; 3] = ["settings", "preset-panel", "tools"];

/// Build the route string for a page and optional active subpage.
///
/// Only `settings` / `preset-panel` / `tools` keep a subpage suffix; any other
/// page ignores `sub_id`.
#[must_use]
pub fn route_for(page_id: &str, sub_id: Option<&str>) -> String {
    match sub_id {
        Some(sub) if !sub.is_empty() && SUBPAGE_PARENTS.contains(&page_id) => {
            format!("{page_id}/{sub}")
        }
        _ => page_id.to_owned(),
    }
}

/// Query string for a route (`?page=<route>`).
#[must_use]
pub fn page_query(route: &str) -> String {
    format!("?{PAGE_PARAM}={route}")
}

/// Read the page route from `location.search` (first non-empty `page` value).
#[must_use]
pub fn page_from_search(search: &str) -> Option<String> {
    query_value(search, PAGE_PARAM)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_queries_and_subpage_parents() {
        assert_eq!(route_for("queue", Some("ignored")), "queue");
        assert_eq!(
            route_for("settings", Some("ffmpeg-versions")),
            "settings/ffmpeg-versions"
        );
        assert_eq!(
            route_for("preset-panel", Some("output")),
            "preset-panel/output"
        );
        assert_eq!(route_for("tools", Some("quality")), "tools/quality");
        assert_eq!(route_for("settings", None), "settings");
        assert_eq!(route_for("settings", Some("")), "settings");
        assert_eq!(page_query("tools/quality"), "?page=tools/quality");
        assert_eq!(
            page_from_search("?page=tools/quality").as_deref(),
            Some("tools/quality")
        );
        assert_eq!(
            page_from_search("?a=1&page=queue&page=start").as_deref(),
            Some("queue")
        );
        assert_eq!(page_from_search("?page="), None);
        assert_eq!(page_from_search(""), None);
    }
}
