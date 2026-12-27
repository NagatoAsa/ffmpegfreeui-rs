#!/usr/bin/env node
'use strict';

// First-paint / first-interaction measurement for the production WASM WebUI.
//
// Usage:
//   node scripts/measure-webui-first-paint.js [options]
//
// Starts the release `ffmpegfreeui-rs-web` binary against the production
// `web/dist` bundle (temporary data/media directory, free loopback port) unless
// `--base-url` points at an already running service, opens it in headless
// Chromium (SwiftShader WebGL) and measures, per trial:
//
//   readyMs        navigation start -> Canvas ready: boot shell loaded the wasm,
//                  boot-status hidden, no panic/boot error, canvas has a live
//                  WebGL2 context and the shell painted its first view (the tab
//                  title switches to the login view)
//   interactiveMs  navigation start -> first real input round-trip: focus the
//                  canvas, Tab to the password field, type the password and
//                  press Enter; the shell must leave the login view
//
// Cold trials use a fresh browser context (empty HTTP cache) with no session;
// warm trials warm the cache with one untracked navigation in a fresh context
// and measure the next navigation. Headless Chromium is launched with the same
// SwiftShader arguments as the e2e suites; the WebGL renderer string is
// recorded. Requests are captured through CDP: first-screen request count and
// wasm transfer bytes are recorded, and every request must be same-origin.
// The production CSP/security headers, live CSP violations, inline scripts,
// page errors and console errors are checked for every trial.
//
// Gates: target readyMs/interactiveMs <= 8000 (recorded); > 15000 fails the
// run. Values between 8000 and 15000 are reported as warnings. Any third-party
// request, CSP violation, boot/inline-script/header violation or measurement
// error fails the run. Test-only tooling: Node/Playwright are not used by the
// product build or image.
//
// Options:
//   --base-url URL       measure an existing service instead of starting the
//                        release binary (requires --password)
//   --password PASS      service password (default env WEB_PERF_PASSWORD or
//                        "web-perf-password"; also used for the login input)
//   --dist DIR           production dist for the started server (default web/dist)
//   --server-bin FILE    service binary (default target/release/ffmpegfreeui-rs-web)
//   --out FILE           JSON report path (default artifacts/web-e2e/perf/first-paint.json)
//   --screenshots DIR    save ready/app screenshots per trial
//   --server-log FILE    server log path (default next to --out)
//   --cold N             cold trials (default 3)
//   --warm N             warm trials (default 3)
//   --help               show this help
//
// Environment: PLAYWRIGHT_BROWSERS_PATH / CHROMIUM_EXECUTABLE locate the
// preinstalled Chromium (no browser is downloaded); default local cache is
// .buildenv/ms-playwright when present. playwright-core is the e2e test
// dependency under scripts/webui-e2e (npm ci there; version locked).

const fs = require('node:fs');
const net = require('node:net');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');

const REPO_ROOT = path.resolve(__dirname, '..');
const E2E_ROOT = path.join(REPO_ROOT, 'scripts', 'webui-e2e');
const TARGET_MS = 8000;
const FAIL_MS = 15000;
const VIEWPORT = { width: 1440, height: 1100 };
// Same SwiftShader WebGL arguments as scripts/webui-e2e/playwright.config.js.
const LAUNCH_ARGS = [
  '--no-sandbox',
  '--disable-dev-shm-usage',
  '--use-gl=angle',
  '--use-angle=swiftshader',
  '--enable-unsafe-swiftshader',
  '--ignore-gpu-blocklist',
  '--enable-webgl',
];
const CSP_NOTE = {
  wasmUnsafeEvalNecessary:
    "Chromium requires 'wasm-unsafe-eval' (or the broader 'unsafe-eval') in script-src "
    + 'to compile/instantiate WebAssembly; without it the production app cannot start.',
  wasmUnsafeEvalRisk:
    "The directive permits compiling arbitrary wasm bytes in this page. Mitigations: "
    + "script-src is 'self' (no third-party scripts, no inline script), no 'unsafe-eval', "
    + 'no eval/Function in app code, and all requests are same-origin under connect-src '
    + "'self'; the wasm bundle is served from the same immutable hashed path. Reviewers "
    + 'should keep this allowance limited to wasm compilation (never widen it to '
    + "'unsafe-eval').",
};

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function usage() {
  const source = fs.readFileSync(__filename, 'utf8').split('\n');
  const lines = [];
  for (const line of source.slice(1)) {
    if (!line.startsWith('//')) break;
    lines.push(line.replace(/^\/\/ ?/, ''));
  }
  console.log(lines.join('\n').trim());
}

