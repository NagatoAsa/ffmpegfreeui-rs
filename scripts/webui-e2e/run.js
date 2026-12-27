#!/usr/bin/env node
'use strict';

// Purpose-built Playwright runner for the WebUI end-to-end suites.
//
// `scripts/web-e2e.sh` builds the e2e and production bundles, starts a real
// `ffmpegfreeui-rs-web` service with temporary data/media and invokes this file
// once per phase. Each suite gets a fresh browser context; all suites in a
// phase share the service instance. Suites export:
//   { name, phase: 'e2e' | 'prod', order, allowedConsoleErrors?, async run(ctx) }
// `ctx` exposes the page/context, the e2e state helpers, an API client, the
// check/step recorder and the evidence directories. See helpers/*.js.

const fs = require('node:fs');
const path = require('node:path');

const { loadConfig } = require('./helpers/config');
const playwrightConfig = require('./playwright.config');
const { Checker } = require('./helpers/report');
const { Ui } = require('./helpers/ui');
const { ApiClient } = require('./helpers/api');
const { HARNESS_KEY, harnessInit } = require('./helpers/harness');
const { BANNED_PHRASES, findBanned, findBannedInJson } = require('./helpers/banned');
const { runConstraints } = require('./helpers/constraints');
const { ROUTES } = require('./helpers/routes');
const { watchRequestFailures, unexpectedRequestFailures } = require('./helpers/network');

function parseArgs(argv) {
  const args = { phase: '', suites: '', shots: false, list: false, help: false };
  for (let index = 0; index < argv.length; index += 1) {
    const arg = argv[index];
    const take = (flag) => {
      const value = argv[index + 1];
      if (value === undefined || value.startsWith('--')) throw new Error(`${flag} 缺少参数`);
      index += 1;
      return value;
    };
    if (arg === '--phase') args.phase = take(arg);
    else if (arg.startsWith('--phase=')) args.phase = arg.slice('--phase='.length);
    else if (arg === '--suite' || arg === '--suites') args.suites = take(arg);
    else if (arg.startsWith('--suite=')) args.suites = arg.slice('--suite='.length);
    else if (arg.startsWith('--suites=')) args.suites = arg.slice('--suites='.length);
    else if (arg === '--shots') args.shots = true;
    else if (arg === '--list') args.list = true;
    else if (arg === '-h' || arg === '--help') args.help = true;
    else throw new Error(`未知参数：${arg}`);
  }
  return args;
}

function helpText() {
  return [
    '用法：node scripts/webui-e2e/run.js [选项]',
    '',
    '由 scripts/web-e2e.sh 调用；也可在服务已启动并设置 BASE_URL/PASSWORD/MEDIA_DIR/',
    'DATA_DIR/FFMPEG_DIR 后直接运行单个阶段/套件。',
    '',
    '选项：',
    '  --phase e2e|prod   运行阶段（默认取 E2E_PHASE，否则 e2e）',
    '  --suite a,b        只运行指定套件（默认当前阶段全部；也读取 SUITE）',
    '  --shots            保存页面截图到 SHOTS_DIR（默认 artifacts/web-e2e/shots）',
    '  --list             列出已发现套件及阶段后退出',
    '  -h, --help         显示本帮助',
    '',
    '环境变量：BASE_URL、PASSWORD、MEDIA_DIR、DATA_DIR、FFMPEG_DIR、SHOTS_DIR、',
    'PROD_DIST、E2E_DIST、WEB_E2E_EVIDENCE_DIR、E2E_RUN_ID、E2E_PHASE、SUITE、',
    'CHROMIUM_EXECUTABLE（预装 Chromium 路径；测试不下载浏览器）。',
  ].join('\n');
}

function safeName(text) {
  return String(text || 'local').replace(/[^a-zA-Z0-9._-]+/g, '-');
}

