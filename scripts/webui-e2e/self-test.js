#!/usr/bin/env node
'use strict';

// Self-test for the network failure detection used by run.js. It checks the
// pure allowlist filtering and then launches the preinstalled Chromium to
// abort a real request, proving that `requestfailed` is observed and that an
// unexpected failure is reported unless an allowlist pattern matches it.

const assert = require('node:assert');
const fs = require('node:fs');
const http = require('node:http');
const path = require('node:path');

const repoRoot = path.resolve(__dirname, '..', '..');
if (!process.env.PLAYWRIGHT_BROWSERS_PATH) {
  const local = path.join(repoRoot, '.buildenv', 'ms-playwright');
  if (fs.existsSync(local)) process.env.PLAYWRIGHT_BROWSERS_PATH = local;
}

const { chromium } = require('playwright-core');
const playwrightConfig = require('./playwright.config');
const {
  watchRequestFailures,
  unexpectedRequestFailures,
  NAVIGATION_ABORT_PATTERNS,
  PAGE_SWEEP_ABORT_PATTERNS,
  createRestartConsoleGate,
} = require('./helpers/network');

function pass(name, detail) {
  console.log(`PASS ${name}${detail ? ` :: ${detail}` : ''}`);
}

function checkUnitFilter() {
  const failures = [
    {
      method: 'GET',
      url: 'http://127.0.0.1:1/api/v1/events',
      resourceType: 'eventsource',
      failure: 'net::ERR_ABORTED',
    },
    {
      method: 'GET',
      url: 'http://127.0.0.1:1/api/v1/queue',
      resourceType: 'fetch',
      failure: 'net::ERR_CONNECTION_REFUSED',
    },
  ];
  assert.equal(unexpectedRequestFailures(failures, []).length, 2);
  assert.equal(unexpectedRequestFailures(failures, [/events.*ERR_ABORTED/]).length, 1);
  assert.equal(unexpectedRequestFailures(failures, ['api/v1/events']).length, 1);
  assert.equal(
    unexpectedRequestFailures(failures, [(entry) => entry.method === 'GET' && entry.url.endsWith('/events')]).length,
    1,
  );
  assert.equal(unexpectedRequestFailures(failures, [/events/, /connection_refused/i]).length, 0);
  pass('allowlist filter: unexpected failure is reported', JSON.stringify(failures[1]));
  pass('allowlist filter: regex/string/predicate patterns match', '2 failures, 3 pattern forms');

  const navigationAborts = [
    {
      method: 'GET',
      url: 'http://127.0.0.1:1/api/v1/about',
      resourceType: 'fetch',
      failure: 'net::ERR_ABORTED',
    },
    {
      method: 'POST',
      url: 'http://127.0.0.1:1/api/v1/ffmpeg/scan',
      resourceType: 'fetch',
      failure: 'net::ERR_ABORTED',
    },
    {
      method: 'GET',
      url: 'http://127.0.0.1:1/api/v1/events',
      resourceType: 'eventsource',
      failure: 'net::ERR_ABORTED',
    },
  ];
  // Navigation allowlist accepts the EventSource/GET aborts, not the scan POST.
  assert.equal(unexpectedRequestFailures(navigationAborts, NAVIGATION_ABORT_PATTERNS).length, 1);
  assert.equal(
    unexpectedRequestFailures(navigationAborts, NAVIGATION_ABORT_PATTERNS)[0].url.endsWith('/ffmpeg/scan'),
    true,
  );
  // The production page sweep needs the narrow scan-POST pattern as well.
  assert.equal(unexpectedRequestFailures(navigationAborts, PAGE_SWEEP_ABORT_PATTERNS).length, 0);
  pass('allowlist scope: GET/SSE navigation aborts only; scan POST needs its own entry', 'unexpected=1 vs 0');
}

