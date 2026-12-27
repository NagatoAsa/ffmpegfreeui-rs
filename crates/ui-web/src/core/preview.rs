//! Pure model for crop clip previews (`POST /api/v1/presets/clip-preview`).
//!
//! The browser transport only performs the binary fetch; request construction,
//! timestamp normalisation, deduplication/caching, pending/ready/error state and
//! stale/cancelled result handling live here so they are natively testable.
//!
//! Semantics (matching the desktop crop dialog and the server previewer):
//! - an empty/default timestamp maps to 10 seconds; fixed options map to seconds;
//!   other values are trimmed and passed through;
//! - the cache key is `(media-root input path, normalised timestamp)`;
//! - a request for the same key while one is in flight shares that fetch;
//! - starting a request for another key supersedes (drops) older in-flight
//!   results so stale PNGs are never applied or cached;
//! - failed/cancelled results are never cached; ready PNG bytes are kept in a
//!   small bounded cache until replaced/invalidated.

use std::collections::{HashMap, VecDeque};

use serde_json::json;

use crate::core::queue::HttpRequest;

/// `POST /api/v1/presets/clip-preview` (same path as the service route table).
pub const CLIP_PREVIEW_PATH: &str = "/api/v1/presets/clip-preview";

/// Bounded number of ready PNG previews kept in the clip cache.
const CLIP_CACHE_LIMIT: usize = 8;

/// Map the UI timestamp text to the desktop/server preview timestamp seconds.
///
/// Mirrors `crop.rs::timestamp_seconds` and `service::presets::parse_preview_timestamp`.
#[must_use]
pub fn normalize_clip_timestamp(text: &str) -> String {
    match text.trim() {
        "" | "（默认第 10 秒）" => "10".to_owned(),
        "第一帧" => "0".to_owned(),
        "1 分钟" => "60".to_owned(),
        "2 分钟" => "120".to_owned(),
        "3 分钟" => "180".to_owned(),
        "5 分钟" => "300".to_owned(),
        "10 分钟" => "600".to_owned(),
        other => other.to_owned(),
    }
}

/// Cache key for a clip preview request: media-root path + normalised timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClipKey {
    /// Media-root input path exactly as sent to the server.
    pub input: String,
    /// Normalised preview timestamp ("10" for empty/default).
    pub timestamp: String,
}

impl ClipKey {
    /// Build a key, normalising the timestamp text like the desktop dialog.
    #[must_use]
    pub fn new(input: impl Into<String>, timestamp: impl Into<String>) -> Self {
        let timestamp = timestamp.into();
        Self {
            input: input.into(),
            timestamp: normalize_clip_timestamp(&timestamp),
        }
    }
}

/// Build the `POST /presets/clip-preview` request for a media-root input path and
/// timestamp text. The timestamp is normalised first; the input is sent as-is
/// (server-side media-root validation rejects paths outside the roots).
#[must_use]
pub fn clip_preview_request(input: &str, timestamp: &str) -> HttpRequest {
    let body = json!({
        "input_path": input,
        "timestamp": normalize_clip_timestamp(timestamp),
    });
    HttpRequest {
        method: "POST",
        path: CLIP_PREVIEW_PATH.to_owned(),
        body: Some(body.to_string()),
        csrf: true,
        if_match: None,
    }
}

/// A fetch the transport must start (its result is reported with [`ClipModel::complete`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipFetch {
    /// Internal fetch id used to resolve the request later.
    pub fetch_id: u64,
    /// HTTP request to perform.
    pub request: HttpRequest,
    /// Cache key for the request.
    pub key: ClipKey,
}

/// Result of [`ClipModel::begin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipBegin {
    /// Public request id returned to the UI (`poll` with this id).
    pub call_id: u64,
    /// Present when a new fetch must be started; `None` when the request is
    /// already cached or shares a fetch that is already in flight.
    pub start: Option<ClipFetch>,
}

/// Result of polling a clip request id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipPoll {
    /// Still loading (or a cancelled/stale id that will never resolve).
    Pending,
    /// PNG bytes from the server (also returned from the cache).
    Ready(Vec<u8>),
    /// Chinese failure message (transport/HTTP/decode-independent).
    Error(String),
}

#[derive(Debug)]
struct Call {
    fetch_id: Option<u64>,
    result: Option<Result<Vec<u8>, String>>,
}

#[derive(Debug)]
struct Fetch {
    key: ClipKey,
    calls: Vec<u64>,
}

/// Pure clip preview request/cache/cancel state machine.
#[derive(Debug, Default)]
pub struct ClipModel {
    next_call: u64,
    next_fetch: u64,
    calls: HashMap<u64, Call>,
    fetches: HashMap<u64, Fetch>,
    by_key: HashMap<ClipKey, u64>,
    cache: HashMap<ClipKey, Vec<u8>>,
    cache_order: VecDeque<ClipKey>,
}

