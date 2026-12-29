'use strict';

const fs = require('node:fs');
const path = require('node:path');

const { waitForLoginPage, loginViaUi } = require('../helpers/flows');
const {
  ensureFfmpegConfigured,
  nextBuiltinPreset,
  waitFor,
} = require('../helpers/api');
const { findBannedInJson } = require('../helpers/banned');
const { EVENTSOURCE_ABORT_PATTERN, NAVIGATION_ABORT_PATTERNS } = require('../helpers/network');

const BENCH_PRESET = 'e2e-c-benchmark';
const WHISPER_MODEL_NAME = '.e2e-c-whisper-model.bin';
// Native `pages::probe_page::OPEN_FILE_BUTTON_TEXT` (exposed verbatim by
// `state.probe.open_button_text`); pin the exact wording for native parity.
const NATIVE_PROBE_OPEN_TEXT =
  '调用 ffprobe 直接展示输出信息，可以把文件直接拖到下方区域；此功能不兼容转译模式！';

function errorCode(response) {
  return response && response.json && response.json.error && response.json.error.code
    ? response.json.error.code
    : null;
}

module.exports = {
  name: 'tools-monitor-player',
  phase: 'e2e',
  order: 600,
  // Deliberately exercises unauth login, invalid probe responses, and the
  // no-FFmpeg capability errors (503).
  allowedConsoleErrors: [
    /status of 401\b/,
    /status of 422\b/,
    /status of 503\b/,
  ],
  allowedRequestFailures: [
    EVENTSOURCE_ABORT_PATTERN,
    ...NAVIGATION_ABORT_PATTERNS,
    // Full-page navigation in this suite can abort the topbar health probe.
    /\bGET\b .*\/healthz fetch net::ERR_ABORTED/,
  ],
  async run(ctx) {
    const {
      ui, api, page, context, check, step, baseUrl, config, mediaDir, ffmpegDir,
    } = ctx;
    const inDir = path.join(mediaDir, 'in');
    const outDir = path.join(mediaDir, 'out');
    const toolOut = path.join(outDir, 'e2e-c-tools');
    const extractOut = path.join(toolOut, 'extract');
    const fixtureRoot = path.join(mediaDir, '.e2e-c-fixtures');
    const fakeWhisperDir = path.join(fixtureRoot, 'whisper');
    const fakeSlowDir = path.join(fixtureRoot, 'slow');
    const slowBitrateDir = path.join(fixtureRoot, 'bitrate-slow');
    const slowBitrateFile = path.join(inDir, 'slow-bitrate.mp4');
    const largeBitrateFile = path.join(inDir, 'large-bitrate.mp4');
    const capBitrateFile = path.join(inDir, 'cap-bitrate.mp4');
    // Keep the media `in/` directory small: the shared file picker only
    // renders its first eight rows, so at most two extra fixtures fit next to
    // slow-bitrate.mp4 and the four harness files.
    const extraBitrateFiles = [largeBitrateFile, capBitrateFile];
    const whisperModel = path.join(mediaDir, WHISPER_MODEL_NAME);
    const clipMp4 = path.join(inDir, 'clip.mp4');
    const clipWebm = path.join(inDir, 'clip.webm');
    const invalidMp4 = path.join(inDir, 'invalid.mp4');
    const createdTaskIds = new Set();
    const pageApi = [];
    let ffmpegBaseline = null;
    let ffmpegDirty = false;
    let settingsBaseline = null;
    let autoStartDirty = false;
    let benchmarkPresetCreated = false;

    const stateNow = () => ui.state();
    const pageRequests = (pathname, method) => pageApi.filter((entry) => entry.kind === 'request'
      && entry.path === pathname && (!method || entry.method === method));
    const pageResponses = (pathname, method) => pageApi.filter((entry) => entry.kind === 'response'
      && entry.path === pathname && (!method || entry.method === method));
    page.on('request', (request) => {
      try {
        const url = new URL(request.url());
        if (!url.pathname.startsWith('/api/v1/')) return;
        pageApi.push({
          kind: 'request',
          method: request.method(),
          path: url.pathname,
          query: url.search,
          body: request.postData() || '',
        });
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
          query: url.search,
          status: response.status(),
        });
      } catch (error) { /* ignore */ }
    });

    const getQueue = async () => {
      const res = await api.request('GET', '/api/v1/queue');
      if (res.status !== 200 || !res.json) {
        throw new Error(`GET /queue failed: ${res.status} ${String(res.text).slice(0, 200)}`);
      }
      return res.json.snapshot.tasks;
    };
    const waitQueueTask = (predicate, { timeout = 20000, message = 'queue task did not appear' } = {}) => waitFor(
      async () => (await getQueue()).find(predicate) || null,
      { timeout, message },
    );
    const removeTaskById = async (id) => {
      const tasks = await getQueue();
      const task = tasks.find((entry) => entry.id === id);
      if (!task) return false;
      if (['running', 'paused'].includes(task.state)) {
        await api.request('POST', '/api/v1/queue/actions', { body: { action: 'stop', ids: [id] } });
        await waitFor(
          async () => {
            const latest = (await getQueue()).find((entry) => entry.id === id);
            return latest && !['running', 'paused'].includes(latest.state) ? latest : null;
          },
          { timeout: 15000, message: `task ${id} did not stop before cleanup` },
        );
      }
      await api.request('POST', '/api/v1/queue/actions', { body: { action: 'remove', ids: [id] } });
      await waitFor(
        async () => !(await getQueue()).some((entry) => entry.id === id),
        { timeout: 10000, message: `task ${id} was not removed` },
      );
      createdTaskIds.delete(id);
      return true;
    };
    const waitToolRun = (id, predicate, { timeout = 60000, message = 'tool run condition not met' } = {}) => waitFor(
      async () => {
        const res = await api.request('GET', `/api/v1/tools/runs/${encodeURIComponent(id)}`);
        return res.status === 200 && res.json && predicate(res.json) ? res.json : null;
      },
      { timeout, message },
    );
    const bitratePointsPath = (runId, index) => (
      `/api/v1/tools/runs/${encodeURIComponent(runId)}/bitrate/files/${index}/points`
    );
    const fetchBitratePoints = (runId, index, offset = 0, limit = 8192) => api.request(
      'GET',
      `${bitratePointsPath(runId, index)}?offset=${offset}&limit=${limit}`,
    );
    const bitratePointRequestsForRun = (runId) => pageApi.filter((entry) => (
      entry.kind === 'request'
      && entry.method === 'GET'
      && entry.path.startsWith(`/api/v1/tools/runs/${encodeURIComponent(runId)}/bitrate/files/`)
      && entry.path.endsWith('/points')
    ));
    const putFfmpeg = async (dirs, assignments) => {
      const current = await api.request('GET', '/api/v1/ffmpeg');
      if (current.status !== 200 || !current.json) {
        throw new Error(`GET /ffmpeg failed: ${current.status}`);
      }
      return api.request('PUT', '/api/v1/ffmpeg/versions', {
        body: { custom_dirs: dirs, feature_assignments: assignments },
        headers: { 'If-Match': current.json.revision },
      });
    };
    const switchFeature = async (feature, dir) => {
      const assignments = { ...ffmpegBaseline.feature_assignments, [feature]: dir };
      const dirs = [...new Set([...(ffmpegBaseline.custom_dirs || []), dir])];
      const response = await putFfmpeg(dirs, assignments);
      if ([200, 204].includes(response.status)) ffmpegDirty = true;
      return response;
    };
    const restoreFfmpeg = async () => {
      if (!ffmpegBaseline) return null;
      const response = await putFfmpeg(ffmpegBaseline.custom_dirs, ffmpegBaseline.feature_assignments);
      if ([200, 204].includes(response.status)) ffmpegDirty = false;
      return response;
    };
    const writeExecutable = (file, content) => {
      fs.mkdirSync(path.dirname(file), { recursive: true });
      fs.writeFileSync(file, content, { mode: 0o755 });
      fs.chmodSync(file, 0o755);
    };
    const makeFixtures = () => {
      fs.mkdirSync(extractOut, { recursive: true });
      fs.mkdirSync(toolOut, { recursive: true });
      const ffprobeDelegate = `#!/bin/sh\nexec ${JSON.stringify(path.join(ffmpegDir, 'ffprobe'))} "$@"\n`;
      const capabilityScript = `#!/bin/sh
# e2e tools capability + slow-run fixture
case " $* " in
  *" -filters "*) printf 'Filters:\\n ... libvmaf VV->V VMAF\\n ... whisper A->A Whisper\\n ... psnr VV->V PSNR\\n ... ssim VV->V SSIM\\n'; exit 0 ;;
  *" -version "*) echo 'ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers'; exit 0 ;;
  *" -encoders "*) printf 'Encoders:\\n V..... mpeg4 MPEG-4 part 2\\n'; exit 0 ;;
  *" -hwaccels "*) printf 'Hardware acceleration methods:\\nvaapi\\n'; exit 0 ;;
  *" -formats "*) printf 'Formats:\\n DE mp4 MP4\\n'; exit 0 ;;
  *"filter=libvmaf"*) printf 'libvmaf options\\n'; exit 0 ;;
esac
sleep 10
exit 0
`;
      for (const dir of [fakeWhisperDir, fakeSlowDir]) {
        writeExecutable(path.join(dir, 'ffmpeg'), capabilityScript);
        writeExecutable(path.join(dir, 'ffprobe'), ffprobeDelegate);
      }
      // Bitrate fixtures: real ffprobe/probe commands stay fast, while packet
      // sampling for the slow files sleeps long enough for the UI stop button
      // or a terminal protocol injection to observe the running window.
      // `large-bitrate.mp4` emits one packet at 8999s (9000 per-second points,
      // requires paging: offset 0 + 8192) and `cap-bitrate.mp4` emits one packet
      // at 600000s (600001 points > the 600000 single-file limit).
      fs.copyFileSync(clipMp4, slowBitrateFile);
      for (const file of extraBitrateFiles) fs.copyFileSync(clipMp4, file);
      fs.mkdirSync(slowBitrateDir, { recursive: true });
      writeExecutable(
        path.join(slowBitrateDir, 'ffmpeg'),
        `#!/bin/sh\nexec ${JSON.stringify(path.join(ffmpegDir, 'ffmpeg'))} "$@"\n`,
      );
      writeExecutable(
        path.join(slowBitrateDir, 'ffprobe'),
        `#!/bin/sh
case " $* " in
  *" -show_packets "*)
    case " $* " in
      *slow-bitrate.mp4*) sleep 10 ;;
      *large-bitrate.mp4*) printf 'stream_index=0|pts_time=8999.000000|dts_time=8999.000000|duration_time=1.000000|size=125000|flags=K__\\n'; exit 0 ;;
      *cap-bitrate.mp4*) printf 'stream_index=0|pts_time=600000.000000|dts_time=600000.000000|duration_time=1.000000|size=125000|flags=K__\\n'; exit 0 ;;
    esac ;;
esac
exec ${JSON.stringify(path.join(ffmpegDir, 'ffprobe'))} "$@"
`,
      );
      fs.writeFileSync(whisperModel, 'e2e whisper model\n');
    };
    // Tools/probe keep their picker inside page state; only the prepare
    // picker is mirrored into `state.file_picker`. These pickers are therefore
    // driven through their shared e2e control anchors.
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
    const pickerRowIndex = async (name) => {
      // Match the Rust picker's directory-first, lowercased byte-name order.
      // `localeCompare` puts punctuation like `_` before `.`, which differs
      // from the Rust ordering once earlier suites leave output files in `in/`.
      const compareNames = (left, right) => {
        const a = left.toLowerCase();
        const b = right.toLowerCase();
        if (a < b) return -1;
        if (a > b) return 1;
        if (left < right) return -1;
        if (left > right) return 1;
        return 0;
      };
      const entries = fs.readdirSync(inDir, { withFileTypes: true })
        .filter((entry) => !entry.name.startsWith('.'))
        .sort((left, right) => (Number(right.isDirectory()) - Number(left.isDirectory()))
          || compareNames(left.name, right.name));
      const index = entries.findIndex((entry) => entry.name === name);
      if (index < 0) throw new Error(`file picker entry missing: ${name}; entries=${JSON.stringify(entries.map((entry) => entry.name))}`);
      return index;
    };
    const pickFiles = async (openAnchor, names) => {
      await ui.waitForFrames(2);
      await ui.clickControl(openAnchor);
      await waitPickerReady();
      await ui.typeIntoControl('file_picker.path', inDir);
      await ui.clickControl('file_picker.goto');
      await waitPickerDir(inDir);
      for (let index = 0; index < names.length; index += 1) {
        const name = names[index];
        const row = await pickerRowIndex(name);
        if (index === 0) {
          await ui.clickControl(`file_picker.row.${row}`);
        } else {
          // Selecting the first row changes the picker footer height and
          // re-centers the dialog; read the next row anchor only after it has
          // settled (and hovered) so a stale center cannot fall into the gap
          // between rows after the reflow.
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
    const typeInto = async (anchor, text) => {
      await ui.scrollControlIntoView(anchor);
      await ui.typeIntoControl(anchor, text);
    };
    const hasNotice = (fragment, timeout = 10000) => waitFor(
      async () => {
        const state = await stateNow();
        const fromState = state && Array.isArray(state.notices) ? state.notices : [];
        const observed = await ui.observedNotices();
        return [...fromState, ...observed].some((entry) => {
          const text = entry && typeof entry === 'object' ? entry.text : entry;
          return String(text || '').includes(fragment);
        });
      },
      { timeout, message: `notice "${fragment}" was not observed` },
    );
    // Drive one real bitrate UI run (slow fixture keeps it in `running`), then
    // rewrite its first running `GET /tools/runs/{id}` response in the browser
    // into a terminal failure and assert the client-side handling. The real
    // run is cancelled and awaited before returning so no active run leaks.
    const runBitrateTerminalFailureInjection = async ({ files, mutate }) => {
      await page.goto(`${baseUrl}/?page=tools/bitrate`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'tools/bitrate'),
        { timeout: 30000, message: 'bitrate page did not load for a terminal protocol injection' },
      );
      await ui.waitForControl('tools.bitrate.add_files');
      await ui.waitForControl('tools.bitrate.start');
      await pickFiles('tools.bitrate.add_files', files);
      const runPattern = /\/api\/v1\/tools\/runs\/[^/]+(?:\?|$)/;
      let injected = null;
      const handler = async (route) => {
        if (route.request().method() !== 'GET' || injected) {
          await route.continue();
          return;
        }
        const response = await route.fetch();
        let body = null;
        try {
          body = await response.json();
        } catch (error) {
          body = null;
        }
        if (!body || body.tool !== 'bitrate' || body.state !== 'running') {
          await route.fulfill({ response });
          return;
        }
        const fromState = body.state;
        mutate(body);
        injected = { runId: body.id, fromState, toState: body.state };
        await route.fulfill({ response, json: body });
      };
      let finalState = null;
      let noticeTexts = [];
      let realRun = null;
      let realRunFinal = null;
      let pointRequests = [];
      let cleanupId = null;
      try {
        await page.route(runPattern, handler);
        try {
          await ui.clickControl('tools.bitrate.start');
          finalState = await ui.waitForState(
            (current) => Boolean(
              current
              && current.tools
              && current.tools.bitrate
              && current.tools.bitrate.finished === true
              && current.tools.bitrate.running === false
              && Array.isArray(current.notices)
              && current.notices.some((entry) => String(
                entry && typeof entry === 'object' ? entry.text : entry || '',
              ).includes('比特率分析失败：')),
            ),
            {
              timeout: 30000,
              message: 'injected bitrate terminal status did not finish the UI run with an explicit failure notice',
            },
          );
        } finally {
          await page.unroute(runPattern, handler).catch(() => {});
        }
        cleanupId = (injected && injected.runId) || (finalState && finalState.tools.bitrate.run_id);
        noticeTexts = (Array.isArray(finalState.notices) ? finalState.notices : [])
          .map((entry) => String(entry && typeof entry === 'object' ? entry.text : entry || ''));
      } finally {
        if (!cleanupId && injected && injected.runId) cleanupId = injected.runId;
        if (cleanupId) {
          const encoded = encodeURIComponent(cleanupId);
          try {
            const current = await api.request('GET', `/api/v1/tools/runs/${encoded}`);
            if (current.status === 200 && current.json && current.json.state === 'running') {
              await api.request('DELETE', `/api/v1/tools/runs/${encoded}`);
            }
            realRun = current.status === 200 ? current.json : null;
            realRunFinal = await waitToolRun(
              cleanupId,
              (run) => run.state !== 'running',
              { timeout: 15000, message: 'injected real bitrate run did not reach a terminal state during cleanup' },
            );
          } catch (error) {
            realRunFinal = { cleanupError: String(error && error.message ? error.message : error) };
          }
        }
      }
      pointRequests = cleanupId ? bitratePointRequestsForRun(cleanupId) : [];
      return {
        injected, finalState, noticeTexts, pointRequests, realRun, realRunFinal,
      };
    };
    const missingResultCaseOk = (outcome, expectedState) => {
      const state = outcome && outcome.finalState;
      const bitrate = state && state.tools ? state.tools.bitrate : null;
      const files = bitrate && Array.isArray(bitrate.files) ? bitrate.files : null;
      return Boolean(
        outcome
        && outcome.injected
        && outcome.injected.fromState === 'running'
        && outcome.injected.toState === expectedState
        && bitrate
        && bitrate.running === false
        && bitrate.finished === true
        && bitrate.cancelled === false
        && files
        && files.length === 1
        && files.every((file) => (
          file
          && file.status === 'Failed'
          && file.has_analysis === false
          && file.error === '服务端未返回比特率结果'
          && file.point_count === 0
          && file.avg_kbps === null
          && file.min_kbps === null
          && file.max_kbps === null
          && file.summary === null
        ))
        && outcome.noticeTexts.some((text) => text.includes('比特率分析失败：服务端未返回比特率结果'))
        && !outcome.noticeTexts.some((text) => /未获取到.*比特率|比特率分析已停止|比特率分析完成/.test(text))
        && outcome.pointRequests.length === 0
        && outcome.realRunFinal
        && ['cancelled', 'completed', 'failed'].includes(outcome.realRunFinal.state)
      );
    };

    try {
      step('setup: FFmpeg fixture, auto-start off, benchmark preset, fake tool fixtures and login');
      const apiLogin = await api.login(ctx.password);
      check(
        'API login succeeds for tools suite setup',
        apiLogin.status === 200 && Boolean(apiLogin.json && apiLogin.json.csrf_token),
        String(apiLogin.status),
      );
      const ffmpegSetup = await ensureFfmpegConfigured(api, ffmpegDir);
      check(
        'host FFmpeg fixture is assigned to all seven Web features',
        ffmpegSetup.configured === true,
        JSON.stringify(ffmpegSetup.state && ffmpegSetup.state.feature_assignments),
      );
      const ffmpegState = await api.request('GET', '/api/v1/ffmpeg');
      ffmpegBaseline = {
        custom_dirs: ffmpegState.json.custom_dirs,
        feature_assignments: ffmpegState.json.feature_assignments,
      };
      const settingsState = await api.request('GET', '/api/v1/settings');
      settingsBaseline = {
        auto_start: settingsState.json.settings.queue.auto_start,
        revision: settingsState.json.revision,
      };
      if (settingsBaseline.auto_start !== false) {
        const paused = await api.request('PATCH', '/api/v1/settings', {
          body: { queue: { auto_start: false } },
          headers: { 'If-Match': settingsBaseline.revision },
        });
        autoStartDirty = paused.status === 200;
        check(
          'queue auto-start is paused for tool queue enqueue isolation',
          paused.status === 200 && paused.json && paused.json.settings.queue.auto_start === false,
          `${paused.status} ${String(paused.text).slice(0, 160)}`,
        );
      }
      makeFixtures();
      await api.request('DELETE', `/api/v1/presets/user/${encodeURIComponent(BENCH_PRESET)}`);
      const builtin = await nextBuiltinPreset(api);
      const savedPreset = await api.request('POST', '/api/v1/presets/user', {
        body: { name: BENCH_PRESET, preset: builtin.preset },
      });
      benchmarkPresetCreated = [200, 201].includes(savedPreset.status);
      check(
        'runnable benchmark user preset is created through the API',
        benchmarkPresetCreated && savedPreset.json && savedPreset.json.name === BENCH_PRESET,
        `${savedPreset.status} ${String(savedPreset.text).slice(0, 160)}`,
      );
      await context.grantPermissions(['clipboard-read', 'clipboard-write'], { origin: baseUrl }).catch(() => {});

      await page.goto(`${baseUrl}/?page=tools/concat`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await waitForLoginPage(ui);
      let state = await loginViaUi(ui, ctx.password, { expectRoute: 'tools/concat' });
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.tools
          && current.tools.capabilities
          && current.tools.capabilities.loaded === true
          && !current.tools.capabilities.error,
        ),
        { timeout: 30000, message: 'tools capabilities did not load on the tools page' },
      );
      check(
        'tools page capability state is available after browser login',
        state.route === 'tools/concat' && state.tools.capabilities.loaded === true,
        JSON.stringify({
          route: state.route,
          loaded: state.tools.capabilities.loaded,
          error: state.tools.capabilities.error,
        }),
      );

      step('capabilities, structured/raw probe and six-tool plans');
      const featureQueries = ['primary_encode', 'media_info', 'concat', 'mux', 'extract', 'quality', 'bitrate'];
      for (const feature of featureQueries) {
        const res = await api.request('GET', `/api/v1/tools/capabilities?feature=${feature}`);
        check(
          `capabilities for ${feature} return ffmpeg/version/filters`,
          res.status === 200
            && res.json
            && typeof res.json.ffmpeg === 'string'
            && res.json.ffmpeg.length > 0
            && typeof res.json.version === 'string'
            && Array.isArray(res.json.filters)
            && Array.isArray(res.json.encoders),
          `${res.status} ${String(res.text).slice(0, 160)}`,
        );
      }
      const probeRes = await api.request('POST', '/api/v1/tools/probe', { body: { path: clipMp4 } });
      const probeMedia = probeRes.json;
      check(
        'structured /tools/probe returns clip media info with streams',
        probeRes.status === 200
          && probeMedia
          && Array.isArray(probeMedia.streams)
          && probeMedia.streams.length >= 2,
        `${probeRes.status} ${String(probeRes.text).slice(0, 200)}`,
      );
      const rawRes = await api.request('POST', '/api/v1/tools/probe/raw', { body: { path: clipMp4 } });
      check(
        'raw /tools/probe/raw returns ffprobe stdout and metadata',
        rawRes.status === 200
          && rawRes.json
          && typeof rawRes.json.raw === 'string'
          && rawRes.json.raw.includes('"streams"')
          && rawRes.json.raw.includes('"format"')
          && typeof rawRes.json.ffprobe === 'string'
          && Number.isFinite(rawRes.json.elapsed_ms),
        `${rawRes.status} ${String(rawRes.text).slice(0, 160)}`,
      );
      const videoStream = (probeMedia.streams || []).find((stream) => stream.codec_type === 'video')
        || (probeMedia.streams || [])[0];
      check(
        'structured probe exposes a video stream for extraction targets',
        Boolean(videoStream && Number.isInteger(videoStream.index)),
        JSON.stringify(videoStream),
      );
      const extractTargets = [{ stream: videoStream, type_index: 0 }];
      const concatPlanBody = {
        files: [clipMp4, clipWebm],
        output: path.join(toolOut, 'concat-plan.mkv'),
      };
      const muxPlanBody = {
        files: [{ path: clipMp4, video: [{ index: 0 }], audio: [{ index: 0 }] }],
        output: path.join(toolOut, 'mux-plan.mkv'),
      };
      const extractPlanBody = {
        source: clipMp4,
        output_dir: extractOut,
        targets: extractTargets,
      };
      const qualityPlanBody = {
        reference: clipMp4,
        candidates: [{ path: clipWebm }],
        metrics: ['psnr', 'ssim'],
      };
      const bitratePlanBody = { files: [{ path: clipMp4, selection: '' }] };
      const whisperPlanBody = {
        input: clipMp4,
        model: whisperModel,
        destination: path.join(toolOut, 'whisper-plan.srt'),
      };
      const planCases = [
        ['concat', concatPlanBody, 'ffmpeg'],
        ['mux', muxPlanBody, 'ffmpeg'],
        ['extract', extractPlanBody, 'ffmpeg'],
        ['quality', qualityPlanBody, 'ffmpeg'],
        ['bitrate', bitratePlanBody, 'ffprobe'],
      ];
      const plans = {};
      for (const [tool, body, program] of planCases) {
        const response = await api.request('POST', `/api/v1/tools/${tool}/plan`, { body });
        const json = response.json;
        plans[tool] = json;
        check(
          `${tool} plan returns core commands without blocking errors`,
          response.status === 200
            && json
            && Array.isArray(json.errors)
            && json.errors.length === 0
            && Array.isArray(json.commands)
            && json.commands.length >= 1
            && json.commands[0].program === program,
          `${response.status} ${String(response.text).slice(0, 220)}`,
        );
      }
      const hostWhisperPlan = await api.request('POST', '/api/v1/tools/whisper/plan', {
        body: whisperPlanBody,
      });
      check(
        'whisper plan with host FFmpeg reports the missing whisper filter explicitly',
        hostWhisperPlan.status === 200
          && hostWhisperPlan.json
          && Array.isArray(hostWhisperPlan.json.errors)
          && hostWhisperPlan.json.errors.length === 1
          && /whisper/i.test(hostWhisperPlan.json.errors[0])
          && Array.isArray(hostWhisperPlan.json.commands)
          && hostWhisperPlan.json.commands.length === 0,
        `${hostWhisperPlan.status} ${String(hostWhisperPlan.text).slice(0, 200)}`,
      );
      const hostWhisperRun = await api.request('POST', '/api/v1/tools/whisper/run', {
        body: {
          input: clipMp4,
          model: whisperModel,
          destination: path.join(toolOut, 'whisper-host.srt'),
        },
      });
      check(
        'whisper run with host FFmpeg reports the missing whisper filter explicitly',
        hostWhisperRun.status === 422
          && errorCode(hostWhisperRun) === 'invalid_request'
          && /whisper/i.test(String(hostWhisperRun.json && hostWhisperRun.json.error && hostWhisperRun.json.error.message)),
        `${hostWhisperRun.status} ${String(hostWhisperRun.text).slice(0, 200)}`,
      );

      step('API runs: quality/extract/bitrate background runs, polling and terminal state');
      const qualityRunRes = await api.request('POST', '/api/v1/tools/quality/run', { body: qualityPlanBody });
      check(
        'quality run starts as a background run',
        qualityRunRes.status === 200 && qualityRunRes.json && qualityRunRes.json.kind === 'run',
        `${qualityRunRes.status} ${String(qualityRunRes.text).slice(0, 160)}`,
      );
      if (qualityRunRes.json && qualityRunRes.json.run_id) {
        const finished = await waitToolRun(
          qualityRunRes.json.run_id,
          (run) => run.state !== 'running',
          { timeout: 60000, message: 'quality background run did not finish' },
        );
        check(
          'quality background run completes with no error',
          finished.state === 'completed' && !finished.error && finished.tool === 'quality',
          JSON.stringify(finished),
        );
      }
      const extractRunRes = await api.request('POST', '/api/v1/tools/extract/run', { body: extractPlanBody });
      check(
        'extract run starts as a background run',
        extractRunRes.status === 200 && extractRunRes.json && extractRunRes.json.kind === 'run',
        `${extractRunRes.status} ${String(extractRunRes.text).slice(0, 160)}`,
      );
      if (extractRunRes.json && extractRunRes.json.run_id) {
        const finished = await waitToolRun(
          extractRunRes.json.run_id,
          (run) => run.state !== 'running',
          { timeout: 30000, message: 'extract background run did not finish' },
        );
        check(
          'extract background run completes and reports its output',
          finished.state === 'completed'
            && !finished.error
            && finished.tool === 'extract'
            && Array.isArray(finished.outputs)
            && finished.outputs.length >= 1,
          JSON.stringify(finished),
        );
      }
      const bitrateRunRes = await api.request('POST', '/api/v1/tools/bitrate/run', { body: bitratePlanBody });
      check(
        'bitrate run starts as a background run',
        bitrateRunRes.status === 200 && bitrateRunRes.json && bitrateRunRes.json.kind === 'run',
        `${bitrateRunRes.status} ${String(bitrateRunRes.text).slice(0, 160)}`,
      );
      if (bitrateRunRes.json && bitrateRunRes.json.run_id) {
        const bitrateApiRunId = bitrateRunRes.json.run_id;
        const finished = await waitToolRun(
          bitrateApiRunId,
          (run) => run.state !== 'running',
          { timeout: 30000, message: 'bitrate background run did not finish' },
        );
        const finishedBitrateFiles = finished.bitrate && Array.isArray(finished.bitrate.files)
          ? finished.bitrate.files
          : [];
        const apiPointsPage = finishedBitrateFiles.length === 1
          ? await fetchBitratePoints(bitrateApiRunId, finishedBitrateFiles[0].index)
          : null;
        const apiPoints = apiPointsPage && apiPointsPage.status === 200 && apiPointsPage.json
          && Array.isArray(apiPointsPage.json.points)
          ? apiPointsPage.json.points
          : [];
        check(
          'bitrate background run completes with a terminal summary and paged chart points',
          finished.state === 'completed'
            && !finished.error
            && finished.tool === 'bitrate'
            && finishedBitrateFiles.length === 1
            && finishedBitrateFiles.every((file) => (
              file
              && Number.isInteger(file.index)
              && file.error === undefined
              && file.error_kind === undefined
              && Number.isFinite(file.duration)
              && file.duration > 0
              && file.analysis
              && !Object.prototype.hasOwnProperty.call(file.analysis, 'points')
              && file.analysis.points === undefined
              && Number.isInteger(file.analysis.point_count)
              && file.analysis.point_count > 0
              && Number.isFinite(file.analysis.duration)
              && file.analysis.duration > 0
              && file.analysis.has_video === true
              && typeof file.analysis.has_audio === 'boolean'
              && Number.isFinite(file.analysis.avg_kbps)
              && file.analysis.avg_kbps > 0
              && Number.isFinite(file.analysis.min_kbps)
              && file.analysis.min_kbps >= 0
              && Number.isFinite(file.analysis.max_kbps)
              && file.analysis.min_kbps <= file.analysis.avg_kbps + 1e-6
              && file.analysis.avg_kbps <= file.analysis.max_kbps + 1e-6
              && file.analysis.max_kbps > 0
            ))
            && apiPointsPage
            && apiPointsPage.status === 200
            && apiPointsPage.json
            && apiPointsPage.json.offset === 0
            && apiPointsPage.json.limit === 8192
            && Number.isInteger(apiPointsPage.json.total)
            && apiPointsPage.json.total === finishedBitrateFiles[0].analysis.point_count
            && apiPoints.length === apiPointsPage.json.total
            && apiPoints.length > 0
            && apiPoints.every((point) => (
              point
              && Number.isFinite(point.time)
              && point.time >= 0
              && Number.isFinite(point.kbps)
              && point.kbps >= 0
              && Number.isFinite(point.kilobits)
              && point.kilobits >= 0
              && Number.isFinite(point.duration)
              && point.duration > 0
            )),
          JSON.stringify({
            finished,
            pointsPage: apiPointsPage && apiPointsPage.json
              ? { ...apiPointsPage.json, points: apiPoints.length }
              : apiPointsPage,
          }),
        );
      }

      step('tools UI: concat and mux enqueue through pickers, probing and start buttons');
      const concatOutUi = path.join(toolOut, 'concat-ui.mkv');
      await ui.waitForControl('tools.concat.add_files');
      await ui.waitForControl('tools.concat.start');
      await pickFiles('tools.concat.add_files', ['clip.mp4', 'clip.webm']);
      await typeInto('tools.concat.output', concatOutUi);
      const concatRunBefore = pageRequests('/api/v1/tools/concat/run', 'POST').length;
      await ui.clickControl('tools.concat.start');
      const concatTask = await waitQueueTask(
        (task) => task.output === concatOutUi,
        { timeout: 20000, message: 'concat UI start did not enqueue a task' },
      );
      createdTaskIds.add(concatTask.id);
      await waitFor(
        () => pageRequests('/api/v1/tools/concat/run', 'POST').length > concatRunBefore
          && pageResponses('/api/v1/tools/concat/run', 'POST').some((entry) => entry.status === 200),
        { timeout: 10000, message: 'concat UI start did not send a successful run request' },
      );
      check(
        'concat UI start enqueues a pending task with feature=concat',
        concatTask.state === 'pending'
          && concatTask.feature === 'concat'
          && concatTask.allow_auto_start === false
          && concatTask.output === concatOutUi,
        JSON.stringify({
          id: concatTask.id,
          state: concatTask.state,
          feature: concatTask.feature,
          allow_auto_start: concatTask.allow_auto_start,
          output: concatTask.output,
        }),
      );
      await removeTaskById(concatTask.id);

      await page.goto(`${baseUrl}/?page=tools/mux`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'tools/mux'),
        { timeout: 30000, message: 'mux page did not load' },
      );
      await ui.waitForControl('tools.mux.add_files');
      await ui.waitForControl('tools.mux.start');
      await pickFiles('tools.mux.add_files', ['clip.mp4']);
      await ui.waitForControl('tools.mux.row.0');
      // The mux table's documented primary action is double-click / Enter on
      // the focused row. Using Enter after selecting the row exercises the same
      // activation path without depending on browser double-click timing.
      await ui.clickControl('tools.mux.row.0');
      await ui.waitForFrames(2);
      await page.keyboard.press('Enter');
      await ui.waitForState(
        (current) => Boolean(
          current
          && current.tools
          && current.tools.probes
          && current.tools.probes.pending === 0
          && Array.isArray(current.tools.probes.keys)
          && current.tools.probes.keys.some(
            (key) => key.feature === 'mux' && key.path === clipMp4,
          ),
        ),
        { timeout: 20000, message: 'mux row probe did not complete' },
      );
      await ui.waitForFrames(4);
      const muxOutUi = path.join(toolOut, 'mux-ui.mkv');
      await typeInto('tools.mux.output', muxOutUi);
      const muxRunBefore = pageRequests('/api/v1/tools/mux/run', 'POST').length;
      await ui.clickControl('tools.mux.start');
      const muxTask = await waitQueueTask(
        (task) => task.output === muxOutUi,
        { timeout: 20000, message: 'mux UI start did not enqueue a task' },
      );
      createdTaskIds.add(muxTask.id);
      await waitFor(
        () => pageRequests('/api/v1/tools/mux/run', 'POST').length > muxRunBefore
          && pageResponses('/api/v1/tools/mux/run', 'POST').some((entry) => entry.status === 200),
        { timeout: 10000, message: 'mux UI start did not send a successful run request' },
      );
      check(
        'mux UI start enqueues a pending task with feature=mux after probing',
        muxTask.state === 'pending'
          && muxTask.feature === 'mux'
          && muxTask.allow_auto_start === false
          && muxTask.output === muxOutUi,
        JSON.stringify({
          id: muxTask.id,
          state: muxTask.state,
          feature: muxTask.feature,
          allow_auto_start: muxTask.allow_auto_start,
          output: muxTask.output,
        }),
      );
      await removeTaskById(muxTask.id);

      step('tools UI: extract slow run starts and cancels through the real stop button + API cancel');
      const switchExtract = await switchFeature('extract', fakeSlowDir);
      check(
        'Extract feature is switched to the slow fixture for cancellation',
        [200, 204].includes(switchExtract.status),
        `${switchExtract.status} ${String(switchExtract.text).slice(0, 160)}`,
      );
      await page.goto(`${baseUrl}/?page=tools/extract`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'tools/extract'),
        { timeout: 30000, message: 'extract page did not load with the slow fixture' },
      );
      await ui.waitForControl('tools.extract.open');
      await pickFiles('tools.extract.open', ['clip.mp4']);
      const extractRows = await waitFor(
        async () => {
          const rows = (await ui.controls()).filter((control) => control.name.startsWith('tools.extract.row.'));
          return rows.length > 0 ? rows : null;
        },
        { timeout: 20000, message: 'extract stream rows did not appear after probing' },
      );
      check(
        'extract page lists probed streams as selectable rows',
        extractRows.length >= 2,
        JSON.stringify(extractRows.map((control) => control.name)),
      );
      await ui.waitForControl('tools.extract.start');
      await ui.clickControl('tools.extract.start');
      const extractRunning = await ui.waitForState(
        (current) => Boolean(
          current
          && current.tools
          && current.tools.extract
          && current.tools.extract.running === true
          && current.tools.extract.run_id,
        ),
        { timeout: 15000, message: 'extract UI start did not enter running state' },
      );
      const extractRunId = extractRunning.tools.extract.run_id;
      await ui.waitForControl('tools.extract.stop', { timeout: 10000 });
      await ui.shot('e2e/tools/extract-running');
      await ui.clickControl('tools.extract.stop');
      const extractCancelled = await ui.waitForState(
        (current) => Boolean(
          current
          && current.tools
          && current.tools.extract
          && current.tools.extract.finished === true
          && current.tools.extract.cancelled === true,
        ),
        { timeout: 20000, message: 'extract UI stop did not cancel the run' },
      );
      const cancelledRun = await waitToolRun(
        extractRunId,
        (run) => run.state !== 'running',
        { timeout: 15000, message: 'cancelled extract run did not reach a terminal state' },
      );
      check(
        'extract stop button cancels the real background run',
        extractCancelled.tools.extract.cancelled === true
          && cancelledRun.state === 'cancelled'
          && cancelledRun.tool === 'extract'
          && pageRequests(`/api/v1/tools/runs/${extractRunId}`, 'DELETE').length >= 1,
        JSON.stringify({
          ui: extractCancelled.tools.extract,
          run: cancelledRun,
          deletes: pageRequests(`/api/v1/tools/runs/${extractRunId}`, 'DELETE').length,
        }),
      );
      const apiExtractStart = await api.request('POST', '/api/v1/tools/extract/run', { body: extractPlanBody });
      check(
        'extract starts a second run through the API for cancellation',
        apiExtractStart.status === 200 && apiExtractStart.json && apiExtractStart.json.kind === 'run',
        `${apiExtractStart.status} ${String(apiExtractStart.text).slice(0, 160)}`,
      );
      if (apiExtractStart.json && apiExtractStart.json.run_id) {
        const apiRunId = apiExtractStart.json.run_id;
        await waitToolRun(apiRunId, (run) => run.state === 'running', {
          timeout: 10000,
          message: 'API extract run did not enter running state',
        });
        const cancel = await api.request('DELETE', `/api/v1/tools/runs/${apiRunId}`);
        check(
          'DELETE on a running extract run returns 204',
          cancel.status === 204,
          `${cancel.status} ${String(cancel.text).slice(0, 120)}`,
        );
        const finished = await waitToolRun(apiRunId, (run) => run.state !== 'running', {
          timeout: 20000,
          message: 'API-cancelled extract run did not finish',
        });
        check(
          'API-cancelled extract run finalizes as cancelled',
          finished.state === 'cancelled',
          JSON.stringify(finished),
        );
        const secondCancel = await api.request('DELETE', `/api/v1/tools/runs/${apiRunId}`);
        check(
          'DELETE on a terminal extract run returns 409 conflict',
          secondCancel.status === 409,
          String(secondCancel.status),
        );
      }
      const restoreExtract = await restoreFfmpeg();
      check(
        'Extract feature is restored to the host fixture after cancellation',
        restoreExtract && [200, 204].includes(restoreExtract.status)
          && (await api.request('GET', '/api/v1/ffmpeg')).json.feature_assignments.extract === ffmpegBaseline.feature_assignments.extract,
        restoreExtract ? String(restoreExtract.status) : 'no restore response',
      );

      step('tools UI: bitrate runs to completion through the real picker/start/state');
      await page.goto(`${baseUrl}/?page=tools/bitrate`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'tools/bitrate'),
        { timeout: 30000, message: 'bitrate page did not load' },
      );
      await ui.waitForControl('tools.bitrate.add_files');
      await ui.waitForControl('tools.bitrate.start');
      await pickFiles('tools.bitrate.add_files', ['clip.mp4']);
      const bitrateRunBefore = pageRequests('/api/v1/tools/bitrate/run', 'POST').length;
      await ui.clickControl('tools.bitrate.start');
      await waitFor(
        () => pageRequests('/api/v1/tools/bitrate/run', 'POST').length > bitrateRunBefore,
        { timeout: 10000, message: 'bitrate UI start did not send a run request' },
      );
      const bitrateState = await ui.waitForState(
        (current) => Boolean(
          current
          && current.tools
          && current.tools.bitrate
          && current.tools.bitrate.run_id
          && current.tools.bitrate.finished === true,
        ),
        { timeout: 30000, message: 'bitrate UI run did not finish' },
      );
      const bitrateRun = await waitToolRun(
        bitrateState.tools.bitrate.run_id,
        (run) => run.state !== 'running',
        { timeout: 15000, message: 'bitrate run state did not finalize' },
      );
      await hasNotice('比特率分析完成', 10000);
      const bitrateFiles = bitrateState.tools.bitrate.files;
      const bitrateNotices = await ui.observedNotices();
      const bitrateUiPointsPath = bitratePointsPath(bitrateState.tools.bitrate.run_id, 0);
      await waitFor(
        () => pageRequests(bitrateUiPointsPath, 'GET').length >= 1
          && pageResponses(bitrateUiPointsPath, 'GET').some((entry) => entry.status === 200),
        { timeout: 5000, message: 'bitrate UI run did not fetch its paged points before finishing' },
      );
      const bitrateUiPointRequests = pageRequests(bitrateUiPointsPath, 'GET');
      const bitrateUiPointResponses = pageResponses(bitrateUiPointsPath, 'GET');
      check(
        'bitrate UI run completes with numeric per-file results after paged points, chart state and no unavailable/protocol-error notice',
        bitrateRun.state === 'completed'
          && !bitrateRun.error
          && bitrateRun.tool === 'bitrate'
          && bitrateState.tools.bitrate.cancelled === false
          && bitrateState.tools.bitrate.running === false
          && Array.isArray(bitrateFiles)
          && bitrateFiles.length === 1
          && bitrateFiles.every((file) => (
            file
            && file.status === 'Done'
            && file.has_analysis === true
            && file.error === ''
            && String(file.path || '').endsWith('clip.mp4')
            && Number.isFinite(file.duration)
            && file.duration > 0
            && Number.isInteger(file.point_count)
            && file.point_count > 0
            && Number.isFinite(file.avg_kbps)
            && file.avg_kbps > 0
            && Number.isFinite(file.min_kbps)
            && file.min_kbps >= 0
            && Number.isFinite(file.max_kbps)
            && file.min_kbps <= file.avg_kbps + 1e-6
            && file.avg_kbps <= file.max_kbps + 1e-6
            && file.max_kbps > 0
            && typeof file.summary === 'string'
            && file.summary.includes('平均')
            && file.summary.includes('kbit/s')
            && file.summary.includes(String(file.point_count))
            && file.summary.includes('采样点')
          ))
          && bitrateUiPointRequests.length >= 1
          && bitrateUiPointRequests.every((entry) => {
            const params = new URLSearchParams(entry.query || '');
            return params.get('offset') === '0' && params.get('limit') === '8192';
          })
          && bitrateUiPointResponses.some((entry) => entry.status === 200)
          && ![...bitrateNotices, ...((bitrateState.notices && Array.isArray(bitrateState.notices)) ? bitrateState.notices : [])]
            .some((entry) => /未获取到.*比特率|比特率分析失败|服务端未返回比特率结果/.test(
              String(entry && typeof entry === 'object' ? entry.text : entry || ''),
            )),
        JSON.stringify({
          run: bitrateRun,
          files: bitrateFiles,
          pointRequests: bitrateUiPointRequests.map((entry) => entry.query || ''),
          pointStatuses: bitrateUiPointResponses.map((entry) => entry.status),
          notices: bitrateNotices.slice(-4),
        }),
      );

      step('tools UI: bitrate stop cancels a slow multi-file run and keeps partial results');
      const switchBitrate = await switchFeature('bitrate', slowBitrateDir);
      check(
        'Bitrate feature is switched to the slow fixture for cancellation',
        [200, 204].includes(switchBitrate.status),
        `${switchBitrate.status} ${String(switchBitrate.text).slice(0, 160)}`,
      );
      await page.goto(`${baseUrl}/?page=tools/bitrate`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'tools/bitrate'),
        { timeout: 30000, message: 'bitrate page did not load with the slow fixture' },
      );
      await ui.waitForControl('tools.bitrate.add_files');
      await pickFiles('tools.bitrate.add_files', ['clip.mp4', 'slow-bitrate.mp4']);
      await ui.waitForControl('tools.bitrate.start');
      await ui.clickControl('tools.bitrate.start');
      await ui.waitForControl('tools.bitrate.stop', { timeout: 10000 });
      const cancelActive = await ui.waitForState(
        (current) => Boolean(
          current
          && current.tools
          && current.tools.bitrate
          && current.tools.bitrate.running === true
          && current.tools.bitrate.run_id
          && Array.isArray(current.tools.bitrate.files)
          && current.tools.bitrate.files.length === 2
          && String(current.tools.bitrate.files[0].path || '').endsWith('clip.mp4')
          && String(current.tools.bitrate.files[1].path || '').endsWith('slow-bitrate.mp4')
          && current.tools.bitrate.files[1].status === 'Reading',
        ),
        { timeout: 15000, message: 'bitrate stop test did not reach the slow second file (expected fast clip.mp4 then slow-bitrate.mp4)' },
      );
      const cancelRunId = cancelActive.tools.bitrate.run_id;
      await ui.shot('e2e/tools/bitrate-cancelling');
      await ui.clickControl('tools.bitrate.stop');
      const cancelUi = await ui.waitForState(
        (current) => Boolean(
          current
          && current.tools
          && current.tools.bitrate
          && current.tools.bitrate.run_id === cancelRunId
          && current.tools.bitrate.finished === true
          && current.tools.bitrate.cancelled === true
          && Array.isArray(current.tools.bitrate.files)
          && current.tools.bitrate.files.length === 2
          && current.tools.bitrate.files[0].status === 'Done'
          && current.tools.bitrate.files[1].status === 'Stopped',
        ),
        { timeout: 30000, message: 'bitrate stop did not reach cancelled terminal state with Done/Stopped files' },
      );
      await hasNotice('比特率分析已停止', 10000);
      const cancelRun = await waitToolRun(
        cancelRunId,
        (run) => run.state !== 'running',
        { timeout: 15000, message: 'cancelled bitrate run did not reach a terminal state' },
      );
      check(
        'bitrate stop button cancels the real slow run through the UI and reaches terminal Stopped state',
        cancelUi.tools.bitrate.cancelled === true
          && cancelUi.tools.bitrate.finished === true
          && cancelUi.tools.bitrate.running === false
          && cancelRun.state === 'cancelled'
          && cancelRun.tool === 'bitrate'
          && !cancelRun.error
          && pageRequests(`/api/v1/tools/runs/${cancelRunId}`, 'DELETE').length >= 1
          && pageRequests(bitratePointsPath(cancelRunId, 0), 'GET').length >= 1,
        JSON.stringify({
          beforeStop: {
            run_id: cancelRunId,
            files: cancelActive.tools.bitrate.files.map((file) => ({ path: file.path, status: file.status })),
          },
          ui: cancelUi.tools.bitrate,
          run: { id: cancelRun.id, tool: cancelRun.tool, state: cancelRun.state },
          deletes: pageRequests(`/api/v1/tools/runs/${cancelRunId}`, 'DELETE').length,
          pointRequests: pageRequests(bitratePointsPath(cancelRunId, 0), 'GET').length,
        }),
      );
      const cancelFiles = cancelUi.tools.bitrate.files;
      const cancelApiFiles = cancelRun.bitrate && Array.isArray(cancelRun.bitrate.files) ? cancelRun.bitrate.files : [];
      const cancelNotices = await ui.observedNotices();
      const cancelNoticeTexts = [...cancelNotices, ...((cancelUi.notices && Array.isArray(cancelUi.notices)) ? cancelUi.notices : [])]
        .map((entry) => String(entry && typeof entry === 'object' ? entry.text : entry || ''));
      const cancelFirstPointsRes = cancelApiFiles.length === 2 && cancelApiFiles[0]
        ? await fetchBitratePoints(cancelRunId, cancelApiFiles[0].index)
        : null;
      const cancelFirstPoints = cancelFirstPointsRes && cancelFirstPointsRes.status === 200 && cancelFirstPointsRes.json
        && Array.isArray(cancelFirstPointsRes.json.points)
        ? cancelFirstPointsRes.json.points
        : [];
      check(
        'bitrate cancel preserves the first Done numeric result through paged points, marks the current file Stopped as 已停止 and never fabricates or uses old unavailable values',
        cancelApiFiles.length === 2
          && cancelApiFiles[0]
          && cancelApiFiles[0].error === undefined
          && cancelApiFiles[0].error_kind === undefined
          && cancelApiFiles[0].analysis
          && !Object.prototype.hasOwnProperty.call(cancelApiFiles[0].analysis, 'points')
          && cancelApiFiles[0].analysis.points === undefined
          && Number.isInteger(cancelApiFiles[0].analysis.point_count)
          && cancelApiFiles[0].analysis.point_count > 0
          && Number.isFinite(cancelApiFiles[0].analysis.avg_kbps)
          && cancelApiFiles[0].analysis.avg_kbps > 0
          && cancelFirstPointsRes
          && cancelFirstPointsRes.status === 200
          && cancelFirstPointsRes.json
          && cancelFirstPointsRes.json.offset === 0
          && cancelFirstPointsRes.json.limit === 8192
          && cancelFirstPointsRes.json.total === cancelApiFiles[0].analysis.point_count
          && cancelFirstPoints.length === cancelFirstPointsRes.json.total
          && cancelFirstPoints.length > 0
          && cancelFirstPoints.every((point) => (
            point
            && Number.isFinite(point.time)
            && point.time >= 0
            && Number.isFinite(point.kbps)
            && point.kbps >= 0
            && Number.isFinite(point.kilobits)
            && point.kilobits >= 0
            && Number.isFinite(point.duration)
            && point.duration > 0
          ))
          && cancelApiFiles[1]
          && cancelApiFiles[1].error_kind === 'stopped'
          && cancelApiFiles[1].error === '已停止'
          && cancelApiFiles[1].analysis === undefined
          && String(cancelApiFiles[1].selected || '').length > 0
          && Number.isFinite(cancelApiFiles[1].duration)
          && cancelApiFiles[1].duration > 0
          && Array.isArray(cancelFiles)
          && cancelFiles.length === 2
          && cancelFiles[0].status === 'Done'
          && cancelFiles[0].has_analysis === true
          && cancelFiles[0].error === ''
          && Number.isFinite(cancelFiles[0].avg_kbps)
          && cancelFiles[0].avg_kbps > 0
          && cancelFiles[0].point_count > 0
          && cancelFiles[1].status === 'Stopped'
          && cancelFiles[1].has_analysis === false
          && cancelFiles[1].error === '已停止'
          && cancelFiles[1].avg_kbps === null
          && cancelFiles[1].min_kbps === null
          && cancelFiles[1].max_kbps === null
          && cancelFiles[1].point_count === 0
          && cancelFiles[1].summary === null
          && String(cancelFiles[1].selected || '').length > 0
          && Number.isFinite(cancelFiles[1].duration)
          && cancelFiles[1].duration > 0
          && !cancelNoticeTexts.some((text) => /未获取到.*比特率|比特率分析失败|服务端未返回比特率结果/.test(text)),
        JSON.stringify({
          apiFiles: cancelApiFiles.map((file) => ({
            index: file.index,
            selected: file.selected,
            duration: file.duration,
            error: file.error,
            error_kind: file.error_kind,
            has_analysis: Boolean(file.analysis),
            avg_kbps: file.analysis && file.analysis.avg_kbps,
            point_count: file.analysis && file.analysis.point_count,
          })),
          pointsPage: cancelFirstPointsRes && cancelFirstPointsRes.json
            ? { ...cancelFirstPointsRes.json, points: cancelFirstPoints.length }
            : cancelFirstPointsRes,
          uiFiles: cancelFiles,
          notices: cancelNoticeTexts.slice(-6),
        }),
      );
      const restoreBitrate = await restoreFfmpeg();
      check(
        'Bitrate feature is restored to the host fixture after cancellation',
        restoreBitrate && [200, 204].includes(restoreBitrate.status)
          && (await api.request('GET', '/api/v1/ffmpeg')).json.feature_assignments.bitrate === ffmpegBaseline.feature_assignments.bitrate,
        restoreBitrate ? String(restoreBitrate.status) : 'no restore response',
      );

      step('tools UI: bitrate large result pagination, point limits and missing-result protocol errors');
      const switchBitrateFixtures = await switchFeature('bitrate', slowBitrateDir);
      const bitrateFixturesSwitched = [200, 204].includes(switchBitrateFixtures.status);

      // Large result: one packet at 8999s yields 9000 per-second points, so the
      // terminal summary needs two pages (offset 0 and 8192). Holding the first
      // points request in the browser proves the UI stays running between the
      // terminal summary and the assembled result.
      await page.goto(`${baseUrl}/?page=tools/bitrate`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'tools/bitrate'),
        { timeout: 30000, message: 'bitrate page did not load with the slow/large fixture' },
      );
      await ui.waitForControl('tools.bitrate.add_files');
      await ui.waitForControl('tools.bitrate.start');
      await pickFiles('tools.bitrate.add_files', ['large-bitrate.mp4']);
      const largePointsPattern = /\/api\/v1\/tools\/runs\/[^/]+\/bitrate\/files\/\d+\/points(?:\?|$)/;
      let releaseLargePoints;
      const largePointsGate = new Promise((resolve) => { releaseLargePoints = resolve; });
      let largePointsUrl = null;
      const largePointsHandler = async (route) => {
        if (route.request().method() !== 'GET') {
          await route.continue();
          return;
        }
        if (!largePointsUrl) {
          largePointsUrl = route.request().url();
          await largePointsGate;
        }
        await route.continue();
      };
      await page.route(largePointsPattern, largePointsHandler);
      let largeStateBeforePoints = null;
      let largeState = null;
      let largeRun = null;
      let largeRunTerminal = null;
      let largeRunId = null;
      try {
        await ui.clickControl('tools.bitrate.start');
        await waitFor(
          () => largePointsUrl,
          { timeout: 30000, message: 'large bitrate run did not request the first points page' },
        );
        largeStateBeforePoints = await stateNow();
        largeRunId = largeStateBeforePoints.tools.bitrate.run_id;
        largeRunTerminal = await waitToolRun(
          largeRunId,
          (run) => run.state !== 'running',
          { timeout: 15000, message: 'large bitrate run terminal summary was not available while points were held' },
        );
        releaseLargePoints();
        largeState = await ui.waitForState(
          (current) => Boolean(
            current
            && current.tools
            && current.tools.bitrate
            && current.tools.bitrate.run_id === largeRunId
            && current.tools.bitrate.finished === true,
          ),
          { timeout: 30000, message: 'large bitrate run did not finish after the paged points' },
        );
        largeRun = await waitToolRun(
          largeRunId,
          (run) => run.state !== 'running',
          { timeout: 15000, message: 'large bitrate run did not finalize' },
        );
      } finally {
        releaseLargePoints();
        await page.unroute(largePointsPattern, largePointsHandler).catch(() => {});
      }
      const largePointRequests = largeRunId ? pageRequests(bitratePointsPath(largeRunId, 0), 'GET') : [];
      const largePointResponses = largeRunId ? pageResponses(bitratePointsPath(largeRunId, 0), 'GET') : [];
      const largePointOffsets = largePointRequests.map(
        (entry) => new URLSearchParams(entry.query || '').get('offset'),
      );
      const largePointLimits = largePointRequests.map(
        (entry) => new URLSearchParams(entry.query || '').get('limit'),
      );
      const largeFiles = largeState && largeState.tools && largeState.tools.bitrate
        ? largeState.tools.bitrate.files
        : null;
      const largeTerminalFiles = largeRun && largeRun.bitrate && Array.isArray(largeRun.bitrate.files)
        ? largeRun.bitrate.files
        : [];
      const largeHealth = await ui.bootHealth();
      check(
        'bitrate large result (9000 points) pages offsets 0 and 8192 and finishes only after the pages are assembled',
        bitrateFixturesSwitched
          && largeRunTerminal
          && largeRunTerminal.state === 'completed'
          && largeRunTerminal.tool === 'bitrate'
          && largeTerminalFiles.length === 1
          && largeTerminalFiles[0]
          && largeTerminalFiles[0].analysis
          && largeTerminalFiles[0].analysis.point_count === 9000
          && !Object.prototype.hasOwnProperty.call(largeTerminalFiles[0].analysis, 'points')
          && largeStateBeforePoints
          && largeStateBeforePoints.tools
          && largeStateBeforePoints.tools.bitrate
          && largeStateBeforePoints.tools.bitrate.run_id === largeRunId
          && largeStateBeforePoints.tools.bitrate.running === true
          && largeStateBeforePoints.tools.bitrate.finished === false
          && largeState
          && largeState.tools
          && largeState.tools.bitrate
          && largeState.tools.bitrate.run_id === largeRunId
          && largeState.tools.bitrate.running === false
          && largeState.tools.bitrate.finished === true
          && largeState.tools.bitrate.cancelled === false
          && largeRun
          && largeRun.state === 'completed'
          && !largeRun.error
          && largeRun.tool === 'bitrate'
          && Array.isArray(largeFiles)
          && largeFiles.length === 1
          && largeFiles.every((file) => (
            file
            && file.status === 'Done'
            && file.has_analysis === true
            && file.error === ''
            && String(file.path || '').endsWith('large-bitrate.mp4')
            && file.point_count === 9000
            && Number.isFinite(file.duration)
            && file.duration > 0
            && Number.isFinite(file.avg_kbps)
            && file.avg_kbps > 0
            && Number.isFinite(file.min_kbps)
            && file.min_kbps >= 0
            && Number.isFinite(file.max_kbps)
            && file.max_kbps > 0
            && file.min_kbps <= file.avg_kbps + 1e-6
            && file.avg_kbps <= file.max_kbps + 1e-6
            && typeof file.summary === 'string'
            && file.summary.includes('9000')
            && file.summary.includes('采样点')
          ))
          && largePointRequests.length === 2
          && largePointOffsets[0] === '0'
          && largePointOffsets[1] === '8192'
          && largePointLimits.every((limit) => limit === '8192')
          && largePointResponses.length === 2
          && largePointResponses.every((entry) => entry.status === 200)
          && largeHealth.panicked === false
          && largeHealth.bootError === null,
        JSON.stringify({
          switched: bitrateFixturesSwitched,
          beforePoints: largeStateBeforePoints
            && largeStateBeforePoints.tools
            && largeStateBeforePoints.tools.bitrate
            ? {
              run_id: largeStateBeforePoints.tools.bitrate.run_id,
              running: largeStateBeforePoints.tools.bitrate.running,
              finished: largeStateBeforePoints.tools.bitrate.finished,
              files: (largeStateBeforePoints.tools.bitrate.files || []).map((file) => ({ status: file.status })),
            }
            : null,
          offsets: largePointOffsets,
          limits: largePointLimits,
          pointStatuses: largePointResponses.map((entry) => entry.status),
          terminalSummary: largeTerminalFiles[0] && largeTerminalFiles[0].analysis
            ? largeTerminalFiles[0].analysis
            : null,
          files: largeFiles,
          health: largeHealth,
        }),
      );

      // Single-file point limit: one packet at 600000s needs 600001
      // per-second points (> 600000). The run still completes and the file
      // carries the explicit limit error; no analysis/points are fabricated.
      await page.goto(`${baseUrl}/?page=tools/bitrate`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'tools/bitrate'),
        { timeout: 30000, message: 'bitrate page did not load for the point limit fixture' },
      );
      await ui.waitForControl('tools.bitrate.add_files');
      await ui.waitForControl('tools.bitrate.start');
      await pickFiles('tools.bitrate.add_files', ['cap-bitrate.mp4']);
      await ui.clickControl('tools.bitrate.start');
      const capUiState = await ui.waitForState(
        (current) => Boolean(
          current
          && current.tools
          && current.tools.bitrate
          && current.tools.bitrate.run_id
          && current.tools.bitrate.finished === true,
        ),
        { timeout: 30000, message: 'bitrate single-file limit run did not finish' },
      );
      const capRunId = capUiState.tools.bitrate.run_id;
      const capRun = await waitToolRun(
        capRunId,
        (run) => run.state !== 'running',
        { timeout: 15000, message: 'bitrate single-file limit run did not finalize' },
      );
      const capUiFiles = capUiState.tools.bitrate.files;
      const capApiFiles = capRun.bitrate && Array.isArray(capRun.bitrate.files)
        ? capRun.bitrate.files
        : [];
      const capPointRequests = bitratePointRequestsForRun(capRunId);

      // Run-wide point limit: a terminal summary whose three files each stay
      // within the single-file limit but exceed the 1200000 run budget is the
      // only shape that reaches the client-side run-budget check; the real
      // service cannot produce it (it fails the over-budget file instead), so
      // the running poll response is rewritten in the browser.
      const runLimitSummary = {
        avg_kbps: 1.0,
        min_kbps: 0.0,
        max_kbps: 2.0,
        duration: 2.0,
        has_video: true,
        has_audio: true,
        point_count: 600000,
      };
      const runLimitInjection = await runBitrateTerminalFailureInjection({
        files: ['clip.mp4', 'clip.webm', 'slow-bitrate.mp4'],
        mutate: (body) => {
          body.state = 'completed';
          body.bitrate = {
            files: [0, 1, 2].map((index) => ({
              index,
              selected: 'v:0, a:0',
              available: 'v:0, a:0',
              duration: 2.0,
              analysis: runLimitSummary,
            })),
          };
        },
      });
      check(
        'bitrate point limits are shown explicitly for one file (600000) and the run budget (1200000) without fabricating results',
        bitrateFixturesSwitched
          && capRun.state === 'completed'
          && !capRun.error
          && capRun.tool === 'bitrate'
          && capApiFiles.length === 1
          && capApiFiles[0]
          && capApiFiles[0].error_kind === 'failed'
          && typeof capApiFiles[0].error === 'string'
          && capApiFiles[0].error.includes('比特率采样点超过单文件上限 600000')
          && capApiFiles[0].analysis === undefined
          && Array.isArray(capUiFiles)
          && capUiFiles.length === 1
          && capUiFiles.every((file) => (
            file
            && file.status === 'Failed'
            && file.has_analysis === false
            && typeof file.error === 'string'
            && file.error.includes('比特率采样点超过单文件上限 600000')
            && file.point_count === 0
            && file.avg_kbps === null
            && file.min_kbps === null
            && file.max_kbps === null
            && file.summary === null
          ))
          && capUiState.tools.bitrate.running === false
          && capUiState.tools.bitrate.cancelled === false
          && capPointRequests.length === 0
          && runLimitInjection.injected
          && runLimitInjection.injected.fromState === 'running'
          && runLimitInjection.injected.toState === 'completed'
          && runLimitInjection.finalState
          && runLimitInjection.finalState.tools
          && runLimitInjection.finalState.tools.bitrate
          && runLimitInjection.finalState.tools.bitrate.running === false
          && runLimitInjection.finalState.tools.bitrate.finished === true
          && runLimitInjection.finalState.tools.bitrate.cancelled === false
          && Array.isArray(runLimitInjection.finalState.tools.bitrate.files)
          && runLimitInjection.finalState.tools.bitrate.files.length === 3
          && runLimitInjection.finalState.tools.bitrate.files.every((file) => (
            file
            && file.status === 'Failed'
            && file.has_analysis === false
            && typeof file.error === 'string'
            && file.error.includes('比特率采样点超过本轮上限 1200000')
            && file.point_count === 0
            && file.summary === null
          ))
          && runLimitInjection.noticeTexts.some(
            (text) => text.includes('比特率分析失败：比特率采样点超过本轮上限 1200000'),
          )
          && !runLimitInjection.noticeTexts.some(
            (text) => /未获取到.*比特率|比特率分析已停止|比特率分析完成/.test(text),
          )
          && runLimitInjection.pointRequests.length === 0
          && runLimitInjection.realRunFinal
          && ['cancelled', 'completed', 'failed'].includes(runLimitInjection.realRunFinal.state),
        JSON.stringify({
          switched: bitrateFixturesSwitched,
          singleFile: {
            run: { id: capRun.id, state: capRun.state, error: capRun.error },
            apiFiles: capApiFiles,
            uiFiles: capUiFiles,
            pointRequests: capPointRequests.length,
          },
          runBudget: {
            injected: runLimitInjection.injected,
            uiBitrate: runLimitInjection.finalState && runLimitInjection.finalState.tools
              ? runLimitInjection.finalState.tools.bitrate
              : null,
            notices: runLimitInjection.noticeTexts,
            pointRequests: runLimitInjection.pointRequests.length,
            cleanupRun: runLimitInjection.realRunFinal && runLimitInjection.realRunFinal.state,
          },
        }),
      );

      // Completed without a usable bitrate result (missing `bitrate` and empty
      // `bitrate.files`) is a protocol error: the UI fails all files, shows the
      // explicit missing-result error and never falls back to old unavailable
      // wording or a completed notice.
      const completedMissing = await runBitrateTerminalFailureInjection({
        files: ['slow-bitrate.mp4'],
        mutate: (body) => {
          body.state = 'completed';
          delete body.bitrate;
        },
      });
      const completedEmpty = await runBitrateTerminalFailureInjection({
        files: ['slow-bitrate.mp4'],
        mutate: (body) => {
          body.state = 'completed';
          body.bitrate = { files: [] };
        },
      });
      check(
        'bitrate Completed without bitrate results (missing or empty files) fails all files with the explicit missing-result error',
        bitrateFixturesSwitched
          && missingResultCaseOk(completedMissing, 'completed')
          && missingResultCaseOk(completedEmpty, 'completed'),
        JSON.stringify({
          missing: {
            injected: completedMissing.injected,
            bitrate: completedMissing.finalState && completedMissing.finalState.tools
              ? completedMissing.finalState.tools.bitrate
              : null,
            notices: completedMissing.noticeTexts,
            pointRequests: completedMissing.pointRequests.length,
            cleanupRun: completedMissing.realRunFinal && completedMissing.realRunFinal.state,
          },
          empty: {
            injected: completedEmpty.injected,
            bitrate: completedEmpty.finalState && completedEmpty.finalState.tools
              ? completedEmpty.finalState.tools.bitrate
              : null,
            notices: completedEmpty.noticeTexts,
            pointRequests: completedEmpty.pointRequests.length,
            cleanupRun: completedEmpty.realRunFinal && completedEmpty.realRunFinal.state,
          },
        }),
      );

      // Cancelled without a usable bitrate result follows the same explicit
      // FailAll path instead of silently finishing as a normal cancellation.
      const cancelledMissing = await runBitrateTerminalFailureInjection({
        files: ['slow-bitrate.mp4'],
        mutate: (body) => {
          body.state = 'cancelled';
          delete body.bitrate;
        },
      });
      const cancelledEmpty = await runBitrateTerminalFailureInjection({
        files: ['slow-bitrate.mp4'],
        mutate: (body) => {
          body.state = 'cancelled';
          body.bitrate = { files: [] };
        },
      });
      const restoreBitrateFixtures = await restoreFfmpeg();
      const restoredFfmpeg = await api.request('GET', '/api/v1/ffmpeg');
      const bitrateFixturesRestored = Boolean(
        restoreBitrateFixtures
        && [200, 204].includes(restoreBitrateFixtures.status)
        && restoredFfmpeg.status === 200
        && restoredFfmpeg.json
        && restoredFfmpeg.json.feature_assignments
        && restoredFfmpeg.json.feature_assignments.bitrate === ffmpegBaseline.feature_assignments.bitrate,
      );
      check(
        'bitrate Cancelled without bitrate results (missing or empty files) fails all files with cancelled=false, the missing-result error and no stopped/completed notice',
        bitrateFixturesSwitched
          && bitrateFixturesRestored
          && missingResultCaseOk(cancelledMissing, 'cancelled')
          && missingResultCaseOk(cancelledEmpty, 'cancelled'),
        JSON.stringify({
          restored: bitrateFixturesRestored,
          missing: {
            injected: cancelledMissing.injected,
            bitrate: cancelledMissing.finalState && cancelledMissing.finalState.tools
              ? cancelledMissing.finalState.tools.bitrate
              : null,
            notices: cancelledMissing.noticeTexts,
            pointRequests: cancelledMissing.pointRequests.length,
            cleanupRun: cancelledMissing.realRunFinal && cancelledMissing.realRunFinal.state,
          },
          empty: {
            injected: cancelledEmpty.injected,
            bitrate: cancelledEmpty.finalState && cancelledEmpty.finalState.tools
              ? cancelledEmpty.finalState.tools.bitrate
              : null,
            notices: cancelledEmpty.noticeTexts,
            pointRequests: cancelledEmpty.pointRequests.length,
            cleanupRun: cancelledEmpty.realRunFinal && cancelledEmpty.realRunFinal.state,
          },
        }),
      );

      step('tools UI: quality page anchors and whisper enqueue with the fake whisper-capable Primary FFmpeg');
      await page.goto(`${baseUrl}/?page=tools/quality`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'tools/quality'),
        { timeout: 30000, message: 'quality page did not load' },
      );
      const qualityRequiredAnchors = [
        'tools.quality.reference_pick',
        'tools.quality.reference',
        'tools.quality.candidates_pick',
        'tools.quality.start',
        'tools.quality.model_refresh',
        'tools.quality.model_selector',
        'tools.quality.metric_0',
        'tools.quality.metric_1',
        'tools.quality.metric_2',
        'tools.quality.metric_3',
        'tools.quality.threshold_0',
        'tools.quality.threshold_1',
        'tools.quality.threshold_2',
        'tools.quality.threshold_3',
        'tools.quality.trim_edges',
        'tools.quality.trim_outliers',
        'tools.quality.options_info',
        'tools.quality.extremes_info',
        'tools.quality.head',
        'tools.quality.tail',
      ];
      for (const anchor of qualityRequiredAnchors) {
        await ui.waitForControl(anchor);
      }
      const qualityControls = (await ui.controls()).map((control) => control.name);
      check(
        'quality page exposes retained anchors plus aligned metrics/2SE/trim/head/tail/VMAF controls',
        qualityRequiredAnchors.every((anchor) => qualityControls.includes(anchor)),
        JSON.stringify(qualityControls.filter((name) => name.startsWith('tools.quality.'))),
      );

      await page.goto(`${baseUrl}/?page=tools/whisper`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'tools/whisper'),
        { timeout: 30000, message: 'whisper page did not load with host FFmpeg' },
      );
      await ui.waitForControl('tools.whisper.add_queue_disabled', { timeout: 15000 });
      check(
        'whisper add-to-queue is disabled when the active FFmpeg lacks the whisper filter',
        (await ui.controls()).every((control) => control.name !== 'tools.whisper.add_queue'),
        JSON.stringify((await ui.controls()).map((control) => control.name).filter((name) => name.startsWith('tools.whisper.'))),
      );

      const switchPrimary = await switchFeature('primary_encode', fakeWhisperDir);
      check(
        'Primary FFmpeg is switched to the whisper-capable fixture',
        [200, 204].includes(switchPrimary.status),
        `${switchPrimary.status} ${String(switchPrimary.text).slice(0, 160)}`,
      );
      await page.goto(`${baseUrl}/?page=tools/whisper`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.route === 'tools/whisper'
          && current.tools
          && current.tools.capabilities
          && current.tools.capabilities.loaded === true,
        ),
        { timeout: 30000, message: 'whisper page did not reload with the fake Primary FFmpeg' },
      );
      await ui.waitForControl('tools.whisper.add_queue', { timeout: 15000 });
      await ui.waitForControl('tools.whisper.input');
      await ui.waitForControl('tools.whisper.model');
      await ui.waitForControl('tools.whisper.destination');
      const fakeWhisperPlan = await api.request('POST', '/api/v1/tools/whisper/plan', {
        body: whisperPlanBody,
      });
      check(
        'whisper plan succeeds with the whisper-capable Primary FFmpeg fixture',
        fakeWhisperPlan.status === 200
          && fakeWhisperPlan.json
          && Array.isArray(fakeWhisperPlan.json.errors)
          && fakeWhisperPlan.json.errors.length === 0
          && Array.isArray(fakeWhisperPlan.json.commands)
          && fakeWhisperPlan.json.commands.length === 1
          && fakeWhisperPlan.json.commands[0].program === 'ffmpeg',
        `${fakeWhisperPlan.status} ${String(fakeWhisperPlan.text).slice(0, 220)}`,
      );
      const whisperOut = path.join(toolOut, 'whisper-ui.srt');
      await typeInto('tools.whisper.input', clipMp4);
      await typeInto('tools.whisper.model', whisperModel);
      await typeInto('tools.whisper.destination', whisperOut);
      await ui.scrollControlIntoView('tools.whisper.add_queue');
      await ui.clickControl('tools.whisper.add_queue');
      const whisperTask = await waitQueueTask(
        (task) => task.output === whisperOut,
        { timeout: 20000, message: 'whisper UI add-to-queue did not enqueue a task' },
      );
      createdTaskIds.add(whisperTask.id);
      await waitFor(
        () => pageResponses('/api/v1/tools/whisper/run', 'POST').some((entry) => entry.status === 200),
        { timeout: 10000, message: 'whisper UI submit did not send a successful run request' },
      );
      check(
        'whisper UI add-to-queue enqueues a task with the fake whisper fixture',
        whisperTask.state === 'pending'
          && whisperTask.feature === 'primary_encode'
          && whisperTask.output === whisperOut,
        JSON.stringify({
          id: whisperTask.id,
          state: whisperTask.state,
          feature: whisperTask.feature,
          output: whisperTask.output,
        }),
      );
      await removeTaskById(whisperTask.id);
      const restorePrimary = await restoreFfmpeg();
      check(
        'Primary FFmpeg is restored to host after whisper enqueue',
        restorePrimary && [200, 204].includes(restorePrimary.status)
          && (await api.request('GET', '/api/v1/ffmpeg')).json.feature_assignments.primary_encode === ffmpegBaseline.feature_assignments.primary_encode,
        restorePrimary ? String(restorePrimary.status) : 'no restore response',
      );

      step('no FFmpeg: all six tool primary actions are disabled and send no run request');
      const clearFfmpeg = await putFfmpeg([], {});
      if ([200, 204].includes(clearFfmpeg.status)) ffmpegDirty = true;
      check(
        'FFmpeg configuration is cleared for the no-FFmpeg tool disable scenario',
        [200, 204].includes(clearFfmpeg.status),
        `${clearFfmpeg.status} ${String(clearFfmpeg.text).slice(0, 120)}`,
      );
      const disabledCases = [
        {
          route: 'tools/concat',
          disabled: ['tools.concat.start_disabled'],
          enabled: ['tools.concat.start'],
          click: 'tools.concat.start_disabled',
          runPath: '/api/v1/tools/concat/run',
        },
        {
          route: 'tools/mux',
          disabled: ['tools.mux.start_disabled'],
          enabled: ['tools.mux.start'],
          click: 'tools.mux.start_disabled',
          runPath: '/api/v1/tools/mux/run',
        },
        {
          route: 'tools/extract',
          disabled: ['tools.extract.open_disabled', 'tools.extract.start_disabled'],
          enabled: ['tools.extract.open', 'tools.extract.start'],
          click: 'tools.extract.start_disabled',
          runPath: '/api/v1/tools/extract/run',
        },
        {
          route: 'tools/bitrate',
          disabled: ['tools.bitrate.start_disabled'],
          enabled: ['tools.bitrate.start'],
          click: 'tools.bitrate.start_disabled',
          runPath: '/api/v1/tools/bitrate/run',
        },
        {
          route: 'tools/quality',
          disabled: ['tools.quality.start_disabled'],
          enabled: ['tools.quality.start'],
          click: 'tools.quality.start_disabled',
          runPath: '/api/v1/tools/quality/run',
        },
        {
          route: 'tools/whisper',
          disabled: ['tools.whisper.add_queue_disabled'],
          enabled: ['tools.whisper.add_queue'],
          click: 'tools.whisper.add_queue_disabled',
          runPath: '/api/v1/tools/whisper/run',
        },
      ];
      for (const scenario of disabledCases) {
        await page.goto(`${baseUrl}/?page=${scenario.route}`, {
          waitUntil: 'load',
          timeout: config.navigationTimeoutMs,
        });
        await ui.waitForState(
          (current) => Boolean(
            current
            && current.view === 'app'
            && current.route === scenario.route
            && current.tools
            && current.tools.capabilities
            && (current.tools.capabilities.error || current.tools.capabilities.disabled_reason),
          ),
          { timeout: 30000, message: `${scenario.route} did not show the no-FFmpeg tool state` },
        );
        for (const disabled of scenario.disabled) {
          await ui.waitForControl(disabled, { timeout: 10000 });
        }
        const controls = await ui.controls();
        const names = controls.map((control) => control.name);
        const requestsBefore = pageRequests(scenario.runPath, 'POST').length;
        await ui.clickControl(scenario.click);
        await ui.waitForFrames(6);
        const requestsAfter = pageRequests(scenario.runPath, 'POST').length;
        check(
          `${scenario.route} disabled primary action sends no run request`,
          scenario.enabled.every((name) => !names.includes(name))
            && scenario.disabled.every((name) => names.includes(name))
            && requestsAfter === requestsBefore,
          JSON.stringify({
            disabled: scenario.disabled.filter((name) => names.includes(name)),
            stillEnabled: scenario.enabled.filter((name) => names.includes(name)),
            runRequests: requestsAfter - requestsBefore,
            tools: (await ui.state()).tools.capabilities,
          }),
        );
      }
      const restoreAfterNoFfmpeg = await restoreFfmpeg();
      check(
        'host FFmpeg fixture is restored after the no-FFmpeg tool scenario',
        restoreAfterNoFfmpeg && [200, 204].includes(restoreAfterNoFfmpeg.status),
        restoreAfterNoFfmpeg ? String(restoreAfterNoFfmpeg.status) : 'no restore response',
      );

      step('monitor page: polling, pause/resume and no-GPU degradation');
      await page.goto(`${baseUrl}/?page=monitor`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'monitor'),
        { timeout: 30000, message: 'monitor page did not load' },
      );
      let monitorState = await ui.waitForState(
        (current) => Boolean(
          current
          && current.monitor
          && current.monitor.installed === true
          && current.monitor.active === true
          && current.monitor.pending === false
          && current.monitor.has_sample === true
          && current.monitor.status === 'ok',
        ),
        { timeout: 30000, message: 'monitor page did not receive a sample' },
      );
      const initialMonitorRequests = monitorState.monitor.requests;
      monitorState = await ui.waitForState(
        (current) => Boolean(
          current
          && current.monitor
          && current.monitor.requests > initialMonitorRequests,
        ),
        { timeout: 15000, message: 'monitor polling did not issue another sample request' },
      );
      check(
        'monitor page polls samples with CPU/memory data',
        monitorState.monitor.requests > initialMonitorRequests
          && typeof monitorState.monitor.cpu_percent === 'number'
          && typeof monitorState.monitor.mem_total_bytes === 'number',
        JSON.stringify({
          requests: monitorState.monitor.requests,
          samples: monitorState.monitor.samples,
          cpu: monitorState.monitor.cpu_percent,
        }),
      );
      if (monitorState.monitor.gpu_available === true) {
        check(
          'monitor page reports real GPU telemetry when the service exposes a GPU',
          monitorState.monitor.gpu_count >= 1
            && Array.isArray(monitorState.monitor.gpus)
            && monitorState.monitor.gpus.length === monitorState.monitor.gpu_count
            && monitorState.monitor.gpus.every((gpu) => gpu
              && typeof gpu.backend === 'string'
              && typeof gpu.name === 'string'
              && gpu.name.length > 0)
            && (await ui.controls()).every((control) => control.name !== 'monitor.gpu_unavailable'),
          JSON.stringify({
            gpu_available: monitorState.monitor.gpu_available,
            gpu_count: monitorState.monitor.gpu_count,
            gpus: monitorState.monitor.gpus,
          }),
        );
      } else {
        await ui.waitForControl('monitor.gpu_unavailable', { timeout: 10000 });
        check(
          'monitor page degrades explicitly when no readable GPU source is exposed',
          monitorState.monitor.gpu_available === false
            && monitorState.monitor.gpu_count === 0
            && Array.isArray(monitorState.monitor.gpus)
            && monitorState.monitor.gpus.length === 0
            && (await ui.controls()).some((control) => control.name === 'monitor.gpu_unavailable'),
          JSON.stringify({
            gpu_available: monitorState.monitor.gpu_available,
            gpu_count: monitorState.monitor.gpu_count,
            gpus: monitorState.monitor.gpus,
          }),
        );
      }
      // The monitor polls once per second. A negative "is polling frozen?" check
      // needs a real observation window longer than one poll interval; this is
      // not a readiness sleep, and it records both the app counter and the
      // actual browser network request count.
      const monitorNetworkCount = () => pageRequests('/api/v1/monitor', 'GET').length;
      const observeMonitorPause = async (expectedRequests, expectedNetwork, durationMs = 1500) => {
        const started = Date.now();
        let stateRequests = expectedRequests;
        let networkRequests = expectedNetwork;
        let paused = true;
        let active = false;
        while (Date.now() - started < durationMs) {
          await new Promise((resolve) => setTimeout(resolve, 80));
          const current = await ui.state();
          if (current && current.monitor) {
            stateRequests = current.monitor.requests;
            paused = current.monitor.paused;
            active = current.monitor.active;
          }
          networkRequests = monitorNetworkCount();
          if (stateRequests !== expectedRequests || networkRequests !== expectedNetwork) break;
        }
        return {
          stateRequests,
          networkRequests,
          paused,
          active,
          elapsedMs: Date.now() - started,
        };
      };
      await ui.waitForControl('monitor.pause');
      await ui.clickControl('monitor.pause');
      const pausedMonitor = await ui.waitForState(
        (current) => Boolean(
          current
          && current.monitor
          && current.monitor.paused === true
          && current.monitor.active === false
          && current.monitor.pending === false,
        ),
        { timeout: 10000, message: 'monitor pause did not stop polling' },
      );
      await ui.waitForControl('monitor.resume');
      await ui.waitForFrames(4);
      const pausedRequests = pausedMonitor.monitor.requests;
      const pausedNetwork = monitorNetworkCount();
      const pauseObservation = await observeMonitorPause(pausedRequests, pausedNetwork, 1500);
      await ui.clickControl('monitor.resume');
      const resumedMonitor = await ui.waitForState(
        (current) => Boolean(
          current
          && current.monitor
          && current.monitor.paused === false
          && current.monitor.active === true
          && current.monitor.requests > pausedRequests,
        ),
        { timeout: 15000, message: 'monitor resume did not restart polling' },
      );
      await waitFor(
        () => monitorNetworkCount() > pausedNetwork,
        { timeout: 15000, message: 'monitor resume did not restart network polling' },
      );
      const resumedNetwork = monitorNetworkCount();
      check(
        'monitor pause holds state counter and network requests flat for a poll window, then resume restarts both',
        pausedMonitor.monitor.paused === true
          && pausedMonitor.monitor.active === false
          && pauseObservation.stateRequests === pausedRequests
          && pauseObservation.networkRequests === pausedNetwork
          && pauseObservation.paused === true
          && pauseObservation.active === false
          && pauseObservation.elapsedMs >= 1400
          && resumedMonitor.monitor.paused === false
          && resumedMonitor.monitor.active === true
          && resumedMonitor.monitor.requests > pausedRequests
          && resumedNetwork > pausedNetwork,
        JSON.stringify({
          pausedRequests,
          pausedNetwork,
          pauseObservation,
          resumedRequests: resumedMonitor.monitor.requests,
          resumedNetwork,
        }),
      );
      await ui.clickControl('nav.start');
      await ui.waitForState(
        (current) => Boolean(
          current
          && current.route === 'start'
          && current.monitor
          && current.monitor.active === false,
        ),
        { timeout: 15000, message: 'leaving monitor did not deactivate polling' },
      );
      check(
        'leaving the monitor page stops its polling activation',
        (await stateNow()).monitor.active === false,
        JSON.stringify((await stateNow()).monitor),
      );

      step('benchmark card: load preset, short run result and cancel');
      await page.goto(`${baseUrl}/?page=preset-panel/manager`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.route === 'preset-panel/manager'
          && current.preset_manager
          && current.preset_manager.list_dirty === false,
        ),
        { timeout: 30000, message: 'preset manager did not load the benchmark preset list' },
      );
      let manager = await stateNow();
      if (manager.preset_manager.source !== 'User') {
        await ui.chooseOption('preset.sources', 'preset.sources.user', {
          expectedOptions: [
            'preset.sources.builtin',
            'preset.sources.user',
            'preset.sources.community',
          ],
        });
      }
      manager = await ui.waitForState(
        (current) => Boolean(
          current
          && current.preset_manager
          && current.preset_manager.source === 'User'
          && current.preset_manager.list_dirty === false
          && current.preset_manager.list.includes(BENCH_PRESET),
        ),
        { timeout: 15000, message: 'benchmark preset is missing from the user preset list' },
      );
      const benchRow = manager.preset_manager.list.indexOf(BENCH_PRESET);
      await ui.clickControl(`preset.row.${benchRow}`);
      await ui.waitForState(
        (current) => Boolean(
          current
          && current.preset_manager
          && current.preset_manager.selected === BENCH_PRESET,
        ),
        { timeout: 10000, message: 'benchmark preset row was not selected' },
      );
      await ui.waitForControl('preset.load');
      await ui.doubleClickControl('preset.load');
      await ui.waitForState(
        (current) => Boolean(
          current
          && current.param
          && current.param.selected_preset === BENCH_PRESET
          && current.param.modified === false,
        ),
        { timeout: 15000, message: 'benchmark preset was not loaded into the parameter panel' },
      );
      await ui.clickControl('subnav.视频参数 | 编码器');
      await ui.waitForState(
        (current) => Boolean(
          current
          && current.route === 'preset-panel/video-encoder'
          && current.benchmark,
        ),
        { timeout: 15000, message: 'video-encoder page did not open' },
      );
      await ui.waitForControl('benchmark.start');
      await ui.waitForFrames(4);
      await ui.clickControl('benchmark.start');
      await ui.waitForState(
        (current) => Boolean(current && current.benchmark && current.benchmark.pending_confirm === true),
        { timeout: 10000, message: 'benchmark start did not open the confirmation dialog' },
      );
      await ui.waitForControl('benchmark.confirm.start');
      await ui.clickControl('benchmark.confirm.start');
      const benchmarkRunning = await ui.waitForState(
        (current) => Boolean(
          current
          && current.benchmark
          && (current.benchmark.running === true
            || (current.benchmark.backend && current.benchmark.backend.active === true)),
        ),
        { timeout: 15000, message: 'benchmark did not enter running state' },
      );
      check(
        'benchmark short run starts and reports progress state',
        benchmarkRunning.benchmark.pending_confirm === false
          && (benchmarkRunning.benchmark.running === true
            || (benchmarkRunning.benchmark.backend && benchmarkRunning.benchmark.backend.active === true)),
        JSON.stringify({ running: benchmarkRunning.benchmark.running, backend: benchmarkRunning.benchmark.backend }),
      );
      const benchmarkDone = await ui.waitForState(
        (current) => Boolean(
          current
          && current.benchmark
          && current.benchmark.running === false
          && current.benchmark.result,
        ),
        { timeout: 60000, message: 'benchmark run did not produce a result' },
      );
      const benchResult = benchmarkDone.benchmark.result;
      check(
        'benchmark short run completes with frames, fps, duration and rating',
        benchResult
          && Number(benchResult.total_frames) > 0
          && Number(benchResult.average_fps) > 0
          && Number(benchResult.duration_secs) > 0
          && typeof benchResult.rating === 'string'
          && benchResult.rating.length > 0
          && !benchmarkDone.benchmark.error,
        JSON.stringify(benchResult),
      );
      await ui.shot('e2e/tools/benchmark-result');
      await ui.clickControl('benchmark.start');
      await ui.waitForState(
        (current) => Boolean(current && current.benchmark && current.benchmark.pending_confirm === true),
        { timeout: 10000, message: 'second benchmark start did not open the confirmation dialog' },
      );
      await ui.waitForControl('benchmark.confirm.start');
      await ui.clickControl('benchmark.confirm.start');
      await ui.waitForState(
        (current) => Boolean(current && current.benchmark && current.benchmark.running === true),
        { timeout: 15000, message: 'second benchmark run did not enter running state' },
      );
      await ui.waitForControl('benchmark.cancel', { timeout: 5000 });
      await ui.clickControl('benchmark.cancel');
      const benchmarkCancelled = await ui.waitForState(
        (current) => Boolean(
          current
          && current.benchmark
          && current.benchmark.running === false
          && current.benchmark.cancelled === true,
        ),
        { timeout: 20000, message: 'benchmark cancel did not finalize as cancelled' },
      );
      check(
        'benchmark cancel finalizes without an error dialog',
        benchmarkCancelled.benchmark.cancelled === true && !benchmarkCancelled.benchmark.error,
        JSON.stringify({
          cancelled: benchmarkCancelled.benchmark.cancelled,
          error: benchmarkCancelled.benchmark.error,
        }),
      );
      const deletePreset = await api.request('DELETE', `/api/v1/presets/user/${encodeURIComponent(BENCH_PRESET)}`);
      benchmarkPresetCreated = ![200, 204].includes(deletePreset.status);
      check(
        'benchmark user preset is removed after the benchmark checks',
        [200, 204].includes(deletePreset.status) && benchmarkPresetCreated === false,
        String(deletePreset.status),
      );

      step('probe page: empty state, raw ffprobe parity, copy-all, [错误] and Web-label checks');
      await page.goto(`${baseUrl}/?page=probe`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'probe'),
        { timeout: 30000, message: 'probe page did not load' },
      );
      await ui.waitForControl('probe.open');
      let probeState = await ui.waitForState(
        (current) => Boolean(
          current
          && current.probe
          && current.probe.loading === false
          && current.probe.error === null
          && current.probe.has_result === false
          && Array.isArray(current.probe.output_lines)
          && current.probe.output_lines.length === 0,
        ),
        { timeout: 15000, message: 'probe page did not show the empty state' },
      );
      check(
        'probe page empty state exposes native button wording and no Web-specific labels',
        typeof probeState.probe.open_button_text === 'string'
          && probeState.probe.open_button_text === NATIVE_PROBE_OPEN_TEXT
          && findBannedInJson(probeState).length === 0,
        JSON.stringify({
          open_button_text: probeState.probe.open_button_text,
          native_expected: NATIVE_PROBE_OPEN_TEXT,
          banned: findBannedInJson(probeState),
        }),
      );
      await ui.shot('e2e/tools/probe-empty');
      await pickFiles('probe.open', ['clip.mp4']);
      const probeSuccess = await ui.waitForState(
        (current) => Boolean(
          current
          && current.probe
          && current.probe.loading === false
          && current.probe.error === null
          && current.probe.has_result === true
          && typeof current.probe.raw === 'string'
          && current.probe.raw.includes('"streams"')
          && Array.isArray(current.probe.output_lines)
          && current.probe.output_lines.length > 0,
        ),
        { timeout: 30000, message: 'probe raw output did not complete for clip.mp4' },
      );
      const apiRaw = await api.request('POST', '/api/v1/tools/probe/raw', { body: { path: clipMp4 } });
      const apiRawText = String(apiRaw.json && apiRaw.json.raw ? apiRaw.json.raw : '');
      const expectedRawLines = apiRawText.split(/\r?\n/);
      if (expectedRawLines.length && expectedRawLines[expectedRawLines.length - 1] === '') expectedRawLines.pop();
      const uiRawLines = probeSuccess.probe.output_lines;
      const firstMismatch = uiRawLines.findIndex((line, index) => line !== expectedRawLines[index]);
      const linesEqual = uiRawLines.length === expectedRawLines.length
        && firstMismatch === -1
        && uiRawLines.join('\n') === expectedRawLines.join('\n');
      check(
        'probe UI raw output matches /tools/probe/raw line-for-line for the whole output',
        apiRaw.status === 200
          && probeSuccess.probe.raw === apiRawText
          && linesEqual,
        JSON.stringify({
          apiStatus: apiRaw.status,
          rawEqual: probeSuccess.probe.raw === apiRawText,
          linesEqual,
          firstMismatch,
          uiLines: uiRawLines.length,
          rawLines: expectedRawLines.length,
          uiChars: uiRawLines.join('\n').length,
          apiChars: expectedRawLines.join('\n').length,
        }),
      );
      await hasNotice('ffprobe 解析完成', 15000);
      check(
        'probe success emits the native completion notice and stays free of banned labels',
        findBannedInJson(await stateNow()).length === 0
          && (await ui.controls()).some((control) => control.name === 'probe.output'),
        JSON.stringify((await ui.observedNotices()).slice(-4)),
      );
      const outputPoint = await ui.settledControlPoint('probe.output');
      await page.mouse.click(outputPoint.x, outputPoint.y, { button: 'right' });
      await ui.waitForControl('probe.copy_all', { timeout: 5000 });
      await ui.clickControl('probe.copy_all');
      const copiedText = await waitFor(
        async () => {
          try {
            return await page.evaluate(async () => navigator.clipboard.readText());
          } catch (error) {
            return null;
          }
        },
        { timeout: 10000, message: 'copy-all did not write the raw output to the clipboard' },
      );
      check(
        'probe right-click copy-all copies every raw output line',
        copiedText === probeSuccess.probe.output_lines.join('\n'),
        JSON.stringify({ length: copiedText.length, expected: probeSuccess.probe.output_lines.join('\n').length }),
      );
      await ui.shot('e2e/tools/probe-raw');
      await pickFiles('probe.open', ['invalid.mp4']);
      const probeError = await ui.waitForState(
        (current) => Boolean(
          current
          && current.probe
          && current.probe.loading === false
          && typeof current.probe.error === 'string'
          && current.probe.error.length > 0
          && Array.isArray(current.probe.output_lines)
          && current.probe.output_lines.length > 0,
        ),
        { timeout: 30000, message: 'probe did not report an error for invalid.mp4' },
      );
      await hasNotice('ffprobe 解析失败', 15000);
      check(
        'probe error renders the [错误] line and native failure notice',
        String(probeError.probe.output_lines[0]).startsWith('[错误] ')
          && String(probeError.probe.output_lines[0]).includes(probeError.probe.error)
          && findBannedInJson(probeError).length === 0,
        JSON.stringify({
          error: probeError.probe.error,
          firstLine: probeError.probe.output_lines[0],
          notices: (await ui.observedNotices()).slice(-4),
        }),
      );
      await ui.shot('e2e/tools/probe-error');

      step('final tool state, cleanup and banned-label checks');
      if (autoStartDirty) {
        const currentSettings = await api.request('GET', '/api/v1/settings');
        const restoredSettings = await api.request('PATCH', '/api/v1/settings', {
          body: { queue: { auto_start: settingsBaseline.auto_start } },
          headers: { 'If-Match': currentSettings.json.revision },
        });
        autoStartDirty = ![200].includes(restoredSettings.status);
        check(
          'queue auto-start baseline is restored after tool enqueue tests',
          restoredSettings.status === 200
            && restoredSettings.json
            && restoredSettings.json.settings.queue.auto_start === settingsBaseline.auto_start,
          JSON.stringify({
            status: restoredSettings.status,
            auto_start: restoredSettings.json && restoredSettings.json.settings.queue.auto_start,
            baseline: settingsBaseline.auto_start,
          }),
        );
      }
      if (ffmpegDirty) {
        const restored = await restoreFfmpeg();
        check(
          'FFmpeg fixture baseline is restored after tool scenarios',
          restored && [200, 204].includes(restored.status),
          restored ? String(restored.status) : 'no restore response',
        );
      }
      const finalSettings = await api.request('GET', '/api/v1/settings');
      const finalFfmpeg = await api.request('GET', '/api/v1/ffmpeg');
      check(
        'shared queue/FFmpeg baseline is intact at the end of this suite',
        finalSettings.status === 200
          && finalSettings.json.settings.queue.auto_start === settingsBaseline.auto_start
          && finalFfmpeg.status === 200
          && JSON.stringify(finalFfmpeg.json.custom_dirs) === JSON.stringify(ffmpegBaseline.custom_dirs)
          && JSON.stringify(finalFfmpeg.json.feature_assignments) === JSON.stringify(ffmpegBaseline.feature_assignments),
        JSON.stringify({
          auto_start: finalSettings.json && finalSettings.json.settings.queue.auto_start,
          baseline: settingsBaseline.auto_start,
          ffmpeg_dirs: finalFfmpeg.json && finalFfmpeg.json.custom_dirs,
          ffmpeg_assignments: finalFfmpeg.json && finalFfmpeg.json.feature_assignments,
        }),
      );
      check(
        'no task created by this suite remains in the queue',
        (await getQueue()).filter((task) => createdTaskIds.has(task.id) || task.output.startsWith(toolOut)).length === 0,
        JSON.stringify((await getQueue()).map((task) => ({ id: task.id, output: task.output }))),
      );
      const presetsAfter = await api.request('GET', '/api/v1/presets');
      check(
        'benchmark test preset is absent after cleanup',
        presetsAfter.status === 200
          && !presetsAfter.json.user.some((entry) => entry.name === BENCH_PRESET),
        JSON.stringify(presetsAfter.json && presetsAfter.json.user),
      );
      check(
        'tools/monitor/benchmark/probe state contains no banned Web-only labels',
        findBannedInJson(await stateNow()).length === 0,
        JSON.stringify(findBannedInJson(await stateNow())),
      );
      const finalHealth = await ui.bootHealth();
      check(
        'browser remains healthy after tools/monitor/benchmark/probe journeys',
        finalHealth.panicked === false
          && finalHealth.bootError === null
          && finalHealth.hasWeb === true,
        JSON.stringify(finalHealth),
      );
    } finally {
      try {
        const st = await ui.state();
        const bench = st && st.benchmark;
        if (bench && bench.running && bench.run_id) {
          await api.request('DELETE', `/api/v1/benchmark/runs/${encodeURIComponent(bench.run_id)}`);
        }
      } catch (error) { /* best effort */ }
      try {
        const tasks = await getQueue();
        for (const task of tasks) {
          if (createdTaskIds.has(task.id) || String(task.output || '').startsWith(toolOut)) {
            await removeTaskById(task.id).catch(() => {});
          }
        }
      } catch (error) { /* best effort */ }
      try {
        if (benchmarkPresetCreated) {
          await api.request('DELETE', `/api/v1/presets/user/${encodeURIComponent(BENCH_PRESET)}`);
          benchmarkPresetCreated = false;
        }
      } catch (error) { /* best effort */ }
      try {
        if (autoStartDirty) {
          const current = await api.request('GET', '/api/v1/settings');
          if (current.status === 200 && current.json) {
            await api.request('PATCH', '/api/v1/settings', {
              body: { queue: { auto_start: settingsBaseline.auto_start } },
              headers: { 'If-Match': current.json.revision },
            });
            autoStartDirty = false;
          }
        }
      } catch (error) { /* best effort */ }
      try {
        if (ffmpegDirty) await restoreFfmpeg();
      } catch (error) { /* best effort */ }
      try {
        fs.rmSync(fixtureRoot, { recursive: true, force: true });
        fs.rmSync(toolOut, { recursive: true, force: true });
        fs.rmSync(whisperModel, { force: true });
        fs.rmSync(slowBitrateFile, { force: true });
        for (const file of extraBitrateFiles) fs.rmSync(file, { force: true });
      } catch (error) { /* best effort */ }
    }
  },
};
