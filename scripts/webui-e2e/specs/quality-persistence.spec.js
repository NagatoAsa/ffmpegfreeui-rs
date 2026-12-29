'use strict';

// Web quality-page persistence (v0.11.3 D phase) and complete head/tail input
// interaction coverage.
//
// The shared e2e service supplies the API/blocked/restart/404 scenarios and
// uses DATA_DIR/QualityPage.json directly (backed up and restored). The real
// quality-engine run, per-frame curve, active-run attach and guard scenarios
// use a disposable secondary instance of the same release binary/WASM bundle
// with a synthetic /proc/meminfo (see helpers/quality-fixture.js) so the Q-01
// memory budget does not reject the tiny fixtures on an over-committed host.

const fs = require('node:fs');
const path = require('node:path');

const { loginViaUi } = require('../helpers/flows');
const {
  ApiClient,
  ensureFfmpegConfigured,
  waitFor,
  sleep,
} = require('../helpers/api');
const { restartE2eServer } = require('../helpers/service');
const { startQualityFixtureServer } = require('../helpers/quality-fixture');
const { findBannedInJson } = require('../helpers/banned');
const { EVENTSOURCE_ABORT_PATTERN, NAVIGATION_ABORT_PATTERNS } = require('../helpers/network');

const QUALITY_PAGE_PATH = '/api/v1/quality/page';
const QUALITY_PAGE_CONFIG_PATH = '/api/v1/quality/page/config';
const QUALITY_PAGE_CLEAR_PATH = '/api/v1/quality/page/clear';
const QUALITY_PAGE_REMOVE_PATH = '/api/v1/quality/page/remove';
const QUALITY_RUN_PATH = '/api/v1/tools/quality/run';

const LOAD_FAILED_PREFIX = '读取质量评测页面状态失败';
const BLOCKED_WRITE_MESSAGE = '质量评测页面状态文件损坏或版本不兼容，已保留原文件并暂停自动保存。';
const CONFIG_SAVE_ACTIVE_MESSAGE = '质量评测正在运行，暂不能保存页面配置';
const CLEAR_ACTIVE_MESSAGE = '质量评测正在运行，暂不能清除页面记录';
const SECOND_RUN_MESSAGE = '已有质量评测正在运行';

const OLD_FALLBACK_PATTERN = /(不支持持久化|无持久化|不持久化|无法持久化|旧服务端|未启用.{0,6}持久化)/;

const CONFIG_KEYS = [
  'reference',
  'candidates',
  'head',
  'tail',
  'metric_flags',
  'sampling_flags',
  'thresholds',
  'trim_edges',
  'trim_outliers',
  'pool_index',
  'subsample_index',
  'model',
  'local_models',
  'chart_metric',
];

function stableStringify(value) {
  if (Array.isArray(value)) return `[${value.map(stableStringify).join(',')}]`;
  if (value && typeof value === 'object') {
    const keys = Object.keys(value).sort();
    return `{${keys.map((key) => `${JSON.stringify(key)}:${stableStringify(value[key])}`).join(',')}}`;
  }
  return JSON.stringify(value);
}

function configFromDocument(document) {
  if (!document || typeof document !== 'object') return null;
  const config = {};
  for (const key of CONFIG_KEYS) {
    if (Object.prototype.hasOwnProperty.call(document, key)) config[key] = document[key];
  }
  return config;
}

function noOldFallbackText(text) {
  return !OLD_FALLBACK_PATTERN.test(String(text || ''));
}

function errorEnvelope(response) {
  return response && response.json && response.json.error ? response.json.error : null;
}

function errorDetailsReason(response) {
  const error = errorEnvelope(response);
  return error && error.details && typeof error.details.reason === 'string'
    ? error.details.reason
    : null;
}

function pageKey(value) {
  try {
    const url = new URL(value);
    return `${url.origin}${url.pathname}${url.search}`;
  } catch (error) {
    return null;
  }
}

// Chromium logs `Failed to load resource: net::ERR_FAILED` for the explicitly
// aborted quality-page GET. Only allow that exact console entry for the tested
// page URL while the network-failure injection window is open.
const networkAbortConsoleGate = (() => {
  let window = null;
  const isExactText = (entry) => Boolean(
    entry && entry.text === 'Failed to load resource: net::ERR_FAILED',
  );
  return {
    begin(pageUrl) {
      window = { pageKey: pageKey(pageUrl), startedAt: Date.now(), endedAt: null };
    },
    end({ at = Date.now(), graceMs = 1500 } = {}) {
      if (window && window.endedAt === null) window.endedAt = at + graceMs;
    },
    allow(entry) {
      if (!window || !isExactText(entry)) return false;
      if (!Number.isFinite(entry.at) || entry.at < window.startedAt) return false;
      if (window.endedAt !== null && entry.at > window.endedAt) return false;
      return pageKey(entry.url) === window.pageKey;
    },
  };
})();