function discoverSuites() {
  const dir = path.join(__dirname, 'specs');
  if (!fs.existsSync(dir)) return [];
  const suites = [];
  for (const file of fs.readdirSync(dir).filter((name) => name.endsWith('.spec.js')).sort()) {
    const loaded = require(path.join(dir, file));
    if (!loaded || typeof loaded.name !== 'string' || !loaded.name || typeof loaded.run !== 'function') {
      throw new Error(`无效套件 ${file}：需要导出 name 与 run(ctx)`);
    }
    const phase = loaded.phase === 'prod' ? 'prod' : 'e2e';
    suites.push({
      name: loaded.name,
      phase,
      order: Number.isFinite(loaded.order) ? loaded.order : 1000,
      allowedConsoleErrors: Array.isArray(loaded.allowedConsoleErrors) ? loaded.allowedConsoleErrors : [],
      allowedRequestFailures: Array.isArray(loaded.allowedRequestFailures)
        ? loaded.allowedRequestFailures
        : [],
      run: loaded.run,
      file,
    });
  }
  const names = new Set();
  for (const suite of suites) {
    if (names.has(suite.name)) throw new Error(`套件名称重复：${suite.name}`);
    names.add(suite.name);
  }
  return suites;
}

function selectSuites(suites, phase, requestedText) {
  const requested = String(requestedText || '')
    .split(',')
    .map((name) => name.trim())
    .filter(Boolean);
  const byName = new Map(suites.map((suite) => [suite.name, suite]));
  for (const name of requested) {
    if (!byName.has(name)) {
      throw new Error(`未知套件：${name}（可用：${[...byName.keys()].join(', ')}）`);
    }
  }
  let selected = suites.filter((suite) => suite.phase === phase);
  if (requested.length > 0) {
    selected = selected.filter((suite) => requested.includes(suite.name));
  }
  selected.sort((left, right) => left.order - right.order || left.name.localeCompare(right.name));
  return selected;
}

function loadPlaywright() {
  try {
    return require('playwright-core');
  } catch (error) {
    throw new Error(
      '缺少测试依赖 playwright-core：请在 scripts/webui-e2e 执行 npm ci（锁版本 1.66.1；不会下载浏览器）。'
      + ` 原始错误：${error.message}`,
    );
  }
}

function matchesAllowedConsoleError(entry, pattern) {
  if (typeof pattern === 'function') return Boolean(pattern(entry));
  if (pattern instanceof RegExp) {
    pattern.lastIndex = 0;
    return pattern.test(entry.text);
  }
  return entry.text.includes(String(pattern));
}

async function finalChecks(ctx, {
  consoleErrors,
  pageErrors,
  requestFailures,
  allowedConsoleErrors,
  allowedRequestFailures,
  checker,
}) {
  const { ui, phase } = ctx;
  await ui.waitForFrames(1);
  checker.step('final health checks');
  const health = await ui.bootHealth();
  checker.check(
    'browser boot is healthy',
    health.hasWeb
      && health.panicked === false
      && health.bootError === null
      && health.bootStatusHidden === true,
    JSON.stringify(health),
  );
  checker.check(
    phase === 'prod' ? 'production page exposes no e2e hook' : 'e2e page exposes the e2e hook',
    phase === 'prod' ? health.e2ePresent === false : health.e2ePresent === true,
    JSON.stringify({ phase, e2ePresent: health.e2ePresent }),
  );
  checker.check(
    'no uncaught page errors',
    pageErrors.length === 0,
    JSON.stringify(pageErrors.slice(0, 5)),
  );
  const csp = await ui.cspViolations();
  checker.check('no CSP violations', csp.length === 0, JSON.stringify(csp.slice(0, 5)));
  const rejections = await ui.rejections();
  checker.check(
    'no unhandled promise rejections',
    rejections.length === 0,
    JSON.stringify(rejections.slice(0, 5)),
  );
  const unexpected = consoleErrors.filter(
    (entry) => !allowedConsoleErrors.some((pattern) => matchesAllowedConsoleError(entry, pattern)),
  );
  checker.check(
    'no unexpected console errors',
    unexpected.length === 0,
    JSON.stringify(unexpected.slice(0, 5)),
  );
  const unexpectedRequests = unexpectedRequestFailures(requestFailures, allowedRequestFailures);
  checker.check(
    'no unexpected failed network requests',
    unexpectedRequests.length === 0,
    JSON.stringify({
      allowed: requestFailures.length - unexpectedRequests.length,
      unexpected: unexpectedRequests.slice(0, 5),
    }),
  );
  const notices = await ui.observedNotices();
  const state = await ui.state().catch(() => null);
  const stateNotices = state && Array.isArray(state.notices) ? state.notices : [];
  const noticeText = JSON.stringify({ observed: notices, state: stateNotices });
  const banned = findBanned(noticeText);
  checker.check(
    'notifications contain no banned Web-only labels',
    banned.length === 0,
    JSON.stringify(banned),
  );
  if (state) {
    const stateBanned = findBannedInJson(state);
    checker.check(
      'final e2e state contains no banned Web-only labels',
      stateBanned.length === 0,
      JSON.stringify(stateBanned),
    );
  }
}

