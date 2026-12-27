'use strict';

// Per-context browser observations persisted across navigations in
// sessionStorage: CSP violations, unhandled rejections and the deduplicated
// history of e2e state notices. `harnessInit` is serialized by Playwright, so it
// must stay self-contained and receive the storage key as its only argument.
const HARNESS_KEY = '__webui_e2e_harness_v1';

function harnessInit(key) {
  const blank = { csp: [], rejections: [], notices: [], seen: [] };
  let store = blank;
  try {
    const raw = sessionStorage.getItem(key);
    if (raw) store = Object.assign(blank, JSON.parse(raw) || {});
  } catch (error) {
    store = blank;
  }
  for (const name of ['csp', 'rejections', 'notices', 'seen']) {
    if (!Array.isArray(store[name])) store[name] = [];
  }
  const persist = () => {
    try {
      sessionStorage.setItem(key, JSON.stringify(store));
    } catch (error) {
      // Storage unavailable: observations stay in memory for this document.
    }
  };
  document.addEventListener('securitypolicyviolation', (event) => {
    const blocked = event.blockedURI || '';
    const directive = event.effectiveDirective || event.violatedDirective || '';
    const item = `${directive} ${blocked}`.trim();
    if (item && !store.csp.includes(item)) {
      store.csp.push(item);
      persist();
    }
  });
  window.addEventListener('unhandledrejection', (event) => {
    let text = 'unknown rejection';
    try {
      const reason = event.reason;
      text = String((reason && (reason.stack || reason.message)) || reason);
    } catch (error) {
      text = 'unknown rejection';
    }
    store.rejections.push(text);
    persist();
  });
  const seen = new Set(store.seen);
  const poll = () => {
    try {
      const hook = window.__ffmpegfreeuiE2E;
      const state = hook && typeof hook.state === 'function' ? hook.state() : null;
      if (!state || !Array.isArray(state.notices)) return;
      for (const notice of state.notices) {
        const noticeKey = `${notice.level}\u0000${notice.text}`;
        if (seen.has(noticeKey)) continue;
        seen.add(noticeKey);
        store.seen.push(noticeKey);
        store.notices.push({ level: notice.level, text: notice.text });
        persist();
      }
    } catch (error) {
      // The hook appears after WASM boot; ignore transient failures.
    }
  };
  setInterval(poll, 50);
  poll();
}

module.exports = { HARNESS_KEY, harnessInit };
