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
  // Deliberately exercises unauth login, invalid probe/media responses, and
  // the no-FFmpeg capability errors (503).
  allowedConsoleErrors: [
    /status of 401\b/,
    /status of 422\b/,
    /status of 503\b/,
  ],
  allowedRequestFailures: [
    EVENTSOURCE_ABORT_PATTERN,
    ...NAVIGATION_ABORT_PATTERNS,
    // Closing/leaving a playing <video> aborts its range media request.
    /\bGET\b .*\/api\/v1\/media.* net::ERR_ABORTED/,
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
      fs.writeFileSync(whisperModel, 'e2e whisper model\n');
    };
    // Tools/player/probe keep their picker inside page state; only the prepare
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
          const point = await ui.controlPoint(`file_picker.row.${row}`);
          await page.keyboard.down('Control');
          await page.mouse.click(point.x, point.y);
          await page.keyboard.up('Control');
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
        'host FFmpeg fixture is assigned to all eight features',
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
        const finished = await waitToolRun(
          bitrateRunRes.json.run_id,
          (run) => run.state !== 'running',
          { timeout: 30000, message: 'bitrate background run did not finish' },
        );
        check(
          'bitrate background run completes with no error',
          finished.state === 'completed' && !finished.error && finished.tool === 'bitrate',
          JSON.stringify(finished),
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
      check(
        'bitrate UI run completes and exposes analyzed files',
        bitrateRun.state === 'completed'
          && !bitrateRun.error
          && Array.isArray(bitrateState.tools.bitrate.files)
          && bitrateState.tools.bitrate.files.length >= 1,
        JSON.stringify({ run: bitrateRun, files: bitrateState.tools.bitrate.files }),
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
      await ui.waitForControl('tools.quality.reference_pick');
      await ui.waitForControl('tools.quality.candidates_pick');
      await ui.waitForControl('tools.quality.start');
      await ui.waitForControl('tools.quality.model_refresh');
      check(
        'quality page exposes the reference/candidate/start/model controls shared with VMAF coverage',
        (await ui.controls()).some((control) => control.name === 'tools.quality.reference_pick')
          && (await ui.controls()).some((control) => control.name === 'tools.quality.candidates_pick')
          && (await ui.controls()).some((control) => control.name === 'tools.quality.start'),
        JSON.stringify((await ui.controls()).map((control) => control.name).filter((name) => name.startsWith('tools.quality.'))),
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

      step('player page: WebM video element, playback, close, leave cleanup and error');
      await page.goto(`${baseUrl}/?page=player`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.route === 'player'
          && current.player,
        ),
        { timeout: 30000, message: 'player page did not load' },
      );
      await ui.waitForControl('player.open');
      await ui.waitForControl('player.close');
      const playerEmptyDom = await page.evaluate(() => ({
        media: document.querySelectorAll('video,audio').length,
        rawForms: document.querySelectorAll('button,input,select,textarea,a[href]').length,
        visibleForms: Array.from(document.querySelectorAll('button,input,select,textarea,a[href]'))
          .filter((el) => {
            const style = getComputedStyle(el);
            const rect = el.getBoundingClientRect();
            return style.display !== 'none'
              && style.visibility !== 'hidden'
              && Number(style.opacity) > 0.01
              && style.pointerEvents !== 'none'
              && rect.width > 2
              && rect.height > 2;
          }).length,
        hiddenFrameworkInputs: Array.from(document.querySelectorAll('input[type=text]'))
          .filter((el) => {
            const style = getComputedStyle(el);
            const rect = el.getBoundingClientRect();
            return Number(style.opacity) <= 0.01
              && style.pointerEvents === 'none'
              && rect.width <= 16
              && rect.height <= 16;
          }).length,
        canvas: Boolean(document.getElementById('the_canvas_id')),
      }));
      check(
        'player page starts without a media element or visible DOM form controls',
        playerEmptyDom.media === 0
          && playerEmptyDom.visibleForms === 0
          && playerEmptyDom.rawForms === playerEmptyDom.hiddenFrameworkInputs
          && playerEmptyDom.canvas === true,
        JSON.stringify(playerEmptyDom),
      );
      let playerProbeBefore = pageResponses('/api/v1/tools/probe', 'POST').length;
      await pickFiles('player.open', ['clip.webm']);
      await page.waitForFunction(
        () => {
          const video = document.querySelector('video#ffmpegfreeui-player');
          return Boolean(video && video.readyState >= 1 && Number.isFinite(video.duration) && video.duration > 0);
        },
        { timeout: 30000 },
      );
      await waitFor(
        () => pageResponses('/api/v1/tools/probe', 'POST').length > playerProbeBefore,
        { timeout: 15000, message: 'player media-info probe did not settle before closing' },
      );
      const videoOpen = await page.evaluate(() => {
        const video = document.querySelector('video#ffmpegfreeui-player');
        return {
          tag: video ? video.tagName : null,
          controls: Boolean(video && video.controls),
          src: video ? video.getAttribute('src') : null,
          readyState: video ? video.readyState : null,
          duration: video ? video.duration : null,
          network: video ? video.networkState : null,
        };
      });
      check(
        'WebM opens as a native <video controls> from /api/v1/media',
        videoOpen.tag === 'VIDEO'
          && videoOpen.controls === true
          && String(videoOpen.src || '').includes('/api/v1/media?path=')
          && String(videoOpen.src || '').includes('clip.webm')
          && Number(videoOpen.duration) > 0,
        JSON.stringify(videoOpen),
      );
      const playResult = await page.evaluate(async () => {
        const video = document.querySelector('video#ffmpegfreeui-player');
        if (!video) return { error: 'missing video' };
        try {
          video.muted = true;
          await video.play();
          return { playError: null };
        } catch (error) {
          return { playError: String(error && error.message ? error.message : error) };
        }
      });
      await page.waitForFunction(
        () => {
          const video = document.querySelector('video#ffmpegfreeui-player');
          return Boolean(video && !video.paused && video.currentTime > 0.05);
        },
        { timeout: 15000 },
      );
      const playInfo = await page.evaluate(() => {
        const video = document.querySelector('video#ffmpegfreeui-player');
        return {
          paused: video ? video.paused : null,
          currentTime: video ? video.currentTime : null,
          duration: video ? video.duration : null,
          readyState: video ? video.readyState : null,
        };
      });
      check(
        'WebM actually plays in the native browser video element',
        !playResult.playError
          && playInfo.paused === false
          && Number(playInfo.currentTime) > 0.05
          && Number(playInfo.readyState) >= 2,
        JSON.stringify({ playResult, playInfo }),
      );
      await ui.waitForControl('player.close');
      await ui.clickControl('player.close');
      await page.waitForFunction(
        () => !document.querySelector('video#ffmpegfreeui-player,audio#ffmpegfreeui-player'),
        { timeout: 10000 },
      );
      const closedPlayer = await ui.waitForState(
        (current) => Boolean(current && current.player && String(current.player.status).includes('Closed')),
        { timeout: 10000, message: 'player close did not reset the status to Closed' },
      );
      check(
        'player close removes the media element and resets state',
        closedPlayer.player.status === 'Closed',
        JSON.stringify(closedPlayer.player),
      );
      playerProbeBefore = pageResponses('/api/v1/tools/probe', 'POST').length;
      await pickFiles('player.open', ['clip.webm']);
      await page.waitForFunction(
        () => Boolean(document.querySelector('video#ffmpegfreeui-player')),
        { timeout: 30000 },
      );
      await waitFor(
        () => pageResponses('/api/v1/tools/probe', 'POST').length > playerProbeBefore,
        { timeout: 15000, message: 'player media-info probe did not settle before leaving' },
      );
      await ui.clickControl('nav.start');
      await ui.waitForState(
        (current) => Boolean(current && current.route === 'start'),
        { timeout: 15000, message: 'navigating away from the player did not reach start' },
      );
      await page.waitForFunction(
        () => !document.querySelector('video#ffmpegfreeui-player,audio#ffmpegfreeui-player'),
        { timeout: 10000 },
      );
      const leftPlayer = await ui.waitForState(
        (current) => Boolean(current && current.player && String(current.player.status).includes('Closed')),
        { timeout: 10000, message: 'leaving player did not close the media element state' },
      );
      check(
        'leaving the player page cleans up the video element',
        leftPlayer.player.status === 'Closed'
          && await page.evaluate(() => !document.querySelector('video#ffmpegfreeui-player,audio#ffmpegfreeui-player')),
        JSON.stringify(leftPlayer.player),
      );
      await page.goto(`${baseUrl}/?page=player`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(current && current.view === 'app' && current.route === 'player'),
        { timeout: 30000, message: 'player page did not reopen for the error path' },
      );
      await ui.waitForControl('player.open');
      playerProbeBefore = pageResponses('/api/v1/tools/probe', 'POST').length;
      await pickFiles('player.open', ['invalid.mp4']);
      const playerError = await ui.waitForState(
        (current) => Boolean(
          current
          && current.player
          && String(current.player.status).startsWith('Error('),
        ),
        { timeout: 30000, message: 'invalid media did not produce a player error state' },
      );
      await hasNotice('无法播放', 15000);
      await waitFor(
        () => pageResponses('/api/v1/tools/probe', 'POST').length > playerProbeBefore,
        { timeout: 15000, message: 'invalid-media player probe did not settle before navigating away' },
      );
      check(
        'invalid media shows a Chinese player error notice without opening parallel UI',
        String(playerError.player.status).startsWith('Error(')
          && findBannedInJson(playerError).length === 0
          && (await imageDomAudit(page)).visibleForms === 0,
        JSON.stringify({ player: playerError.player, notices: (await ui.observedNotices()).slice(-4) }),
      );
      await ui.shot('e2e/tools/player-error');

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
      const outputPoint = await ui.controlPoint('probe.output');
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
        'tools/monitor/benchmark/player/probe state contains no banned Web-only labels',
        findBannedInJson(await stateNow()).length === 0,
        JSON.stringify(findBannedInJson(await stateNow())),
      );
      const finalHealth = await ui.bootHealth();
      check(
        'browser remains healthy after tools/monitor/benchmark/player/probe journeys',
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
      } catch (error) { /* best effort */ }
    }
  },
};

// The prototype above intentionally keeps the DOM audit local to the player
// scenario; this helper is declared after module.exports because function
// declarations are hoisted.
function imageDomAudit(page) {
  return page.evaluate(() => {
    const controls = Array.from(document.querySelectorAll('button,input,select,textarea,a[href]'));
    const visible = controls.filter((el) => {
      const style = getComputedStyle(el);
      const rect = el.getBoundingClientRect();
      return style.display !== 'none'
        && style.visibility !== 'hidden'
        && Number(style.opacity) > 0.01
        && style.pointerEvents !== 'none'
        && rect.width > 2
        && rect.height > 2;
    });
    return {
      canvas: Boolean(document.getElementById('the_canvas_id')),
      rawForms: controls.length,
      visibleForms: visible.length,
      react: document.querySelectorAll('#root,#app,#react-root,[data-reactroot]').length,
      media: document.querySelectorAll('video,audio').length,
    };
  });
}