module.exports = {
  name: 'quality-persistence',
  phase: 'e2e',
  order: 800,
  // Session loss after the intentional restarts (401) and the injected
  // quality-page GET / clear responses (404/405/409) are expected browser
  // network status logs; everything else must stay clean.
  allowedConsoleErrors: [
    /status of 401\b/,
    /status of 404\b/,
    /status of 405\b/,
    /status of 409\b/,
    (entry) => networkAbortConsoleGate.allow(entry),
  ],
  allowedRequestFailures: [
    EVENTSOURCE_ABORT_PATTERN,
    ...NAVIGATION_ABORT_PATTERNS,
    /\bGET\b .*\/healthz fetch net::ERR_ABORTED/,
    // The explicit network-failure injection aborts only quality page GETs.
    (entry) => {
      if (entry.method !== 'GET' || entry.failure !== 'net::ERR_FAILED') return false;
      try {
        return new URL(entry.url).pathname === QUALITY_PAGE_PATH;
      } catch (error) {
        return false;
      }
    },
  ],
  async run(ctx) {
    const {
      ui, api, page, check, step, baseUrl, config, mediaDir, dataDir, ffmpegDir, ffmpegFixtureDir,
    } = ctx;

    if (!dataDir) throw new Error('DATA_DIR is required for the quality-persistence suite');
    if (!ffmpegFixtureDir) {
      throw new Error('FFMPEG_FIXTURE_DIR is required for the quality fixture service');
    }

    const sharedInDir = path.join(mediaDir, 'in');
    const sharedClipMp4 = path.join(sharedInDir, 'clip.mp4');
    const sharedClipWebm = path.join(sharedInDir, 'clip.webm');
    for (const file of [sharedClipMp4, sharedClipWebm]) {
      if (!fs.existsSync(file)) throw new Error(`media fixture missing: ${file}`);
    }

    // Neutral throwaway root for the secondary quality fixture service. It
    // sits under the harness work directory (DATA_DIR's parent), which
    // web-e2e.sh removes on exit unless --keep is given.
    const workRoot = path.dirname(dataDir);
    const tempRoot = fs.mkdtempSync(path.join(workRoot, 'quality-e2e-'));
    const fixtureMediaRoot = path.join(tempRoot, 'media');
    const fixtureDataDir = path.join(tempRoot, 'data');
    const fixtureInDir = path.join(fixtureMediaRoot, 'in');
    const fixtureOutDir = path.join(fixtureMediaRoot, 'out');
    fs.mkdirSync(fixtureInDir, { recursive: true });
    fs.mkdirSync(fixtureOutDir, { recursive: true });
    const fixtureClipMp4 = path.join(fixtureInDir, 'clip.mp4');
    const fixtureClipWebm = path.join(fixtureInDir, 'clip.webm');
    const fixtureSecondWebm = path.join(fixtureInDir, 'second.webm');
    fs.copyFileSync(sharedClipMp4, fixtureClipMp4);
    fs.copyFileSync(sharedClipWebm, fixtureClipWebm);
    fs.copyFileSync(sharedClipWebm, fixtureSecondWebm);

    const mainPageFile = path.join(dataDir, 'QualityPage.json');
    const mainOriginalBytes = fs.existsSync(mainPageFile) ? fs.readFileSync(mainPageFile) : null;
    let mainOriginalView = null;
    let mainPageTouched = false;
    let mainRestored = true;
    let fixture = null;
    let fixtureApi = null;

    const stateNow = () => ui.state();
    const toolsOf = (state) => (state && state.tools ? state.tools : null);
    const qpOf = (state) => {
      const tools = toolsOf(state);
      return tools ? tools.quality_page : null;
    };
    const qOf = (state) => {
      const tools = toolsOf(state);
      return tools ? tools.quality : null;
    };
    const pageApi = [];
    page.on('request', (request) => {
      try {
        const url = new URL(request.url());
        if (!url.pathname.startsWith('/api/v1/')) return;
        pageApi.push({ kind: 'request', method: request.method(), path: url.pathname });
      } catch (error) { /* ignore */ }
    });
    page.on('response', (response) => {
      try {
        const url = new URL(response.url());
        if (!url.pathname.startsWith('/api/v1/')) return;
        pageApi.push({
          kind: 'response',
          method: response.request().method(),
          path: url.pathname,
          status: response.status(),
        });
      } catch (error) { /* ignore */ }
    });
    const resetPageApi = () => {
      pageApi.length = 0;
    };
    const countPageRequests = (pathname, method) => pageApi.filter(
      (entry) => entry.kind === 'request' && entry.path === pathname && (!method || entry.method === method),
    ).length;

    const waitForQualityReady = (message = 'quality page persistence did not become ready') => ui.waitForState(
      (state) => {
        if (!state || state.view !== 'app' || state.route !== 'tools/quality') return false;
        const tools = toolsOf(state);
        const qp = qpOf(state);
        return Boolean(
          tools
          && tools.capabilities
          && tools.capabilities.loaded === true
          && qp
          && qp.load
          && qp.load.state === 'ready',
        );
      },
      { timeout: 30000, message },
    );
    const waitForPageFailed = (fragment, message) => ui.waitForState(
      (state) => {
        const qp = qpOf(state);
        return Boolean(
          qp
          && qp.load
          && qp.load.state === 'failed'
          && typeof qp.load.error === 'string'
          && qp.load.error.includes(fragment),
        );
      },
      { timeout: 15000, message },
    );
    const waitForPageError = (fragment, message) => ui.waitForState(
      (state) => {
        const qp = qpOf(state);
        return Boolean(qp && typeof qp.error === 'string' && qp.error.includes(fragment));
      },
      { timeout: 15000, message },
    );
    const waitForConfig = (predicate, message) => ui.waitForState(
      (state) => {
        const qp = qpOf(state);
        return Boolean(
          qp
          && qp.load
          && qp.load.state === 'ready'
          && !qp.saving
          && !qp.save_pending
          && qp.config
          && predicate(qp.config),
        );
      },
      { timeout: 20000, message },
    );
    const waitForRunDone = ({
      runId = null, previousRunId = null, expectedFiles, timeout = 30000, message,
    }) => ui.waitForState(
      (state) => {
        const q = qOf(state);
        const qp = qpOf(state);
        if (!q || !qp || !q.run_id) return false;
        if (runId !== null && q.run_id !== runId) return false;
        if (runId === null && q.run_id === previousRunId) return false;
        if (q.finished !== true || q.running !== false || q.cancelled !== false) return false;
        if (!Array.isArray(q.cells) || q.cells.length !== expectedFiles) return false;
        if (!q.cells.every((cell) => cell.state === 'done' && cell.frames > 0)) return false;
        const load = qp.load || {};
        return load.state === 'ready' && load.active_run_id === null && load.evaluation_run_id === q.run_id;
      },
      { timeout, message: message || 'quality run did not finish' },
    );
    const settleQualityRoute = async () => {
      await ui.waitForState(
        (state) => Boolean(
          state
          && (
            (state.view === 'login' && state.auth && state.auth.session_checked === true)
            || (state.view === 'app' && state.route === 'tools/quality')
          )
        ),
        { timeout: 30000, message: 'quality route did not settle (login/app)' },
      );
      let state = await stateNow();
      if (state && state.view === 'login') {
        state = await loginViaUi(ui, ctx.password, { expectRoute: 'tools/quality' });
      }
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'tools/quality'),
        { timeout: 30000, message: 'quality page did not reach the app view' },
      );
      return state;
    };
    const openQualityPage = async (targetBase) => {
      await page.goto(`${targetBase}/?page=tools/quality`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await settleQualityRoute();
      return waitForQualityReady();
    };
    const reloadQualityPage = async () => {
      await page.reload({ waitUntil: 'load', timeout: config.navigationTimeoutMs });
      await settleQualityRoute();
      return waitForQualityReady();
    };
    const typeInto = async (anchor, text) => {
      await ui.scrollControlIntoView(anchor);
      await ui.typeIntoControl(anchor, text);
      await ui.waitForFrames(4);
    };
    const clickAction = async (anchor) => {
      await ui.scrollControlIntoView(anchor);
      await ui.clickControl(anchor);
      await ui.waitForFrames(4);
    };
    const selectRow = async (index) => {
      await ui.scrollControlIntoView(`tools.quality.row.${index}`);
      await ui.clickControl(`tools.quality.row.${index}`);
      await ui.waitForFrames(3);
    };
    const waitPickerReady = async () => {
      await ui.waitForControl('file_picker.window', { timeout: 5000 });
      await ui.waitForControl('file_picker.path', { timeout: 5000 });
      await waitFor(
        async () => {
          const controls = await ui.controls();
          return controls.some((control) => control.name.startsWith('file_picker.row.'));
        },
        { timeout: 15000, message: 'file picker rows did not become ready' },
      );
    };
    const waitPickerGone = () => ui.waitForControlGone('file_picker.window', { timeout: 10000 });
    const waitPickerDir = async (dir) => {
      const expectedRows = fs.readdirSync(dir, { withFileTypes: true })
        .filter((entry) => !entry.name.startsWith('.')).length;
      await ui.waitForControl(`file_picker.row.${Math.max(0, expectedRows - 1)}`, { timeout: 15000 });
      await ui.waitForFrames(4);
    };
    const pickerRowIndex = (dir, name) => {
      const compareNames = (left, right) => {
        const a = left.toLowerCase();
        const b = right.toLowerCase();
        if (a < b) return -1;
        if (a > b) return 1;
        if (left < right) return -1;
        if (left > right) return 1;
        return 0;
      };
      const entries = fs.readdirSync(dir, { withFileTypes: true })
        .filter((entry) => !entry.name.startsWith('.'))
        .sort((left, right) => (Number(right.isDirectory()) - Number(left.isDirectory()))
          || compareNames(left.name, right.name));
      const index = entries.findIndex((entry) => entry.name === name);
      if (index < 0) {
        throw new Error(`file picker entry missing: ${name}; entries=${JSON.stringify(entries.map((entry) => entry.name))}`);
      }
      return index;
    };
    const pickCandidates = async (names) => {
      // Let the page settle after a remove/remove-all reflow before opening the
      // picker; the first click after a row removal can be consumed by egui
      // (same picker-reflow interaction class), so retry the open action once.
      await ui.waitForFrames(8);
      await ui.scrollControlIntoView('tools.quality.candidates_pick');
      await ui.clickControl('tools.quality.candidates_pick');
      const pickerOpened = await waitFor(
        async () => (await ui.controls()).some((control) => control.name === 'file_picker.window'),
        { timeout: 2500, message: 'candidates picker did not open on the first click' },
      ).then(() => true).catch(() => false);
      if (!pickerOpened) {
        await ui.clickControl('tools.quality.candidates_pick');
      }
      await waitPickerReady();
      await ui.typeIntoControl('file_picker.path', fixtureInDir);
      await ui.clickControl('file_picker.goto');
      await waitPickerDir(fixtureInDir);
      for (let index = 0; index < names.length; index += 1) {
        const row = pickerRowIndex(fixtureInDir, names[index]);
        if (index === 0) {
          await ui.clickControl(`file_picker.row.${row}`);
        } else {
          // The picker reflows after the first selection; use the settled
          // control point so the modifier click lands on the row after reflow.
          const point = await ui.settledControlPoint(`file_picker.row.${row}`);
          await page.keyboard.down('Control');
          try {
            await page.mouse.click(point.x, point.y);
          } finally {
            await page.keyboard.up('Control');
          }
        }
        await ui.waitForFrames(2);
      }
      await ui.clickControl('file_picker.confirm');
      await waitPickerGone();
      await ui.waitForFrames(2);
    };
    const readFixturePageFile = () => {
      const file = path.join(fixtureDataDir, 'QualityPage.json');
      const text = fs.readFileSync(file, 'utf8');
      return { file, text, document: JSON.parse(text) };
    };
    const fixturePageView = async () => {
      const response = await fixtureApi.request('GET', QUALITY_PAGE_PATH);
      if (response.status !== 200 || !response.json) {
        throw new Error(`fixture GET quality page failed: ${response.status} ${String(response.text).slice(0, 200)}`);
      }
      return response.json;
    };
    const configMatchesExpected = (cfg) => Boolean(
      cfg
      && cfg.reference === fixtureClipMp4
      && Array.isArray(cfg.candidates)
      && cfg.candidates.length === 1
      && cfg.candidates[0] === fixtureClipWebm
      && cfg.head === '00:00:00.500'
      && cfg.tail === '00:00:01.500'
      && Array.isArray(cfg.metric_flags)
      && JSON.stringify(cfg.metric_flags) === JSON.stringify([false, true, false, false])
      && Array.isArray(cfg.sampling_flags)
      && JSON.stringify(cfg.sampling_flags) === JSON.stringify([false, false, false, false]),
    );

    const serverBin = process.env.WEB_E2E_SERVER_BIN
      || path.join(ctx.repoRoot, 'target', 'release', 'ffmpegfreeui-rs-web');
    const staticDir = ctx.e2eDist || path.join(ctx.repoRoot, 'web', 'dist-e2e');
    const mainBase = baseUrl;

    try {
      step('setup: main service backup, quality fixture service and fixtures');
      const mainLogin = await api.login(ctx.password);
      check(
        'main e2e API login succeeds for the quality persistence suite',
        mainLogin.status === 200 && Boolean(mainLogin.json && mainLogin.json.csrf_token),
        String(mainLogin.status),
      );
      const mainFfmpeg = await ensureFfmpegConfigured(api, ffmpegDir);
      check(
        'main e2e service has the host FFmpeg fixture assigned',
        mainFfmpeg.configured === true,
        JSON.stringify(mainFfmpeg.state && mainFfmpeg.state.feature_assignments),
      );
      const originalViewRes = await api.request('GET', QUALITY_PAGE_PATH);
      mainOriginalView = originalViewRes.status === 200 && originalViewRes.json
        ? originalViewRes.json
        : null;
      check(
        'main service quality page GET is available before restart scenarios',
        originalViewRes.status === 200 && mainOriginalView !== null,
        `${originalViewRes.status} ${String(originalViewRes.text).slice(0, 160)}`,
      );

      fixture = await startQualityFixtureServer({
        serverBin,
        staticDir,
        ffmpegFixtureDir,
        tempRoot,
        mediaRoot: fixtureMediaRoot,
        dataDir: fixtureDataDir,
        password: ctx.password,
      });
      fixtureApi = new ApiClient(fixture.baseUrl);
      const fixtureLogin = await fixtureApi.login(ctx.password);
      check(
        'quality fixture service logs in through the API',
        fixtureLogin.status === 200 && Boolean(fixtureLogin.json && fixtureLogin.json.csrf_token),
        `${fixtureLogin.status} bwrap=${fixture.useBwrap}`,
      );
      const fixtureFfmpeg = await ensureFfmpegConfigured(fixtureApi, ffmpegFixtureDir);
      const fixtureInitialView = await fixturePageView();
      check(
        'quality fixture service uses the real FFmpeg fixture with a clean empty quality page',
        fixtureFfmpeg.configured === true
          && fixtureInitialView.document === null
          && fixtureInitialView.blocked === null
          && fixtureInitialView.active_run_id === null
          && fixtureInitialView.evaluation_run_id === null
          && !fs.existsSync(path.join(fixtureDataDir, 'QualityPage.json')),
        JSON.stringify({
          configured: fixtureFfmpeg.configured,
          initial: fixtureInitialView,
          page_file_exists: fs.existsSync(path.join(fixtureDataDir, 'QualityPage.json')),
          bwrap: fixture.useBwrap,
        }),
      );

      step('quality page: full input interaction (reference, picker candidate, head/tail, metrics) and config save');
      await openQualityPage(fixture.baseUrl);
      await ui.waitForControl('tools.quality.reference');
      await ui.waitForControl('tools.quality.candidates_pick');
      await ui.waitForControl('tools.quality.head');
      await ui.waitForControl('tools.quality.tail');
      await ui.waitForControl('tools.quality.metric_0');
      await ui.waitForControl('tools.quality.metric_1');
      await ui.waitForControl('tools.quality.metric_2');
      await ui.waitForControl('tools.quality.metric_3');
      await ui.waitForControl('tools.quality.start');
      const emptyReadyState = await stateNow();
      const emptyTools = toolsOf(emptyReadyState);
      check(
        'quality page loads ready from the empty server page and enables start',
        emptyTools.quality_page.load.state === 'ready'
          && emptyTools.quality_page.load.document === false
          && emptyTools.quality_page.config === null
          && emptyTools.quality_page.error === null
          && emptyTools.quality_page.saving === false
          && emptyTools.quality_page.save_pending === false
          && (await ui.controls()).some((control) => control.name === 'tools.quality.start')
          && !(await ui.controls()).some((control) => control.name === 'tools.quality.start_disabled'),
        JSON.stringify({
          load: emptyTools.quality_page.load,
          config: emptyTools.quality_page.config,
          error: emptyTools.quality_page.error,
        }),
      );

      resetPageApi();
      await typeInto('tools.quality.reference', fixtureClipMp4);
      await pickCandidates(['clip.webm']);
      await typeInto('tools.quality.head', '00:00:00.500');
      await typeInto('tools.quality.tail', '00:00:01.500');
      // SSIM default is sampled; cycle to full, and switch VMAF/XPSNR off so
      // the real run stays tiny and deterministic (one 24-frame SSIM curve).
      await clickAction('tools.quality.metric_1');
      await clickAction('tools.quality.metric_2');
      await clickAction('tools.quality.metric_2');
      await clickAction('tools.quality.metric_3');
      await clickAction('tools.quality.metric_3');
      await waitForConfig(
        configMatchesExpected,
        'quality page config (reference/candidate/head/tail/metrics) was not saved',
      );
      const savedState = await stateNow();
      const savedConfig = qpOf(savedState).config;
      const savedView = await fixturePageView();
      const savedFile = readFixturePageFile();
      const savedDocument = savedFile.document;
      check(
        'reference, picked candidate, head/tail inputs and metric toggles are saved through the page config API',
        configMatchesExpected(savedConfig)
          && savedView.document !== null
          && savedView.blocked === null
          && savedView.active_run_id === null
          && savedView.evaluation_run_id === null
          && configMatchesExpected(configFromDocument(savedView.document))
          && savedDocument.version === 4
          && configMatchesExpected(savedDocument)
          && savedDocument.evaluation
          && typeof savedDocument.evaluation === 'object'
          && countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT') >= 1
          && findBannedInJson(savedState).length === 0,
        JSON.stringify({
          stateConfig: savedConfig,
          apiDocument: savedView.document,
          fileConfig: configFromDocument(savedDocument),
          version: savedDocument.version,
          puts: countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT'),
        }),
      );

      step('quality page: refresh restores config, then a real SSIM run restores results and frames');
      resetPageApi();
      await reloadQualityPage();
      const reloadedState = await stateNow();
      const reloadedTools = toolsOf(reloadedState);
      const reloadedPage = reloadedTools.quality_page;
      const reloadedQuality = reloadedTools.quality;
      check(
        'page config (reference/candidate/head/tail/metrics) is restored after refresh without writes',
        reloadedPage.load.state === 'ready'
          && reloadedPage.load.document === true
          && reloadedPage.load.blocked === null
          && reloadedPage.load.active_run_id === null
          && reloadedPage.error === null
          && configMatchesExpected(reloadedPage.config)
          && reloadedQuality.running === false
          && reloadedQuality.finished === false
          && reloadedQuality.cancelled === false
          && !reloadedQuality.error
          && countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT') === 0
          && (await ui.controls()).some((control) => control.name === 'tools.quality.start'),
        JSON.stringify({
          load: reloadedPage.load,
          config: reloadedPage.config,
          error: reloadedPage.error,
          quality: { running: reloadedQuality.running, finished: reloadedQuality.finished, cancelled: reloadedQuality.cancelled, error: reloadedQuality.error },
          puts: countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT'),
        }),
      );

      resetPageApi();
      const runButton = await ui.waitForControl('tools.quality.start');
      check(
        'quality start button is enabled once the persisted page is loaded',
        Boolean(runButton),
        JSON.stringify((await ui.controls()).map((control) => control.name).filter((name) => name.startsWith('tools.quality.'))),
      );
      await clickAction('tools.quality.start');
      const runOneState = await waitForRunDone({
        expectedFiles: 1,
        message: 'quality SSIM run started from the page did not finish with frames',
      });
      const runOneQuality = toolsOf(runOneState).quality;
      const runOnePage = toolsOf(runOneState).quality_page;
      const runOneCell = runOneQuality.cells[0];
      const runOneId = runOneQuality.run_id;
      const runOneView = await fixturePageView();
      const runOneFile = readFixturePageFile().document;
      const runOneFileEntry = (runOneFile.evaluation && Array.isArray(runOneFile.evaluation.files))
        ? runOneFile.evaluation.files.find((entry) => entry.path === fixtureClipWebm)
        : null;
      const runOneResult = runOneFileEntry && runOneFileEntry.results
        ? runOneFileEntry.results.SSIM
        : null;
      check(
        'quality run started from the page completes with a 24-frame SSIM curve and server read-back',
        runOneQuality.run_id
          && runOneQuality.finished === true
          && runOneQuality.running === false
          && runOneQuality.cancelled === false
          && !runOneQuality.error
          && runOneCell.path === fixtureClipWebm
          && runOneCell.metric === 'ssim'
          && runOneCell.state === 'done'
          && runOneCell.frames === 24
          && runOneCell.frames_first === 0
          && runOneCell.frames_last === 23
          && runOneCell.first_frame === 12
          && runOneCell.processed_frames === 24
          && runOneCell.sampled === false
          && typeof runOneCell.summary === 'number'
          && Number.isFinite(runOneCell.summary)
          && runOnePage.load.evaluation_run_id === runOneQuality.run_id
          && runOnePage.load.active_run_id === null
          && runOnePage.error === null
          && appRunReadbackOk(runOneView, fixtureClipWebm, 24)
          && runOneFile.version === 4
          && runOneFile.evaluation
          && runOneFile.evaluation.finished === true
          && runOneFile.evaluation.running === false
          && runOneFileEntry
          && runOneFileEntry.status === 'done'
          && runOneResult
          && runOneResult.status === 'done'
          && Array.isArray(runOneResult.frames)
          && runOneResult.frames.length === 24
          && Array.isArray(runOneResult.frame_numbers)
          && runOneResult.frame_numbers.length === 24
          && runOneResult.first_frame === 12
          && runOneResult.processed_frames === 24,
        JSON.stringify({
          runId: runOneQuality.run_id,
          cell: runOneCell,
          page: runOnePage.load,
          view: runOneView,
          fileEvaluation: runOneFile.evaluation,
        }),
      );

      resetPageApi();
      await reloadQualityPage();
      const refreshedRunState = await ui.waitForState(
        (state) => {
          const q = qOf(state);
          const qp = qpOf(state);
          return Boolean(
            q
            && qp
            && q.finished === true
            && q.running === false
            && q.cancelled === false
            && Array.isArray(q.cells)
            && q.cells.length === 1
            && q.cells[0].frames === 24
            && qp.load.active_run_id === null
            && qp.load.evaluation_run_id === runOneId,
          );
        },
        { timeout: 15000, message: 'refresh did not restore the quality result and frames' },
      );
      const refreshedRunTools = toolsOf(refreshedRunState);
      const refreshedRunQuality = refreshedRunTools.quality;
      const refreshedRunPage = refreshedRunTools.quality_page;
      const refreshedCell = refreshedRunQuality.cells[0];
      const refreshedNotices = [
        ...(Array.isArray(refreshedRunState.notices) ? refreshedRunState.notices : []),
        ...(await ui.observedNotices()),
      ].map((entry) => String(entry && typeof entry === 'object' ? entry.text : entry || ''));
      check(
        'refresh restores the evaluation result and per-frame curve without stale running/cancelled state',
        refreshedRunQuality.finished === true
          && refreshedRunQuality.running === false
          && refreshedRunQuality.cancelled === false
          && !refreshedRunQuality.error
          && refreshedCell.path === fixtureClipWebm
          && refreshedCell.metric === 'ssim'
          && refreshedCell.state === 'done'
          && refreshedCell.frames === 24
          && refreshedCell.frames_first === 0
          && refreshedCell.frames_last === 23
          && refreshedCell.first_frame === 12
          && refreshedCell.processed_frames === 24
          && refreshedCell.sampled === false
          && refreshedRunPage.load.state === 'ready'
          && refreshedRunPage.load.document === true
          && refreshedRunPage.load.blocked === null
          && refreshedRunPage.load.active_run_id === null
          && refreshedRunPage.load.evaluation_run_id === runOneId
          && refreshedRunPage.load.snapshot === true
          && refreshedRunPage.error === null
          && configMatchesExpected(refreshedRunPage.config)
          && !refreshedNotices.some((text) => /已取消|评测失败|正在运行/.test(text))
          && !(await ui.controls()).some((control) => control.name === 'tools.quality.start_disabled'),
        JSON.stringify({
          cell: refreshedCell,
          load: refreshedRunPage.load,
          error: refreshedRunPage.error,
          config: refreshedRunPage.config,
          notices: refreshedNotices.slice(-6),
        }),
      );

      step('quality page: clear/remove actions, file semantics and server-authoritative failures');
      resetPageApi();
      await selectRow(0);
      await clickAction('tools.quality.clear');
      const clearedView = await waitFor(
        async () => {
          const view = await fixturePageView();
          const document = view.document;
          const entry = document
            && document.evaluation
            && Array.isArray(document.evaluation.files)
            ? document.evaluation.files.find((file) => file.path === fixtureClipWebm)
            : null;
          return entry && entry.status === 'waiting' && Object.keys(entry.results || {}).length === 0
            ? { view, document, entry }
            : null;
        },
        { timeout: 15000, message: 'clear record did not clear the server evaluation entry' },
      );
      await ui.waitForState(
        (state) => {
          const q = qOf(state);
          return Boolean(q && Array.isArray(q.cells) && q.cells.every((cell) => cell.frames === 0));
        },
        { timeout: 10000, message: 'clear record did not update the local UI cells' },
      );
      const clearedFile = readFixturePageFile().document;
      const clearedFileEntry = clearedFile.evaluation.files.find((file) => file.path === fixtureClipWebm);
      await reloadQualityPage();
      const clearedReloadState = await stateNow();
      const clearedTools = toolsOf(clearedReloadState);
      check(
        'clear record keeps candidates/config while clearing the UI, API and file record',
        clearedView.document.reference === fixtureClipMp4
          && Array.isArray(clearedView.document.candidates)
          && clearedView.document.candidates.includes(fixtureClipWebm)
          && clearedView.document.head === '00:00:00.500'
          && clearedView.document.tail === '00:00:01.500'
          && clearedFile.version === 4
          && clearedFileEntry
          && clearedFileEntry.status === 'waiting'
          && Object.keys(clearedFileEntry.results || {}).length === 0
          && clearedTools.quality_page.load.state === 'ready'
          && clearedTools.quality_page.error === null
          && configMatchesExpected(clearedTools.quality_page.config)
          && clearedTools.quality.cancelled === false
          && clearedTools.quality.cells.every((cell) => cell.frames === 0),
        JSON.stringify({
          view: clearedView.document,
          fileEntry: clearedFileEntry,
          state: {
            load: clearedTools.quality_page.load,
            config: clearedTools.quality_page.config,
            cells: clearedTools.quality.cells,
          },
        }),
      );

      resetPageApi();
      await clickAction('tools.quality.start');
      await waitForRunDone({
        expectedFiles: 1,
        message: 'second quality run before remove did not finish',
      });
      await selectRow(0);
      await clickAction('tools.quality.remove');
      const removedView = await waitFor(
        async () => {
          const view = await fixturePageView();
          const document = view.document;
          const candidates = Array.isArray(document && document.candidates) ? document.candidates : null;
          const files = document && document.evaluation && Array.isArray(document.evaluation.files)
            ? document.evaluation.files
            : null;
          return candidates && !candidates.includes(fixtureClipWebm)
            && files && !files.some((file) => file.path === fixtureClipWebm)
            ? { view, document }
            : null;
        },
        { timeout: 15000, message: 'remove file did not remove candidate and record from the server page' },
      );
      await ui.waitForControlGone('tools.quality.row.0', { timeout: 10000 });
      const removedFile = readFixturePageFile().document;
      await reloadQualityPage();
      const removedReloadState = await stateNow();
      const removedTools = toolsOf(removedReloadState);
      check(
        'remove file deletes the candidate and its record from config, file and UI',
        removedView.document.reference === fixtureClipMp4
          && removedView.document.head === '00:00:00.500'
          && removedView.document.tail === '00:00:01.500'
          && Array.isArray(removedView.document.candidates)
          && removedView.document.candidates.length === 0
          && removedFile.version === 4
          && Array.isArray(removedFile.candidates)
          && removedFile.candidates.length === 0
          && Array.isArray(removedFile.evaluation.files)
          && removedFile.evaluation.files.length === 0
          && removedTools.quality_page.load.state === 'ready'
          && removedTools.quality_page.error === null
          && removedTools.quality_page.config
          && Array.isArray(removedTools.quality_page.config.candidates)
          && removedTools.quality_page.config.candidates.length === 0
          && Array.isArray(removedTools.quality.cells)
          && removedTools.quality.cells.length === 0
          && (await ui.controls()).every((control) => control.name !== 'tools.quality.row.0'),
        JSON.stringify({
          view: removedView.document,
          file: removedFile,
          state: {
            config: removedTools.quality_page.config,
            cells: removedTools.quality.cells,
            load: removedTools.quality_page.load,
          },
        }),
      );

      step('quality page: clear-all/remove-all and failure paths');
      await pickCandidates(['clip.webm', 'second.webm']);
      await waitForConfig(
        (cfg) => Array.isArray(cfg.candidates)
          && cfg.candidates.length === 2
          && cfg.candidates.includes(fixtureClipWebm)
          && cfg.candidates.includes(fixtureSecondWebm),
        'adding two candidates after remove did not save the page config',
      );
      await clickAction('tools.quality.start');
      const multiRunState = await waitForRunDone({
        expectedFiles: 2,
        message: 'two-candidate quality run did not finish with both frames restored',
      });
      const multiRunQuality = toolsOf(multiRunState).quality;
      check(
        'two-candidate quality run completes with per-candidate 24-frame curves',
        multiRunQuality.cells.length === 2
          && multiRunQuality.cells.every((cell) => cell.state === 'done' && cell.frames === 24 && cell.frames_first === 0 && cell.frames_last === 23 && cell.processed_frames === 24 && cell.sampled === false)
          && multiRunQuality.cells.some((cell) => cell.path === fixtureClipWebm)
          && multiRunQuality.cells.some((cell) => cell.path === fixtureSecondWebm),
        JSON.stringify(multiRunQuality.cells),
      );

      // CSRF failure path: wrong token is rejected, the server page and disk
      // file stay authoritative and untouched.
      const csrfBefore = fs.readFileSync(path.join(fixtureDataDir, 'QualityPage.json'));
      const csrfResponse = await fixtureApi.request('POST', QUALITY_PAGE_CLEAR_PATH, {
        body: { path: fixtureClipWebm },
        csrf: 'wrong',
      });
      const csrfAfter = fs.readFileSync(path.join(fixtureDataDir, 'QualityPage.json'));
      const csrfError = errorEnvelope(csrfResponse);
      const csrfView = await fixturePageView();
      const csrfEntry = csrfView.document.evaluation.files.find((file) => file.path === fixtureClipWebm);
      check(
        'clear with an invalid CSRF token is rejected (403) and the record/file remain intact',
        csrfResponse.status === 403
          && csrfError
          && csrfError.code === 'csrf_failed'
          && csrfBefore.equals(csrfAfter)
          && csrfEntry
          && csrfEntry.status === 'done'
          && csrfEntry.results
          && csrfEntry.results.SSIM
          && Array.isArray(csrfEntry.results.SSIM.frames)
          && csrfEntry.results.SSIM.frames.length === 24,
        JSON.stringify({
          status: csrfResponse.status,
          error: csrfError,
          entryStatus: csrfEntry && csrfEntry.status,
          frames: csrfEntry && csrfEntry.results && csrfEntry.results.SSIM
            ? csrfEntry.results.SSIM.frames.length
            : null,
        }),
      );

      // 409 failure path via route injection: the local UI clears first, the
      // host surfaces the server message, then re-reads the page and restores
      // the authoritative record (with frames). A delayed page GET keeps the
      // error observable before the reload clears it.
      const pageGetPattern = '**/api/v1/quality/page';
      const clearPattern = '**/api/v1/quality/page/clear';
      let holdPageGet = true;
      const holdGetHandler = async (route) => {
        if (route.request().method() !== 'GET') {
          await route.continue();
          return;
        }
        if (holdPageGet) await sleep(1200);
        await route.continue();
      };
      const clearConflictHandler = async (route) => {
        if (route.request().method() !== 'POST') {
          await route.continue();
          return;
        }
        await route.fulfill({
          status: 409,
          contentType: 'application/json',
          body: JSON.stringify({
            error: {
              code: 'conflict',
              message: CLEAR_ACTIVE_MESSAGE,
              details: { reason: 'quality_run_active' },
            },
          }),
        });
      };
      let clearErrorState = null;
      let clearConflictRecovered = null;
      try {
        await page.route(pageGetPattern, holdGetHandler);
        await page.route(clearPattern, clearConflictHandler);
        await selectRow(0);
        await clickAction('tools.quality.clear');
        clearErrorState = await waitForPageError(
          CLEAR_ACTIVE_MESSAGE,
          'injected 409 clear failure did not surface the server message',
        );
        clearConflictRecovered = await ui.waitForState(
          (state) => {
            const q = qOf(state);
            const qp = qpOf(state);
            if (!qp || qp.load.state !== 'ready' || qp.error !== null) return false;
            if (!q || !Array.isArray(q.cells)) return false;
            return q.cells.some((cell) => cell.path === fixtureClipWebm && cell.frames === 24)
              && q.cells.some((cell) => cell.path === fixtureSecondWebm && cell.frames === 24);
          },
          { timeout: 15000, message: 'server-authoritative reload after 409 clear did not restore the records' },
        );
      } finally {
        holdPageGet = false;
        await page.unroute(clearPattern, clearConflictHandler).catch(() => {});
        await page.unroute(pageGetPattern, holdGetHandler).catch(() => {});
      }
      const conflictView = await fixturePageView();
      const conflictEntry = conflictView.document.evaluation.files.find((file) => file.path === fixtureClipWebm);
      check(
        'failed clear (409) displays the server error and re-reads the page so the server stays authoritative',
        clearErrorState
          && qpOf(clearErrorState).error === CLEAR_ACTIVE_MESSAGE
          && clearConflictRecovered
          && conflictEntry
          && conflictEntry.status === 'done'
          && conflictEntry.results.SSIM.frames.length === 24
          && qpOf(clearConflictRecovered).error === null,
        JSON.stringify({
          error: clearErrorState && qpOf(clearErrorState).error,
          recovered: clearConflictRecovered
            ? {
              error: qpOf(clearConflictRecovered).error,
              cells: qOf(clearConflictRecovered).cells,
            }
            : null,
          serverEntryStatus: conflictEntry && conflictEntry.status,
        }),
      );

      resetPageApi();
      await clickAction('tools.quality.clear_all');
      const clearAllView = await waitFor(
        async () => {
          const view = await fixturePageView();
          const document = view.document;
          const files = document && document.evaluation && Array.isArray(document.evaluation.files)
            ? document.evaluation.files
            : null;
          return files
            && files.length === 2
            && files.every((file) => file.status === 'waiting' && Object.keys(file.results || {}).length === 0)
            ? { view, document, files }
            : null;
        },
        { timeout: 15000, message: 'clear-all did not clear all server records' },
      );
      const clearAllFile = readFixturePageFile().document;
      await reloadQualityPage();
      const clearAllReload = await stateNow();
      const clearAllTools = toolsOf(clearAllReload);
      check(
        'clear-all clears every record while keeping both candidates and the page config',
        Array.isArray(clearAllView.document.candidates)
          && clearAllView.document.candidates.length === 2
          && clearAllView.document.reference === fixtureClipMp4
          && clearAllFile.version === 4
          && Array.isArray(clearAllFile.candidates)
          && clearAllFile.candidates.length === 2
          && clearAllFile.evaluation.files.every((file) => file.status === 'waiting' && Object.keys(file.results || {}).length === 0)
          && clearAllTools.quality_page.load.state === 'ready'
          && clearAllTools.quality_page.error === null
          && clearAllTools.quality_page.config
          && clearAllTools.quality_page.config.candidates.length === 2
          && clearAllTools.quality.cells.every((cell) => cell.frames === 0),
        JSON.stringify({
          view: clearAllView.document,
          file: clearAllFile,
          state: {
            config: clearAllTools.quality_page.config,
            cells: clearAllTools.quality.cells,
          },
        }),
      );

      await clickAction('tools.quality.start');
      await waitForRunDone({
        expectedFiles: 2,
        message: 'quality run before remove-all did not finish',
      });
      await clickAction('tools.quality.remove_all');
      const removeAllView = await waitFor(
        async () => {
          const view = await fixturePageView();
          const document = view.document;
          return document
            && Array.isArray(document.candidates)
            && document.candidates.length === 0
            && document.evaluation
            && Array.isArray(document.evaluation.files)
            && document.evaluation.files.length === 0
            ? { view, document }
            : null;
        },
        { timeout: 15000, message: 'remove-all did not clear candidates and records' },
      );
      await ui.waitForControlGone('tools.quality.row.0', { timeout: 10000 });
      const removeAllFile = readFixturePageFile().document;
      await reloadQualityPage();
      const removeAllReload = await stateNow();
      const removeAllTools = toolsOf(removeAllReload);
      check(
        'remove-all clears candidates and records in the UI, API and file',
        removeAllFile.version === 4
          && removeAllFile.candidates.length === 0
          && removeAllFile.evaluation.files.length === 0
          && removeAllTools.quality_page.load.state === 'ready'
          && removeAllTools.quality_page.error === null
          && removeAllTools.quality_page.config
          && removeAllTools.quality_page.config.candidates.length === 0
          && Array.isArray(removeAllTools.quality.cells)
          && removeAllTools.quality.cells.length === 0
          && (await ui.controls()).every((control) => control.name !== 'tools.quality.row.0'),
        JSON.stringify({
          view: removeAllView.document,
          file: removeAllFile,
          state: {
            config: removeAllTools.quality_page.config,
            cells: removeAllTools.quality.cells,
          },
        }),
      );

      step('quality page: active-run guard, concurrent config save and active-run refresh attach');
      await pickCandidates(['clip.webm']);
      await waitForConfig(
        (cfg) => Array.isArray(cfg.candidates) && cfg.candidates.length === 1 && cfg.candidates[0] === fixtureClipWebm,
        'candidate added for the slow active-run scenarios was not saved',
      );
      const slowDir = path.join(tempRoot, 'fixtures', 'slow-quality');
      fs.mkdirSync(slowDir, { recursive: true });
      const realFfmpeg = path.join(ffmpegFixtureDir, 'ffmpeg');
      const realFfprobe = path.join(ffmpegFixtureDir, 'ffprobe');
      const slowFfmpeg = `#!/bin/sh\ncase " $* " in\n  *"filter_complex"*|*" -lavfi "*) sleep 10 ;;\nesac\nexec ${JSON.stringify(realFfmpeg)} "$@"\n`;
      const slowFfprobe = `#!/bin/sh\nexec ${JSON.stringify(realFfprobe)} "$@"\n`;
      fs.writeFileSync(path.join(slowDir, 'ffmpeg'), slowFfmpeg, { mode: 0o755 });
      fs.writeFileSync(path.join(slowDir, 'ffprobe'), slowFfprobe, { mode: 0o755 });
      fs.chmodSync(path.join(slowDir, 'ffmpeg'), 0o755);
      fs.chmodSync(path.join(slowDir, 'ffprobe'), 0o755);
      const ffStateRes = await fixtureApi.request('GET', '/api/v1/ffmpeg');
      if (ffStateRes.status !== 200 || !ffStateRes.json) {
        throw new Error(`fixture GET /ffmpeg failed: ${ffStateRes.status}`);
      }
      const ffState = ffStateRes.json;
      const slowAssignments = { ...ffState.feature_assignments, quality: slowDir };
      const slowDirs = [...new Set([...(ffState.custom_dirs || []), slowDir])];
      const slowSwitch = await fixtureApi.request('PUT', '/api/v1/ffmpeg/versions', {
        body: { custom_dirs: slowDirs, feature_assignments: slowAssignments },
        headers: { 'If-Match': ffState.revision },
      });
      check(
        'quality feature switches to the slow FFmpeg wrapper for active-run windows',
        [200, 204].includes(slowSwitch.status),
        `${slowSwitch.status} ${String(slowSwitch.text).slice(0, 160)}`,
      );
      await reloadQualityPage();
      await waitForConfig(
        (cfg) => Array.isArray(cfg.candidates) && cfg.candidates.length === 1 && cfg.candidates[0] === fixtureClipWebm,
        'quality page config was not restored after the slow FFmpeg switch',
      );
      resetPageApi();
      const beforeSlowState = await stateNow();
      const previousSlowRunId = qOf(beforeSlowState).run_id;
      await clickAction('tools.quality.start');
      const activeSlowState = await ui.waitForState(
        (state) => {
          const q = qOf(state);
          const qp = qpOf(state);
          return Boolean(
            q
            && qp
            && q.run_id
            && q.run_id !== previousSlowRunId
            && q.running === true
            && q.finished === false
            && qp.load.state === 'ready'
            && qp.load.active_run_id === q.run_id,
          );
        },
        { timeout: 20000, message: 'slow quality run did not become active' },
      );
      const slowRunId = qOf(activeSlowState).run_id;
      const activeConfig = qpOf(activeSlowState).config;
      const metricFlagsBefore = JSON.stringify(activeConfig.metric_flags);
      // Metric toggle is disabled while running: a click must not change the
      // saved config and no config PUT may be emitted by the page.
      await clickAction('tools.quality.metric_1');
      await ui.waitForFrames(6);
      const frozenState = await stateNow();
      const frozenConfig = qpOf(frozenState).config;
      await sleep(400);
      const activeView = await fixturePageView();
      const activeConfigBody = configFromDocument(activeView.document);
      const activeBytes = fs.readFileSync(path.join(fixtureDataDir, 'QualityPage.json'));
      const activePut = await fixtureApi.request('PUT', QUALITY_PAGE_CONFIG_PATH, {
        body: activeConfigBody,
      });
      const activeBytesAfter = fs.readFileSync(path.join(fixtureDataDir, 'QualityPage.json'));
      const secondRunRes = await fixtureApi.request('POST', QUALITY_RUN_PATH, {
        body: {
          reference: fixtureClipMp4,
          candidates: [{ path: fixtureClipWebm }],
          metrics: ['ssim'],
          head: 0.5,
          tail: 1.5,
          page_config: { ...activeConfigBody, head: '00:00:00.700' },
          preserve_existing: false,
        },
      });
      const afterSecondRunView = await fixturePageView();
      check(
        'while a quality run is active, config saves and a second run are rejected and the page config is frozen',
        JSON.stringify(frozenConfig.metric_flags) === metricFlagsBefore
          && countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT') === 0
          && activePut.status === 409
          && errorEnvelope(activePut)
          && errorEnvelope(activePut).code === 'conflict'
          && errorEnvelope(activePut).message === CONFIG_SAVE_ACTIVE_MESSAGE
          && errorDetailsReason(activePut) === 'quality_run_active'
          && activeBytes.equals(activeBytesAfter)
          && secondRunRes.status === 409
          && errorEnvelope(secondRunRes)
          && errorEnvelope(secondRunRes).code === 'conflict'
          && typeof errorEnvelope(secondRunRes).message === 'string'
          && errorEnvelope(secondRunRes).message.includes(SECOND_RUN_MESSAGE)
          && afterSecondRunView.active_run_id === slowRunId
          && afterSecondRunView.document
          && afterSecondRunView.document.head === '00:00:00.500',
        JSON.stringify({
          uiConfigUnchanged: JSON.stringify(frozenConfig.metric_flags) === metricFlagsBefore,
          uiConfigPuts: countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT'),
          putStatus: activePut.status,
          putError: errorEnvelope(activePut),
          bytesUnchanged: activeBytes.equals(activeBytesAfter),
          secondRun: {
            status: secondRunRes.status,
            error: errorEnvelope(secondRunRes),
          },
          activeRunId: afterSecondRunView.active_run_id,
        }),
      );

      // Race a config save against the run terminal: 409s while active, then
      // the first 204 after the sink finishes; the v4 file and frames stay
      // complete and the server page is the final authority.
      const raceConfig = { ...activeConfigBody, chart_metric: 1 };
      let sawConflict = false;
      let accepted = false;
      let lastStatus = 0;
      const raceDeadline = Date.now() + 25000;
      while (!accepted && Date.now() < raceDeadline) {
        const response = await fixtureApi.request('PUT', QUALITY_PAGE_CONFIG_PATH, { body: raceConfig });
        lastStatus = response.status;
        if (response.status === 409) {
          sawConflict = true;
          await sleep(120);
          continue;
        }
        if (response.status === 204) {
          accepted = true;
          break;
        }
        throw new Error(`unexpected config status during terminal race: ${response.status} ${String(response.text).slice(0, 160)}`);
      }
      const raceTerminalState = await waitForRunDone({
        runId: slowRunId,
        expectedFiles: 1,
        timeout: 20000,
        message: 'slow quality run did not finish after the config-save race',
      });
      const raceView = await fixturePageView();
      const raceFile = readFixturePageFile().document;
      const raceFileEntry = raceFile.evaluation.files.find((file) => file.path === fixtureClipWebm);
      const raceResult = raceFileEntry && raceFileEntry.results ? raceFileEntry.results.SSIM : null;
      await reloadQualityPage();
      const raceReloadState = await stateNow();
      const raceReloadTools = toolsOf(raceReloadState);
      check(
        'config saves racing the run terminal converge on a complete v4 page with frames intact',
        sawConflict
          && accepted
          && lastStatus === 204
          && raceTerminalState
          && raceFile.version === 4
          && raceFile.chart_metric === 1
          && raceFile.reference === fixtureClipMp4
          && raceFile.head === '00:00:00.500'
          && raceFile.tail === '00:00:01.500'
          && raceFile.evaluation
          && raceFile.evaluation.finished === true
          && raceFile.evaluation.running === false
          && raceFileEntry
          && raceFileEntry.status === 'done'
          && raceResult
          && Array.isArray(raceResult.frames)
          && raceResult.frames.length === 24
          && raceView.evaluation_run_id === slowRunId
          && raceView.active_run_id === null
          && raceView.document.chart_metric === 1
          && raceReloadTools.quality_page.load.state === 'ready'
          && raceReloadTools.quality_page.error === null
          && raceReloadTools.quality_page.config
          && raceReloadTools.quality_page.config.chart_metric === 1
          && raceReloadTools.quality.cells.length === 1
          && raceReloadTools.quality.cells[0].frames === 24,
        JSON.stringify({
          sawConflict,
          accepted,
          lastStatus,
          view: {
            active_run_id: raceView.active_run_id,
            evaluation_run_id: raceView.evaluation_run_id,
            chart_metric: raceView.document.chart_metric,
          },
          file: {
            version: raceFile.version,
            chart_metric: raceFile.chart_metric,
            evaluation: raceFile.evaluation,
          },
          state: {
            config: raceReloadTools.quality_page.config,
            cells: raceReloadTools.quality.cells,
            load: raceReloadTools.quality_page.load,
          },
        }),
      );

      // Clear the record from the race run so clicking start does not open
      // the overwrite-confirmation prompt.
      await clickAction('tools.quality.clear_all');
      await waitFor(
        async () => {
          const view = await fixturePageView();
          const files = view.document.evaluation.files;
          return files.length === 1
            && files[0].path === fixtureClipWebm
            && files[0].status === 'waiting'
            && Object.keys(files[0].results || {}).length === 0;
        },
        { timeout: 15000, message: 'clear before the active-attach run did not clear the record' },
      );
      await ui.waitForState(
        (state) => {
          const q = qOf(state);
          return Boolean(q && Array.isArray(q.cells) && q.cells.every((cell) => cell.frames === 0));
        },
        { timeout: 10000, message: 'clear before the active-attach run did not update the UI' },
      );
      resetPageApi();
      const beforeAttachState = await stateNow();
      const attachPreviousRunId = qOf(beforeAttachState).run_id;
      await clickAction('tools.quality.start');
      const attachActiveState = await ui.waitForState(
        (state) => {
          const q = qOf(state);
          const qp = qpOf(state);
          return Boolean(
            q
            && qp
            && q.run_id
            && q.run_id !== attachPreviousRunId
            && q.running === true
            && q.finished === false
            && qp.load.active_run_id === q.run_id,
          );
        },
        { timeout: 20000, message: 'second slow quality run did not become active before refresh' },
      );
      const attachRunId = qOf(attachActiveState).run_id;
      await page.reload({ waitUntil: 'load', timeout: config.navigationTimeoutMs });
      await settleQualityRoute();
      await waitForQualityReady('quality page did not load while a run was active');
      const attachReloadState = await ui.waitForState(
        (state) => {
          const q = qOf(state);
          const qp = qpOf(state);
          return Boolean(
            q
            && qp
            && qp.load.state === 'ready'
            && qp.load.document === true
            && qp.load.active_run_id === attachRunId
            && q.run_id === attachRunId
            && q.running === true
            && q.finished === false
            && q.cancelled === false,
          );
        },
        { timeout: 15000, message: 'refresh did not attach to the active quality run' },
      );
      const attachReloadTools = toolsOf(attachReloadState);
      const attachDoneState = await waitForRunDone({
        runId: attachRunId,
        expectedFiles: 1,
        timeout: 25000,
        message: 'attached quality run did not finish with restored frames',
      });
      const attachDoneTools = toolsOf(attachDoneState);
      const attachNotices = [
        ...(Array.isArray(attachDoneState.notices) ? attachDoneState.notices : []),
        ...(await ui.observedNotices()),
      ].map((entry) => String(entry && typeof entry === 'object' ? entry.text : entry || ''));
      check(
        'refresh while a run is active attaches to active_run_id and restores frames instead of cancelling',
        attachReloadTools.quality_page.load.active_run_id === attachRunId
          && attachReloadTools.quality.running === true
          && attachReloadTools.quality.finished === false
          && attachReloadTools.quality.cancelled === false
          && attachDoneTools.quality.running === false
          && attachDoneTools.quality.finished === true
          && attachDoneTools.quality.cancelled === false
          && !attachDoneTools.quality.error
          && attachDoneTools.quality.cells.length === 1
          && attachDoneTools.quality.cells[0].state === 'done'
          && attachDoneTools.quality.cells[0].frames === 24
          && attachDoneTools.quality.cells[0].frames_first === 0
          && attachDoneTools.quality.cells[0].frames_last === 23
          && attachDoneTools.quality.cells[0].processed_frames === 24
          && attachDoneTools.quality_page.load.active_run_id === null
          && attachDoneTools.quality_page.load.evaluation_run_id === attachRunId
          && attachDoneTools.quality_page.error === null
          && !attachNotices.some((text) => /已取消|评测失败|正在运行/.test(text)),
        JSON.stringify({
          attached: {
            runId: attachRunId,
            load: attachReloadTools.quality_page.load,
            quality: {
              running: attachReloadTools.quality.running,
              finished: attachReloadTools.quality.finished,
              cancelled: attachReloadTools.quality.cancelled,
            },
          },
          done: {
            cells: attachDoneTools.quality.cells,
            load: attachDoneTools.quality_page.load,
            error: attachDoneTools.quality_page.error,
          },
          notices: attachNotices.slice(-6),
        }),
      );

      step('quality page: remove/re-add baseline sync and in-flight config PUT ordering');
      // Removal/save-baseline regression: removing the last candidate must sync
      // the host saver baseline; otherwise re-adding the same candidate is
      // skipped as "already saved" and the server page loses it on refresh.
      await ui.waitForControl('tools.quality.row.0');
      resetPageApi();
      await selectRow(0);
      await clickAction('tools.quality.remove');
      const afterLastRemove = await waitFor(
        async () => {
          const view = await fixturePageView();
          const document = view.document;
          return document
            && Array.isArray(document.candidates)
            && document.candidates.length === 0
            && document.evaluation
            && Array.isArray(document.evaluation.files)
            && document.evaluation.files.length === 0
            ? view
            : null;
        },
        { timeout: 15000, message: 'removing the last candidate did not clear the server page' },
      );
      await ui.waitForControlGone('tools.quality.row.0', { timeout: 10000 });
      await waitForConfig(
        (cfg) => Array.isArray(cfg.candidates) && cfg.candidates.length === 0,
        'post-remove baseline config did not reach the page state',
      );
      await pickCandidates(['clip.webm']);
      await waitForConfig(
        (cfg) => Array.isArray(cfg.candidates)
          && cfg.candidates.length === 1
          && cfg.candidates[0] === fixtureClipWebm,
        're-added last candidate was not saved through the page config API',
      );
      const reAddedView = await waitFor(
        async () => {
          const view = await fixturePageView();
          const document = view.document;
          return document
            && Array.isArray(document.candidates)
            && document.candidates.length === 1
            && document.candidates[0] === fixtureClipWebm
            ? view
            : null;
        },
        { timeout: 15000, message: 're-added last candidate did not reach the server page' },
      );
      const reAddedPuts = countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT');
      const reAddedFile = readFixturePageFile().document;
      await reloadQualityPage();
      const reAddedReloadTools = toolsOf(await stateNow());
      check(
        'remove last candidate then re-add and refresh keeps the candidate (saver baseline synced)',
        afterLastRemove.document.candidates.length === 0
          && reAddedPuts >= 1
          && reAddedView.document.candidates[0] === fixtureClipWebm
          && reAddedFile.version === 4
          && Array.isArray(reAddedFile.candidates)
          && reAddedFile.candidates.length === 1
          && reAddedFile.candidates[0] === fixtureClipWebm
          && reAddedReloadTools.quality_page.load.state === 'ready'
          && reAddedReloadTools.quality_page.error === null
          && reAddedReloadTools.quality_page.saving === false
          && reAddedReloadTools.quality_page.save_pending === false
          && reAddedReloadTools.quality_page.config
          && JSON.stringify(reAddedReloadTools.quality_page.config.candidates) === JSON.stringify([fixtureClipWebm])
          && reAddedReloadTools.quality_page.config.reference === fixtureClipMp4
          && reAddedReloadTools.quality_page.config.head === '00:00:00.500'
          && reAddedReloadTools.quality_page.config.tail === '00:00:01.500'
          && reAddedReloadTools.quality_page.config.chart_metric === 1,
        JSON.stringify({
          afterLastRemove: afterLastRemove.document.candidates,
          reAddedPuts,
          reAddedView: reAddedView.document.candidates,
          reAddedFile: reAddedFile.candidates,
          reloadConfig: reAddedReloadTools.quality_page.config,
          reloadError: reAddedReloadTools.quality_page.error,
        }),
      );

      // remove-all + re-add both candidates in their original order.
      await pickCandidates(['second.webm']);
      await waitForConfig(
        (cfg) => Array.isArray(cfg.candidates)
          && cfg.candidates.length === 2
          && cfg.candidates[0] === fixtureClipWebm
          && cfg.candidates[1] === fixtureSecondWebm,
        'second candidate was not saved in the original order',
      );
      resetPageApi();
      await clickAction('tools.quality.remove_all');
      const afterAllRemove = await waitFor(
        async () => {
          const view = await fixturePageView();
          const document = view.document;
          return document
            && Array.isArray(document.candidates)
            && document.candidates.length === 0
            && document.evaluation
            && Array.isArray(document.evaluation.files)
            && document.evaluation.files.length === 0
            ? view
            : null;
        },
        { timeout: 15000, message: 'remove-all did not clear candidates and records' },
      );
      await ui.waitForControlGone('tools.quality.row.0', { timeout: 10000 });
      await waitForConfig(
        (cfg) => Array.isArray(cfg.candidates) && cfg.candidates.length === 0,
        'post-remove-all baseline config did not reach the page state',
      );
      await pickCandidates(['clip.webm', 'second.webm']);
      await waitForConfig(
        (cfg) => Array.isArray(cfg.candidates)
          && cfg.candidates.length === 2
          && cfg.candidates[0] === fixtureClipWebm
          && cfg.candidates[1] === fixtureSecondWebm,
        're-added candidates were not saved in the original order',
      );
      const reAddedAllView = await waitFor(
        async () => {
          const view = await fixturePageView();
          const document = view.document;
          return document
            && JSON.stringify(document.candidates) === JSON.stringify([fixtureClipWebm, fixtureSecondWebm])
            ? view
            : null;
        },
        { timeout: 15000, message: 're-added candidates did not reach the server page in order' },
      );
      const reAddedAllPuts = countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT');
      const reAddedAllFile = readFixturePageFile().document;
      await reloadQualityPage();
      const reAddedAllReloadTools = toolsOf(await stateNow());
      check(
        'remove-all then re-add candidates in original order and refresh keeps both candidates',
        afterAllRemove.document.candidates.length === 0
          && reAddedAllPuts >= 1
          && JSON.stringify(reAddedAllView.document.candidates) === JSON.stringify([fixtureClipWebm, fixtureSecondWebm])
          && reAddedAllFile.version === 4
          && JSON.stringify(reAddedAllFile.candidates) === JSON.stringify([fixtureClipWebm, fixtureSecondWebm])
          && reAddedAllReloadTools.quality_page.load.state === 'ready'
          && reAddedAllReloadTools.quality_page.error === null
          && reAddedAllReloadTools.quality_page.config
          && JSON.stringify(reAddedAllReloadTools.quality_page.config.candidates) === JSON.stringify([fixtureClipWebm, fixtureSecondWebm])
          && reAddedAllReloadTools.quality_page.config.reference === fixtureClipMp4
          && reAddedAllReloadTools.quality_page.config.head === '00:00:00.500'
          && reAddedAllReloadTools.quality_page.config.tail === '00:00:01.500',
        JSON.stringify({
          afterAllRemove: afterAllRemove.document.candidates,
          reAddedAllPuts,
          reAddedAllView: reAddedAllView.document.candidates,
          reAddedAllFile: reAddedAllFile.candidates,
          reloadConfig: reAddedAllReloadTools.quality_page.config,
          reloadError: reAddedAllReloadTools.quality_page.error,
        }),
      );

      // In-flight config PUT while removing/remove-all: the remove barrier must
      // wait for the old PUT, then align the baseline so the old body (which
      // still contains the removed candidates) cannot resurrect them.
      const configPutPattern = '**/api/v1/quality/page/config';
      const installConfigPutHold = () => {
        let heldBody = null;
        let holding = true;
        let releaseResolve;
        const releasePromise = new Promise((resolve) => {
          releaseResolve = resolve;
        });
        let holdDoneResolve;
        const holdDone = new Promise((resolve) => {
          holdDoneResolve = resolve;
        });
        const handler = async (route) => {
          if (route.request().method() !== 'PUT') {
            await route.continue();
            return;
          }
          const body = route.request().postData() || '';
          if (holding) {
            holding = false;
            heldBody = body;
            try {
              await releasePromise;
              await route.continue();
            } finally {
              holdDoneResolve();
            }
            return;
          }
          await route.continue();
        };
        return {
          handler,
          holdDone,
          get heldBody() {
            return heldBody;
          },
          get started() {
            return heldBody !== null;
          },
          release: () => releaseResolve(),
        };
      };
      const errorNoticeTexts = async (state) => {
        const entries = [
          ...(Array.isArray(state && state.notices) ? state.notices : []),
          ...(await ui.observedNotices()),
        ];
        return entries
          .map((entry) => String(entry && typeof entry === 'object' ? entry.text : entry || ''))
          .filter((text) => /质量评测页面状态失败|移除质量评测页面文件失败|保存质量评测页面状态失败|清除质量评测页面记录失败/.test(text));
      };

      let putHold = installConfigPutHold();
      try {
        await page.route(configPutPattern, putHold.handler);
        const beforeB1 = qpOf(await stateNow()).config;
        resetPageApi();
        // Single-click config edit starts exactly one save PUT; hold it.
        await clickAction('tools.quality.metric_0');
        await waitFor(
          () => putHold.heldBody !== null,
          { timeout: 10000, message: 'in-flight remove config PUT did not start' },
        );
        const heldB1Config = JSON.parse(putHold.heldBody);
        await selectRow(1);
        await clickAction('tools.quality.remove');
        await ui.waitForFrames(8);
        const removeRequestsWhileHeld = countPageRequests(QUALITY_PAGE_REMOVE_PATH, 'POST');
        putHold.release();
        await putHold.holdDone;
        await waitForConfig(
          (cfg) => Array.isArray(cfg.candidates)
            && cfg.candidates.length === 1
            && cfg.candidates[0] === fixtureClipWebm
            && JSON.stringify(cfg.metric_flags) === JSON.stringify(heldB1Config.metric_flags),
          'remove after an in-flight config PUT did not converge to the post-remove config',
        );
        const b1View = await fixturePageView();
        const b1File = readFixturePageFile().document;
        const b1State = await stateNow();
        const b1Tools = toolsOf(b1State);
        const b1ErrorNotices = await errorNoticeTexts(b1State);
        const b1PutResponseIndex = pageApi.findIndex((entry) => entry.kind === 'response'
          && entry.method === 'PUT'
          && entry.path === QUALITY_PAGE_CONFIG_PATH
          && entry.status === 204);
        const b1RemoveRequestIndex = pageApi.findIndex((entry) => entry.kind === 'request'
          && entry.method === 'POST'
          && entry.path === QUALITY_PAGE_REMOVE_PATH);
        await reloadQualityPage();
        const b1ReloadTools = toolsOf(await stateNow());
        check(
          'in-flight config PUT before remove never resurrects the removed candidate and page/server/file converge',
          JSON.stringify(heldB1Config.metric_flags) !== JSON.stringify(beforeB1.metric_flags)
            && heldB1Config.metric_flags[0] === true
            && JSON.stringify(heldB1Config.candidates) === JSON.stringify([fixtureClipWebm, fixtureSecondWebm])
            && removeRequestsWhileHeld === 0
            && b1PutResponseIndex >= 0
            && b1RemoveRequestIndex > b1PutResponseIndex
            && b1View.document
            && JSON.stringify(b1View.document.candidates) === JSON.stringify([fixtureClipWebm])
            && b1View.document.evaluation
            && Array.isArray(b1View.document.evaluation.files)
            && !b1View.document.evaluation.files.some((file) => file.path === fixtureSecondWebm)
            && b1View.document.reference === fixtureClipMp4
            && b1View.document.head === '00:00:00.500'
            && b1View.document.tail === '00:00:01.500'
            && JSON.stringify(b1View.document.metric_flags) === JSON.stringify(heldB1Config.metric_flags)
            && b1File.version === 4
            && JSON.stringify(b1File.candidates) === JSON.stringify([fixtureClipWebm])
            && JSON.stringify(b1File.metric_flags) === JSON.stringify(heldB1Config.metric_flags)
            && b1Tools.quality_page.load.state === 'ready'
            && b1Tools.quality_page.load.blocked === null
            && b1Tools.quality_page.error === null
            && b1Tools.quality_page.saving === false
            && b1Tools.quality_page.save_pending === false
            && b1Tools.quality_page.config
            && JSON.stringify(b1Tools.quality_page.config.candidates) === JSON.stringify([fixtureClipWebm])
            && JSON.stringify(b1Tools.quality_page.config.metric_flags) === JSON.stringify(heldB1Config.metric_flags)
            && b1Tools.quality.cells.every((cell) => cell.path !== fixtureSecondWebm)
            && b1ErrorNotices.length === 0
            && b1ReloadTools.quality_page.load.state === 'ready'
            && b1ReloadTools.quality_page.error === null
            && b1ReloadTools.quality_page.config
            && JSON.stringify(b1ReloadTools.quality_page.config.candidates) === JSON.stringify([fixtureClipWebm])
            && JSON.stringify(b1ReloadTools.quality_page.config.metric_flags) === JSON.stringify(heldB1Config.metric_flags),
          JSON.stringify({
            beforeMetricFlags: beforeB1.metric_flags,
            heldConfig: {
              candidates: heldB1Config.candidates,
              metric_flags: heldB1Config.metric_flags,
            },
            removeRequestsWhileHeld,
            b1PutResponseIndex,
            b1RemoveRequestIndex,
            b1ViewCandidates: b1View.document && b1View.document.candidates,
            b1FileCandidates: b1File.candidates,
            b1State: {
              error: b1Tools.quality_page.error,
              saving: b1Tools.quality_page.saving,
              save_pending: b1Tools.quality_page.save_pending,
              candidates: b1Tools.quality_page.config && b1Tools.quality_page.config.candidates,
            },
            b1ErrorNotices,
            reloadCandidates: b1ReloadTools.quality_page.config && b1ReloadTools.quality_page.config.candidates,
          }),
        );
      } finally {
        putHold.release();
        if (putHold.started) await putHold.holdDone.catch(() => {});
        await page.unroute(configPutPattern, putHold.handler).catch(() => {});
      }

      // remove-all similar, delaying the second config PUT of this scenario.
      await pickCandidates(['second.webm']);
      await waitForConfig(
        (cfg) => JSON.stringify(cfg.candidates) === JSON.stringify([fixtureClipWebm, fixtureSecondWebm]),
        'second candidate was not re-added for remove-all with an in-flight save',
      );
      await clickAction('tools.quality.trim_edges');
      await waitForConfig(
        (cfg) => cfg.trim_edges === true
          && JSON.stringify(cfg.candidates) === JSON.stringify([fixtureClipWebm, fixtureSecondWebm]),
        'first config PUT before remove-all did not complete',
      );
      putHold = installConfigPutHold();
      try {
        await page.route(configPutPattern, putHold.handler);
        const beforeB2 = qpOf(await stateNow()).config;
        resetPageApi();
        await clickAction('tools.quality.trim_outliers');
        await waitFor(
          () => putHold.heldBody !== null,
          { timeout: 10000, message: 'in-flight remove-all config PUT did not start' },
        );
        const heldB2Config = JSON.parse(putHold.heldBody);
        await clickAction('tools.quality.remove_all');
        await ui.waitForFrames(8);
        const removeAllRequestsWhileHeld = countPageRequests(QUALITY_PAGE_REMOVE_PATH, 'POST');
        putHold.release();
        await putHold.holdDone;
        await waitForConfig(
          (cfg) => Array.isArray(cfg.candidates)
            && cfg.candidates.length === 0
            && cfg.trim_edges === true
            && cfg.trim_outliers === true,
          'remove-all after an in-flight config PUT did not converge to the post-remove config',
        );
        const b2View = await fixturePageView();
        const b2File = readFixturePageFile().document;
        const b2State = await stateNow();
        const b2Tools = toolsOf(b2State);
        const b2ErrorNotices = await errorNoticeTexts(b2State);
        const b2PutResponseIndex = pageApi.findIndex((entry) => entry.kind === 'response'
          && entry.method === 'PUT'
          && entry.path === QUALITY_PAGE_CONFIG_PATH
          && entry.status === 204);
        const b2RemoveRequestIndex = pageApi.findIndex((entry) => entry.kind === 'request'
          && entry.method === 'POST'
          && entry.path === QUALITY_PAGE_REMOVE_PATH);
        await reloadQualityPage();
        const b2ReloadTools = toolsOf(await stateNow());
        check(
          'in-flight second config PUT before remove-all never resurrects candidates and page/server/file converge',
          beforeB2.trim_edges === true
            && beforeB2.trim_outliers === false
            && heldB2Config.trim_edges === true
            && heldB2Config.trim_outliers === true
            && JSON.stringify(heldB2Config.candidates) === JSON.stringify([fixtureClipWebm, fixtureSecondWebm])
            && removeAllRequestsWhileHeld === 0
            && b2PutResponseIndex >= 0
            && b2RemoveRequestIndex > b2PutResponseIndex
            && b2View.document
            && JSON.stringify(b2View.document.candidates) === JSON.stringify([])
            && b2View.document.evaluation
            && Array.isArray(b2View.document.evaluation.files)
            && b2View.document.evaluation.files.length === 0
            && b2View.document.reference === fixtureClipMp4
            && b2View.document.head === '00:00:00.500'
            && b2View.document.tail === '00:00:01.500'
            && b2View.document.trim_edges === true
            && b2View.document.trim_outliers === true
            && JSON.stringify(b2View.document.metric_flags) === JSON.stringify(heldB2Config.metric_flags)
            && b2File.version === 4
            && JSON.stringify(b2File.candidates) === JSON.stringify([])
            && b2File.trim_edges === true
            && b2File.trim_outliers === true
            && b2Tools.quality_page.load.state === 'ready'
            && b2Tools.quality_page.load.blocked === null
            && b2Tools.quality_page.error === null
            && b2Tools.quality_page.saving === false
            && b2Tools.quality_page.save_pending === false
            && b2Tools.quality_page.config
            && JSON.stringify(b2Tools.quality_page.config.candidates) === JSON.stringify([])
            && b2Tools.quality_page.config.trim_edges === true
            && b2Tools.quality_page.config.trim_outliers === true
            && Array.isArray(b2Tools.quality.cells)
            && b2Tools.quality.cells.length === 0
            && b2ErrorNotices.length === 0
            && b2ReloadTools.quality_page.load.state === 'ready'
            && b2ReloadTools.quality_page.error === null
            && b2ReloadTools.quality_page.config
            && JSON.stringify(b2ReloadTools.quality_page.config.candidates) === JSON.stringify([])
            && b2ReloadTools.quality_page.config.trim_edges === true
            && b2ReloadTools.quality_page.config.trim_outliers === true,
          JSON.stringify({
            beforeB2: {
              trim_edges: beforeB2.trim_edges,
              trim_outliers: beforeB2.trim_outliers,
            },
            heldConfig: {
              candidates: heldB2Config.candidates,
              trim_edges: heldB2Config.trim_edges,
              trim_outliers: heldB2Config.trim_outliers,
            },
            removeAllRequestsWhileHeld,
            b2PutResponseIndex,
            b2RemoveRequestIndex,
            b2ViewCandidates: b2View.document && b2View.document.candidates,
            b2FileCandidates: b2File.candidates,
            b2State: {
              error: b2Tools.quality_page.error,
              saving: b2Tools.quality_page.saving,
              save_pending: b2Tools.quality_page.save_pending,
              candidates: b2Tools.quality_page.config && b2Tools.quality_page.config.candidates,
              cells: b2Tools.quality.cells,
            },
            b2ErrorNotices,
            reloadCandidates: b2ReloadTools.quality_page.config && b2ReloadTools.quality_page.config.candidates,
          }),
        );
      } finally {
        putHold.release();
        if (putHold.started) await putHold.holdDone.catch(() => {});
        await page.unroute(configPutPattern, putHold.handler).catch(() => {});
      }

      await fixture.stop();
      fixture = null;
      fixtureApi = null;

      step('main service: no old-server fallback (404/405/network) and blocked corrupt/newer page files');
      const injectedGetPattern = '**/api/v1/quality/page';
      let injectedMode = null;
      const injectedGetHandler = async (route) => {
        if (route.request().method() !== 'GET') {
          await route.continue();
          return;
        }
        if (injectedMode === '404') {
          await route.fulfill({
            status: 404,
            contentType: 'application/json',
            body: JSON.stringify({ error: { code: 'not_found', message: '资源不存在' } }),
          });
          return;
        }
        if (injectedMode === '405') {
          await route.fulfill({ status: 405, contentType: 'text/plain', body: 'Method Not Allowed' });
          return;
        }
        if (injectedMode === 'abort') {
          await route.abort('failed');
          return;
        }
        await route.continue();
      };
      resetPageApi();
      await page.route(injectedGetPattern, injectedGetHandler);
      let failed404State = null;
      let failed405State = null;
      let failedNetworkState = null;
      let recoveredMainState = null;
      try {
        injectedMode = '404';
        await page.goto(`${mainBase}/?page=tools/quality`, {
          waitUntil: 'load',
          timeout: config.navigationTimeoutMs,
        });
        await settleQualityRoute();
        failed404State = await waitForPageFailed(
          '资源不存在',
          'quality page did not surface the injected GET 404 error',
        );
        await ui.waitForControl('tools.quality.start_disabled');
        injectedMode = '405';
        await page.reload({ waitUntil: 'load', timeout: config.navigationTimeoutMs });
        await settleQualityRoute();
        failed405State = await waitForPageFailed(
          'HTTP 405',
          'quality page did not surface the injected GET 405 error',
        );
        await ui.waitForControl('tools.quality.start_disabled');
        injectedMode = 'abort';
        networkAbortConsoleGate.begin(`${mainBase}/?page=tools/quality`);
        await page.reload({ waitUntil: 'load', timeout: config.navigationTimeoutMs });
        await settleQualityRoute();
        failedNetworkState = await waitForPageFailed(
          LOAD_FAILED_PREFIX,
          'quality page did not surface the injected GET network failure',
        );
        await ui.waitForControl('tools.quality.start_disabled');
        injectedMode = null;
        await page.unroute(injectedGetPattern, injectedGetHandler);
        await page.reload({ waitUntil: 'load', timeout: config.navigationTimeoutMs });
        await settleQualityRoute();
        await waitForQualityReady('quality page did not recover after the injected GET failure was removed');
        recoveredMainState = await stateNow();
        networkAbortConsoleGate.end();
      } finally {
        injectedMode = null;
        networkAbortConsoleGate.end();
        await page.unroute(injectedGetPattern, injectedGetHandler).catch(() => {});
      }
      const failed404Tools = toolsOf(failed404State);
      const failed404Page = failed404Tools.quality_page;
      const failed405Tools = toolsOf(failed405State);
      const failed405Page = failed405Tools.quality_page;
      const failedNetworkTools = toolsOf(failedNetworkState);
      const failedNetworkPage = failedNetworkTools.quality_page;
      const recoveredMainTools = toolsOf(recoveredMainState);
      const expected404Message = `${LOAD_FAILED_PREFIX}：资源不存在`;
      const expected405Prefix = `${LOAD_FAILED_PREFIX}：HTTP 405`;
      check(
        'quality page GET 404 and 405 show explicit load errors, disable start and never fall back',
        failed404Page.load.state === 'failed'
          && failed404Page.load.error === expected404Message
          && failed404Page.error === expected404Message
          && failed404Page.config === null
          && failed405Page.load.state === 'failed'
          && typeof failed405Page.load.error === 'string'
          && failed405Page.load.error.startsWith(expected405Prefix)
          && failed405Page.error === failed405Page.load.error
          && failed405Page.config === null
          && failed404State.tools.quality.running === false
          && failed405State.tools.quality.running === false
          && findBannedInJson(failed404State).length === 0
          && findBannedInJson(failed405State).length === 0
          && noOldFallbackText(failed404Page.load.error)
          && noOldFallbackText(failed405Page.load.error)
          && countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT') === 0
          && !(failed404Tools.quality_page.load.document),
        JSON.stringify({
          state404: failed404Page,
          state405: failed405Page,
          puts: countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT'),
        }),
      );
      check(
        'quality page GET network failure shows an explicit load error without fallback and recovers after unroute',
        failedNetworkPage.load.state === 'failed'
          && typeof failedNetworkPage.load.error === 'string'
          && failedNetworkPage.load.error.startsWith(`${LOAD_FAILED_PREFIX}：`)
          && failedNetworkPage.error === failedNetworkPage.load.error
          && failedNetworkPage.config === null
          && failedNetworkState.tools.quality.running === false
          && noOldFallbackText(failedNetworkPage.load.error)
          && findBannedInJson(failedNetworkState).length === 0
          && countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT') === 0
          && recoveredMainTools.quality_page.load.state === 'ready'
          && recoveredMainTools.quality_page.load.blocked === null
          && recoveredMainTools.quality_page.error === null
          && recoveredMainTools.quality_page.load.document === (mainOriginalView.document !== null),
        JSON.stringify({
          stateNetwork: failedNetworkPage,
          recovered: {
            load: recoveredMainTools.quality_page.load,
            error: recoveredMainTools.quality_page.error,
          },
          originalDocumentPresent: mainOriginalView.document !== null,
        }),
      );

      // Corrupt page file: overwrite, restart, verify blocked API/UI, no writes
      // and preserved bytes; then do the same for a newer schema version.
      await page.goto('about:blank');
      mainPageTouched = true;
      mainRestored = false;
      const corruptText = '{"version":4,"reference":"unterminated';
      fs.writeFileSync(mainPageFile, corruptText);
      const corruptRestart = await restartE2eServer(ctx);
      const staleSession = await api.request('GET', QUALITY_PAGE_PATH);
      const corruptRelogin = await api.login(ctx.password);
      const corruptGet = await api.request('GET', QUALITY_PAGE_PATH);
      const corruptBlocked = corruptGet.json ? corruptGet.json.blocked : null;
      const corruptBytesAfterGet = fs.readFileSync(mainPageFile, 'utf8');
      await openQualityPage(mainBase);
      await ui.waitForControl('tools.quality.reference');
      await ui.waitForControl('tools.quality.head');
      await ui.waitForControl('tools.quality.tail');
      const corruptUiState = await stateNow();
      const corruptUiPage = qpOf(corruptUiState);
      resetPageApi();
      await typeInto('tools.quality.head', '00:00:01.000');
      await ui.waitForFrames(8);
      const corruptPutsAfterTyping = countPageRequests(QUALITY_PAGE_CONFIG_PATH, 'PUT');
      const corruptBytesAfterTyping = fs.readFileSync(mainPageFile, 'utf8');
      const blockedConfigBody = {
        reference: '',
        candidates: [],
        head: '',
        tail: '',
        metric_flags: [false, true, true, true],
        sampling_flags: [false, true, true, true],
        thresholds: ['0.1', '0.001', '0.1', '0.1'],
        trim_edges: false,
        trim_outliers: false,
        pool_index: 0,
        subsample_index: 0,
        model: { label: 'AUTO', cuda: false, local: false },
        local_models: [],
        chart_metric: 0,
      };
      const blockedPut = await api.request('PUT', QUALITY_PAGE_CONFIG_PATH, { body: blockedConfigBody });
      const blockedClear = await api.request('POST', QUALITY_PAGE_CLEAR_PATH, { body: {} });
      const blockedRemove = await api.request('POST', QUALITY_PAGE_REMOVE_PATH, { body: { all: true } });
      const corruptBytesAfterApi = fs.readFileSync(mainPageFile, 'utf8');
      check(
        'corrupt QualityPage.json blocks the page, displays the server message, pauses writes and is preserved',
        Boolean(corruptRestart && corruptRestart.newPid && corruptRestart.newPid !== corruptRestart.oldPid)
          && staleSession.status === 401
          && corruptRelogin.status === 200
          && corruptGet.status === 200
          && corruptGet.json.document === null
          && corruptGet.json.active_run_id === null
          && corruptGet.json.evaluation_run_id === null
          && corruptBlocked
          && corruptBlocked.reason === 'corrupt'
          && corruptBlocked.message.includes('质量评测页面状态文件损坏')
          && corruptBlocked.message.includes('已保留原文件并暂停自动保存')
          && corruptBytesAfterGet === corruptText
          && corruptUiPage.load.state === 'ready'
          && corruptUiPage.load.document === false
          && corruptUiPage.load.blocked
          && corruptUiPage.load.blocked.reason === 'corrupt'
          && corruptUiPage.load.blocked.message === corruptBlocked.message
          && typeof corruptUiPage.error === 'string'
          && corruptUiPage.error.includes(corruptBlocked.message)
          && corruptUiPage.config === null
          && corruptPutsAfterTyping === 0
          && corruptBytesAfterTyping === corruptText
          && blockedPut.status === 409
          && errorEnvelope(blockedPut)
          && errorEnvelope(blockedPut).message === BLOCKED_WRITE_MESSAGE
          && errorDetailsReason(blockedPut) === 'quality_page_blocked'
          && blockedClear.status === 409
          && errorDetailsReason(blockedClear) === 'quality_page_blocked'
          && blockedRemove.status === 409
          && errorDetailsReason(blockedRemove) === 'quality_page_blocked'
          && corruptBytesAfterApi === corruptText
          && findBannedInJson(corruptUiState).length === 0,
        JSON.stringify({
          restart: corruptRestart,
          staleSession: staleSession.status,
          blocked: corruptBlocked,
          ui: {
            load: corruptUiPage.load,
            error: corruptUiPage.error,
            config: corruptUiPage.config,
            putsAfterTyping: corruptPutsAfterTyping,
          },
          api: {
            put: { status: blockedPut.status, error: errorEnvelope(blockedPut) },
            clear: { status: blockedClear.status, error: errorEnvelope(blockedClear) },
            remove: { status: blockedRemove.status, error: errorEnvelope(blockedRemove) },
          },
          filePreserved: corruptBytesAfterApi === corruptText,
        }),
      );

      await page.goto('about:blank');
      const newerText = '{"version":5,"reference":"placeholder"}\n';
      fs.writeFileSync(mainPageFile, newerText);
      const newerRestart = await restartE2eServer(ctx);
      const newerStale = await api.request('GET', QUALITY_PAGE_PATH);
      const newerRelogin = await api.login(ctx.password);
      const newerGet = await api.request('GET', QUALITY_PAGE_PATH);
      const newerBlocked = newerGet.json ? newerGet.json.blocked : null;
      const newerBytesAfterGet = fs.readFileSync(mainPageFile, 'utf8');
      await openQualityPage(mainBase);
      await ui.waitForControl('tools.quality.reference');
      await ui.waitForControl('tools.quality.head');
      const newerUiState = await stateNow();
      const newerUiPage = qpOf(newerUiState);
      const newerPut = await api.request('PUT', QUALITY_PAGE_CONFIG_PATH, { body: blockedConfigBody });
      const newerBytesAfterApi = fs.readFileSync(mainPageFile, 'utf8');
      check(
        'newer version QualityPage.json (version 5) blocks the page, shows the version message and is preserved',
        Boolean(newerRestart && newerRestart.newPid && newerRestart.newPid !== newerRestart.oldPid)
          && newerStale.status === 401
          && newerRelogin.status === 200
          && newerGet.status === 200
          && newerGet.json.document === null
          && newerBlocked
          && newerBlocked.reason === 'version_newer'
          && newerBlocked.message.includes('版本较新（5）')
          && newerBlocked.message.includes('已保留原文件并暂停自动保存')
          && newerBytesAfterGet === newerText
          && newerUiPage.load.state === 'ready'
          && newerUiPage.load.document === false
          && newerUiPage.load.blocked
          && newerUiPage.load.blocked.reason === 'version_newer'
          && newerUiPage.load.blocked.message === newerBlocked.message
          && typeof newerUiPage.error === 'string'
          && newerUiPage.error.includes(newerBlocked.message)
          && newerUiPage.config === null
          && newerPut.status === 409
          && errorDetailsReason(newerPut) === 'quality_page_blocked'
          && newerBytesAfterApi === newerText
          && findBannedInJson(newerUiState).length === 0,
        JSON.stringify({
          restart: newerRestart,
          staleSession: newerStale.status,
          blocked: newerBlocked,
          ui: {
            load: newerUiPage.load,
            error: newerUiPage.error,
            config: newerUiPage.config,
          },
          put: { status: newerPut.status, error: errorEnvelope(newerPut) },
          filePreserved: newerBytesAfterApi === newerText,
        }),
      );

      await page.goto('about:blank');
      if (mainOriginalBytes !== null) fs.writeFileSync(mainPageFile, mainOriginalBytes);
      else fs.rmSync(mainPageFile, { force: true });
      const restoreRestart = await restartE2eServer(ctx);
      const restoreRelogin = await api.login(ctx.password);
      const restoredGet = await api.request('GET', QUALITY_PAGE_PATH);
      const restoredView = restoredGet.json;
      const restoredDocumentMatches = restoredView
        && stableStringify(restoredView.document) === stableStringify(mainOriginalView.document);
      await openQualityPage(mainBase);
      await ui.waitForControl('tools.quality.start');
      const restoredUiState = await stateNow();
      const restoredUiTools = toolsOf(restoredUiState);
      mainPageTouched = false;
      mainRestored = true;
      check(
        'original QualityPage.json and service state are restored after the blocked scenarios',
        Boolean(restoreRestart && restoreRestart.newPid && restoreRestart.newPid !== restoreRestart.oldPid)
          && restoreRelogin.status === 200
          && restoredGet.status === 200
          && restoredView.blocked === null
          && restoredView.active_run_id === null
          && restoredView.evaluation_run_id === null
          && restoredDocumentMatches
          && restoredUiTools.quality_page.load.state === 'ready'
          && restoredUiTools.quality_page.load.blocked === null
          && restoredUiTools.quality_page.error === null
          && restoredUiTools.quality_page.load.document === (mainOriginalView.document !== null)
          && findBannedInJson(restoredUiState).length === 0,
        JSON.stringify({
          restart: restoreRestart,
          originalDocumentPresent: mainOriginalView.document !== null,
          restoredBlocked: restoredView && restoredView.blocked,
          documentMatches: restoredDocumentMatches,
          ui: {
            load: restoredUiTools.quality_page.load,
            error: restoredUiTools.quality_page.error,
          },
        }),
      );
    } finally {
      if (fixture) {
        try {
          await fixture.stop();
        } catch (error) {
          // Best-effort cleanup of the disposable fixture service.
        }
        fixture = null;
      }
      if (mainPageTouched && !mainRestored) {
        try {
          await page.goto('about:blank').catch(() => {});
        } catch (error) { /* ignore */ }
        try {
          if (mainOriginalBytes !== null) fs.writeFileSync(mainPageFile, mainOriginalBytes);
          else fs.rmSync(mainPageFile, { force: true });
        } catch (error) { /* ignore */ }
        try {
          if (ctx.config.serverRestartFlag && ctx.config.serverChildPidFile) {
            await restartE2eServer(ctx);
            await api.login(ctx.password);
          }
        } catch (error) { /* ignore */ }
      }
    }
  },
};

function appRunReadbackOk(view, pathValue, frames) {
  if (!view || !view.document) return false;
  const evaluation = view.document.evaluation;
  if (!evaluation || !Array.isArray(evaluation.files)) return false;
  const entry = evaluation.files.find((file) => file.path === pathValue);
  if (!entry || entry.status !== 'done') return false;
  const result = entry.results && entry.results.SSIM;
  return Boolean(
    result
    && result.status === 'done'
    && Array.isArray(result.frames)
    && result.frames.length === frames
    && result.first_frame === 12
    && result.processed_frames === frames
    && Array.isArray(result.frame_numbers)
    && result.frame_numbers.length === frames,
  );
}