function parseArgs(argv) {
  const args = {
    baseUrl: process.env.WEB_PERF_BASE_URL || '',
    password: process.env.WEB_PERF_PASSWORD || '',
    dist: 'web/dist',
    serverBin: '',
    out: path.join('artifacts', 'web-e2e', 'perf', 'first-paint.json'),
    screenshots: '',
    serverLog: '',
    cold: 3,
    warm: 3,
    help: false,
  };
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    const take = (flag) => {
      const value = argv[i + 1];
      if (value === undefined || value.startsWith('--')) throw new Error(`${flag} needs a value`);
      i += 1;
      return value;
    };
    if (arg === '--base-url') args.baseUrl = take(arg);
    else if (arg.startsWith('--base-url=')) args.baseUrl = arg.slice('--base-url='.length);
    else if (arg === '--password') args.password = take(arg);
    else if (arg.startsWith('--password=')) args.password = arg.slice('--password='.length);
    else if (arg === '--dist') args.dist = take(arg);
    else if (arg.startsWith('--dist=')) args.dist = arg.slice('--dist='.length);
    else if (arg === '--server-bin') args.serverBin = take(arg);
    else if (arg.startsWith('--server-bin=')) args.serverBin = arg.slice('--server-bin='.length);
    else if (arg === '--out') args.out = take(arg);
    else if (arg.startsWith('--out=')) args.out = arg.slice('--out='.length);
    else if (arg === '--screenshots') args.screenshots = take(arg);
    else if (arg.startsWith('--screenshots=')) args.screenshots = arg.slice('--screenshots='.length);
    else if (arg === '--server-log') args.serverLog = take(arg);
    else if (arg.startsWith('--server-log=')) args.serverLog = arg.slice('--server-log='.length);
    else if (arg === '--cold') args.cold = Number(take(arg));
    else if (arg.startsWith('--cold=')) args.cold = Number(arg.slice('--cold='.length));
    else if (arg === '--warm') args.warm = Number(take(arg));
    else if (arg.startsWith('--warm=')) args.warm = Number(arg.slice('--warm='.length));
    else if (arg === '--help' || arg === '-h') args.help = true;
    else throw new Error(`unknown argument: ${arg}`);
  }
  for (const key of ['cold', 'warm']) {
    if (!Number.isInteger(args[key]) || args[key] < 1 || args[key] > 20) {
      throw new Error(`--${key} must be an integer between 1 and 20`);
    }
  }
  if (!args.password) args.password = 'web-perf-password';
  return args;
}

function loadPlaywright() {
  const local = path.join(E2E_ROOT, 'node_modules', 'playwright-core');
  try {
    return require(local);
  } catch (error) {
    try {
      return require('playwright-core');
    } catch (inner) {
      throw new Error(
        'missing test dependency playwright-core: run `npm ci` in scripts/webui-e2e '
        + '(version 1.66.1; Node is test-only and never used by the build/image)',
      );
    }
  }
}

function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const port = server.address().port;
      server.close(() => resolve(port));
    });
  });
}

async function waitForHealth(baseUrl, child, logBuffer, timeoutMs = 30000) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (child && child.exitCode !== null) {
      throw new Error(`web server exited with code ${child.exitCode} before becoming healthy\n${logBuffer()}`);
    }
    try {
      const response = await fetch(`${baseUrl}/healthz`);
      if (response.ok) return;
    } catch (error) {
      // Not listening yet.
    }
    await sleep(100);
  }
  throw new Error(`web server did not become healthy at ${baseUrl}/healthz within ${timeoutMs}ms\n${logBuffer()}`);
}

async function startServer({ dist, serverBin, password }) {
  const binary = serverBin ? path.resolve(REPO_ROOT, serverBin) : path.join(REPO_ROOT, 'target', 'release', 'ffmpegfreeui-rs-web');
  if (!fs.existsSync(binary)) {
    throw new Error(`missing web server binary: ${binary} (build with scripts/cargo.sh build --release -p ffmpegfreeui-rs-web)`);
  }
  const distDir = path.resolve(REPO_ROOT, dist);
  if (!fs.existsSync(path.join(distDir, 'index.html'))) {
    throw new Error(`missing production dist: ${distDir}/index.html`);
  }
  const port = await freePort();
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'webui-first-paint-'));
  const dataDir = path.join(tmpRoot, 'data');
  const mediaDir = path.join(tmpRoot, 'media');
  fs.mkdirSync(dataDir, { recursive: true });
  fs.mkdirSync(mediaDir, { recursive: true });
  let logs = '';
  const child = spawn(
    binary,
    ['--data-dir', dataDir, '--bind', `127.0.0.1:${port}`, '--static-dir', distDir],
    {
      env: {
        ...process.env,
        FFMPEGFREEUI_RS_WEB_PASSWORD: password,
        FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS: mediaDir,
      },
      stdio: ['ignore', 'pipe', 'pipe'],
    },
  );
  child.stdout.on('data', (chunk) => { logs += chunk.toString(); });
  child.stderr.on('data', (chunk) => { logs += chunk.toString(); });
  const baseUrl = `http://127.0.0.1:${port}`;
  try {
    await waitForHealth(baseUrl, child, () => logs);
  } catch (error) {
    try { child.kill('SIGKILL'); } catch (inner) { /* ignore */ }
    fs.rmSync(tmpRoot, { recursive: true, force: true });
    throw error;
  }
  return {
    baseUrl,
    distDir,
    startedServer: true,
    logText: () => logs,
    async stop() {
      if (child.exitCode === null) {
        child.kill('SIGTERM');
        for (let i = 0; i < 60 && child.exitCode === null; i += 1) await sleep(100);
        if (child.exitCode === null) {
          try { child.kill('SIGKILL'); } catch (error) { /* ignore */ }
          await sleep(100);
        }
      }
      fs.rmSync(tmpRoot, { recursive: true, force: true });
    },
  };
}

