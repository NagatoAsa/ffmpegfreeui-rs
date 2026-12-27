'use strict';

// Collect browser request failures (`requestfailed`) and filter expected ones.
// A failure entry is matched against allowlist patterns as
// "<METHOD> <URL> <RESOURCE_TYPE> <ERROR_TEXT>"; patterns may be RegExp,
// substring strings, or predicate functions `(entry, text) => boolean`.
function failureText(entry) {
  return `${entry.method || ''} ${entry.url || ''} ${entry.resourceType || ''} ${entry.failure || ''}`.trim();
}

function watchRequestFailures(page) {
  const failures = [];
  page.on('requestfailed', (request) => {
    let errorText = 'unknown';
    try {
      const failure = request.failure();
      if (failure && failure.errorText) errorText = failure.errorText;
    } catch (error) {
      errorText = 'unknown';
    }
    failures.push({
      method: request.method(),
      url: request.url(),
      resourceType: request.resourceType(),
      failure: errorText,
    });
  });
  return failures;
}

function matchesFailure(entry, pattern) {
  const text = failureText(entry);
  if (typeof pattern === 'function') return Boolean(pattern(entry, text));
  if (pattern instanceof RegExp) {
    pattern.lastIndex = 0;
    return pattern.test(text);
  }
  return text.includes(String(pattern));
}

function unexpectedRequestFailures(failures, allowedPatterns = []) {
  const patterns = Array.isArray(allowedPatterns) ? allowedPatterns : [];
  return failures.filter((entry) => !patterns.some((pattern) => matchesFailure(entry, pattern)));
}

// The shell keeps one EventSource open; intentional page reloads (the page
// sweep suites use deep-link navigation) abort that stream. A reload may also
// abort an in-flight same-origin GET /api/v1/* request. Only these two
// navigation-driven aborts are expected; any other failed request (connection
// errors, POST aborts, asset failures, ...) still fails the suite.
const EVENTSOURCE_ABORT_PATTERN = /\bGET\b .*\/api\/v1\/events eventsource net::ERR_ABORTED/;
const FFMPEG_SCAN_ABORT_PATTERN = /\bPOST\b .*\/api\/v1\/ffmpeg\/scan fetch net::ERR_ABORTED/;
const NAVIGATION_ABORT_PATTERNS = Object.freeze([
  EVENTSOURCE_ABORT_PATTERN,
  /\bGET\b .*\/api\/v1\/.* fetch net::ERR_ABORTED/,
]);
// Production deep-link sweeps have no e2e state to wait for the FFmpeg page's
// read-only scan, so leaving that page intentionally aborts its POST as well.
const PAGE_SWEEP_ABORT_PATTERNS = Object.freeze([
  ...NAVIGATION_ABORT_PATTERNS,
  FFMPEG_SCAN_ABORT_PATTERN,
]);

module.exports = {
  failureText,
  watchRequestFailures,
  unexpectedRequestFailures,
  EVENTSOURCE_ABORT_PATTERN,
  NAVIGATION_ABORT_PATTERNS,
  FFMPEG_SCAN_ABORT_PATTERN,
  PAGE_SWEEP_ABORT_PATTERNS,
  createRestartConsoleGate,
};

// The queue suite deliberately sends SIGTERM to the service it is testing.
// While that child is down, the already-open page can emit Chromium's
// `Failed to load resource: net::ERR_CONNECTION_REFUSED` console error for
// its polling/SSE requests. This gate tolerates that one exact message only
// when all of the following are recorded:
// - the intentional restart window is open (start before SIGTERM, end at
//   health recovery plus a small, recorded event-delivery grace);
// - the page URL is the exact tested page captured before the restart;
// - the console event is from that same, tested service origin.
// A connection-refused message before/after the window, from another page or
// origin, or any other console error is not allowed.
const RESTART_CONNECTION_REFUSED_TEXT = 'Failed to load resource: net::ERR_CONNECTION_REFUSED';

function consolePageKey(value) {
  try {
    const url = new URL(value);
    return `${url.origin}${url.pathname}${url.search}`;
  } catch (error) {
    return null;
  }
}

function createRestartConsoleGate() {
  let window = null;
  const observed = [];
  const isExactRefusedText = (entry) => Boolean(
    entry && typeof entry.text === 'string' && entry.text === RESTART_CONNECTION_REFUSED_TEXT,
  );
  const allow = (entry) => {
    if (!window || window.endedAt === null) return false;
    if (!isExactRefusedText(entry)) return false;
    if (!entry || typeof entry.url !== 'string' || !Number.isFinite(entry.at)) return false;
    if (entry.at < window.startedAt || entry.at > window.endedAt) return false;
    return consolePageKey(entry.url) === window.pageKey;
  };
  return {
    reset() {
      window = null;
      observed.length = 0;
    },
    begin({ baseUrl, pageUrl, at = Date.now() }) {
      const base = new URL(baseUrl);
      const page = new URL(pageUrl);
      if (base.origin !== page.origin) {
        throw new Error(`restart console gate page origin ${page.origin} does not match tested base ${base.origin}`);
      }
      window = {
        origin: base.origin,
        pageUrl,
        pageKey: consolePageKey(pageUrl),
        startedAt: at,
        healthyAt: null,
        graceMs: null,
        endedAt: null,
      };
    },
    end({ at = Date.now(), graceMs = 500 } = {}) {
      if (!window) return;
      window.healthyAt = at;
      window.graceMs = graceMs;
      window.endedAt = at + graceMs;
    },
    allow,
    observe(entry) {
      if (!entry || typeof entry.text !== 'string' || !entry.text.includes('net::ERR_CONNECTION_REFUSED')) {
        return null;
      }
      const inWindow = Boolean(window
        && Number.isFinite(entry.at)
        && entry.at >= window.startedAt
        && (window.endedAt === null || entry.at <= window.endedAt));
      const samePage = Boolean(window && consolePageKey(entry.url) === window.pageKey);
      const record = {
        text: entry.text,
        url: entry.url,
        at: entry.at,
        exactText: isExactRefusedText(entry),
        inWindow,
        samePage,
        allowed: isExactRefusedText(entry) && inWindow && samePage,
      };
      observed.push(record);
      return record;
    },
    snapshot() {
      return {
        window: window ? { ...window } : null,
        observed: observed.map((record) => ({ ...record })),
        allowedCount: observed.filter((record) => record.allowed).length,
        notAllowedCount: observed.filter((record) => !record.allowed).length,
      };
    },
  };
}