function checkRestartGate() {
  const gate = createRestartConsoleGate();
  const base = 'http://127.0.0.1:43210';
  const pageUrl = `${base}/?page=queue`;
  const otherPage = `${base}/?page=prepare`;
  const request = (overrides = {}) => ({
    method: 'GET',
    url: `${base}/healthz`,
    failure: 'net::ERR_CONNECTION_REFUSED',
    at: 1000,
    pageUrl,
    ...overrides,
  });
  assert.equal(gate.allowRequest(request()), false, 'no restart window yet');
  gate.begin({ baseUrl: base, pageUrl, at: 1000 });
  assert.equal(gate.allowRequest(request({ at: 1010 })), false, 'window end not recorded yet');
  assert.equal(gate.allowRequest(request({ at: 999 })), false, 'before restart window');
  assert.equal(gate.observeRequest(request({ at: 1010 })).allowed, true, 'GET /healthz in open window');
  assert.equal(
    gate.observeRequest(request({ at: 1020, url: `${base}/api/v1/queue` })).allowed,
    true,
    'GET /api/v1/queue in open window',
  );
  const rejected = [
    ['other path', request({ at: 1030, url: `${base}/api/v1/settings` })],
    ['POST', request({ at: 1030, method: 'POST' })],
    ['abort text', request({ at: 1030, failure: 'net::ERR_ABORTED' })],
    ['other origin', request({ at: 1030, url: 'http://127.0.0.1:43211/healthz' })],
    ['other page', request({ at: 1030, pageUrl: otherPage })],
    ['missing page URL', request({ at: 1030, pageUrl: '' })],
    ['missing time', request({ at: undefined })],
    ['nested queue path', request({ at: 1030, url: `${base}/api/v1/queue/order` })],
  ];
  for (const [name, entry] of rejected) {
    assert.equal(gate.allowRequest(entry), false, `allowRequest must reject ${name}`);
    const record = gate.observeRequest(entry);
    if (entry.failure === 'net::ERR_CONNECTION_REFUSED') {
      assert.equal(record.allowed, false, `observeRequest must reject ${name}`);
    } else {
      assert.equal(record, null, `observeRequest must ignore non-refused ${name}`);
    }
  }
  gate.end({ at: 1100, graceMs: 50 });
  assert.equal(gate.allowRequest(request({ at: 1010 })), true, 'healthz inside closed window');
  assert.equal(gate.allowRequest(request({ at: 1010, url: `${base}/api/v1/queue` })), true, 'queue inside closed window');
  assert.equal(gate.allowRequest(request({ at: 1120 })), true, 'inside grace end');
  assert.equal(gate.allowRequest(request({ at: 1160 })), false, 'after restart window');
  assert.equal(gate.observeRequest(request({ at: 1160 })).allowed, false, 'observe after restart window');
  const snapshot = gate.snapshot();
  assert.equal(snapshot.window.endedAt, 1150);
  assert.equal(snapshot.requestAllowedCount, 2);
  assert.equal(
    snapshot.requestNotAllowedCount,
    rejected.filter(([, entry]) => entry.failure === 'net::ERR_CONNECTION_REFUSED').length + 1,
  );
  assert.equal(
    gate.allow({ text: 'Failed to load resource: net::ERR_CONNECTION_REFUSED', url: pageUrl, at: 1050 }),
    true,
    'console path keeps its existing window/page rule',
  );
  assert.equal(
    gate.allow({ text: 'Failed to load resource: net::ERR_CONNECTION_REFUSED', url: otherPage, at: 1050 }),
    false,
    'console path still rejects another page',
  );
  const filterEntries = [
    request({ at: 1010, url: `${base}/healthz` }),
    request({ at: 1010, url: `${base}/api/v1/queue` }),
    request({ at: 1160, url: `${base}/healthz` }),
    request({ at: 1030, url: `${base}/api/v1/settings` }),
    request({ at: 1030, pageUrl: otherPage }),
    request({ at: 1030, method: 'POST' }),
    request({ at: 1030, failure: 'net::ERR_ABORTED' }),
  ];
  const unexpected = unexpectedRequestFailures(filterEntries, [(entry) => gate.allowRequest(entry)]);
  assert.equal(unexpected.length, 5, 'allowRequest predicate must leave out-of-window/other failures unexpected');
  pass('restart gate: bounded GET retry failures allowed only inside window/page; others rejected', JSON.stringify({
    requestAllowedCount: snapshot.requestAllowedCount,
    requestNotAllowedCount: snapshot.requestNotAllowedCount,
    unexpectedWithGatePredicate: unexpected.length,
  }));
}