// Harness injected before every document: CSP violations, unhandled rejections
// and uncaught errors of the current navigation. Recreated on each document.
function initHarness() {
  window.__webuiPerfHarness = { csp: [], pageErrors: [], rejections: [] };
  const store = window.__webuiPerfHarness;
  document.addEventListener('securitypolicyviolation', (event) => {
    store.csp.push({
      directive: event.effectiveDirective || event.violatedDirective || '',
      blockedURI: event.blockedURI || '',
      sourceFile: event.sourceFile || '',
      lineNumber: event.lineNumber || 0,
    });
  });
  window.addEventListener('error', (event) => {
    store.pageErrors.push(String(event.message || event.error || 'error'));
  });
  window.addEventListener('unhandledrejection', (event) => {
    store.rejections.push(String((event.reason && (event.reason.stack || event.reason.message)) || event.reason));
  });
}

function waitFrames(page, count) {
  return page.evaluate((frames) => new Promise((resolve) => {
    let remaining = frames;
    const tick = () => {
      remaining -= 1;
      if (remaining <= 0) resolve(null);
      else requestAnimationFrame(tick);
    };
    requestAnimationFrame(tick);
  }), count);
}

async function readReadyState(page) {
  return page.evaluate(() => {
    const web = window.__ffmpegfreeuiWeb;
    const status = document.getElementById('boot-status');
    const error = document.getElementById('boot-error');
    const canvas = document.getElementById('the_canvas_id');
    let panicked = false;
    let panicMessage = null;
    try {
      if (web && typeof web.has_panicked === 'function') panicked = Boolean(web.has_panicked());
      if (web && typeof web.panic_message === 'function') {
        const value = web.panic_message();
        panicMessage = value === undefined || value === null ? null : String(value);
      }
    } catch (e) {
      panicked = true;
      panicMessage = String(e);
    }
    // Real WebGL2 availability is part of Canvas readiness (egui/glow renders
    // through WebGL2): the canvas must own a usable context, not just have a
    // non-zero backing size. getContext('webgl2') returns the existing context
    // created by the app; a missing context or zero drawing buffer is a
    // readiness failure, never silently accepted.
    let webgl2 = false;
    let webgl2Error = null;
    try {
      const gl = canvas ? canvas.getContext('webgl2') : null;
      webgl2 = Boolean(gl && gl.drawingBufferWidth > 0 && gl.drawingBufferHeight > 0);
    } catch (e) {
      webgl2Error = String(e);
    }
    const title = document.title || '';
    const ready = Boolean(web)
      && !panicked
      && Boolean(status && status.hidden)
      && Boolean(error && error.hidden)
      && Boolean(canvas && canvas.width > 0 && canvas.height > 0)
      && webgl2
      && title.startsWith('登录 — ');
    return {
      ready,
      panicked,
      panicMessage,
      bootError: error && !error.hidden ? (error.textContent || '').slice(0, 4000) : null,
      title,
      now: performance.now(),
      statusHidden: Boolean(status && status.hidden),
      canvas: canvas ? { width: canvas.width, height: canvas.height } : null,
      webgl2,
      webgl2Error,
    };
  });
}

async function waitForReady(page, label) {
  const deadline = Date.now() + FAIL_MS + 2000;
  let last = null;
  while (Date.now() < deadline) {
    try {
      last = await readReadyState(page);
    } catch (error) {
      // Page may be mid-navigation.
      await sleep(25);
      continue;
    }
    if (last.panicked) throw new Error(`${label}: app panicked: ${last.panicMessage || 'unknown panic'}`);
    if (last.bootError) throw new Error(`${label}: boot error: ${last.bootError}`);
    // A rendered login title without a usable WebGL2 context is still a failed
    // Canvas readiness; report it explicitly instead of waiting for timeout.
    if (last.title.startsWith('登录 — ') && last.statusHidden && last.webgl2 === false) {
      throw new Error(
        `${label}: canvas has no usable WebGL2 context `
        + `(${last.webgl2Error || 'getContext("webgl2") returned no 2d/GL context or a zero drawing buffer'})`,
      );
    }
    if (last.ready) return last;
    await sleep(25);
  }
  throw new Error(
    `${label}: canvas was not ready within ${FAIL_MS + 2000}ms `
    + `(last title="${last ? last.title : ''}", statusHidden=${last ? last.statusHidden : '?'}, `
    + `webgl2=${last ? last.webgl2 : '?'})`,
  );
}

