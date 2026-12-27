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
  await checkDeliberateBrowserFailure();
  pass('network self-test complete', '3 unit cases + deliberate Chromium abort');
})().catch((error) => {
  console.error(`FAIL network self-test :: ${error && error.stack ? error.stack : error}`);
  process.exitCode = 1;
});