async function checkDeliberateBrowserFailure() {
  const server = http.createServer((_request, response) => {
    response.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
    response.end('<!doctype html><html><body><p>network self-test</p></body></html>');
  });
  await new Promise((resolve, reject) => {
    server.once('error', reject);
    server.listen(0, '127.0.0.1', resolve);
  });
  const port = server.address().port;
  const launchOptions = { headless: true, args: playwrightConfig.launchArgs };
  if (process.env.CHROMIUM_EXECUTABLE) launchOptions.executablePath = process.env.CHROMIUM_EXECUTABLE;
  const browser = await chromium.launch(launchOptions);
  try {
    const page = await browser.newPage();
    page.setDefaultTimeout(15000);
    const failures = watchRequestFailures(page);
    await page.route('**/deliberate-failure', (route) => route.abort('failed'));
    await page.goto(`http://127.0.0.1:${port}/`, { waitUntil: 'load', timeout: 15000 });
    await page.evaluate(async () => {
      try {
        await fetch('/deliberate-failure', { cache: 'no-store' });
      } catch (error) {
        // The abort is the expected outcome.
      }
    });
    const started = Date.now();
    while (failures.length === 0 && Date.now() - started < 5000) {
      await new Promise((resolve) => setTimeout(resolve, 20));
    }
    assert.equal(failures.length, 1, `expected exactly one failed request, got ${JSON.stringify(failures)}`);
    const [failure] = failures;
    assert.equal(failure.method, 'GET');
    assert.match(failure.url, /\/deliberate-failure$/);
    assert.ok(failure.failure, 'failure error text must be present');
    assert.equal(failure.resourceType, 'fetch');
    assert.ok(Number.isFinite(failure.at), 'failure time must be recorded');
    assert.equal(failure.pageUrl, page.url(), 'failure page URL must be recorded');
    pass('requestfailed: deliberate abort is observed', JSON.stringify(failure));
    assert.equal(unexpectedRequestFailures(failures, []).length, 1);
    assert.equal(unexpectedRequestFailures(failures, [/deliberate-failure/]).length, 0);
    assert.equal(unexpectedRequestFailures(failures, ['deliberate-failure']).length, 0);
    assert.equal(unexpectedRequestFailures(failures, [(entry) => entry.resourceType === 'fetch']).length, 0);
    assert.equal(unexpectedRequestFailures(failures, [/api\/v1\/events/]).length, 1);
    pass('requestfailed: allowlist controls whether it is unexpected', 'unexpected=1; allowed patterns=0');

    const before = failures.length;
    const responsePromise = page.waitForResponse((response) => response.url().endsWith('/ok'));
    const finishedPromise = page.waitForEvent('requestfinished', (request) => request.url().endsWith('/ok'));
    await page.evaluate(async () => {
      const response = await fetch('/ok');
      await response.text();
      return response.status;
    });
    await responsePromise;
    await finishedPromise;
    assert.equal(failures.length, before, 'a successful request must not add a requestfailure');
    pass('requestfailed: successful request adds no failure', `count=${before}`);
  } finally {
    await browser.close().catch(() => {});
    await new Promise((resolve) => server.close(resolve));
  }
}

(async () => {
  checkUnitFilter();
  checkRestartGate();
  await checkDeliberateBrowserFailure();
  pass('network self-test complete', '4 unit cases + deliberate Chromium abort');
})().catch((error) => {
  console.error(`FAIL network self-test :: ${error && error.stack ? error.stack : error}`);
  process.exitCode = 1;
});