impl ClipModel {
    /// Fresh empty model (call ids start at 1).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Begin a clip preview request.
    ///
    /// * cached key → ready immediately (`start = None`);
    /// * same key already in flight → attaches to it (`start = None`);
    /// * otherwise starts a fetch, superseding all older in-flight fetches
    ///   (their late results are ignored and never cached).
    pub fn begin(&mut self, input: &str, timestamp: &str) -> ClipBegin {
        let key = ClipKey::new(input, timestamp);
        let call_id = self.allocate_call();
        if let Some(&fetch_id) = self.by_key.get(&key) {
            self.calls.insert(
                call_id,
                Call {
                    fetch_id: Some(fetch_id),
                    result: None,
                },
            );
            if let Some(fetch) = self.fetches.get_mut(&fetch_id) {
                fetch.calls.push(call_id);
            }
            return ClipBegin {
                call_id,
                start: None,
            };
        }
        // Latest request wins: drop all older in-flight fetches so a stale
        // result can never be delivered to the current UI.
        let stale_fetches: Vec<u64> = self.fetches.keys().copied().collect();
        for fetch_id in stale_fetches {
            if let Some(fetch) = self.fetches.remove(&fetch_id) {
                if self.by_key.get(&fetch.key) == Some(&fetch_id) {
                    self.by_key.remove(&fetch.key);
                }
                for stale_call in fetch.calls {
                    self.calls.remove(&stale_call);
                }
            }
        }
        if let Some(bytes) = self.cache.get(&key).cloned() {
            self.calls.insert(
                call_id,
                Call {
                    fetch_id: None,
                    result: Some(Ok(bytes)),
                },
            );
            return ClipBegin {
                call_id,
                start: None,
            };
        }
        let fetch_id = self.allocate_fetch();
        self.calls.insert(
            call_id,
            Call {
                fetch_id: Some(fetch_id),
                result: None,
            },
        );
        self.fetches.insert(
            fetch_id,
            Fetch {
                key: key.clone(),
                calls: vec![call_id],
            },
        );
        self.by_key.insert(key.clone(), fetch_id);
        ClipBegin {
            call_id,
            start: Some(ClipFetch {
                fetch_id,
                request: clip_preview_request(input, timestamp),
                key,
            }),
        }
    }

    /// Poll a request id. Results are delivered once; unknown/cancelled/stale
    /// ids stay `Pending` forever so a cancelled request can never resolve.
    pub fn poll(&mut self, call_id: u64) -> ClipPoll {
        let Some(call) = self.calls.get_mut(&call_id) else {
            return ClipPoll::Pending;
        };
        let Some(result) = call.result.take() else {
            return ClipPoll::Pending;
        };
        self.calls.remove(&call_id);
        match result {
            Ok(bytes) => ClipPoll::Ready(bytes),
            Err(message) => ClipPoll::Error(message),
        }
    }

    /// Cancel a call. When the last waiter of a fetch cancels, the fetch is
    /// abandoned and any late completion is ignored (never cached).
    pub fn cancel(&mut self, call_id: u64) {
        let Some(call) = self.calls.remove(&call_id) else {
            return;
        };
        let Some(fetch_id) = call.fetch_id else {
            return;
        };
        let remove_fetch = match self.fetches.get_mut(&fetch_id) {
            Some(fetch) => {
                fetch.calls.retain(|id| *id != call_id);
                fetch.calls.is_empty()
            }
            None => false,
        };
        if remove_fetch
            && let Some(fetch) = self.fetches.remove(&fetch_id)
            && self.by_key.get(&fetch.key) == Some(&fetch_id)
        {
            self.by_key.remove(&fetch.key);
        }
    }

    /// Resolve a fetch with its result (from the async transport).
    ///
    /// Completions for superseded/cancelled fetches are ignored; successful
    /// results populate the bounded cache and are delivered to every waiter.
    pub fn complete(&mut self, fetch_id: u64, result: Result<Vec<u8>, String>) {
        let Some(fetch) = self.fetches.remove(&fetch_id) else {
            return;
        };
        if self.by_key.get(&fetch.key) == Some(&fetch_id) {
            self.by_key.remove(&fetch.key);
        }
        if let Ok(bytes) = &result {
            self.store_cache(fetch.key.clone(), bytes.clone());
        }
        for call_id in fetch.calls {
            if let Some(call) = self.calls.get_mut(&call_id) {
                call.fetch_id = None;
                call.result = Some(result.clone());
            }
        }
    }

    /// Drop all cached previews and abandon in-flight fetches (session end /
    /// FFmpeg feature path change). Ids stay monotonic.
    pub fn invalidate(&mut self) {
        self.clear_cache();
        let fetches: Vec<u64> = self.fetches.keys().copied().collect();
        for fetch_id in fetches {
            if let Some(fetch) = self.fetches.remove(&fetch_id) {
                for call_id in fetch.calls {
                    self.calls.remove(&call_id);
                }
            }
        }
        self.by_key.clear();
    }

    /// Drop only ready cached PNGs (session end); in-flight calls stay alive so
    /// their transport result (e.g. a 401 error) can still resolve the UI.
    pub fn clear_cache(&mut self) {
        self.cache.clear();
        self.cache_order.clear();
    }

    /// Number of ready PNG bytes currently cached (diagnostics/tests).
    #[must_use]
    pub fn cached_len(&self) -> usize {
        self.cache.len()
    }

    fn allocate_call(&mut self) -> u64 {
        self.next_call += 1;
        self.next_call
    }

    fn allocate_fetch(&mut self) -> u64 {
        self.next_fetch += 1;
        self.next_fetch
    }

    fn store_cache(&mut self, key: ClipKey, bytes: Vec<u8>) {
        if self.cache.insert(key.clone(), bytes).is_none() {
            self.cache_order.push_back(key);
        }
        while self.cache.len() > CLIP_CACHE_LIMIT {
            let Some(oldest) = self.cache_order.pop_front() else {
                break;
            };
            self.cache.remove(&oldest);
        }
    }
}