async function collectPageDetails(page) {
  return page.evaluate(() => {
    const canvas = document.getElementById('the_canvas_id');
    let webgl = null;
    try {
      const gl = canvas ? canvas.getContext('webgl2') : null;
      if (gl) {
        const ext = gl.getExtension('WEBGL_debug_renderer_info');
        webgl = {
          version: gl.getParameter(gl.VERSION),
          vendor: ext ? gl.getParameter(ext.UNMASKED_VENDOR_WEBGL) : gl.getParameter(gl.VENDOR),
          renderer: ext ? gl.getParameter(ext.UNMASKED_RENDERER_WEBGL) : gl.getParameter(gl.RENDERER),
          drawingBuffer: [gl.drawingBufferWidth, gl.drawingBufferHeight],
        };
      }
    } catch (error) {
      webgl = { error: String(error) };
    }
    const scripts = Array.from(document.querySelectorAll('script'));
    const resources = performance.getEntriesByType('resource').map((entry) => ({
      name: entry.name,
      initiatorType: entry.initiatorType,
      duration: Math.round(entry.duration * 10) / 10,
      transferSize: entry.transferSize,
      encodedBodySize: entry.encodedBodySize,
      decodedBodySize: entry.decodedBodySize,
    }));
    const nav = performance.getEntriesByType('navigation')[0];
    return {
      now: performance.now(),
      title: document.title || '',
      inlineScripts: scripts.filter((node) => !node.hasAttribute('src')).length,
      scripts: scripts.map((node) => node.getAttribute('src') || '<inline>'),
      webgl,
      resources,
      navigation: nav ? {
        domContentLoadedEventEnd: Math.round(nav.domContentLoadedEventEnd * 10) / 10,
        loadEventEnd: Math.round(nav.loadEventEnd * 10) / 10,
        responseEnd: Math.round(nav.responseEnd * 10) / 10,
      } : null,
      harness: window.__webuiPerfHarness || { csp: [], pageErrors: [], rejections: [] },
    };
  });
}

function auditCsp(headers, pageDetails) {
  const checks = [];
  const add = (name, ok, detail) => checks.push({ name, ok, detail });
  const csp = headers['content-security-policy'] || '';
  add('CSP header present', csp.length > 0, csp);
  add("default-src 'self'", csp.includes("default-src 'self'"), csp);
  add("connect-src 'self'", csp.includes("connect-src 'self'"), csp);
  const scriptSrc = (csp.split(';').map((part) => part.trim()).find((part) => part.startsWith('script-src ')) || '');
  const scriptTokens = scriptSrc.replace(/^script-src\s+/, '').split(/\s+/).filter(Boolean);
  add("script-src allows 'wasm-unsafe-eval'", scriptTokens.includes("'wasm-unsafe-eval'"), scriptSrc);
  add("script-src excludes 'unsafe-eval'", !scriptTokens.includes("'unsafe-eval'") && !csp.includes("'unsafe-eval'"), scriptSrc);
  add(
    "script-src is same-origin only ('self', no 'unsafe-inline', no third-party/wildcard)",
    scriptTokens.includes("'self'")
      && !scriptTokens.includes("'unsafe-inline'")
      && !scriptTokens.some((token) => token === '*' || /^https?:/i.test(token) || token.startsWith('http:') || token.startsWith('https:')),
    scriptSrc,
  );
  add('CSP excludes third-party/wildcard sources', !/https?:|\*/.test(csp), csp);
  add('CSP allows inline styles only via style-src', csp.includes("style-src 'self' 'unsafe-inline'"), csp);
  add('Document content-type is text/html', String(headers['content-type'] || '').startsWith('text/html'), headers['content-type'] || '');
  add('x-content-type-options is nosniff', String(headers['x-content-type-options'] || '').toLowerCase() === 'nosniff', headers['x-content-type-options'] || '');
  add('x-frame-options is DENY', String(headers['x-frame-options'] || '').toUpperCase() === 'DENY', headers['x-frame-options'] || '');
  add('referrer-policy is no-referrer', String(headers['referrer-policy'] || '').toLowerCase() === 'no-referrer', headers['referrer-policy'] || '');
  if (pageDetails) {
    add('no inline <script> in live DOM', pageDetails.inlineScripts === 0, `scripts=${JSON.stringify(pageDetails.scripts)}`);
    add(
      'Canvas has a usable WebGL2 context',
      Boolean(
        pageDetails.webgl
        && !pageDetails.webgl.error
        && Array.isArray(pageDetails.webgl.drawingBuffer)
        && pageDetails.webgl.drawingBuffer[0] > 0
        && pageDetails.webgl.drawingBuffer[1] > 0,
      ),
      JSON.stringify(pageDetails.webgl),
    );
  }
  return { csp, scriptSrc, checks };
}

function summarizeNetwork({ requests, responses, finished, baseOrigin }) {
  const byId = new Map();
  for (const event of requests) {
    byId.set(event.requestId, event);
  }
  const responseById = new Map(responses.map((event) => [event.requestId, event]));
  const finishedById = new Map(finished.map((event) => [event.requestId, event]));
  const entries = [];
  const thirdParty = [];
  const seen = new Set();
  for (const event of requests) {
    const url = event.url || '';
    let origin = '';
    try { origin = new URL(url).origin; } catch (error) { origin = ''; }
    if (!/^https?:/i.test(url)) continue;
    if (seen.has(event.requestId)) continue;
    seen.add(event.requestId);
    const response = responseById.get(event.requestId);
    const done = finishedById.get(event.requestId);
    const entry = {
      url,
      type: event.type || (response && response.type) || '',
      method: event.method || '',
      status: response ? response.status : null,
      mimeType: response ? response.mimeType : null,
      fromCache: response ? Boolean(response.fromDiskCache || response.fromMemoryCache || response.fromPrefetchCache) : false,
      fromDiskCache: response ? Boolean(response.fromDiskCache) : false,
      fromMemoryCache: response ? Boolean(response.fromMemoryCache) : false,
      transferBytes: done && Number.isFinite(done.encodedDataLength) ? done.encodedDataLength : null,
      contentEncoding: response && response.headers ? (response.headers['content-encoding'] || response.headers['Content-Encoding'] || '') : '',
      contentLength: response && response.headers ? (response.headers['content-length'] || response.headers['Content-Length'] || '') : '',
    };
    entries.push(entry);
    if (origin !== baseOrigin) thirdParty.push({ url, type: entry.type, method: entry.method });
  }
  return { entries, thirdParty, byId, responseById, finishedById };
}

