//! Pure model for raw ffprobe probes (`POST /api/v1/tools/probe/raw`).
//!
//! The browser probe page consumes `ProbeBackend::probe_raw` / `poll_probe_raw`; the
//! request body, response mapping, latest-request deduplication and status
//! classification live here so they are natively testable without wasm. Error
//! messages are passed through unchanged (no Web-specific wording is added).

use std::collections::HashMap;

use ffmpegfreeui_rs_ui::remote::probe::ProbeRawData;
use serde::Deserialize;
use serde_json::json;

use crate::core::queue::HttpRequest;
use crate::core::settings::parse_api_error;

/// `POST /api/v1/tools/probe/raw` (default feature `media_info`).
pub const PROBE_RAW_PATH: &str = "/api/v1/tools/probe/raw";

/// Server raw-probe response DTO (snake_case; additive).
#[derive(Debug, Deserialize)]
struct ProbeRawDto {
    raw: String,
    ffprobe: String,
    elapsed_ms: u64,
}

/// Build the raw probe request: only `path` is sent, so the server uses its
/// default `media_info` feature (matching the desktop probe page's ffprobe).
#[must_use]
pub fn probe_raw_request(path: &str) -> HttpRequest {
    HttpRequest {
        method: "POST",
        path: PROBE_RAW_PATH.to_owned(),
        body: Some(json!({ "path": path }).to_string()),
        csrf: true,
        if_match: None,
    }
}

/// Parse a `POST /tools/probe/raw` response body into raw output + metadata.
///
/// The `raw` text is preserved byte-for-byte (no reformat/reorder).
///
/// # Errors
/// Returns a Chinese message when the body is malformed.
pub fn parse_probe_raw_response(text: &str) -> Result<ProbeRawData, String> {
    let dto: ProbeRawDto = serde_json::from_str(text).map_err(|error| {
        ffmpegfreeui_rs_ui::components::notice::probe_parse_failure(&error.to_string())
    })?;
    Ok(ProbeRawData {
        raw: dto.raw,
        ffprobe: dto.ffprobe,
        elapsed_ms: dto.elapsed_ms,
    })
}

/// Classification of a raw probe HTTP response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeRawOutcome {
    /// Successful raw output.
    Ready(ProbeRawData),
    /// HTTP 401: the caller must expire/clear the browser session.
    SessionExpired,
    /// Network/HTTP/parse failure with a Chinese message passed through as-is.
    Error(String),
}

/// Map a raw probe HTTP status + body to a UI outcome.
///
/// 2xx bodies are parsed; 401 signals session expiry; other statuses keep the
/// server's Chinese message (or `HTTP <status>: ...` fallback) unchanged.
#[must_use]
pub fn classify_probe_raw_response(status: u16, text: &str) -> ProbeRawOutcome {
    match status {
        200..=299 => match parse_probe_raw_response(text) {
            Ok(data) => ProbeRawOutcome::Ready(data),
            Err(message) => ProbeRawOutcome::Error(message),
        },
        401 => ProbeRawOutcome::SessionExpired,
        _ => ProbeRawOutcome::Error(parse_api_error(status, text).message),
    }
}

/// Latest-request-only storage for raw probe results.
///
/// Starting a new request supersedes (drops) older results; only the current
/// request's completion is stored/delivered. `clear` drops in-flight/ready
/// state on session end.
#[derive(Default)]
pub struct ProbeRawCalls {
    next: u64,
    current: Option<u64>,
    ready: HashMap<u64, Result<ProbeRawData, String>>,
}

impl ProbeRawCalls {
    /// Begin a new request, superseding any older request/results.
    pub fn begin(&mut self) -> u64 {
        self.next += 1;
        let request_id = self.next;
        self.current = Some(request_id);
        self.ready.clear();
        request_id
    }

    /// Complete a request; stale/superseded completions are dropped.
    pub fn complete(&mut self, request_id: u64, result: Result<ProbeRawData, String>) {
        if self.current == Some(request_id) {
            self.ready.insert(request_id, result);
        }
    }

    /// Take a request's result once (None = still pending or dropped).
    pub fn poll(&mut self, request_id: u64) -> Option<Result<ProbeRawData, String>> {
        self.ready.remove(&request_id)
    }

    /// Drop all in-flight/ready raw probe state (session end/logout/401).
    pub fn clear(&mut self) {
        self.current = None;
        self.ready.clear();
    }
}