async function captureFailure({
  suite,
  phase,
  runId,
  failuresDir,
  page,
  ui,
  checker,
  consoleErrors,
  pageErrors,
  requestFailures,
  apiLog,
  failure,
}) {
  const stamp = new Date().toISOString().replace(/[:.]/g, '-');
  const dir = path.join(
    failuresDir,
    `${safeName(phase)}-${safeName(suite.name)}-${safeName(runId)}-${stamp}`,
  );
  fs.mkdirSync(dir, { recursive: true });
  const write = (name, value) => {
    try {
      fs.writeFileSync(
        path.join(dir, name),
        typeof value === 'string' ? value : JSON.stringify(value, null, 2),
      );
    } catch (error) {
      // Best-effort evidence collection.
    }
  };
  write('error.txt', `${failure.message}\n\n${failure.stack || ''}\n`);
  write('checks.json', checker.checks);
  write('console-errors.json', consoleErrors);
  write('page-errors.json', pageErrors);
  write('request-failures.json', requestFailures);
  write('api-responses.json', apiLog);
  try { write('url.txt', page.url()); } catch (error) { /* ignore */ }
  try { write('state.json', await ui.state()); } catch (error) { /* ignore */ }
  try { write('controls.json', await ui.controls()); } catch (error) { /* ignore */ }
  try { write('boot-health.json', await ui.bootHealth()); } catch (error) { /* ignore */ }
  try { write('csp-violations.json', await ui.cspViolations()); } catch (error) { /* ignore */ }
  try { write('observed-notices.json', await ui.observedNotices()); } catch (error) { /* ignore */ }
  try { write('dom.txt', await page.evaluate(() => document.body.innerText || '')); } catch (error) { /* ignore */ }
  try {
    await page.screenshot({ path: path.join(dir, 'failure.png'), timeout: 15000 });
  } catch (error) {
    // Page may be at about:blank or already closed.
  }
  failure.artifacts = dir;
  console.error(`[suite][失败] 失败产物：${dir}`);
}