function median(values) {
  const sorted = values.filter((value) => Number.isFinite(value)).sort((a, b) => a - b);
  if (sorted.length === 0) return null;
  const middle = Math.floor(sorted.length / 2);
  return sorted.length % 2 === 1 ? sorted[middle] : Math.round(((sorted[middle - 1] + sorted[middle]) / 2) * 10) / 10;
}

function round(value) {
  return Math.round(value * 10) / 10;
}

async function measureTrial({
  browser,
  baseUrl,
  baseOrigin,
  password,
  kind,
  index,
  screenshotsDir,
  devtools,
}) {
  const context = await browser.newContext({ viewport: VIEWPORT });
  const page = await context.newPage();
  const trial = {
    kind,
    index,
    ok: false,
    readyMs: null,
    interactiveMs: null,
    readyTitle: null,
    finalTitle: null,
    webgl: null,
    wasm: null,
    firstScreenRequestCount: null,
    requests: [],
    thirdPartyRequests: [],
    cspViolations: [],
    pageErrors: [],
    consoleErrors: [],
    expectedConsoleErrors: [],
    unhandledRejections: [],
    security: null,
    screenshots: [],
    error: null,
  };
  const consoleErrors = [];
  const pageErrors = [];
  const expectedConsoleErrors = [];
  const onConsole = (message) => {
    if (message.type() !== 'error') return;
    const text = message.text();
    // The unauthenticated first screen probes /api/v1/auth/session once and the
    // server correctly answers 401; Chromium logs that as a resource error.
    // The e2e login-session suite allows the same expected 401 entry.
    if (/status of 401\b/.test(text)) expectedConsoleErrors.push(text);
    else consoleErrors.push(text);
  };
  const onPageError = (error) => {
    pageErrors.push(String((error && (error.stack || error.message)) || error));
  };
  page.on('console', onConsole);
  page.on('pageerror', onPageError);
  const cdp = await context.newCDPSession(page);
  await cdp.send('Network.enable');
  let requests = [];
  let responses = [];
  let finished = [];
  cdp.on('Network.requestWillBeSent', (event) => {
    requests.push({
      requestId: event.requestId,
      url: event.request.url,
      type: event.type,
      method: event.request.method,
    });
  });
  cdp.on('Network.responseReceived', (event) => {
    responses.push({
      requestId: event.requestId,
      url: event.response.url,
      status: event.response.status,
      mimeType: event.response.mimeType,
      fromDiskCache: event.response.fromDiskCache,
      fromMemoryCache: event.response.fromMemoryCache,
      fromPrefetchCache: event.response.fromPrefetchCache,
      headers: event.response.headers || {},
      encodedDataLength: event.response.encodedDataLength,
    });
  });
  cdp.on('Network.loadingFinished', (event) => {
    finished.push({ requestId: event.requestId, encodedDataLength: event.encodedDataLength });
  });
  const resetCollectors = () => {
    requests = [];
    responses = [];
    finished = [];
    consoleErrors.length = 0;
    expectedConsoleErrors.length = 0;
    pageErrors.length = 0;
  };

  try {
    await context.addInitScript(initHarness);
    if (kind === 'warm') {
      // Untracked warm-up navigation in this fresh context (fills the HTTP
      // cache); the login view stays unauthenticated because we do not submit.
      // The warm-up uses a different deep link so the measured navigation is a
      // real cross-document navigation (not a same-URL reload); the hashed
      // asset URLs are identical, so cached assets are reused.
      await page.goto(`${baseUrl}/?page=queue`, { waitUntil: 'domcontentloaded', timeout: 60000 });
      await waitForReady(page, `warm#${index} warm-up`);
      await waitFrames(page, 2);
      resetCollectors();
    }
    const navStarted = Date.now();
    const measureUrl = `${baseUrl}/?page=start`;
    let docResponse = null;
    try {
      docResponse = await page.goto(measureUrl, { waitUntil: 'domcontentloaded', timeout: 60000 });
    } catch (error) {
      docResponse = null;
    }
    if (!docResponse) throw new Error(`navigation to ${measureUrl} produced no document response`);
    const docHeaders = await docResponse.allHeaders();
    const readyState = await waitForReady(page, `${kind}#${index}`);
    trial.readyMs = round(readyState.now);
    trial.readyTitle = readyState.title;
    await waitFrames(page, 2);
    const readyDetails = await collectPageDetails(page);
    trial.webgl = readyDetails.webgl;
    if (screenshotsDir) {
      fs.mkdirSync(screenshotsDir, { recursive: true });
      const shot = path.join(screenshotsDir, `first-paint-${kind}-${index}-ready.png`);
      await page.screenshot({ path: shot, timeout: 20000 });
      trial.screenshots.push(shot);
    }

    // First-screen network snapshot (navigation start -> canvas ready).
    const firstScreen = summarizeNetwork({ requests, responses, finished, baseOrigin });
    trial.firstScreenRequestCount = firstScreen.entries.length;
    trial.requests = firstScreen.entries;
    trial.thirdPartyRequests = firstScreen.thirdParty;
    const wasmEntry = firstScreen.entries.find((entry) => /\.wasm(\?|$)/.test(entry.url));
    const wasmResource = readyDetails.resources.find((entry) => /\.wasm(\?|$)/.test(entry.name));
    if (wasmEntry) {
      const wasmResponse = responses.find((event) => /\.wasm(\?|$)/.test(event.url || '')) || null;
      trial.wasm = {
        url: wasmEntry.url,
        status: wasmEntry.status,
        mimeType: wasmEntry.mimeType,
        contentEncoding: wasmEntry.contentEncoding,
        contentLength: wasmEntry.contentLength,
        transferBytes: wasmEntry.transferBytes,
        fromCache: wasmEntry.fromCache,
        fromDiskCache: wasmEntry.fromDiskCache,
        fromMemoryCache: wasmEntry.fromMemoryCache,
        resourceTiming: wasmResource ? {
          transferSize: wasmResource.transferSize,
          encodedBodySize: wasmResource.encodedBodySize,
          decodedBodySize: wasmResource.decodedBodySize,
          durationMs: wasmResource.duration,
        } : null,
        responseHeaders: wasmResponse ? wasmResponse.headers : null,
      };
    }

    // First real input round-trip: focus the canvas in a neutral area, Tab to
    // the password field, type the service password and press Enter.
    const box = await page.locator('#the_canvas_id').boundingBox();
    if (!box) throw new Error('canvas #the_canvas_id has no box');
    await page.mouse.click(box.x + 200, box.y + 200);
    await waitFrames(page, 8);
    await page.keyboard.press('Tab');
    await waitFrames(page, 4);
    await page.keyboard.type(password, { delay: 10 });
    await waitFrames(page, 8);
    await page.keyboard.press('Enter');
    const interactiveDeadline = Date.now() + FAIL_MS + 2000;
    let interactive = null;
    while (Date.now() < interactiveDeadline) {
      const state = await page.evaluate(() => ({ title: document.title || '', now: performance.now() }));
      if (!state.title.startsWith('登录 — ') && state.title.includes(' WebUI')) {
        interactive = state;
        break;
      }
      await sleep(25);
    }
    if (!interactive) {
      throw new Error(
        `interactive input did not leave the login view within ${FAIL_MS + 2000}ms `
        + `(title="${await page.title()}", elapsed wall=${Date.now() - navStarted}ms)`,
      );
    }
    trial.interactiveMs = round(interactive.now);
    trial.finalTitle = interactive.title;
    await waitFrames(page, 2);
    if (screenshotsDir) {
      const shot = path.join(screenshotsDir, `first-paint-${kind}-${index}-app.png`);
      await page.screenshot({ path: shot, timeout: 20000 });
      trial.screenshots.push(shot);
    }

    const finalDetails = await collectPageDetails(page);
    const allNetwork = summarizeNetwork({ requests, responses, finished, baseOrigin });
    trial.thirdPartyRequests = allNetwork.thirdParty;
    trial.cspViolations = finalDetails.harness.csp;
    trial.unhandledRejections = finalDetails.harness.rejections;
    trial.pageErrors = [...new Set([...pageErrors, ...finalDetails.harness.pageErrors])];
    trial.consoleErrors = [...consoleErrors];
    trial.expectedConsoleErrors = [...expectedConsoleErrors];

    const cspAudit = auditCsp(docHeaders, readyDetails);
    const cspHeaderAudit = auditCsp(docHeaders, null);
    trial.security = {
      headers: {
        csp: docHeaders['content-security-policy'] || '',
        contentType: docHeaders['content-type'] || '',
        cacheControl: docHeaders['cache-control'] || '',
        xContentTypeOptions: docHeaders['x-content-type-options'] || '',
        xFrameOptions: docHeaders['x-frame-options'] || '',
        referrerPolicy: docHeaders['referrer-policy'] || '',
      },
      csp: cspAudit,
      cspHeaderChecks: cspHeaderAudit.checks,
      wasmUnsafeEval: {
        present: cspAudit.scriptSrc.includes("'wasm-unsafe-eval'"),
        unsafeEvalPresent: /'unsafe-eval'/.test(cspAudit.csp),
        ...CSP_NOTE,
      },
    };

    const failures = [];
    const warnings = [];
    const checkMetric = (name, value) => {
      if (value > FAIL_MS) failures.push(`${name} ${value}ms > ${FAIL_MS}ms hard limit`);
      else if (value > TARGET_MS) warnings.push(`${name} ${value}ms > ${TARGET_MS}ms target`);
    };
    checkMetric('readyMs', trial.readyMs);
    checkMetric('interactiveMs', trial.interactiveMs);
    if (!trial.wasm) failures.push('no .wasm request observed during first-screen load');
    else if (trial.wasm.mimeType !== 'application/wasm') failures.push(`wasm MIME is ${trial.wasm.mimeType}`);
    if (trial.thirdPartyRequests.length > 0) failures.push(`third-party requests observed: ${JSON.stringify(trial.thirdPartyRequests)}`);
    // Enforce every CSP/header/DOM check, including the live inline-script and
    // WebGL2 assertions (no skipped checks: a failure is recorded and fails the
    // trial).
    for (const check of cspAudit.checks) {
      if (!check.ok) failures.push(`CSP/page check failed: ${check.name} (${check.detail})`);
    }
    if (finalDetails.harness.csp.length > 0) failures.push(`CSP violations: ${JSON.stringify(finalDetails.harness.csp)}`);
    if (trial.pageErrors.length > 0) failures.push(`page errors: ${JSON.stringify(trial.pageErrors)}`);
    if (trial.consoleErrors.length > 0) failures.push(`console errors: ${JSON.stringify(trial.consoleErrors)}`);
    if (trial.unhandledRejections.length > 0) failures.push(`unhandled rejections: ${JSON.stringify(trial.unhandledRejections)}`);
    trial.failures = failures;
    trial.warnings = warnings;
    trial.ok = failures.length === 0;
    trial.error = failures.length > 0 ? failures.join('; ') : null;
    return trial;
  } catch (error) {
    trial.error = error && error.message ? error.message : String(error);
    trial.failures = [trial.error];
    trial.warnings = [];
    try {
      trial.cspViolations = (await collectPageDetails(page)).harness.csp;
    } catch (inner) { /* ignore */ }
    return trial;
  } finally {
    page.off('console', onConsole);
    page.off('pageerror', onPageError);
    await context.close().catch(() => {});
  }
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  if (args.help) {
    usage();
    return;
  }
  // playwright-core reads PLAYWRIGHT_BROWSERS_PATH when the module is loaded, so
  // point it at the preinstalled local browser cache before requiring it.
  if (!process.env.PLAYWRIGHT_BROWSERS_PATH && fs.existsSync(path.join(REPO_ROOT, '.buildenv', 'ms-playwright'))) {
    process.env.PLAYWRIGHT_BROWSERS_PATH = path.join(REPO_ROOT, '.buildenv', 'ms-playwright');
  }
  const { chromium } = loadPlaywright();
  const outPath = args.out === '-' ? '-' : path.resolve(REPO_ROOT, args.out);
  const serverLogPath = args.serverLog
    ? path.resolve(REPO_ROOT, args.serverLog)
    : (outPath === '-' ? '' : path.join(path.dirname(outPath), 'first-paint-server.log'));
  const screenshotsDir = args.screenshots ? path.resolve(REPO_ROOT, args.screenshots) : '';

  let server = null;
  let browser = null;
  let baseUrl = args.baseUrl ? args.baseUrl.replace(/\/+$/, '') : '';
  const report = {
    tool: 'measure-webui-first-paint',
    generatedAt: new Date().toISOString(),
    dist: args.dist,
    baseUrl: '',
    startedServer: false,
    viewport: VIEWPORT,
    thresholds: { targetMs: TARGET_MS, failMs: FAIL_MS },
    browser: null,
    csp: null,
    trials: [],
    summary: null,
  };
  let exitCode = 0;
  try {
    if (!baseUrl) {
      server = await startServer({ dist: args.dist, serverBin: args.serverBin, password: args.password });
      baseUrl = server.baseUrl;
      report.startedServer = true;
    }
    report.baseUrl = baseUrl;
    const baseOrigin = new URL(baseUrl).origin;

    const launchOptions = { headless: true, args: LAUNCH_ARGS };
    if (process.env.CHROMIUM_EXECUTABLE) launchOptions.executablePath = process.env.CHROMIUM_EXECUTABLE;
    try {
      browser = await chromium.launch(launchOptions);
    } catch (error) {
      throw new Error(
        `failed to launch Chromium: ${error.message} (test-only preinstalled browser; set CHROMIUM_EXECUTABLE or PLAYWRIGHT_BROWSERS_PATH)`,
      );
    }
    report.browser = {
      name: 'chromium',
      version: browser.version(),
      headless: true,
      launchArgs: LAUNCH_ARGS,
      userAgent: await (async () => {
        const context = await browser.newContext({ viewport: VIEWPORT });
        const page = await context.newPage();
        const ua = await page.evaluate(() => navigator.userAgent);
        await context.close().catch(() => {});
        return ua;
      })(),
    };

    const trials = [];
    for (let i = 1; i <= args.cold; i += 1) {
      const trial = await measureTrial({
        browser, baseUrl, baseOrigin, password: args.password, kind: 'cold', index: i, screenshotsDir,
      });
      trials.push(trial);
      const state = trial.ok ? (trial.warnings.length ? 'warn' : 'ok') : 'fail';
      console.log(
        `[first-paint] cold#${i} ${state}: ready=${trial.readyMs}ms interactive=${trial.interactiveMs}ms `
        + `wasm_transfer=${trial.wasm ? trial.wasm.transferBytes : 'n/a'}B wasm_encoded=${trial.wasm && trial.wasm.resourceTiming ? trial.wasm.resourceTiming.encodedBodySize : 'n/a'}B `
        + `wasm_cache=${trial.wasm ? trial.wasm.fromCache : 'n/a'} requests=${trial.firstScreenRequestCount} `
        + `third_party=${trial.thirdPartyRequests.length} csp_violations=${trial.cspViolations.length}`
        + (trial.error ? ` error=${trial.error}` : ''),
      );
    }
    for (let i = 1; i <= args.warm; i += 1) {
      const trial = await measureTrial({
        browser, baseUrl, baseOrigin, password: args.password, kind: 'warm', index: i, screenshotsDir,
      });
      trials.push(trial);
      const state = trial.ok ? (trial.warnings.length ? 'warn' : 'ok') : 'fail';
      console.log(
        `[first-paint] warm#${i} ${state}: ready=${trial.readyMs}ms interactive=${trial.interactiveMs}ms `
        + `wasm_transfer=${trial.wasm ? trial.wasm.transferBytes : 'n/a'}B wasm_encoded=${trial.wasm && trial.wasm.resourceTiming ? trial.wasm.resourceTiming.encodedBodySize : 'n/a'}B `
        + `wasm_cache=${trial.wasm ? trial.wasm.fromCache : 'n/a'} requests=${trial.firstScreenRequestCount} `
        + `third_party=${trial.thirdPartyRequests.length} csp_violations=${trial.cspViolations.length}`
        + (trial.error ? ` error=${trial.error}` : ''),
      );
    }
    report.trials = trials;

    const kindSummary = (kind) => {
      const subset = trials.filter((trial) => trial.kind === kind);
      const ready = subset.map((trial) => trial.readyMs).filter((value) => Number.isFinite(value));
      const interactive = subset.map((trial) => trial.interactiveMs).filter((value) => Number.isFinite(value));
      return {
        trials: subset.length,
        ok: subset.filter((trial) => trial.ok).length,
        medianReadyMs: median(ready),
        maxReadyMs: ready.length ? Math.max(...ready) : null,
        medianInteractiveMs: median(interactive),
        maxInteractiveMs: interactive.length ? Math.max(...interactive) : null,
        wasmTransferBytes: subset.map((trial) => (trial.wasm ? trial.wasm.transferBytes : null)),
        firstScreenRequestCounts: subset.map((trial) => trial.firstScreenRequestCount),
      };
    };
    const failures = [];
    const warnings = [];
    for (const trial of trials) {
      failures.push(...(trial.failures || []));
      warnings.push(...(trial.warnings || []).map((warning) => `${trial.kind}#${trial.index}: ${warning}`));
    }
    const cold = kindSummary('cold');
    const warm = kindSummary('warm');
    const result = failures.length > 0 ? 'FAIL' : (warnings.length > 0 ? 'WARN' : 'PASS');
    report.summary = {
      cold,
      warm,
      result,
      failures,
      warnings,
      cspNote: CSP_NOTE,
    };
    const firstGood = trials.find((trial) => trial.security) || trials[0];
    report.csp = firstGood ? firstGood.security : null;

    console.log(
      `[first-paint] summary: cold median ready=${cold.medianReadyMs}ms interactive=${cold.medianInteractiveMs}ms; `
      + `warm median ready=${warm.medianReadyMs}ms interactive=${warm.medianInteractiveMs}ms; `
      + `renderer=${firstGood && firstGood.webgl ? firstGood.webgl.renderer : 'n/a'}`,
    );
    if (report.csp) {
      const headerFailures = report.csp.cspHeaderChecks.filter((check) => !check.ok);
      console.log(
        `[first-paint] csp: header=${headerFailures.length === 0 ? 'ok' : 'FAIL'} `
        + `wasm-unsafe-eval=${report.csp.wasmUnsafeEval.present} unsafe-eval=${report.csp.wasmUnsafeEval.unsafeEvalPresent}`,
      );
    }
    console.log(
      `[first-paint] thresholds: target <= ${TARGET_MS}ms, fail > ${FAIL_MS}ms; `
      + `RESULT: ${result}${warnings.length ? ` (${warnings.length} warning(s))` : ''}${failures.length ? ` (${failures.length} failure(s))` : ''}`,
    );
    if (failures.length) {
      for (const failure of failures) console.error(`[first-paint][failure] ${failure}`);
      exitCode = 1;
    }
    for (const warning of warnings) console.log(`[first-paint][warning] ${warning}`);

    if (server) {
      const log = server.logText();
      if (serverLogPath) {
        fs.mkdirSync(path.dirname(serverLogPath), { recursive: true });
        fs.writeFileSync(serverLogPath, log);
      }
    }
    const json = `${JSON.stringify(report, null, 2)}\n`;
    if (outPath === '-') {
      process.stdout.write(json);
    } else {
      fs.mkdirSync(path.dirname(outPath), { recursive: true });
      fs.writeFileSync(outPath, json);
      console.log(`[first-paint] report: ${outPath}`);
    }
  } catch (error) {
    console.error(`[first-paint][error] ${error && error.message ? error.message : error}`);
    report.summary = {
      ...(report.summary || {}),
      result: 'FAIL',
      failures: [...((report.summary && report.summary.failures) || []), String(error && error.message ? error.message : error)],
    };
    try {
      if (outPath !== '-') {
        fs.mkdirSync(path.dirname(outPath), { recursive: true });
        fs.writeFileSync(outPath, `${JSON.stringify(report, null, 2)}\n`);
      }
    } catch (inner) { /* ignore */ }
    exitCode = 1;
  } finally {
    if (browser) await browser.close().catch(() => {});
    if (server) await server.stop().catch(() => {});
  }
  process.exitCode = exitCode;
}

main().catch((error) => {
  console.error(`[first-paint][error] ${error && error.stack ? error.stack : error}`);
  process.exitCode = 1;
});
