'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { execFileSync } = require('node:child_process');

const { waitForLoginPage, loginViaUi } = require('../helpers/flows');
const {
  ApiClient,
  ensureFfmpegConfigured,
  nextBuiltinPreset,
  waitFor,
} = require('../helpers/api');
const {
  EVENTSOURCE_ABORT_PATTERN,
  NAVIGATION_ABORT_PATTERNS,
  createRestartConsoleGate,
} = require('../helpers/network');
const { findBannedInJson } = require('../helpers/banned');
const { restartE2eServer } = require('../helpers/service');

const FAST_PRESET = 'e2e-queue-fast';
const SLOW_PRESET = 'e2e-queue-slow';
const RENAMED_TASK = 'e2e-renamed-queue-task';
const LONG_SECONDS = 20;
const restartConsoleGate = createRestartConsoleGate();

function normalizedPresetName(value) {
  return String(value || '').replace(/^\./, '');
}

module.exports = {
  name: 'queue-encode',
  phase: 'e2e',
  order: 400,
  // The suite intentionally exercises 401/session loss, CSRF 403 refresh,
  // no-FFmpeg tool/probe failures, an in-place service restart and a browser
  // EventSource reconnect. Connection-refused console errors and failed
  // read-only polling requests (GET /healthz, GET /api/v1/queue) are tolerated
  // only for the exact tested queue page during that intentional restart
  // window; every other console error/request failure still fails.
  allowedConsoleErrors: [
    /status of 401\b/,
    /status of 403\b/,
    /status of 422\b/,
    /status of 503\b/,
    (entry) => restartConsoleGate.allow(entry),
  ],
  allowedRequestFailures: [
    EVENTSOURCE_ABORT_PATTERN,
    ...NAVIGATION_ABORT_PATTERNS,
    (entry) => restartConsoleGate.allowRequest(entry),
  ],
  async run(ctx) {
    const { ui, api, page, context, check, step, baseUrl, config, mediaDir } = ctx;
    restartConsoleGate.reset();
    page.on('console', (message) => {
      if (message.type() !== 'error') return;
      restartConsoleGate.observe({ text: message.text(), url: page.url(), at: Date.now() });
    });
    page.on('requestfailed', (request) => {
      let failure = 'unknown';
      try {
        const details = request.failure();
        if (details && details.errorText) failure = details.errorText;
      } catch (error) {
        failure = 'unknown';
      }
      restartConsoleGate.observeRequest({
        method: request.method(),
        url: request.url(),
        failure,
        at: Date.now(),
        pageUrl: page.url(),
      });
    });
    const logsRoot = path.dirname(ctx.logsDir);
    const downloadsDir = path.join(logsRoot, 'downloads');
    const inDir = path.join(mediaDir, 'in');
    const longInput = path.join(inDir, 'queue-long.mp4');
    // Completed test encodes write their default output next to the input
    // (`$MEDIA_DIR/in/clip_<timestamp>.mp4`). Remember the initial entries so
    // the suite can remove only files it created and later suites still see the
    // original shared media root (the shared picker renders at most 8 rows).
    const initialInFiles = new Set(fs.readdirSync(inDir));
    const apiLog = [];
    const createdTaskIds = new Set();
    let settingsBaseline = null;
    let autoStartChanged = false;
    let ffmpegBaseline = null;
    let ffmpegCleared = false;
    let api2 = null;
    let sessionRouteInstalled = false;
    let currentRunPresets = [FAST_PRESET, SLOW_PRESET];

    const apiRequests = (pathname, method) => apiLog.filter(
      (entry) => entry.kind === 'request'
        && entry.path === pathname
        && (!method || entry.method === method),
    );
    const apiResponses = (pathname, method) => apiLog.filter(
      (entry) => entry.kind === 'response'
        && entry.path === pathname
        && (!method || entry.method === method),
    );
    page.on('request', (request) => {
      try {
        const url = new URL(request.url());
        if (!url.pathname.startsWith('/api/v1/')) return;
        const headers = request.headers();
        apiLog.push({
          kind: 'request',
          method: request.method(),
          path: url.pathname,
          query: url.search,
          body: request.postData() || '',
          headers,
          lastEventId: headers['last-event-id'] || headers['Last-Event-ID'] || '',
          resourceType: request.resourceType(),
        });
      } catch (error) {
        // Ignore unparsable URLs.
      }
    });
    page.on('response', (response) => {
      try {
        const url = new URL(response.url());
        if (!url.pathname.startsWith('/api/v1/')) return;
        apiLog.push({
          kind: 'response',
          method: response.request().method(),
          path: url.pathname,
          query: url.search,
          status: response.status(),
          requestHeaders: response.request().headers(),
        });
      } catch (error) {
        // Ignore unparsable URLs.
      }
    });
    const stateNow = () => ui.state();
    const waitUiTask = (id, predicate = () => true, options = {}) => ui.waitForState(
      (state) => {
        const task = state && state.queue && state.queue.tasks
          ? state.queue.tasks.find((entry) => entry.id === id)
          : null;
        return Boolean(task && predicate(task));
      },
      { message: options.message || `UI task ${id} did not reach expected state`, ...options },
    );
    const uiTasks = async () => {
      const state = await stateNow();
      return state && state.queue && state.queue.tasks ? state.queue.tasks : [];
    };
    const taskIndex = async (id) => {
      const tasks = await uiTasks();
      const index = tasks.findIndex((task) => task.id === id);
      if (index < 0) throw new Error(`UI queue task not found: ${id}`);
      return index;
    };
    const getApiQueue = async () => {
      const res = await api.request('GET', '/api/v1/queue');
      if (res.status !== 200 || !res.json) {
        throw new Error(`GET /queue failed: ${res.status} ${String(res.text).slice(0, 200)}`);
      }
      return res.json.snapshot.tasks;
    };
    const waitApiTask = (id, predicate = () => true, options = {}) => waitFor(
      async () => {
        const tasks = await getApiQueue();
        const task = tasks.find((entry) => entry.id === id);
        return task && predicate(task) ? task : null;
      },
      { timeout: options.timeout || 30000, message: options.message || `server task ${id} did not reach expected state` },
    );
    const taskDetail = async (id) => {
      const res = await api.request('GET', `/api/v1/tasks/${encodeURIComponent(id)}`);
      if (res.status !== 200 || !res.json) {
        throw new Error(`GET /tasks/${id} failed: ${res.status} ${String(res.text).slice(0, 200)}`);
      }
      return res.json;
    };
    const userPresetSnapshot = async () => {
      const list = await api.request('GET', '/api/v1/presets');
      if (list.status !== 200 || !list.json) {
        throw new Error(`GET /presets failed: ${list.status} ${String(list.text).slice(0, 200)}`);
      }
      const names = list.json.user.map((entry) => entry.name);
      const details = {};
      for (const name of names) {
        const detail = await api.request('GET', `/api/v1/presets/user/${encodeURIComponent(name)}`);
        if (detail.status !== 200 || !detail.json) {
          throw new Error(`GET /presets/user/${name} failed: ${detail.status}`);
        }
        details[name] = detail.json;
      }
      return { names, list: list.json.user, order: list.json.order, details };
    };
    const presetSummary = (snapshot) => Object.fromEntries(snapshot.names.map((name) => {
      const preset = snapshot.details[name].preset || {};
      return [name, {
        container: preset['输出容器'],
        note: preset['预设备注'],
      }];
    }));
    const renderedOrder = async () => {
      const controls = await ui.controls();
      const rows = [];
      for (const control of controls) {
        const match = /^queue\.rowpos\.(\d+)\.(.+)$/.exec(control.name);
        if (match) rows.push({ index: Number(match[1]), id: match[2] });
      }
      rows.sort((left, right) => left.index - right.index);
      return rows.map((row) => row.id);
    };
    const renderedIndex = async (id) => {
      const controls = await ui.controls();
      const match = controls
        .map((control) => /^queue\.rowpos\.(\d+)\.(.+)$/.exec(control.name))
        .find((entry) => entry && entry[2] === id);
      if (!match) throw new Error(`rendered queue row not found for ${id}`);
      return Number(match[1]);
    };
    const waitRenderedTask = (id, timeout = 10000) => ui.waitForControl(`queue.rendered.${id}`, {
      timeout,
      message: `queue row for ${id} was not rendered`,
    });
    const waitRenderedState = (id, state, timeout = 10000) => ui.waitForControl(
      `queue.rowstate.${id}.${state}`,
      { timeout, message: `queue row for ${id} did not render state ${state}` },
    );
    const waitRenderedAuto = (id, autoStart, timeout = 10000) => ui.waitForControl(
      `queue.rowauto.${id}.${autoStart ? 1 : 0}`,
      { timeout, message: `queue row for ${id} did not render auto_start=${autoStart}` },
    );
    const getTaskLog = async (id) => {
      const res = await api.request('GET', `/api/v1/tasks/${encodeURIComponent(id)}/log`);
      if (res.status !== 200 || !res.json) {
        throw new Error(`GET /tasks/${id}/log failed: ${res.status} ${String(res.text).slice(0, 200)}`);
      }
      return res.json;
    };
    const normalizedLogEntries = (entries) => (entries || []).map((entry) => String(entry.text || '').replace(/[\r\n]/g, ' '));
    const openLogForTask = async (id) => {
      await selectTask(id);
      await ui.waitForFrames(4);
      let controls = await ui.controls();
      const tabName = `log.tab.${id}`;
      // Reopening/re-login may leave the log window open; selecting one task
      // then auto-opens its tab through the queue's selection sync. Accept that
      // already-open tab instead of clicking the toolbar menu (which the
      // floating log window may cover).
      if (!controls.some((control) => control.name === tabName)) {
        if (controls.some((control) => control.name.startsWith('log.'))) {
          await closeAllLogTabs();
          await selectTask(id);
          await ui.waitForFrames(4);
          controls = await ui.controls();
        }
        if (!controls.some((control) => control.name === tabName)) {
          await menuClick('queue.open_log');
        }
      }
      await ui.waitForControl(`log.tab.${id}`, { timeout: 10000 });
      await ui.waitForControl(`log.active.${id}`, { timeout: 5000 });
      await ui.waitForState(
        (current) => Boolean(current && current.queue && current.queue.logs && current.queue.logs[id]),
        { timeout: 15000, message: `log window did not load logs for ${id}` },
      );
      await ui.waitForFrames(2);
    };
    const openSecondLogTab = async (id) => {
      await selectTask(id);
      await ui.waitForControl(`log.tab.${id}`, { timeout: 10000 });
      await ui.waitForControl(`log.active.${id}`, { timeout: 5000 });
    };
    const waitUiLogMatchesServer = async (id, timeout = 20000) => {
      let last = null;
      await waitFor(
        async () => {
          const server = await getTaskLog(id);
          const state = await stateNow();
          const uiLog = state && state.queue && state.queue.logs ? state.queue.logs[id] : null;
          const uiTexts = normalizedLogEntries(uiLog ? uiLog.entries : []);
          const serverTexts = normalizedLogEntries(server.entries);
          last = {
            uiCount: uiTexts.length,
            serverCount: serverTexts.length,
            uiTail: uiTexts.slice(-2),
            serverTail: serverTexts.slice(-2),
          };
          return JSON.stringify(uiTexts) === JSON.stringify(serverTexts) ? { uiTexts, serverTexts } : null;
        },
        { timeout, interval: 150, message: `UI log cache for ${id} did not match server entries: ${JSON.stringify(last)}` },
      );
      return last;
    };
    const exportActiveLog = async (id) => {
      const before = apiRequests(`/api/v1/tasks/${id}/log/export`, 'GET').length;
      const downloadPromise = page.waitForEvent('download', { timeout: 15000 });
      await ui.clickControl('log.export');
      const download = await downloadPromise;
      const downloadPath = await download.path();
      const text = fs.readFileSync(downloadPath, 'utf8');
      fs.mkdirSync(downloadsDir, { recursive: true });
      const targetName = `e2e-queue-log-${id}.txt`;
      fs.copyFileSync(downloadPath, path.join(downloadsDir, targetName));
      const exported = await api.request('GET', `/api/v1/tasks/${encodeURIComponent(id)}/log/export`);
      return {
        suggestedFilename: download.suggestedFilename(),
        text,
        exportedText: exported.text,
        exportRequest: apiRequests(`/api/v1/tasks/${id}/log/export`, 'GET').slice(before),
      };
    };
    const stopAndRemoveTask = async (id, { waitRendered = true } = {}) => {
      const tasks = await getApiQueue();
      const task = tasks.find((entry) => entry.id === id);
      if (!task) return { existed: false, removed: true };
      if (['running', 'paused'].includes(task.state)) {
        await api.request('POST', '/api/v1/queue/actions', {
          body: { action: 'stop', ids: [id] },
        });
        await waitApiTask(id, (entry) => !['running', 'paused'].includes(entry.state), {
          timeout: 20000,
          message: `task ${id} could not be stopped before cleanup`,
        });
      }
      await api.request('POST', '/api/v1/queue/actions', {
        body: { action: 'remove', ids: [id] },
      });
      await waitFor(
        async () => !(await getApiQueue()).some((entry) => entry.id === id),
        { timeout: 10000, message: `task ${id} could not be removed` },
      );
      if (waitRendered) {
        await waitFor(
          async () => !(await ui.controls()).some((control) => control.name === `queue.rendered.${id}`),
          { timeout: 10000, message: `rendered row for ${id} was not removed` },
        ).catch(() => {});
      }
      return { existed: true, removed: true };
    };
    const closeAllLogTabs = async () => {
      for (let attempt = 0; attempt < 8; attempt += 1) {
        const controls = await ui.controls();
        const close = controls.find((control) => control.name.startsWith('log.tab_close.'));
        if (!close) break;
        await ui.clickControl(close.name);
        await ui.waitForControlGone(close.name, { timeout: 5000 });
      }
      await waitFor(
        async () => (await ui.controls()).every((control) => !control.name.startsWith('log.')),
        { timeout: 10000, message: 'log window did not close after tab cleanup' },
      );
    };
    const pickFileFromProbe = async (name) => {
      await ui.waitForFrames(2);
      await ui.clickControl('probe.open');
      await ui.waitForControl('file_picker.window', { timeout: 5000 });
      await waitPickerReady();
      await ui.typeIntoControl('file_picker.path', inDir);
      await ui.clickControl('file_picker.goto');
      await waitPickerDir(inDir);
      const index = await pickerRowIndex(name);
      await ui.clickControl(`file_picker.row.${index}`);
      await ui.waitForState(
        (state) => Boolean(
          state
          && state.file_picker
          && state.file_picker.selected.includes(path.join(inDir, name)),
        ),
        { message: `probe picker row was not selected: ${name}` },
      );
      await ui.clickControl('file_picker.confirm');
      await waitPickerGone();
    };
    const selectTask = async (id) => {
      await waitRenderedTask(id);
      await ui.clickControl(`queue.rendered.${id}`);
      await ui.waitForControl(`queue.selected.${id}`, { timeout: 5000 });
      await ui.waitForFrames(2);
    };
    const menuClick = async (item) => {
      await ui.waitForFrames(2);
      await ui.clickControl('queue.menu');
      await ui.waitForControl(item, { timeout: 5000 });
      await ui.waitForFrames(2);
      await ui.clickControl(item);
      await ui.waitForControlGone(item, { timeout: 3000 });
      await ui.waitForFrames(2);
    };
    const queueAction = async (id, toolbarAnchor) => {
      await selectTask(id);
      await ui.clickControl(toolbarAnchor);
    };
    const waitPickerGone = () => ui.waitForState(
      (state) => Boolean(state && state.file_picker === null),
      { message: 'file picker did not close' },
    );
    const waitPickerReady = () => ui.waitForState(
      (state) => {
        const picker = state && state.file_picker;
        return Boolean(picker && picker.loading === false && picker.error === null);
      },
      { message: 'file picker did not become ready' },
    );
    const waitPickerDir = async (dir, timeout = 10000) => {
      const state = await ui.waitForState(
        (current) => {
          const picker = current && current.file_picker;
          return Boolean(
            picker
            && picker.current_dir === dir
            && picker.loading === false
            && picker.error === null,
          );
        },
        { timeout, message: `file picker did not enter ${dir}` },
      );
      await ui.waitForFrames(4);
      return state.file_picker;
    };
    const pickerRowIndex = async (name) => {
      const state = await stateNow();
      const entries = state && state.file_picker ? state.file_picker.entries : [];
      const index = entries.indexOf(name);
      if (index < 0) throw new Error(`file picker entry missing: ${name}; entries=${JSON.stringify(entries)}`);
      return index;
    };
    const addPreparedFile = async (name) => {
      await ui.waitForFrames(2);
      await ui.clickControl('prepare.add_files');
      await ui.waitForControl('file_picker.window', { timeout: 5000 });
      await waitPickerReady();
      await ui.typeIntoControl('file_picker.path', inDir);
      await ui.clickControl('file_picker.goto');
      await waitPickerDir(inDir);
      const index = await pickerRowIndex(name);
      await ui.clickControl(`file_picker.row.${index}`);
      await ui.waitForState(
        (state) => Boolean(
          state
          && state.file_picker
          && state.file_picker.selected.includes(path.join(inDir, name)),
        ),
        { message: `picker row was not selected: ${name}` },
      );
      await ui.clickControl('file_picker.confirm');
      await waitPickerGone();
      await ui.waitForState(
        (state) => Boolean(state && state.prepare && state.prepare.files.includes(name)),
        { message: `prepare list did not receive ${name}` },
      );
    };
    const openPresetManager = async () => {
      await ui.clickControl('nav.preset-panel');
      let state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.route
          && current.route.startsWith('preset-panel/'),
        ),
        { message: 'preset panel did not open' },
      );
      await ui.clickControl('subnav.预设管理');
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.route === 'preset-panel/manager'
          && current.preset_manager
          && current.preset_manager.list_dirty === false,
        ),
        { message: 'preset manager did not finish loading' },
      );
      if (state.preset_manager.source !== 'User') {
        await ui.chooseOption('preset.sources', 'preset.sources.user', {
          expectedOptions: [
            'preset.sources.builtin',
            'preset.sources.user',
            'preset.sources.community',
          ],
        });
        state = await ui.waitForState(
          (current) => Boolean(
            current
            && current.preset_manager
            && current.preset_manager.source === 'User'
            && current.preset_manager.list_dirty === false,
          ),
          { message: 'preset manager source did not switch to User' },
        );
      }
      return state;
    };
    // The Web prepare page has no Web-only preset picker; presets are loaded through
    // the unified parameter panel / preset manager UI and enqueue uses that panel preset.
    const loadPresetViaManager = async (name) => {
      let state = await openPresetManager();
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.preset_manager
          && current.preset_manager.source === 'User'
          && Array.isArray(current.preset_manager.list)
          && current.preset_manager.list.includes(name)
          && current.preset_manager.list_dirty === false,
        ),
        { message: `preset manager list did not include ${name}` },
      );
      const index = state.preset_manager.list.indexOf(name);
      await ui.clickControl(`preset.row.${index}`);
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.preset_manager
          && current.preset_manager.selected === name,
        ),
        { message: `preset row ${name} was not selected` },
      );
      await ui.waitForControl('preset.load');
      await page.waitForTimeout(450);
      await ui.doubleClickControl('preset.load');
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.param
          && current.param.selected_preset === name
          && current.param.modified === false,
        ),
        { timeout: 15000, message: `preset ${name} did not load into the param panel` },
      );
      await ui.clickControl('nav.prepare');
      await ui.waitForState(
        (current) => Boolean(current && current.route === 'prepare' && current.prepare),
        { message: 'prepare page did not reopen after loading the preset' },
      );
      await ui.waitForControl('prepare.enqueue');
      return stateNow();
    };
    const prepareEnqueue = async (inputPath) => {
      const beforeIds = new Set((await getApiQueue()).map((task) => task.id));
      const beforeRequests = apiRequests('/api/v1/queue/files', 'POST').length;
      await ui.clickControl('prepare.enqueue');
      const task = await waitFor(
        async () => {
          const tasks = await getApiQueue();
          return tasks.find((entry) => !beforeIds.has(entry.id) && entry.input === inputPath) || null;
        },
        { timeout: 15000, message: 'prepared file batch did not create a queue task' },
      );
      createdTaskIds.add(task.id);
      await waitUiTask(task.id, () => true, { message: `new task ${task.id} did not appear in UI` });
      const request = await waitFor(
        () => apiRequests('/api/v1/queue/files', 'POST')[beforeRequests] || null,
        { timeout: 5000, message: 'queue/files request was not captured' },
      );
      return { task, request };
    };
    const apiEnqueue = async (presetName, inputPath, allowAutoStart = false) => {
      const beforeIds = new Set((await getApiQueue()).map((task) => task.id));
      const response = await api.request('POST', '/api/v1/queue/files', {
        body: { preset: presetName, inputs: [inputPath], allow_auto_start: allowAutoStart },
      });
      if (response.status !== 202) {
        throw new Error(`POST /queue/files failed: ${response.status} ${String(response.text).slice(0, 300)}`);
      }
      const task = await waitFor(
        async () => {
          const tasks = await getApiQueue();
          return tasks.find((entry) => !beforeIds.has(entry.id) && entry.input === inputPath) || null;
        },
        { timeout: 15000, message: `API enqueue for ${inputPath} did not create a task` },
      );
      createdTaskIds.add(task.id);
      await waitUiTask(task.id, () => true, { timeout: 15000, message: `API task ${task.id} did not appear in UI` });
      return task;
    };
    const installTamperedCsrfRoute = async () => {
      let tampered = false;
      await page.route('**/api/v1/auth/session', async (route) => {
        if (route.request().method() !== 'GET' || tampered) {
          await route.continue();
          return;
        }
        const response = await route.fetch();
        if (!response.ok()) {
          await route.fulfill({ response });
          return;
        }
        const json = await response.json();
        json.csrf_token = 'e2e-tampered-csrf-token';
        tampered = true;
        await route.fulfill({ response, json });
      });
      sessionRouteInstalled = true;
      return () => tampered;
    };

    try {
      step('fixture setup: presets, FFmpeg assignment, long clip and login');
      const apiLogin = await api.login(ctx.password);
      check(
        'API login succeeds for queue setup',
        apiLogin.status === 200 && Boolean(apiLogin.json && apiLogin.json.csrf_token),
        `${apiLogin.status} csrf_present=${Boolean(apiLogin.json && apiLogin.json.csrf_token)}`,
      );
      const ffmpegSetup = await ensureFfmpegConfigured(api, ctx.ffmpegDir);
      check(
        'FFmpeg fixture is assigned to all seven Web feature slots',
        ffmpegSetup.configured === true,
        JSON.stringify(ffmpegSetup.state.feature_assignments || {}),
      );
      const ffmpegState = await api.request('GET', '/api/v1/ffmpeg');
      ffmpegBaseline = {
        custom_dirs: ffmpegState.json.custom_dirs,
        feature_assignments: ffmpegState.json.feature_assignments,
      };

      step('queue settings baseline and auto-start');
      const settingsBefore = await api.request('GET', '/api/v1/settings');
      settingsBaseline = settingsBefore.json.settings;
      if (settingsBaseline.queue.auto_start !== true) {
        const patched = await api.request('PATCH', '/api/v1/settings', {
          body: { queue: { auto_start: true } },
          headers: { 'If-Match': settingsBefore.json.revision },
        });
        check(
          'enabling global auto-start for the queue suite succeeds',
          patched.status === 200 && patched.json && patched.json.settings.queue.auto_start === true,
          `${patched.status} ${String(patched.text).slice(0, 120)}`,
        );
        autoStartChanged = true;
      }

      const presetListBefore = await api.request('GET', '/api/v1/presets');
      for (const name of [FAST_PRESET, SLOW_PRESET]) {
        if (presetListBefore.json.user.some((entry) => entry.name === name)) {
          await api.request('DELETE', `/api/v1/presets/user/${encodeURIComponent(name)}`);
        }
      }
      const fastBuiltin = await nextBuiltinPreset(api);
      const fastSave = await api.request('POST', '/api/v1/presets/user', {
        body: { name: FAST_PRESET, preset: fastBuiltin.preset },
      });
      check(
        'runnable fast user preset is created',
        [200, 201].includes(fastSave.status) && fastSave.json && fastSave.json.name === FAST_PRESET,
        `${fastSave.status} ${String(fastSave.text).slice(0, 120)}`,
      );
      const slowSource = await api.request(
        'GET',
        `/api/v1/presets/builtin/${encodeURIComponent('SVT-AV1-HDR 适用平衡点')}`,
      );
      const slowPreset = slowSource.json.preset;
      slowPreset['输出容器'] = '.mp4';
      slowPreset['视频参数_编码器_具体编码'] = 'libsvtav1';
      slowPreset['视频参数_编码器_编码预设'] = '2';
      slowPreset['视频参数_色彩管理_像素格式'] = 'yuv420p';
      slowPreset['视频参数_质量控制_参数名'] = 'crf';
      slowPreset['视频参数_质量控制_值'] = '38';
      slowPreset['视频参数_比特率_控制方式'] = '未选择';
      const slowSave = await api.request('POST', '/api/v1/presets/user', {
        body: { name: SLOW_PRESET, preset: slowPreset },
      });
      check(
        'slow SVT-AV1 user preset is created',
        [200, 201].includes(slowSave.status) && slowSave.json && slowSave.json.name === SLOW_PRESET,
        `${slowSave.status} ${String(slowSave.text).slice(0, 120)}`,
      );

      const hostFfmpeg = path.join(config.ffmpegFixtureDir || '/usr/bin', 'ffmpeg');
      execFileSync(hostFfmpeg, [
        '-y', '-hide_banner', '-loglevel', 'error',
        '-f', 'lavfi', '-i', 'testsrc2=size=640x360:rate=24',
        '-f', 'lavfi', '-i', 'sine=frequency=440:sample_rate=48000',
        '-t', String(LONG_SECONDS),
        '-c:v', 'mpeg4', '-q:v', '4', '-c:a', 'aac', '-b:a', '64k', '-shortest',
        longInput,
      ], { timeout: 60000 });
      check('long queue input clip is generated', fs.existsSync(longInput) && fs.statSync(longInput).size > 0, longInput);

      // Fault-injection capture: expose the native EventSource instances so the
      // SSE test can close the browser connection while keeping its last event
      // id, then drive the UI reconnect with that id (server replay/resync).
      await context.addInitScript(() => {
        if (window.__e2eEventSourceWrapped || typeof window.EventSource !== 'function') return;
        const Native = window.EventSource;
        const sources = [];
        const eventNames = ['snapshot', 'task', 'progress', 'log', 'task_failed', 'notice', 'error', 'batch', 'resync'];
        function Wrapped(url, options) {
          const source = new Native(url, options);
          for (const name of eventNames) {
            source.addEventListener(name, (event) => {
              if (event && typeof event.lastEventId === 'string' && event.lastEventId) {
                source.__e2eLastEventId = event.lastEventId;
              }
            });
          }
          sources.push(source);
          return source;
        }
        Wrapped.prototype = Native.prototype;
        Object.setPrototypeOf(Wrapped, Native);
        Wrapped.CONNECTING = Native.CONNECTING;
        Wrapped.OPEN = Native.OPEN;
        Wrapped.CLOSED = Native.CLOSED;
        window.EventSource = Wrapped;
        window.__e2eEventSources = sources;
        window.__e2eEventSourceWrapped = true;
      });

      await page.goto(`${baseUrl}/?page=prepare`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await waitForLoginPage(ui);
      let state = await loginViaUi(ui, ctx.password, { expectRoute: 'prepare' });
      check(
        'prepare page renders after login and queue deep link is active',
        state.page === 'prepare' && state.route === 'prepare' && state.sse_status === 'open',
        `${state.page}/${state.route}/${state.sse_status}`,
      );
      await ui.waitForControl('prepare.add_files');
      await ui.waitForControl('prepare.enqueue');
      const prepareControls = (await ui.controls()).map((control) => control.name);
      const removedPrepareControls = prepareControls.filter((name) => (
        name === 'prepare.preset_source'
        || name.startsWith('prepare.preset_source.')
        || name === 'prepare.select_preset'
        || name.startsWith('prepare.select_preset.')
        || name === 'prepare.allow_auto_start'
        || name === 'prepare.result'
        || name === 'prepare.preset_empty'
        || name === 'prepare.preset_error'
        || /^prepare\.preset\.\d+$/.test(name)
      ));
      check(
        'prepare page keeps the native toolbar/table layout with no Web-only preset or auto-start controls',
        removedPrepareControls.length === 0
          && !('allow_auto_start' in state.prepare)
          && !('preset_source' in state.prepare)
          && !('preset_list' in state.prepare)
          && !('selected_preset' in state.prepare)
          && !('last_batch' in state.prepare)
          && Array.isArray(state.prepare.files)
          && Array.isArray(state.prepare.files_detail),
        JSON.stringify({ removedPrepareControls, prepareKeys: Object.keys(state.prepare) }),
      );

      step('prepare page: enqueue the current panel preset (allow_auto_start=true; global auto_start controls start)');
      state = await loadPresetViaManager(FAST_PRESET);
      check(
        'parameter panel loads the saved fast user preset (unified preset manager UI)',
        state.param.selected_preset === FAST_PRESET && state.param.modified === false,
        JSON.stringify({ param: state.param.selected_preset, modified: state.param.modified }),
      );
      await addPreparedFile('clip.mp4');
      state = await stateNow();
      check(
        'prepare list holds the picked media-root file',
        state.prepare.files.includes('clip.mp4')
          && state.prepare.files_detail.some((entry) => entry.name === 'clip.mp4' && entry.size > 0),
        JSON.stringify(state.prepare.files_detail),
      );
      const fastEnqueue = await prepareEnqueue(path.join(inDir, 'clip.mp4'));
      const fastTask = fastEnqueue.task;
      const fastRequestBody = JSON.parse(fastEnqueue.request.body || '{}');
      check(
        'saved prepare enqueue sends the preset name and default allow_auto_start=true',
        fastRequestBody.preset === FAST_PRESET
          && fastRequestBody.allow_auto_start === true
          && Array.isArray(fastRequestBody.inputs)
          && fastRequestBody.inputs.includes(path.join(inDir, 'clip.mp4')),
        JSON.stringify(fastRequestBody),
      );
      const fastCompleted = await waitApiTask(
        fastTask.id,
        (task) => task.state === 'completed',
        { timeout: 30000, message: 'prepare enqueue did not auto-start and complete the task with global auto_start=true' },
      );
      await waitUiTask(fastTask.id, (task) => task.state === 'completed', {
        timeout: 30000,
        message: 'UI fast task did not reach completed',
      });
      await waitRenderedState(fastTask.id, 'completed', 15000);
      check(
        'prepare enqueue auto-starts under global auto_start=true and runs to real ffmpeg completion',
        fastCompleted.state === 'completed'
          && fastCompleted.allow_auto_start === true
          && fastCompleted.output
          && fs.existsSync(fastCompleted.output)
          && fs.statSync(fastCompleted.output).size > 0,
        JSON.stringify({ state: fastCompleted.state, allow_auto_start: fastCompleted.allow_auto_start, output: fastCompleted.output }),
      );
      await ui.shot('e2e/queue/01-prepare-manual-completed');

      step('unsaved parameter edits enqueue via preset_json without writing a preset');
      const settingsForPending = await api.request('GET', '/api/v1/settings');
      const disableAutoStart = await api.request('PATCH', '/api/v1/settings', {
        body: { queue: { auto_start: false } },
        headers: { 'If-Match': settingsForPending.json.revision },
      });
      if (disableAutoStart.status === 200) autoStartChanged = true;
      check(
        'global auto-start is disabled before pending prepare/restart scenarios',
        disableAutoStart.status === 200
          && disableAutoStart.json
          && disableAutoStart.json.settings.queue.auto_start === false,
        `${disableAutoStart.status} ${String(disableAutoStart.text).slice(0, 160)}`,
      );
      await ui.clickControl('nav.preset-panel');
      await ui.waitForState(
        (current) => Boolean(current && current.route && current.route.startsWith('preset-panel/')),
        { message: 'parameter panel did not open' },
      );
      await ui.clickControl('subnav.输出文件设置');
      state = await ui.waitForState(
        (current) => Boolean(current && current.route === 'preset-panel/output'),
        { message: 'output settings subpage did not open' },
      );
      await ui.waitForControl('param.output_container');
      const originalContainer = normalizedPresetName(state.param.preset.output_container);
      const editedContainer = originalContainer === 'mkv' ? 'mp4' : 'mkv';
      await ui.typeIntoControl('param.output_container', editedContainer);
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.param
          && current.param.preset.output_container === editedContainer
          && current.param.modified === true,
        ),
        { message: 'unsaved container edit did not mark the preset modified' },
      );
      const paramPresetName = state.param.selected_preset;
      check(
        'parameter edit stays unsaved and selected preset name is retained',
        state.param.modified === true && paramPresetName === FAST_PRESET,
        JSON.stringify({ selected: paramPresetName, modified: state.param.modified }),
      );
      await ui.clickControl('nav.prepare');
      state = await ui.waitForState(
        (current) => Boolean(current && current.route === 'prepare' && current.prepare),
        { message: 'prepare page did not reopen' },
      );
      await addPreparedFile('audio.ogg');
      const userPresetsBeforeUnsaved = await userPresetSnapshot();
      const unsavedEnqueue = await prepareEnqueue(path.join(inDir, 'audio.ogg'));
      const unsavedTask = unsavedEnqueue.task;
      const unsavedRequest = JSON.parse(unsavedEnqueue.request.body || '{}');
      let inlinePreset = null;
      try {
        inlinePreset = JSON.parse(unsavedRequest.preset_json || '{}');
      } catch (error) {
        inlinePreset = null;
      }
      const userPresetsAfterUnsaved = await userPresetSnapshot();
      check(
        'unsaved enqueue sends preset_json (no saved preset name) with edited container',
        Boolean(inlinePreset)
          && unsavedRequest.preset === undefined
          && unsavedRequest.allow_auto_start === true
          && inlinePreset['输出容器'] === editedContainer,
        JSON.stringify({ preset: unsavedRequest.preset, allow_auto_start: unsavedRequest.allow_auto_start, keys: Object.keys(unsavedRequest) }),
      );
      check(
        'unsaved enqueue does not create or modify any user preset',
        JSON.stringify(userPresetsAfterUnsaved) === JSON.stringify(userPresetsBeforeUnsaved),
        JSON.stringify({
          beforeNames: userPresetsBeforeUnsaved.names,
          afterNames: userPresetsAfterUnsaved.names,
          beforeOrder: userPresetsBeforeUnsaved.order,
          afterOrder: userPresetsAfterUnsaved.order,
          beforeContents: presetSummary(userPresetsBeforeUnsaved),
          afterContents: presetSummary(userPresetsAfterUnsaved),
        }),
      );
      const unsavedDetail = await taskDetail(unsavedTask.id);
      check(
        'queued unsaved task carries the edited preset and remains unsaved',
        unsavedDetail.preset
          && unsavedDetail.preset['输出容器'] === editedContainer
          && unsavedTask.state === 'pending',
        JSON.stringify({ state: unsavedTask.state, container: unsavedDetail.preset && unsavedDetail.preset['输出容器'] }),
      );
      await ui.shot('e2e/queue/02-unsaved-preset-enqueued');

      step('queue page: API tasks for actions, error, logs and encode timing');
      await ui.clickControl('nav.queue');
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.route === 'queue'
          && current.queue
          && current.queue_summary
          && current.queue_summary.loaded === true,
        ),
        { message: 'queue page did not load' },
      );
      await ui.waitForControl('queue.menu');
      await ui.waitForControl('queue.row.0');
      const taskApply = await apiEnqueue(FAST_PRESET, path.join(inDir, 'clip.mp4'), false);
      const taskError = await apiEnqueue(FAST_PRESET, path.join(inDir, 'invalid.mp4'), false);
      const taskLong = await apiEnqueue(SLOW_PRESET, longInput, false);
      const taskSse = await apiEnqueue(SLOW_PRESET, longInput, false);
      check(
        'API enqueues create distinct pending tasks visible in the UI',
        [taskApply, taskError, taskLong, taskSse].every((task) => task && task.id)
          && new Set([fastTask.id, unsavedTask.id, taskApply.id, taskError.id, taskLong.id, taskSse.id]).size === 6,
        JSON.stringify([fastTask.id, unsavedTask.id, taskApply.id, taskError.id, taskLong.id, taskSse.id]),
      );
      await ui.waitForState(
        (current) => Boolean(current && current.queue && current.queue.tasks.length >= 6),
        { message: 'UI did not receive all six queue tasks' },
      );
      for (const task of [fastTask, unsavedTask, taskApply, taskError, taskLong, taskSse]) {
        await waitRenderedTask(task.id, 15000);
      }
      await ui.shot('e2e/queue/03-queue-tasks');

      step('queue actions: apply preset, slow-click rename, auto-start toggle and sort');
      const applyBefore = await taskDetail(taskApply.id);
      check(
        'target task starts with the fast mp4 preset before applying the panel preset',
        applyBefore.preset
          && applyBefore.preset['输出容器'] === '.mp4'
          && normalizedPresetName(applyBefore.preset['视频参数_编码器_具体编码']) === 'mpeg4',
        JSON.stringify({ container: applyBefore.preset && applyBefore.preset['输出容器'], codec: applyBefore.preset && applyBefore.preset['视频参数_编码器_具体编码'] }),
      );
      await selectTask(taskApply.id);
      await menuClick('queue.apply_preset');
      const applyAfter = await waitFor(
        async () => {
          const detail = await taskDetail(taskApply.id);
          return detail.preset && detail.preset['输出容器'] === editedContainer ? detail : null;
        },
        { timeout: 15000, message: 'apply preset did not update the selected pending task' },
      );
      check(
        'apply-preset menu replaces the pending task preset with the current panel preset',
        applyAfter.preset['输出容器'] === editedContainer,
        JSON.stringify({ container: applyAfter.preset['输出容器'] }),
      );

      await selectTask(unsavedTask.id);
      // 选择点击落在整行中心，随后点击已渲染的任务名锚点：两击位置相距超过
      // egui 双击的 6px 判定距离，因此这是已选中行的单次慢速点击（不需要固定延时）。
      await ui.waitForControl(`queue.selected.${unsavedTask.id}`, { timeout: 5000 });
      const renameIndex = await renderedIndex(unsavedTask.id);
      await ui.waitForControl(`queue.name.${renameIndex}`, { timeout: 5000 });
      const renamePatchBefore = apiRequests(`/api/v1/tasks/${unsavedTask.id}`, 'PATCH').length;
      await ui.clickControl(`queue.name.${renameIndex}`);
      await ui.waitForControl(`queue.name_edit.${renameIndex}`, { timeout: 5000 });
      await ui.waitForFrames(4);
      await page.keyboard.press('Control+A');
      await page.keyboard.type(RENAMED_TASK, { delay: 5 });
      await page.keyboard.press('Enter');
      await ui.waitForControlGone(`queue.name_edit.${renameIndex}`, { timeout: 5000 });
      await waitFor(
        () => apiRequests(`/api/v1/tasks/${unsavedTask.id}`, 'PATCH').length > renamePatchBefore
          ? true
          : null,
        { timeout: 5000, message: 'slow-click rename did not send a PATCH request' },
      );
      const renamedUiState = await waitUiTask(unsavedTask.id, (task) => task.name === RENAMED_TASK, {
        message: 'slow-click rename did not update the UI task name',
      });
      const renamedApi = await waitApiTask(unsavedTask.id, (task) => task.name === RENAMED_TASK, {
        message: 'slow-click rename did not update the server task name',
      });
      const renameRequests = apiRequests(`/api/v1/tasks/${unsavedTask.id}`, 'PATCH').slice(renamePatchBefore);
      const renameBodies = renameRequests.map((request) => {
        try {
          return JSON.parse(request.body || '{}');
        } catch (error) {
          return { invalid_json: request.body };
        }
      });
      const renamedUiName = renamedUiState.queue.tasks
        .find((task) => task.id === unsavedTask.id).name;
      check(
        'slow-click inline rename commits once to UI and server',
        renameRequests.length === 1
          && renameBodies.length === 1
          && renameBodies[0].name === RENAMED_TASK
          && renamedUiName === RENAMED_TASK
          && renamedApi.name === RENAMED_TASK,
        JSON.stringify({
          patches: renameRequests.length,
          bodies: renameBodies,
          uiName: renamedUiName,
          apiName: renamedApi.name,
        }),
      );
      await ui.shot('e2e/queue/04-renamed');

      const fastBeforeToggle = (await getApiQueue()).find((task) => task.id === fastTask.id);
      await selectTask(fastTask.id);
      await waitRenderedAuto(fastTask.id, fastBeforeToggle.allow_auto_start);
      await menuClick('queue.auto_start');
      const toggled = await waitFor(
        async () => {
          const task = (await getApiQueue()).find((entry) => entry.id === fastTask.id);
          return task && task.allow_auto_start !== fastBeforeToggle.allow_auto_start ? task : null;
        },
        { timeout: 10000, message: 'auto-start menu did not toggle the task flag' },
      );
      await waitUiTask(fastTask.id, (task) => task.auto_start === toggled.allow_auto_start, {
        message: 'UI auto-start flag did not match server after toggle',
      });
      await waitRenderedAuto(fastTask.id, toggled.allow_auto_start);
      check(
        'auto-start menu toggles the server/UI task flag',
        toggled.allow_auto_start === !fastBeforeToggle.allow_auto_start,
        JSON.stringify({ before: fastBeforeToggle.allow_auto_start, after: toggled.allow_auto_start }),
      );
      await selectTask(fastTask.id);
      await menuClick('queue.auto_start');
      await waitFor(
        async () => {
          const task = (await getApiQueue()).find((entry) => entry.id === fastTask.id);
          return task && task.allow_auto_start === fastBeforeToggle.allow_auto_start;
        },
        { timeout: 10000, message: 'auto-start menu did not restore the task flag' },
      );
      await waitRenderedAuto(fastTask.id, fastBeforeToggle.allow_auto_start);

      await ui.waitForState(
        (current) => Boolean(current && current.queue && current.queue.tasks.length >= 6),
        { message: 'queue state missing before reorder' },
      );
      const orderBefore = await renderedOrder();
      if (orderBefore.length < 2) throw new Error('not enough rendered tasks for reorder');
      const sortTarget = orderBefore[0];
      await selectTask(sortTarget);
      await menuClick('queue.move_down');
      const orderAfter = await waitFor(
        async () => {
          const ids = (await getApiQueue()).map((task) => task.id);
          return JSON.stringify(ids) !== JSON.stringify(orderBefore) ? ids : null;
        },
        { timeout: 10000, message: 'move-down menu did not reorder the queue' },
      );
      const uiOrder = await waitFor(
        async () => {
          const rendered = await renderedOrder();
          return JSON.stringify(rendered) === JSON.stringify(orderAfter) ? rendered : null;
        },
        { timeout: 10000, message: 'rendered queue order did not follow the server order' },
      );
      check(
        'sort menu moves the selected task and UI order follows the server order',
        JSON.stringify(orderAfter) === JSON.stringify(uiOrder)
          && orderAfter.indexOf(sortTarget) === orderBefore.indexOf(sortTarget) + 1,
        JSON.stringify({ before: orderBefore, after: orderAfter, ui: uiOrder }),
      );

      step('queue actions: start, pause, resume and stop a real long encode');
      await queueAction(taskLong.id, 'queue.start');
      await waitUiTask(taskLong.id, (task) => task.state === 'running', {
        message: 'long task did not reach running in UI',
      });
      await waitRenderedState(taskLong.id, 'running');
      await waitApiTask(taskLong.id, (task) => task.state === 'running', {
        message: 'long task did not reach running on server',
      });
      await waitUiTask(taskLong.id, (task) => task.progress > 0, {
        timeout: 20000,
        message: 'long task did not report progress',
      });
      await ui.shot('e2e/queue/05-long-running');
      await queueAction(taskLong.id, 'queue.pause');
      await waitUiTask(taskLong.id, (task) => task.state === 'paused', {
        message: 'long task did not reach paused',
      });
      await waitRenderedState(taskLong.id, 'paused');
      await waitApiTask(taskLong.id, (task) => task.state === 'paused', {
        message: 'long task did not reach paused on server',
      });
      await ui.shot('e2e/queue/06-long-paused');
      await queueAction(taskLong.id, 'queue.resume');
      await waitUiTask(taskLong.id, (task) => task.state === 'running', {
        message: 'long task did not resume',
      });
      await waitRenderedState(taskLong.id, 'running');
      await waitApiTask(taskLong.id, (task) => task.state === 'running', {
        message: 'long task did not resume on server',
      });
      await queueAction(taskLong.id, 'queue.stop');
      await waitUiTask(taskLong.id, (task) => task.state === 'stopped', {
        message: 'long task did not stop',
      });
      await waitRenderedState(taskLong.id, 'stopped');
      const stoppedTask = await waitApiTask(taskLong.id, (task) => task.state === 'stopped', {
        message: 'long task did not stop on server',
      });
      check(
        'start/pause/resume/stop drive the real encoder and server state',
        stoppedTask.state === 'stopped',
        JSON.stringify({ state: stoppedTask.state }),
      );
      await ui.shot('e2e/queue/07-long-stopped');

      step('error task opens the failure dialog with exit code and advice, reset removes the failure');
      await selectTask(taskError.id);
      await ui.clickControl('queue.start');
      const errorState = await ui.waitForState(
        (current) => Boolean(current && current.error_dialog),
        { timeout: 30000, message: 'failing task did not open the error dialog' },
      );
      const errorDialog = errorState.error_dialog;
      check(
        'error dialog names the task, exit code and diagnostic advice',
        errorDialog.task_id === taskError.id
          && /退出码/.test(errorDialog.title)
          && /退出码：/.test(errorDialog.message)
          && /建议：/.test(errorDialog.message)
          && errorDialog.confirm_text === '确定',
        JSON.stringify({ title: errorDialog.title, message: errorDialog.message, task_id: errorDialog.task_id }),
      );
      await ui.waitForControl('error.confirm');
      await ui.waitForControl('error.view_log');
      await ui.shot('e2e/queue/08-error-dialog');
      await ui.clickControl('error.confirm');
      await ui.waitForState(
        (current) => Boolean(current && current.error_dialog === null),
        { message: 'error dialog did not close on confirm' },
      );
      await ui.waitForControlGone('error.confirm', { timeout: 5000 });
      const failedTask = await waitApiTask(
        taskError.id,
        (task) => task.state === 'error',
        { message: 'failing task did not reach error state' },
      );
      await waitUiTask(taskError.id, (task) => task.state === 'error', {
        timeout: 15000,
        message: 'UI error task state did not arrive',
      });
      const uiFailed = (await uiTasks()).find((task) => task.id === taskError.id);
      check(
        'failed task carries a server failure summary with exit code/advice and UI error state',
        failedTask.failure
          && failedTask.failure.kind === 'stage_exit'
          && Number.isInteger(failedTask.failure.exit_code)
          && String(failedTask.failure.advice || '').length > 0
          && uiFailed
          && uiFailed.state === 'error'
          && uiFailed.failure
          && uiFailed.failure.kind === 'stage_exit',
        JSON.stringify({ failure: failedTask.failure, uiFailure: uiFailed && uiFailed.failure }),
      );
      await waitRenderedState(taskError.id, 'error', 15000);
      await selectTask(taskError.id);
      await ui.clickControl('queue.reset');
      await ui.waitForFrames(20);
      let resetApiError = null;
      let resetApiTask = null;
      try {
        resetApiTask = await waitApiTask(
          taskError.id,
          (task) => task.state === 'pending',
          { timeout: 10000, message: 'reset did not return the server task to pending' },
        );
      } catch (error) {
        resetApiError = error.message;
      }
      let resetUiError = null;
      let resetUiTask = null;
      try {
        await waitUiTask(taskError.id, (task) => task.state === 'pending', {
          timeout: 10000,
          message: 'reset did not return the error task to pending in UI',
        });
        resetUiTask = (await uiTasks()).find((task) => task.id === taskError.id);
      } catch (error) {
        resetUiError = error.message;
      }
      if (resetApiError || resetUiError) {
        const latestApi = (await getApiQueue()).find((task) => task.id === taskError.id) || null;
        const latestUi = (await uiTasks()).find((task) => task.id === taskError.id) || null;
        check(
          'reset clears the failure and returns the task to pending',
          false,
          JSON.stringify({
            resetApiError,
            resetUiError,
            allowAutoStartBeforeReset: failedTask.allow_auto_start,
            latestApi: latestApi && { state: latestApi.state, allow_auto_start: latestApi.allow_auto_start, failure: latestApi.failure },
            latestUi: latestUi && { state: latestUi.state, auto_start: latestUi.auto_start, failure: latestUi.failure, can_reset: latestUi.can_reset },
            selectedNotInState: true,
          }),
        );
      }
      const resetTask = await waitApiTask(taskError.id, (task) => task.state === 'pending', {
        message: 'reset did not return the server task to pending',
      });
      await waitRenderedState(taskError.id, 'pending', 15000);
      check(
        'reset clears the failure and returns the task to pending',
        resetTask.state === 'pending' && !resetTask.failure,
        JSON.stringify({ state: resetTask.state, failure: resetTask.failure }),
      );
      await stopAndRemoveTask(taskError.id);

      await selectTask(taskApply.id);
      await ui.clickControl('queue.remove');
      await waitFor(
        async () => !(await getApiQueue()).some((task) => task.id === taskApply.id),
        { timeout: 10000, message: 'remove did not delete the task on the server' },
      );
      await ui.waitForState(
        (current) => Boolean(current && current.queue && !current.queue.tasks.some((task) => task.id === taskApply.id)),
        { message: 'remove did not delete the task from the UI queue' },
      );
      await waitFor(
        async () => {
          const controls = await ui.controls();
          return !controls.some((control) => control.name === `queue.rendered.${taskApply.id}`);
        },
        { timeout: 10000, message: 'rendered queue row was not removed' },
      );

      step('view task parameters from the row context menu');
      const rowPoint = await ui.settledControlPoint(`queue.rendered.${fastTask.id}`);
      await page.mouse.click(rowPoint.x, rowPoint.y, { button: 'right' });
      await ui.waitForControl('queue.view_params', { timeout: 5000 });
      await ui.clickControl('queue.view_params');
      await ui.waitForControl('queue.view_params.copy_command', { timeout: 5000 });
      await ui.waitForControl('queue.view_params.copy_overview', { timeout: 5000 });
      await ui.shot('e2e/queue/09-view-params');
      await page.keyboard.press('Escape');
      await ui.waitForControlGone('queue.view_params.copy_command', { timeout: 5000 });
      check(
        'row context menu opens the parameter/command window and Escape closes it',
        (await ui.controls()).every((control) => !control.name.startsWith('queue.view_params.')),
        (await ui.controls()).map((control) => control.name).filter((name) => name.startsWith('queue.view_params.')).join(','),
      );

      step('log window: subscribe, multi-tab, active switch and export download');
      await openLogForTask(fastTask.id);
      await waitUiLogMatchesServer(fastTask.id, 15000);
      const fastServerLog = await getTaskLog(fastTask.id);
      check(
        'opening a task log subscribes and receives real server entries',
        apiRequests(`/api/v1/tasks/${fastTask.id}/log`, 'POST').length > 0
          && fastServerLog.entries.length > 0
          && fastServerLog.entries.some((entry) => /ffmpeg|编码|完成|开始|进程|系统/.test(entry.text)),
        JSON.stringify({ posts: apiRequests(`/api/v1/tasks/${fastTask.id}/log`, 'POST').length, entries: fastServerLog.entries.length, sample: fastServerLog.entries.slice(0, 3) }),
      );
      await ui.shot('e2e/queue/10-log-window-single-tab');
      await openSecondLogTab(taskLong.id);
      await waitUiLogMatchesServer(taskLong.id, 15000);
      let logControls = (await ui.controls()).map((control) => control.name);
      check(
        'opening a second task adds a second tab and activates it',
        logControls.includes(`log.tab.${fastTask.id}`)
          && logControls.includes(`log.tab.${taskLong.id}`)
          && logControls.includes(`log.active.${taskLong.id}`)
          && !logControls.includes(`log.active.${fastTask.id}`),
        JSON.stringify(logControls.filter((name) => name.startsWith('log.tab') || name.startsWith('log.active'))),
      );
      await ui.clickControl(`log.tab.${fastTask.id}`);
      await ui.waitForControl(`log.active.${fastTask.id}`, { timeout: 5000 });
      logControls = (await ui.controls()).map((control) => control.name);
      check(
        'clicking a tab switches the active log tab',
        logControls.includes(`log.active.${fastTask.id}`)
          && !logControls.includes(`log.active.${taskLong.id}`),
        JSON.stringify(logControls.filter((name) => name.startsWith('log.active'))),
      );
      await ui.shot('e2e/queue/11-log-window-multi-tab');
      const fastExport = await exportActiveLog(fastTask.id);
      check(
        'export downloads the active log text through the server export endpoint',
        fastExport.suggestedFilename.includes(fastTask.id)
          && fastExport.suggestedFilename.endsWith('.txt')
          && fastExport.text.length > 0
          && fastExport.text === fastExport.exportedText
          && fastExport.text === normalizedLogEntries(fastServerLog.entries).join('\n'),
        JSON.stringify({
          filename: fastExport.suggestedFilename,
          length: fastExport.text.length,
          exportedLength: fastExport.exportedText.length,
          exportRequests: fastExport.exportRequest.length,
        }),
      );
      const deleteFastBefore = apiRequests(`/api/v1/tasks/${fastTask.id}/log`, 'DELETE').length;
      await ui.clickControl(`log.tab_close.${fastTask.id}`);
      await ui.waitForControlGone(`log.tab.${fastTask.id}`, { timeout: 5000 });
      await ui.waitForControl(`log.active.${taskLong.id}`, { timeout: 5000 });
      await waitFor(
        () => apiRequests(`/api/v1/tasks/${fastTask.id}/log`, 'DELETE').length > deleteFastBefore,
        { timeout: 5000, message: 'closing the log tab did not unsubscribe the task log' },
      );
      check(
        'closing the active log tab activates the neighbor and unsubscribes',
        (await ui.controls()).every((control) => control.name !== `log.tab.${fastTask.id}`)
          && (await ui.controls()).some((control) => control.name === `log.active.${taskLong.id}`),
        JSON.stringify((await ui.controls()).map((control) => control.name).filter((name) => name.startsWith('log.'))),
      );
      const deleteLongBefore = apiRequests(`/api/v1/tasks/${taskLong.id}/log`, 'DELETE').length;
      await ui.clickControl(`log.tab_close.${taskLong.id}`);
      await waitFor(
        async () => (await ui.controls()).every((control) => !control.name.startsWith('log.')),
        { timeout: 10000, message: 'closing the last log tab did not close the log window' },
      );
      await waitFor(
        () => apiRequests(`/api/v1/tasks/${taskLong.id}/log`, 'DELETE').length > deleteLongBefore,
        { timeout: 5000, message: 'closing the last log tab did not unsubscribe its task log' },
      );

      step('SSE disconnect/reconnect, Last-Event-ID replay and after_seq resync');
      await selectTask(taskSse.id);
      await ui.clickControl('queue.start');
      await waitUiTask(taskSse.id, (task) => task.state === 'running', {
        timeout: 20000,
        message: 'SSE slow task did not start',
      });
      await waitRenderedState(taskSse.id, 'running', 15000);
      await openLogForTask(taskSse.id);
      await openSecondLogTab(taskLong.id);
      await waitFor(
        async () => {
          const state = await stateNow();
          const log = state && state.queue && state.queue.logs ? state.queue.logs[taskSse.id] : null;
          return log && log.line_count > 0;
        },
        { timeout: 20000, message: 'running task log did not deliver entries before SSE fault injection' },
      );
      const taskC = await apiEnqueue(FAST_PRESET, path.join(inDir, 'clip.webm'), false);
      await waitRenderedTask(taskC.id, 15000);
      api2 = new ApiClient(baseUrl);
      const api2Login = await api2.login(ctx.password);
      check(
        'second API session logs in for unsubscribed-log gap injection',
        api2Login.status === 200 && Boolean(api2Login.json && api2Login.json.csrf_token),
        String(api2Login.status),
      );
      const subscribeC = await api2.request('POST', `/api/v1/tasks/${taskC.id}/log`, { body: {} });
      check(
        'second API session subscribes to the gap task log',
        subscribeC.status === 200 && Boolean(subscribeC.json),
        `${subscribeC.status} ${String(subscribeC.text).slice(0, 120)}`,
      );
      const sseLogCursor = apiLog.length;
      const esBefore = await page.evaluate(() => {
        const list = window.__e2eEventSources || [];
        const source = list[list.length - 1];
        if (!source) return null;
        const lastEventId = source.lastEventId || source.__e2eLastEventId || '';
        source.close();
        return { count: list.length, lastEventId, readyState: source.readyState };
      });
      check(
        'browser EventSource fault injection closes the live stream with a last event id',
        Boolean(esBefore && Number(esBefore.lastEventId) > 0 && esBefore.readyState === 2),
        JSON.stringify(esBefore),
      );
      const startC = await api.request('POST', '/api/v1/queue/actions', {
        body: { action: 'start', ids: [taskC.id] },
      });
      const completedC = await waitApiTask(taskC.id, (task) => task.state === 'completed', {
        timeout: 30000,
        message: 'gap task did not complete while the browser was offline',
      });
      const gapLog = await waitFor(
        async () => {
          const res = await api2.request('GET', `/api/v1/tasks/${encodeURIComponent(taskC.id)}/log`);
          return res.status === 200 && res.json && res.json.entries.length > 0 ? res.json : null;
        },
        { timeout: 15000, message: 'gap task log entries did not appear for the second session' },
      );
      check(
        'browser SSE is closed while another session keeps the gap task log in the hub',
        startC.status === 200 && completedC.state === 'completed' && gapLog.entries.length > 0,
        JSON.stringify({ start: startC.status, state: completedC.state, gapLogEntries: gapLog.entries.length }),
      );
      let injectedLastEventId = null;
      await page.route('**/api/v1/events', async (route) => {
        if (route.request().method() === 'GET' && esBefore && esBefore.lastEventId) {
          injectedLastEventId = String(esBefore.lastEventId);
          await route.continue({
            headers: {
              ...route.request().headers(),
              'Last-Event-ID': injectedLastEventId,
            },
          });
          return;
        }
        await route.continue();
      });
      await ui.clickControl('topbar.reconnect');
      await page.waitForFunction(
        (count) => (window.__e2eEventSources || []).length > count,
        esBefore.count,
        { timeout: 10000 },
      );
      await ui.waitForState(
        (current) => Boolean(current && current.sse_status === 'open'),
        { timeout: 30000, message: 'SSE did not reopen after the reconnect action' },
      );
      const reconnectRequest = await waitFor(
        () => apiLog.slice(sseLogCursor).find(
          (entry) => entry.kind === 'request'
            && entry.method === 'GET'
            && entry.path === '/api/v1/events',
        ) || null,
        { timeout: 15000, message: 'SSE reconnect request was not observed' },
      );
      check(
        'reconnect carries the captured Last-Event-ID',
        injectedLastEventId === String(esBefore.lastEventId)
          && Boolean(reconnectRequest),
        JSON.stringify({
          captured: esBefore.lastEventId,
          injected: injectedLastEventId,
          requestHeader: reconnectRequest.lastEventId,
        }),
      );
      const resyncRequest = await waitFor(
        () => apiLog.slice(sseLogCursor).find((entry) => {
          if (entry.kind !== 'request' || entry.method !== 'GET') return false;
          if (!/^\/api\/v1\/tasks\/[^/]+\/log$/.test(entry.path)) return false;
          const params = new URLSearchParams(entry.query);
          return Number(params.get('after_seq') || 0) > 0;
        }) || null,
        { timeout: 15000, message: 'resync did not refetch an open log with after_seq' },
      );
      await page.unroute('**/api/v1/events');
      const resyncAfterSeq = Number(new URLSearchParams(resyncRequest.query).get('after_seq'));
      check(
        'resync uses a non-zero after_seq cursor for an open task log',
        resyncAfterSeq > 0,
        JSON.stringify({ path: resyncRequest.path, query: resyncRequest.query }),
      );
      const sseBeforeStop = (await getApiQueue()).find((task) => task.id === taskSse.id);
      if (sseBeforeStop && ['running', 'paused'].includes(sseBeforeStop.state)) {
        const stopRes = await api.request('POST', '/api/v1/queue/actions', {
          body: { action: 'stop', ids: [taskSse.id] },
        });
        check(
          'SSE slow task can be stopped after reconnect',
          stopRes.status === 200,
          String(stopRes.status),
        );
      }
      const sseFinal = await waitApiTask(
        taskSse.id,
        (task) => ['stopped', 'completed'].includes(task.state),
        { timeout: 30000, message: 'SSE slow task did not reach a terminal state' },
      );
      await waitUiTask(taskSse.id, (task) => task.state === sseFinal.state, {
        timeout: 15000,
        message: 'UI SSE slow task did not reach its terminal state',
      });
      await waitRenderedState(taskSse.id, sseFinal.state, 15000);
      await waitUiLogMatchesServer(taskSse.id, 20000);
      await waitUiLogMatchesServer(taskLong.id, 20000);
      const reconciledQueue = await waitFor(
        async () => {
          const apiIds = (await getApiQueue()).map((task) => task.id).sort();
          const state = await stateNow();
          const uiTasksNow = state && state.queue && state.queue.tasks ? state.queue.tasks : [];
          const uiIds = uiTasksNow.map((task) => task.id).sort();
          const gapUi = uiTasksNow.find((task) => task.id === taskC.id);
          return JSON.stringify(apiIds) === JSON.stringify(uiIds)
            && gapUi
            && gapUi.state === 'completed'
            && new Set(uiIds).size === uiIds.length
            ? { apiIds, uiIds, gapUi }
            : null;
        },
        { timeout: 20000, message: 'queue snapshot did not resync after SSE reconnect' },
      );
      check(
        'SSE reconnect resyncs the queue snapshot without duplicate or missing tasks',
        reconciledQueue.apiIds.length === reconciledQueue.uiIds.length
          && reconciledQueue.gapUi.state === 'completed',
        JSON.stringify({ api: reconciledQueue.apiIds.length, ui: reconciledQueue.uiIds.length, gap: reconciledQueue.gapUi.state }),
      );
      const sseUiLog = (await stateNow()).queue.logs[taskSse.id];
      const longUiLog = (await stateNow()).queue.logs[taskLong.id];
      const sseServerLog = await getTaskLog(taskSse.id);
      const longServerLog = await getTaskLog(taskLong.id);
      check(
        'after SSE resync both open logs still contain every server entry',
        Boolean(sseUiLog && longUiLog)
          && sseUiLog.line_count === sseServerLog.entries.length
          && longUiLog.line_count === longServerLog.entries.length
          && sseUiLog.line_count > 0
          && longUiLog.line_count > 0,
        JSON.stringify({
          sseUi: sseUiLog && sseUiLog.line_count,
          sseServer: sseServerLog.entries.length,
          longUi: longUiLog && longUiLog.line_count,
          longServer: longServerLog.entries.length,
        }),
      );
      await ui.shot('e2e/queue/12-sse-reconnected');
      const deleteSseBefore = apiRequests(`/api/v1/tasks/${taskSse.id}/log`, 'DELETE').length;
      const deleteLongBeforeSse = apiRequests(`/api/v1/tasks/${taskLong.id}/log`, 'DELETE').length;
      await ui.clickControl(`log.tab_close.${taskSse.id}`);
      await ui.waitForControlGone(`log.tab.${taskSse.id}`, { timeout: 5000 });
      await ui.clickControl(`log.tab_close.${taskLong.id}`);
      await ui.waitForControlGone(`log.tab.${taskLong.id}`, { timeout: 5000 });
      await waitFor(
        async () => (await ui.controls()).every((control) => !control.name.startsWith('log.')),
        { timeout: 10000, message: 'log window did not close after closing all tabs' },
      );
      await waitFor(
        () => apiRequests(`/api/v1/tasks/${taskSse.id}/log`, 'DELETE').length > deleteSseBefore
          && apiRequests(`/api/v1/tasks/${taskLong.id}/log`, 'DELETE').length > deleteLongBeforeSse,
        { timeout: 5000, message: 'closing the log tabs did not unsubscribe their tasks' },
      );
      check(
        'closing the log tabs unsubscribes both tasks and closes the window',
        (await ui.controls()).every((control) => !control.name.startsWith('log.')),
        JSON.stringify((await ui.controls()).map((control) => control.name).filter((name) => name.startsWith('log.'))),
      );
      await api2.request('DELETE', `/api/v1/tasks/${taskC.id}/log`);
      await api2.logout();
      api2 = null;
      await stopAndRemoveTask(taskSse.id, { waitRendered: false });
      await stopAndRemoveTask(taskLong.id, { waitRendered: false });
      await stopAndRemoveTask(taskC.id, { waitRendered: false });

      step('CSRF csrf_failed: tampered frontend token is refreshed and the write retried once');
      const taskCsrf = await apiEnqueue(FAST_PRESET, path.join(inDir, 'clip.mp4'), false);
      await waitRenderedTask(taskCsrf.id, 15000);
      const csrfBefore = (await getApiQueue()).find((task) => task.id === taskCsrf.id);
      const csrfPatchBefore = apiResponses(`/api/v1/tasks/${taskCsrf.id}`, 'PATCH').length;
      const sessionGetBefore = apiRequests('/api/v1/auth/session', 'GET').length;
      const tamperObserved = await installTamperedCsrfRoute();
      await page.reload({ waitUntil: 'load', timeout: config.navigationTimeoutMs });
      await waitFor(() => tamperObserved(), { timeout: 15000, message: 'tampered /auth/session response was not served' });
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.auth
          && current.auth.authenticated === true
          && current.route === 'queue'
          && current.queue_summary
          && current.queue_summary.loaded === true,
        ),
        { timeout: 30000, message: 'app did not restore queue after reload with tampered CSRF token' },
      );
      await ui.waitForState(
        (current) => Boolean(current && current.sse_status === 'open'),
        { timeout: 30000, message: 'SSE did not reopen after CSRF tamper reload' },
      );
      await waitRenderedTask(taskCsrf.id, 15000);
      await selectTask(taskCsrf.id);
      await menuClick('queue.auto_start');
      const csrfResult = await waitFor(
        async () => {
          const apiTask = (await getApiQueue()).find((task) => task.id === taskCsrf.id);
          const patchStatuses = apiResponses(`/api/v1/tasks/${taskCsrf.id}`, 'PATCH')
            .slice(csrfPatchBefore)
            .map((entry) => entry.status);
          const sessionRequests = apiRequests('/api/v1/auth/session', 'GET').slice(sessionGetBefore);
          return apiTask
            && apiTask.allow_auto_start !== csrfBefore.allow_auto_start
            && patchStatuses.includes(403)
            && patchStatuses[patchStatuses.length - 1] === 200
            && sessionRequests.length >= 2
            ? { apiTask, patchStatuses, sessionRequests }
            : null;
        },
        { timeout: 15000, message: 'tampered CSRF token did not trigger 403 + refresh + successful retry' },
      );
      await waitRenderedAuto(taskCsrf.id, csrfResult.apiTask.allow_auto_start, 15000);
      check(
        'frontend refreshes CSRF once and retries the write successfully',
        csrfResult.patchStatuses.join(',') === '403,200'
          && csrfResult.sessionRequests.length >= 2
          && csrfResult.apiTask.allow_auto_start !== csrfBefore.allow_auto_start,
        JSON.stringify({
          patchStatuses: csrfResult.patchStatuses,
          sessionGetsAfterReload: csrfResult.sessionRequests.length,
          autoStartBefore: csrfBefore.allow_auto_start,
          autoStartAfter: csrfResult.apiTask.allow_auto_start,
        }),
      );
      await ui.shot('e2e/queue/13-csrf-refreshed');
      await page.unroute('**/api/v1/auth/session');
      sessionRouteInstalled = false;
      await stopAndRemoveTask(taskCsrf.id);

      step('service restart recovery: queue, settings, presets and empty logs');
      const beforeRestartTasks = await getApiQueue();
      check(
        'restart setup leaves one completed log task and one pending task',
        beforeRestartTasks.length === 2
          && beforeRestartTasks.some((task) => task.id === fastTask.id && task.state === 'completed')
          && beforeRestartTasks.some((task) => task.id === unsavedTask.id && task.state === 'pending'),
        JSON.stringify(beforeRestartTasks.map((task) => ({ id: task.id, state: task.state, name: task.name }))),
      );
      await openLogForTask(fastTask.id);
      await waitFor(
        async () => {
          const current = await stateNow();
          const log = current && current.queue && current.queue.logs ? current.queue.logs[fastTask.id] : null;
          return log && log.line_count > 0;
        },
        { timeout: 15000, message: 'completed task log was not loaded before restart' },
      );
      const settingsForRestart = await api.request('GET', '/api/v1/settings');
      const restartAffinity = settingsForRestart.json.settings.queue.processor_affinity === '0,1' ? '0,2' : '0,1';
      const affinityPatch = await api.request('PATCH', '/api/v1/settings', {
        body: { queue: { processor_affinity: restartAffinity } },
        headers: { 'If-Match': settingsForRestart.json.revision },
      });
      check(
        'distinct queue processor affinity is persisted before restart',
        affinityPatch.status === 200
          && affinityPatch.json
          && affinityPatch.json.settings.queue.processor_affinity === restartAffinity,
        `${affinityPatch.status} ${String(affinityPatch.text).slice(0, 120)}`,
      );
      const beforeLog = await getTaskLog(fastTask.id);
      check(
        'task log has entries before service restart',
        beforeLog.entries.length > 0,
        String(beforeLog.entries.length),
      );
      // Record the intentional outage window before SIGTERM; the gate ends
      // after /healthz recovers plus a short console-event delivery grace.
      restartConsoleGate.begin({ baseUrl, pageUrl: page.url() });
      let restartInfo;
      try {
        restartInfo = await restartE2eServer(ctx);
      } finally {
        restartConsoleGate.end({ graceMs: 500 });
      }
      check(
        'e2e service restarts in place with a new child process',
        Boolean(restartInfo && restartInfo.newPid) && restartInfo.newPid !== restartInfo.oldPid,
        JSON.stringify(restartInfo),
      );
      const oldSessionQueue = await api.request('GET', '/api/v1/queue');
      check(
        'service restart invalidates the previous API session',
        oldSessionQueue.status === 401,
        `${oldSessionQueue.status} ${String(oldSessionQueue.text).slice(0, 120)}`,
      );
      const loginAfterRestart = await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'login'
          && current.auth
          && current.auth.authenticated === false
          && current.auth.session_checked === true,
        ),
        { timeout: 30000, message: 'browser did not fall back to login after service restart' },
      );
      check(
        'browser observes session loss after the service restart',
        loginAfterRestart.view === 'login' && loginAfterRestart.auth.authenticated === false,
        JSON.stringify(loginAfterRestart.auth),
      );
      const apiRelogin = await api.login(ctx.password);
      check(
        'API relogin after restart succeeds',
        apiRelogin.status === 200 && Boolean(apiRelogin.json && apiRelogin.json.csrf_token),
        String(apiRelogin.status),
      );
      state = await loginViaUi(ui, ctx.password, { expectRoute: 'queue' });
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.route === 'queue'
          && current.queue
          && current.queue.tasks
          && current.queue.tasks.some((task) => task.id === fastTask.id && task.state === 'completed')
          && current.queue.tasks.some((task) => task.id === unsavedTask.id && task.state === 'pending')
          && current.settings
          && current.settings.queue
          && current.settings.queue.processor_affinity === restartAffinity,
        ),
        { timeout: 30000, message: 'queue and settings were not restored after restart' },
      );
      const afterRestartQueue = await getApiQueue();
      check(
        'queue tasks and the pending task are restored after restart',
        afterRestartQueue.length === 2
          && afterRestartQueue.some((task) => task.id === fastTask.id && task.state === 'completed')
          && afterRestartQueue.some((task) => task.id === unsavedTask.id && task.state === 'pending' && task.name === RENAMED_TASK),
        JSON.stringify(afterRestartQueue.map((task) => ({ id: task.id, state: task.state, name: task.name }))),
      );
      const serverSettingsAfterRestart = await api.request('GET', '/api/v1/settings');
      const presetsAfterRestart = await api.request('GET', '/api/v1/presets');
      const userPresetsAfterRestart = presetsAfterRestart.json.user.map((entry) => entry.name);
      check(
        'server settings and user presets survive restart',
        serverSettingsAfterRestart.status === 200
          && serverSettingsAfterRestart.json.settings.queue.processor_affinity === restartAffinity
          && state.settings.queue.processor_affinity === restartAffinity
          && [FAST_PRESET, SLOW_PRESET].every((name) => userPresetsAfterRestart.includes(name)),
        JSON.stringify({
          affinityApi: serverSettingsAfterRestart.json.settings.queue.processor_affinity,
          affinityUi: state.settings.queue.processor_affinity,
          presets: userPresetsAfterRestart,
        }),
      );
      const logAfterRestart = await getTaskLog(fastTask.id);
      check(
        'server task logs are empty after restart',
        Array.isArray(logAfterRestart.entries) && logAfterRestart.entries.length === 0,
        JSON.stringify(logAfterRestart.entries.slice(0, 3)),
      );
      await closeAllLogTabs();
      await openLogForTask(fastTask.id);
      const emptyUiLog = await ui.waitForState(
        (current) => Boolean(
          current
          && current.queue
          && current.queue.logs
          && current.queue.logs[fastTask.id]
          && Array.isArray(current.queue.logs[fastTask.id].entries)
          && current.queue.logs[fastTask.id].entries.length === 0,
        ),
        { timeout: 15000, message: 'reopened UI log for the restored task was not empty' },
      );
      check(
        'UI log window shows an empty log for the restored task',
        emptyUiLog.queue.logs[fastTask.id].line_count === 0,
        JSON.stringify(emptyUiLog.queue.logs[fastTask.id]),
      );
      await ui.shot('e2e/queue/14-restart-log-empty');
      await closeAllLogTabs();
      await ui.waitForState(
        (current) => Boolean(current && current.sse_status === 'open'),
        { timeout: 15000, message: 'SSE did not reopen after restart and relogin' },
      );

      await page.goto(`${baseUrl}/?page=prepare`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.route === 'prepare'
          && current.settings
          && current.settings.queue
          && current.settings.queue.processor_affinity === restartAffinity
          && current.prepare,
        ),
        { timeout: 30000, message: 'prepare page did not load restored settings after restart' },
      );
      await ui.waitForControl('prepare.add_files');
      const restartPrepareControls = (await ui.controls()).map((control) => control.name);
      check(
        'prepare page after restart still has no Web-only preset/auto-start controls',
        !restartPrepareControls.some((name) => (
          name === 'prepare.preset_source'
          || name.startsWith('prepare.preset_source.')
          || name === 'prepare.select_preset'
          || name.startsWith('prepare.select_preset.')
          || name === 'prepare.allow_auto_start'
          || name === 'prepare.result'
          || name === 'prepare.preset_empty'
          || name === 'prepare.preset_error'
          || /^prepare\.preset\.\d+$/.test(name)
        ))
          && !('allow_auto_start' in state.prepare)
          && !('preset_list' in state.prepare),
        JSON.stringify({
          prepareKeys: Object.keys(state.prepare),
          controls: restartPrepareControls.filter((name) => name.startsWith('prepare.')),
        }),
      );
      await ui.shot('e2e/queue/15-restart-restored');
      await openPresetManager();
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.preset_manager
          && current.preset_manager.source === 'User'
          && current.preset_manager.list_dirty === false
          && [FAST_PRESET, SLOW_PRESET].every((name) => current.preset_manager.list.includes(name)),
        ),
        { timeout: 15000, message: 'restored user presets did not load in the preset manager' },
      );
      check(
        'UI preset list and settings survive restart',
        [FAST_PRESET, SLOW_PRESET].every((name) => state.preset_manager.list.includes(name))
          && state.settings.queue.processor_affinity === restartAffinity,
        JSON.stringify({ presets: state.preset_manager.list, affinity: state.settings.queue.processor_affinity }),
      );

      step('no-FFmpeg: settings, tools, probe and queue degrade explicitly without crashing');
      await stopAndRemoveTask(fastTask.id, { waitRendered: false });
      const ffmpegBeforeClear = await api.request('GET', '/api/v1/ffmpeg');
      const clearFfmpeg = await api.request('PUT', '/api/v1/ffmpeg/versions', {
        body: { custom_dirs: [], feature_assignments: {} },
        headers: { 'If-Match': ffmpegBeforeClear.json.revision },
      });
      check(
        'FFmpeg configuration is cleared through the API for the no-FFmpeg scenario',
        [200, 204].includes(clearFfmpeg.status),
        `${clearFfmpeg.status} ${String(clearFfmpeg.text).slice(0, 120)}`,
      );
      ffmpegCleared = [200, 204].includes(clearFfmpeg.status);
      const clearedFfmpeg = await api.request('GET', '/api/v1/ffmpeg');
      check(
        'no FFmpeg dirs or assignments remain after clearing',
        clearedFfmpeg.status === 200
          && (clearedFfmpeg.json.custom_dirs || []).length === 0
          && Object.keys(clearedFfmpeg.json.feature_assignments || {}).length === 0,
        JSON.stringify(clearedFfmpeg.json),
      );
      await page.goto(`${baseUrl}/?page=settings/ffmpeg-versions`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.route === 'settings/ffmpeg-versions'
          && current.ffmpeg
          && current.ffmpeg.available === false
          && typeof current.ffmpeg.unavailable_message === 'string'
          && current.ffmpeg.unavailable_message.length > 0,
        ),
        { timeout: 30000, message: 'FFmpeg settings page did not show the no-mount state' },
      );
      await ui.waitForControl('ffmpeg.add_dir');
      const noFfmpegHealth = await ui.bootHealth();
      check(
        'FFmpeg page states FFmpeg is unavailable without crashing',
        state.ffmpeg.custom_dirs.length === 0
          && Object.keys(state.ffmpeg.feature_assignments || {}).length === 0
          && state.ffmpeg.resolved.every((entry) => entry.available === false)
          && noFfmpegHealth.panicked === false
          && noFfmpegHealth.bootError === null,
        JSON.stringify({
          message: state.ffmpeg.unavailable_message,
          resolved: state.ffmpeg.resolved,
          health: noFfmpegHealth,
        }),
      );
      await ui.shot('e2e/queue/16-no-ffmpeg-settings');

      await page.goto(`${baseUrl}/?page=tools/quality`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.route === 'tools/quality'
          && current.tools
          && current.tools.capabilities
          && (current.tools.capabilities.error || current.tools.capabilities.disabled_reason),
        ),
        { timeout: 30000, message: 'tools/quality page did not expose an unavailable capability reason' },
      );
      await ui.waitForControl('tools.quality.model_refresh');
      await ui.waitForControl('tools.quality.start_disabled');
      const toolsControls = await ui.controls();
      const qualityStartEnabled = toolsControls.some((control) => control.name === 'tools.quality.start');
      const qualityStartDisabled = toolsControls.some((control) => control.name === 'tools.quality.start_disabled');
      const qualityRefreshAvailable = toolsControls.some((control) => control.name === 'tools.quality.model_refresh');
      const toolsHealth = await ui.bootHealth();
      check(
        'tools page disables the quality start action with an explicit reason and does not crash',
        Boolean(state.tools.capabilities.error || state.tools.capabilities.disabled_reason)
          && qualityStartDisabled
          && !qualityStartEnabled
          && qualityRefreshAvailable
          && toolsHealth.panicked === false
          && toolsHealth.bootError === null,
        JSON.stringify({
          capabilities: state.tools.capabilities,
          startDisabled: qualityStartDisabled,
          startEnabled: qualityStartEnabled,
          refreshAvailable: qualityRefreshAvailable,
          health: toolsHealth,
        }),
      );
      await ui.shot('e2e/queue/17-no-ffmpeg-tools');

      await page.goto(`${baseUrl}/?page=probe`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'probe'),
        { timeout: 30000, message: 'probe page did not load without FFmpeg' },
      );
      await ui.waitForControl('probe.open');
      await pickFileFromProbe('clip.mp4');
      const probeErrorState = await ui.waitForState(
        (current) => Boolean(
          current
          && current.probe
          && current.probe.loading === false
          && typeof current.probe.error === 'string'
          && current.probe.error.length > 0,
        ),
        { timeout: 30000, message: 'probe page did not report an explicit no-FFmpeg error' },
      );
      const probeHealth = await ui.bootHealth();
      check(
        'probe page reports a clear error without FFmpeg and does not crash',
        /ffmpeg|FFmpeg|不可用|失败/.test(probeErrorState.probe.error)
          && probeHealth.panicked === false
          && probeHealth.bootError === null,
        JSON.stringify({ error: probeErrorState.probe.error, health: probeHealth }),
      );
      await ui.shot('e2e/queue/18-no-ffmpeg-probe');

      await page.goto(`${baseUrl}/?page=queue`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.route === 'queue'
          && current.queue
          && current.queue.tasks.some((task) => task.id === unsavedTask.id),
        ),
        { timeout: 30000, message: 'queue page did not load the pending task without FFmpeg' },
      );
      await waitRenderedTask(unsavedTask.id, 15000);
      await selectTask(unsavedTask.id);
      await ui.clickControl('queue.start');
      const noFfmpegDialogState = await ui.waitForState(
        (current) => Boolean(current && current.error_dialog),
        { timeout: 30000, message: 'starting a queue task without FFmpeg did not show an error dialog' },
      );
      const noFfmpegDialog = noFfmpegDialogState.error_dialog;
      check(
        'queue start without FFmpeg reports the missing FFmpeg in the error dialog',
        noFfmpegDialog.task_id === unsavedTask.id
          && /ffmpeg|FFmpeg/i.test(`${noFfmpegDialog.title}\n${noFfmpegDialog.message}`)
          && /建议：|FFmpeg 版本管理|未找到/.test(noFfmpegDialog.message),
        JSON.stringify({ title: noFfmpegDialog.title, message: noFfmpegDialog.message }),
      );
      await ui.shot('e2e/queue/19-no-ffmpeg-queue-error');
      await ui.clickControl('error.confirm');
      await ui.waitForState(
        (current) => Boolean(current && current.error_dialog === null),
        { message: 'no-FFmpeg error dialog did not close' },
      );
      const noFfmpegTask = await waitFor(
        async () => (await getApiQueue()).find((task) => task.id === unsavedTask.id) || null,
        { timeout: 10000, message: 'no-FFmpeg queue task disappeared unexpectedly' },
      );
      check(
        'no-FFmpeg queue task ends in an explicit error state',
        noFfmpegTask.state === 'error' && Boolean(noFfmpegTask.failure),
        JSON.stringify({ state: noFfmpegTask.state, failure: noFfmpegTask.failure }),
      );

      const ffmpegForRestore = await api.request('GET', '/api/v1/ffmpeg');
      const restoreFfmpeg = await api.request('PUT', '/api/v1/ffmpeg/versions', {
        body: ffmpegBaseline,
        headers: { 'If-Match': ffmpegForRestore.json.revision },
      });
      ffmpegCleared = ![200, 204].includes(restoreFfmpeg.status);
      check(
        'FFmpeg fixture assignment is restored for later suites',
        [200, 204].includes(restoreFfmpeg.status),
        `${restoreFfmpeg.status} ${String(restoreFfmpeg.text).slice(0, 120)}`,
      );
      const restoredFfmpeg = await api.request('GET', '/api/v1/ffmpeg');
      check(
        'restored FFmpeg assignments match the suite baseline',
        restoredFfmpeg.status === 200
          && JSON.stringify(restoredFfmpeg.json.custom_dirs) === JSON.stringify(ffmpegBaseline.custom_dirs)
          && JSON.stringify(restoredFfmpeg.json.feature_assignments) === JSON.stringify(ffmpegBaseline.feature_assignments),
        JSON.stringify({ dirs: restoredFfmpeg.json.custom_dirs, assignments: restoredFfmpeg.json.feature_assignments }),
      );

      step('final cleanup: tasks, test presets and settings baseline');
      await stopAndRemoveTask(unsavedTask.id, { waitRendered: false });
      const remainingCreated = (await getApiQueue()).filter((task) => createdTaskIds.has(task.id));
      check(
        'all queue tasks created by the suite are removed',
        remainingCreated.length === 0,
        JSON.stringify(remainingCreated.map((task) => ({ id: task.id, state: task.state }))),
      );
      for (const name of currentRunPresets) {
        const removed = await api.request('DELETE', `/api/v1/presets/user/${encodeURIComponent(name)}`);
        check(
          `cleanup test preset ${name}`,
          removed.status === 204 || removed.status === 404,
          String(removed.status),
        );
      }
      const presetsAfterCleanup = await api.request('GET', '/api/v1/presets');
      check(
        'test-created user presets are removed',
        [FAST_PRESET, SLOW_PRESET].every((name) => !presetsAfterCleanup.json.user.some((entry) => entry.name === name)),
        JSON.stringify(presetsAfterCleanup.json.user.map((entry) => entry.name)),
      );
      const settingsBeforeRestore = await api.request('GET', '/api/v1/settings');
      const restoreSettings = await api.request('PATCH', '/api/v1/settings', {
        body: {
          queue: {
            processor_affinity: settingsBaseline.queue.processor_affinity,
            auto_start: settingsBaseline.queue.auto_start,
          },
        },
        headers: { 'If-Match': settingsBeforeRestore.json.revision },
      });
      check(
        'suite queue settings baseline is restored',
        restoreSettings.status === 200
          && restoreSettings.json.settings.queue.processor_affinity === settingsBaseline.queue.processor_affinity
          && restoreSettings.json.settings.queue.auto_start === settingsBaseline.queue.auto_start,
        JSON.stringify({ base: settingsBaseline.queue, restored: restoreSettings.json && restoreSettings.json.settings.queue }),
      );
      try { fs.rmSync(longInput, { force: true }); } catch (error) { /* best effort */ }
      check(
        'long test clip is removed after cleanup',
        !fs.existsSync(longInput),
        longInput,
      );

      const restartConsole = restartConsoleGate.snapshot();
      check(
        'connection-refused console errors stay inside the intentional restart window for the tested queue URL',
        restartConsole.window !== null
          && restartConsole.window.endedAt !== null
          && restartConsole.notAllowedCount === 0
          && restartConsole.observed.every((entry) => entry.allowed),
        JSON.stringify({
          window: restartConsole.window,
          observed: restartConsole.observed,
          allowedCount: restartConsole.allowedCount,
          notAllowedCount: restartConsole.notAllowedCount,
        }),
      );
      check(
        'connection-refused request failures stay inside the intentional restart window for the tested queue page and bounded read-only endpoints',
        restartConsole.window !== null
          && restartConsole.window.endedAt !== null
          && restartConsole.requestNotAllowedCount === 0
          && restartConsole.requests.every((entry) => entry.allowed),
        JSON.stringify({
          window: restartConsole.window,
          requests: restartConsole.requests,
          requestAllowedCount: restartConsole.requestAllowedCount,
          requestNotAllowedCount: restartConsole.requestNotAllowedCount,
        }),
      );
      check(
        'queue state has no banned Web-only labels at the stage end',
        findBannedInJson(await stateNow()).length === 0,
        JSON.stringify(findBannedInJson(await stateNow())),
      );
      await ui.shot('e2e/queue/10-core-actions-done');
    } finally {
      if (sessionRouteInstalled) {
        try { await page.unroute('**/api/v1/auth/session'); } catch (error) { /* best effort */ }
      }
      try {
        if (ffmpegCleared && ffmpegBaseline) {
          const current = await api.request('GET', '/api/v1/ffmpeg');
          if (current.status === 200 && current.json) {
            await api.request('PUT', '/api/v1/ffmpeg/versions', {
              body: ffmpegBaseline,
              headers: { 'If-Match': current.json.revision },
            });
          }
        }
      } catch (error) { /* best effort */ }
      try {
        if (createdTaskIds.size > 0) {
          const tasks = await getApiQueue().catch(() => []);
          const ids = tasks.filter((task) => createdTaskIds.has(task.id)).map((task) => task.id);
          const active = tasks
            .filter((task) => createdTaskIds.has(task.id) && ['running', 'paused'].includes(task.state))
            .map((task) => task.id);
          if (active.length > 0) {
            await api.request('POST', '/api/v1/queue/actions', { body: { action: 'stop', ids: active } });
          }
          const removable = tasks
            .filter((task) => createdTaskIds.has(task.id) && !['running', 'paused'].includes(task.state))
            .map((task) => task.id);
          if (removable.length > 0) {
            await api.request('POST', '/api/v1/queue/actions', { body: { action: 'remove', ids: removable } });
          }
          void ids;
        }
      } catch (error) { /* best effort */ }
      try {
        for (const name of currentRunPresets) {
          await api.request('DELETE', `/api/v1/presets/user/${encodeURIComponent(name)}`);
        }
      } catch (error) { /* best effort */ }
      try {
        if (autoStartChanged && settingsBaseline) {
          const current = await api.request('GET', '/api/v1/settings');
          if (current.status === 200 && current.json) {
            await api.request('PATCH', '/api/v1/settings', {
              body: { queue: { auto_start: settingsBaseline.queue.auto_start } },
              headers: { 'If-Match': current.json.revision },
            });
          }
        }
      } catch (error) { /* best effort */ }
      try {
        if (api2) await api2.logout();
      } catch (error) { /* best effort */ }
      try { fs.rmSync(longInput, { force: true }); } catch (error) { /* best effort */ }
      try {
        for (const entry of fs.readdirSync(inDir, { withFileTypes: true })) {
          if (entry.isFile() && !initialInFiles.has(entry.name)) {
            fs.rmSync(path.join(inDir, entry.name), { force: true });
          }
        }
      } catch (error) { /* best effort */ }
    }
  },
};