async function runSuite({ suite, phase, runId, config, browser }) {
  const checker = new Checker(suite.name);
  const startedAt = Date.now();
  console.log(`\n[suite] ${suite.name}（阶段 ${phase}）`);
  const context = await browser.newContext({ viewport: config.viewport });
  await context.addInitScript(harnessInit, HARNESS_KEY);
  const page = await context.newPage();
  page.setDefaultTimeout(config.actionTimeoutMs);
  page.setDefaultNavigationTimeout(config.navigationTimeoutMs);
  const consoleErrors = [];
  const pageErrors = [];
  const requestFailures = watchRequestFailures(page);
  const apiLog = [];
  page.on('console', (message) => {
    if (message.type() === 'error') {
      consoleErrors.push({ text: message.text(), url: page.url(), at: Date.now() });
    }
  });
  page.on('pageerror', (error) => {
    pageErrors.push({
      message: String((error && (error.stack || error.message)) || error),
      url: page.url(),
    });
  });
  page.on('response', (response) => {
    try {
      if (response.url().includes('/api/') && apiLog.length < 500) {
        apiLog.push({
          method: response.request().method(),
          url: response.url(),
          status: response.status(),
        });
      }
    } catch (error) {
      // Best-effort request log.
    }
  });

  const ui = new Ui({
    page,
    config,
    shotsDir: config.shotsDir,
    shotsEnabled: config.shots,
  });
  const api = new ApiClient(config.baseUrl);
  const ctx = {
    config,
    phase,
    suite: suite.name,
    runId,
    baseUrl: config.baseUrl,
    password: config.password,
    mediaDir: config.mediaDir,
    dataDir: config.dataDir,
    ffmpegDir: config.ffmpegDir,
    ffmpegFixtureDir: config.ffmpegFixtureDir,
    repoRoot: config.repoRoot,
    prodDist: config.prodDist,
    e2eDist: config.e2eDist,
    logsDir: config.logsDir,
    shotsDir: config.shotsDir,
    resultsDir: config.resultsDir,
    failuresDir: config.failuresDir,
    shots: config.shots,
    page,
    context,
    browser,
    api,
    ui,
    checker,
    check: (name, condition, detail) => checker.check(name, condition, detail),
    step: (name) => checker.step(name),
    shot: (name) => ui.shot(name),
    banned: { BANNED_PHRASES, findBanned, findBannedInJson },
    constraints: { run: (args, label) => runConstraints(ctx, args, label) },
    routes: ROUTES,
  };

  let failure = null;
  try {
    await suite.run(ctx);
    await finalChecks(ctx, {
      consoleErrors,
      pageErrors,
      requestFailures,
      allowedConsoleErrors: suite.allowedConsoleErrors,
      allowedRequestFailures: suite.allowedRequestFailures,
      checker,
    });
  } catch (error) {
    failure = {
      message: error && error.message ? error.message : String(error),
      stack: error && error.stack ? error.stack : '',
      checkName: error && error.checkName ? error.checkName : null,
    };
    if (failure.checkName === null) {
      checker.checks.push({
        name: 'unexpected error',
        ok: false,
        detail: failure.message.slice(0, 4000),
        step: checker.currentStep,
      });
    }
    console.error(`[suite][失败] ${suite.name}: ${failure.message}`);
    await captureFailure({
      suite,
      phase,
      runId,
      failuresDir: config.failuresDir,
      page,
      ui,
      checker,
      consoleErrors,
      pageErrors,
      requestFailures,
      apiLog,
      failure,
    });
  } finally {
    await context.close().catch(() => {});
  }

  const passed = checker.checks.filter((entry) => entry.ok).length;
  const failed = checker.checks.filter((entry) => !entry.ok).length;
  const durationMs = Date.now() - startedAt;
  console.log(
    `[suite] ${suite.name}：${passed}/${checker.checks.length} 通过，失败 ${failed}，耗时 ${(durationMs / 1000).toFixed(1)}s`,
  );
  return {
    name: suite.name,
    phase: suite.phase,
    file: suite.file,
    durationMs,
    passed,
    failed,
    checks: checker.checks,
    error: failure,
    screenshots: ui.screenshots,
    requestFailures,
  };
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  if (args.help) {
    console.log(helpText());
    return;
  }
  const suites = discoverSuites();
  if (args.list) {
    for (const suite of suites.sort((left, right) => left.phase.localeCompare(right.phase) || left.order - right.order || left.name.localeCompare(right.name))) {
      console.log(`${suite.phase}\t${String(suite.order).padStart(4, '0')}\t${suite.name}\t${suite.file}`);
    }
    return;
  }

  const fileConfig = loadConfig();
  const config = { ...playwrightConfig, ...fileConfig };
  if (args.shots) config.shots = true;
  const phase = args.phase || config.phase || 'e2e';
  if (!['e2e', 'prod'].includes(phase)) {
    throw new Error(`未知阶段：${phase}（只支持 e2e 或 prod）`);
  }
  config.phase = phase;
  const runId = config.runId || `${phase}-${Date.now()}`;
  config.runId = runId;
  const selected = selectSuites(suites, phase, args.suites || config.suiteFilter);
  if (selected.length === 0) {
    console.log(`[web-e2e] 阶段 ${phase} 没有可运行套件`);
    return;
  }
  if (!config.baseUrl) throw new Error('缺少 BASE_URL');
  if (!config.password) throw new Error('缺少 PASSWORD');
  if (!config.mediaDir || !fs.existsSync(config.mediaDir)) {
    throw new Error(`MEDIA_DIR 不存在：${config.mediaDir || '(empty)'}`);
  }
  if (!config.ffmpegDir) throw new Error('缺少 FFMPEG_DIR');
  for (const dir of [config.resultsDir, config.failuresDir, config.logsDir]) {
    fs.mkdirSync(dir, { recursive: true });
  }

  const { chromium } = loadPlaywright();
  const launchOptions = { headless: config.headless !== false, args: config.launchArgs };
  if (config.chromiumExecutable) launchOptions.executablePath = config.chromiumExecutable;
  let browser;
  try {
    browser = await chromium.launch(launchOptions);
  } catch (error) {
    throw new Error(
      `启动 Chromium 失败：${error.message}\n`
      + '测试只使用预装 Chromium（不下载浏览器）；请设置 CHROMIUM_EXECUTABLE 或 PLAYWRIGHT_BROWSERS_PATH。',
    );
  }

  const startedAt = new Date();
  const results = [];
  try {
    for (const suite of selected) {
      const result = await runSuite({ suite, phase, runId, config, browser });
      results.push(result);
      if (result.error) {
        if (process.env.E2E_CONTINUE_ON_FAILURE !== '1') break;
      }
    }
  } finally {
    await browser.close().catch(() => {});
  }
  const finishedAt = new Date();
  const checks = results.reduce((sum, result) => sum + result.checks.length, 0);
  const passed = results.reduce((sum, result) => sum + result.passed, 0);
  const failed = results.reduce((sum, result) => sum + result.failed, 0);
  const failures = results.filter((result) => result.error).length;
  const summary = {
    phase,
    runId,
    baseUrl: config.baseUrl,
    startedAt: startedAt.toISOString(),
    finishedAt: finishedAt.toISOString(),
    durationMs: finishedAt.getTime() - startedAt.getTime(),
    viewport: config.viewport,
    shots: config.shots,
    suites: results,
    totals: {
      suites: results.length,
      checks,
      passed,
      failed,
      failures,
    },
  };
  const resultFile = path.join(config.resultsDir, `${safeName(phase)}-${safeName(runId)}.json`);
  fs.writeFileSync(resultFile, `${JSON.stringify(summary, null, 2)}\n`);
  fs.writeFileSync(
    path.join(config.resultsDir, `${safeName(phase)}-latest.json`),
    `${JSON.stringify(summary, null, 2)}\n`,
  );
  console.log(
    `\n[web-e2e] 阶段 ${phase}：套件 ${results.length}，断言 ${passed}/${checks} 通过，失败 ${failed}，耗时 ${(summary.durationMs / 1000).toFixed(1)}s`,
  );
  console.log(`[web-e2e] 结果：${resultFile}`);
  if (failures > 0 || failed > 0) process.exitCode = 1;
}

main().catch((error) => {
  console.error(`[web-e2e][错误] ${error && error.message ? error.message : error}`);
  process.exitCode = 1;
});
