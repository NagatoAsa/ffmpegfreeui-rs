'use strict';

const fs = require('node:fs');
const path = require('node:path');

const { waitForLoginPage, loginViaUi } = require('../helpers/flows');
const {
  ApiClient,
  ensureFfmpegConfigured,
  waitFor,
} = require('../helpers/api');
const { findBannedInJson } = require('../helpers/banned');
const { EVENTSOURCE_ABORT_PATTERN, NAVIGATION_ABORT_PATTERNS } = require('../helpers/network');
const { restartE2eServer } = require('../helpers/service');

const VMAF_PATH = '/api/v1/tools/vmaf-model-check';
const FAKE_DIR_NAME = '.e2e-vmaf-ffmpeg';
const CANDIDATES = [
  'vmaf_e2e_a_v0.6.1',
  'vmaf_e2e_b_v0.6.2',
  'vmaf_e2e_c_v0.6.3',
];

function errorCode(response) {
  return response
    && response.json
    && response.json.error
    && response.json.error.code
    ? response.json.error.code
    : null;
}

function isExplicitLibvmafUnavailable(text) {
  return typeof text === 'string'
    && /libvmaf/i.test(text)
    && /不支持|未启用|未编译|不可用|unavailable|unsupported/i.test(text);
}

module.exports = {
  name: 'vmaf-model-check',
  phase: 'e2e',
  order: 500,
  allowedConsoleErrors: [
    /status of 401\b/,
    /status of 503\b/,
  ],
  allowedRequestFailures: [
    EVENTSOURCE_ABORT_PATTERN,
    ...NAVIGATION_ABORT_PATTERNS,
  ],
  async run(ctx) {
    const { ui, api, page, check, step, baseUrl, config, mediaDir } = ctx;
    const apiLog = [];
    let ffmpegBaseline = null;
    let ffmpegModified = false;
    let fakeDir = null;

    page.on('request', (request) => {
      try {
        const url = new URL(request.url());
        if (!url.pathname.startsWith('/api/v1/')) return;
        apiLog.push({ kind: 'request', method: request.method(), path: url.pathname, query: url.search });
      } catch (error) {
        // Ignore unparsable URLs.
      }
    });
    page.on('response', (response) => {
      try {
        const url = new URL(response.url());
        if (!url.pathname.startsWith('/api/v1/')) return;
        apiLog.push({ kind: 'response', method: response.request().method(), path: url.pathname, status: response.status() });
      } catch (error) {
        // Ignore unparsable URLs.
      }
    });
    const pageRequests = (pathname, method) => apiLog.filter(
      (entry) => entry.kind === 'request' && entry.path === pathname && (!method || entry.method === method),
    );
    const pageResponses = (pathname, method) => apiLog.filter(
      (entry) => entry.kind === 'response' && entry.path === pathname && (!method || entry.method === method),
    );
    const stateNow = () => ui.state();
    const envelope = async (client = api) => {
      const res = await client.request('GET', VMAF_PATH);
      if (res.status !== 200 || !res.json) {
        throw new Error(`GET ${VMAF_PATH} failed: ${res.status} ${String(res.text).slice(0, 200)}`);
      }
      return res.json;
    };
    const waitEnvelope = (predicate, { timeout = 30000, message = 'VMAF envelope condition not met' } = {}) => waitFor(
      async () => {
        const body = await envelope();
        return predicate(body) ? body : null;
      },
      { timeout, interval: 150, message },
    );
    const waitVmafState = (predicate, options = {}) => ui.waitForState(
      (state) => {
        const vmaf = state && state.tools && state.tools.vmaf_check;
        return Boolean(vmaf && predicate(vmaf, state));
      },
      { message: options.message || 'vmaf_check UI state did not reach the expected condition', ...options },
    );
    const clickModelMenu = async () => {
      await ui.waitForControl('tools.quality.model_selector', { timeout: 10000 });
      await ui.clickControl('tools.quality.model_selector');
      await ui.waitForControl('tools.quality.model_check_other', { timeout: 5000 });
    };
    const closeModelMenu = async () => {
      await page.keyboard.press('Escape');
      await ui.waitForControlGone('tools.quality.model_check_other', { timeout: 5000 });
    };
    const makeFakeFixture = () => {
      fs.mkdirSync(fakeDir, { recursive: true });
      const ffmpegScript = `#!/bin/sh
# ${CANDIDATES.join(' ')}
case " $* " in
  *" -filters "*) printf 'Filters:\\n ... libvmaf VV->V VMAF\\n'; exit 0 ;;
  *" -version "*) echo 'ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers'; exit 0 ;;
  *" -encoders "*) printf 'Encoders:\\n V..... libx264 H.264\\n'; exit 0 ;;
  *" -hwaccels "*) printf 'Hardware acceleration methods:\\nvaapi\\n'; exit 0 ;;
  *" -formats "*) printf 'Formats:\\n DE mp4 MP4\\n'; exit 0 ;;
  *"filter=libvmaf"*) printf 'libvmaf options\\n'; exit 0 ;;
  *" -filter_complex "*) sleep 1.2; exit 0 ;;
esac
exit 0
`;
      fs.writeFileSync(path.join(fakeDir, 'ffmpeg'), ffmpegScript, { mode: 0o755 });
      fs.writeFileSync(path.join(fakeDir, 'ffprobe'), '#!/bin/sh\nexit 0\n', { mode: 0o755 });
      fs.chmodSync(path.join(fakeDir, 'ffmpeg'), 0o755);
      fs.chmodSync(path.join(fakeDir, 'ffprobe'), 0o755);
    };
    const setFfmpegVersions = async (body) => {
      const current = await api.request('GET', '/api/v1/ffmpeg');
      if (current.status !== 200 || !current.json) {
        throw new Error(`GET /ffmpeg failed: ${current.status}`);
      }
      return api.request('PUT', '/api/v1/ffmpeg/versions', {
        body,
        headers: { 'If-Match': current.json.revision },
      });
    };

    try {
      step('setup: login, host FFmpeg assignment and API authentication/CSRF checks');
      const apiLogin = await api.login(ctx.password);
      check(
        'API login succeeds for VMAF setup',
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
      const anon = new ApiClient(baseUrl);
      const anonGet = await anon.request('GET', VMAF_PATH);
      const anonPost = await anon.request('POST', VMAF_PATH, { body: {} });
      const anonDelete = await anon.request('DELETE', VMAF_PATH, { body: {} });
      check(
        'VMAF API requires a session for GET/POST/DELETE (401 unauthenticated)',
        [anonGet, anonPost, anonDelete].every((res) => res.status === 401 && errorCode(res) === 'unauthenticated'),
        JSON.stringify([anonGet.status, anonPost.status, anonDelete.status].map((status, index) => ({
          status,
          code: errorCode([anonGet, anonPost, anonDelete][index]),
        }))),
      );
      const noCsrfPost = await api.request('POST', VMAF_PATH, { body: {}, csrf: 'omit' });
      const wrongCsrfPost = await api.request('POST', VMAF_PATH, { body: {}, csrf: 'wrong' });
      const noCsrfDelete = await api.request('DELETE', VMAF_PATH, { csrf: 'omit' });
      const wrongCsrfDelete = await api.request('DELETE', VMAF_PATH, { csrf: 'wrong' });
      check(
        'VMAF POST/DELETE reject missing or wrong CSRF tokens with 403 csrf_failed',
        [noCsrfPost, wrongCsrfPost, noCsrfDelete, wrongCsrfDelete].every(
          (res) => res.status === 403 && errorCode(res) === 'csrf_failed',
        ),
        JSON.stringify([noCsrfPost, wrongCsrfPost, noCsrfDelete, wrongCsrfDelete].map((res) => ({
          status: res.status,
          code: errorCode(res),
        }))),
      );
      const initialEnvelope = await envelope();
      check(
        'GET VMAF envelope starts with check=null and a vmaf_models array',
        Object.prototype.hasOwnProperty.call(initialEnvelope, 'check')
          && initialEnvelope.check === null
          && Array.isArray(initialEnvelope.vmaf_models),
        JSON.stringify(initialEnvelope),
      );
      const idleDelete = await api.request('DELETE', VMAF_PATH, { body: {} });
      check(
        'DELETE with no active/available check returns 409 conflict',
        idleDelete.status === 409,
        `${idleDelete.status} ${String(idleDelete.text).slice(0, 160)}`,
      );

      step('quality page: real host FFmpeg check, state shape, buttons and no Web-unsupported labels');
      await page.goto(`${baseUrl}/?page=tools/quality`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await waitForLoginPage(ui);
      let state = await loginViaUi(ui, ctx.password, { expectRoute: 'tools/quality' });
      await ui.waitForControl('tools.quality.start');
      await ui.waitForControl('tools.quality.model_refresh');
      await ui.waitForControl('tools.quality.model_selector');
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.tools
          && current.tools.capabilities
          && current.tools.capabilities.loaded === true
          && current.tools.vmaf_check
          && current.tools.vmaf_check.supported === true,
        ),
        { timeout: 30000, message: 'quality page capabilities/vmaf_check state did not load' },
      );
      check(
        'e2e state exposes vmaf_check={supported:true,check,scan_error}',
        state.tools.vmaf_check.supported === true
          && Object.prototype.hasOwnProperty.call(state.tools.vmaf_check, 'check')
          && Object.prototype.hasOwnProperty.call(state.tools.vmaf_check, 'scan_error'),
        JSON.stringify(state.tools.vmaf_check),
      );
      const hostModels = Array.isArray(state.tools.capabilities.vmaf_models)
        ? state.tools.capabilities.vmaf_models
        : [];
      const hostScanErrorBefore = state.tools.vmaf_check.scan_error || null;
      check(
        'quality page renders model controls and has no removed "Web unsupported" anchor',
        (await ui.controls()).every((control) => control.name !== 'tools.quality.model_refresh_disabled')
          && findBannedInJson(state).length === 0,
        JSON.stringify({
          banned: findBannedInJson(state),
          controls: (await ui.controls()).map((control) => control.name).filter((name) => name.startsWith('tools.quality.')),
        }),
      );
      await clickModelMenu();
      check(
        'model menu exposes the local FFmpeg other-model check action',
        (await ui.controls()).some((control) => control.name === 'tools.quality.model_check_other'),
        JSON.stringify((await ui.controls()).map((control) => control.name).filter((name) => name.startsWith('tools.quality.model'))),
      );
      await closeModelMenu();
      const hostPostBefore = pageResponses(VMAF_PATH, 'POST').length;
      await ui.clickControl('tools.quality.model_refresh');
      state = await waitVmafState(
        (vmaf) => Boolean(vmaf.check && vmaf.check.finished === true),
        { timeout: hostModels.length === 0 ? 30000 : 120000, message: 'real host VMAF model check did not finish' },
      );
      const hostCheck = state.tools.vmaf_check.check;
      const hostError = typeof hostCheck.error === 'string' ? hostCheck.error : null;
      const hostUiPost = await waitFor(
        async () => {
          const responses = pageResponses(VMAF_PATH, 'POST').slice(hostPostBefore);
          return responses.find((entry) => entry.status === 202) || null;
        },
        { timeout: 10000, message: 'quality-page refresh did not start a real 202 VMAF check' },
      );
      const hostLibvmafUnavailable = isExplicitLibvmafUnavailable(hostError)
        || isExplicitLibvmafUnavailable(hostScanErrorBefore);
      // Ubuntu apt ffmpeg in CI is built without libvmaf. Keep the strict
      // real-check assertions for libvmaf-capable hosts, but accept an explicit
      // unsupported-libvmaf error on hosts that lack the filter. The fake
      // fixture, no-FFmpeg and restart scenarios below stay unconditional.
      check(
        hostLibvmafUnavailable
          ? 'host FFmpeg capability recorded: libvmaf unavailable; validating the explicit error branch'
          : 'host FFmpeg capability recorded: libvmaf available; performing the real candidate check',
        Boolean(hostUiPost)
          && hostUiPost.status === 202
          && hostCheck.finished === true
          && (hostLibvmafUnavailable || !hostCheck.error),
        JSON.stringify({
          libvmafAvailable: !hostLibvmafUnavailable,
          hostModels,
          scanErrorBefore: hostScanErrorBefore,
          checkError: hostError,
          check: hostCheck,
          postStatus: hostUiPost && hostUiPost.status,
        }),
      );
      if (hostLibvmafUnavailable) {
        check(
          'host FFmpeg without libvmaf: POST 202 finishes with an explicit libvmaf error, zero candidates and no other models',
          Boolean(hostUiPost)
            && hostUiPost.status === 202
            && hostCheck.finished === true
            && hostCheck.running === false
            && hostCheck.cancelled === false
            && isExplicitLibvmafUnavailable(hostError)
            && hostCheck.total === 0
            && hostCheck.checked === 0
            && Array.isArray(hostCheck.other_models)
            && hostCheck.other_models.length === 0,
          JSON.stringify({
            hostModels,
            scanErrorBefore: hostScanErrorBefore,
            check: hostCheck,
            postStatus: hostUiPost && hostUiPost.status,
          }),
        );
        const hostAfterState = await stateNow();
        check(
          'quality page remains responsive after the unsupported host VMAF check (no crash)',
          Boolean(
            hostAfterState
              && hostAfterState.view === 'app'
              && hostAfterState.route === 'tools/quality'
              && hostAfterState.tools
              && hostAfterState.tools.vmaf_check
              && hostAfterState.tools.vmaf_check.supported === true,
          ),
          JSON.stringify({
            view: hostAfterState && hostAfterState.view,
            route: hostAfterState && hostAfterState.route,
            vmaf_check: hostAfterState && hostAfterState.tools && hostAfterState.tools.vmaf_check,
          }),
        );
      } else {
        check(
          'real host FFmpeg check starts via POST 202 and finishes without an error',
          Boolean(hostUiPost)
            && hostUiPost.status === 202
            && hostCheck.finished === true
            && !hostCheck.error
            && hostCheck.checked === hostCheck.total,
          JSON.stringify({ hostModels, check: hostCheck, postStatus: hostUiPost && hostUiPost.status }),
        );
        if (hostModels.length === 0) {
          check(
            'host FFmpeg with libvmaf but no discoverable other models reports zero candidates',
            hostCheck.total === 0 && hostCheck.other_models.length === 0,
            JSON.stringify(hostCheck),
          );
        } else {
          check(
            'host FFmpeg discovered candidates and validated every one',
            hostCheck.total >= 1 && hostCheck.checked === hostCheck.total,
            JSON.stringify(hostCheck),
          );
        }
      }
      await ui.waitForControl('tools.quality.status', { timeout: 5000 });
      await ui.waitForControlGone('tools.quality.model_cancel', { timeout: 5000 }).catch(() => {});
      check(
        'quality page remains free of banned Web labels after the real check',
        findBannedInJson(await stateNow()).length === 0,
        JSON.stringify(findBannedInJson(await stateNow())),
      );
      await ui.shot('e2e/vmaf/01-host-check');

      step('fake Quality FFmpeg fixture: API 202/snapshot/cancel/409 and UI progress/cancel/complete/other_models');
      fakeDir = path.join(mediaDir, FAKE_DIR_NAME);
      makeFakeFixture();
      const switchFfmpeg = await setFfmpegVersions({
        custom_dirs: [...new Set([...(ffmpegBaseline.custom_dirs || []), fakeDir])],
        feature_assignments: { ...ffmpegBaseline.feature_assignments, quality: fakeDir },
      });
      ffmpegModified = [200, 204].includes(switchFfmpeg.status);
      check(
        'Quality feature is switched to the fake FFmpeg fixture for deterministic VMAF checks',
        [200, 204].includes(switchFfmpeg.status),
        `${switchFfmpeg.status} ${String(switchFfmpeg.text).slice(0, 160)}`,
      );
      await page.goto(`${baseUrl}/?page=tools/quality`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.route === 'tools/quality'
          && current.ffmpeg
          && current.ffmpeg.feature_assignments
          && current.ffmpeg.feature_assignments.quality === fakeDir
          && current.tools
          && current.tools.capabilities
          && current.tools.capabilities.loaded === true
          && Array.isArray(current.tools.capabilities.vmaf_models),
        ),
        { timeout: 30000, message: 'fake Quality fixture did not load on the quality page' },
      );
      const fakeEnvelopeBefore = await waitEnvelope(
        (body) => Array.isArray(body.vmaf_models) && CANDIDATES.every((name) => body.vmaf_models.includes(name)),
        { timeout: 15000, message: 'fake Quality fixture models did not appear in the VMAF envelope' },
      );
      check(
        'fake fixture is scanned into the server VMAF envelope candidates',
        CANDIDATES.every((name) => fakeEnvelopeBefore.vmaf_models.includes(name)),
        JSON.stringify(fakeEnvelopeBefore.vmaf_models),
      );

      const idleDeleteFake = await api.request('DELETE', VMAF_PATH, { body: {} });
      check(
        'DELETE with a finished/idle check returns 409 conflict',
        idleDeleteFake.status === 409,
        `${idleDeleteFake.status} ${String(idleDeleteFake.text).slice(0, 120)}`,
      );
      const apiStart = await api.request('POST', VMAF_PATH, { body: {} });
      check(
        'POST VMAF check returns 202 with a check snapshot',
        apiStart.status === 202 && apiStart.json && apiStart.json.check && apiStart.json.check.finished === false,
        `${apiStart.status} ${String(apiStart.text).slice(0, 200)}`,
      );
      const apiRunning = await waitEnvelope(
        (body) => body.check && body.check.total === CANDIDATES.length && body.check.finished === false,
        { timeout: 10000, message: 'GET did not expose the running fake VMAF check snapshot' },
      );
      check(
        'GET exposes running progress for the active API check',
        apiRunning.check.running === true
          && apiRunning.check.total === CANDIDATES.length
          && apiRunning.check.checked < CANDIDATES.length
          && apiRunning.check.finished === false,
        JSON.stringify(apiRunning.check),
      );
      const conflictPost = await api.request('POST', VMAF_PATH, { body: {} });
      check(
        'POST while a check is active returns 409 conflict',
        conflictPost.status === 409,
        `${conflictPost.status} ${String(conflictPost.text).slice(0, 160)}`,
      );
      const apiCancel = await api.request('DELETE', VMAF_PATH, { body: {} });
      check(
        'DELETE while a check is active returns 202 and marks cancellation',
        apiCancel.status === 202
          && apiCancel.json
          && apiCancel.json.check
          && apiCancel.json.check.cancelled === true,
        `${apiCancel.status} ${String(apiCancel.text).slice(0, 200)}`,
      );
      const cancelled = await waitEnvelope(
        (body) => body.check && body.check.finished === true,
        { timeout: 15000, message: 'cancelled API check did not reach finished' },
      );
      check(
        'cancelled API check finalizes with cancelled=true',
        cancelled.check.cancelled === true && cancelled.check.other_models.length <= cancelled.check.checked,
        JSON.stringify(cancelled.check),
      );
      const deleteAfterCancel = await api.request('DELETE', VMAF_PATH, { body: {} });
      check(
        'DELETE after a finished check returns 409 conflict',
        deleteAfterCancel.status === 409,
        String(deleteAfterCancel.status),
      );
      const completeStart = await api.request('POST', VMAF_PATH, { body: {} });
      check(
        'a new API VMAF check can start after the previous check finished',
        completeStart.status === 202,
        String(completeStart.status),
      );
      const completed = await waitEnvelope(
        (body) => body.check && body.check.finished === true,
        { timeout: 30000, message: 'API VMAF check did not complete' },
      );
      check(
        'API POST 202 -> GET snapshot -> completion validates all fake models and appends other_models',
        completed.check.finished === true
          && completed.check.cancelled === false
          && completed.check.total === CANDIDATES.length
          && completed.check.checked === CANDIDATES.length
          && !completed.check.error
          && CANDIDATES.every((name) => completed.check.other_models.includes(name)),
        JSON.stringify(completed.check),
      );
      const deleteAfterComplete = await api.request('DELETE', VMAF_PATH, { body: {} });
      check(
        'DELETE after completion returns 409 conflict',
        deleteAfterComplete.status === 409,
        String(deleteAfterComplete.status),
      );

      await ui.clickControl('tools.quality.model_refresh');
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.tools
          && current.tools.vmaf_check
          && current.tools.vmaf_check.check
          && current.tools.vmaf_check.check.running === true
          && current.tools.vmaf_check.check.total === CANDIDATES.length
          && current.tools.vmaf_check.check.finished === false
        ),
        { timeout: 15000, message: 'UI VMAF check did not enter running progress' },
      );
      await ui.waitForControl('tools.quality.model_cancel', { timeout: 10000 });
      const uiProgress = await waitVmafState(
        (vmaf) => Boolean(
          vmaf.check
          && vmaf.check.running === true
          && vmaf.check.checked >= 1
          && vmaf.check.finished === false
        ),
        { timeout: 10000, message: 'UI VMAF progress did not advance' },
      );
      check(
        'quality page shows running progress and the cancel control',
        uiProgress.tools.vmaf_check.check.running === true
          && uiProgress.tools.vmaf_check.check.checked >= 1
          && (await ui.controls()).some((control) => control.name === 'tools.quality.model_cancel'),
        JSON.stringify(uiProgress.tools.vmaf_check.check),
      );
      await ui.shot('e2e/vmaf/02-ui-running');
      await ui.clickControl('tools.quality.model_cancel');
      state = await waitVmafState(
        (vmaf) => Boolean(vmaf.check && vmaf.check.finished === true),
        { timeout: 15000, message: 'UI VMAF cancel did not finalize' },
      );
      await ui.waitForControlGone('tools.quality.model_cancel', { timeout: 5000 });
      await clickModelMenu();
      const cancelledMenuNames = (await ui.controls()).map((control) => control.name);
      check(
        'UI cancel finalizes as cancelled and does not append partial candidate models',
        state.tools.vmaf_check.check.cancelled === true
          && CANDIDATES.every((name) => !cancelledMenuNames.includes(`tools.quality.model_option.${name}`)),
        JSON.stringify({
          check: state.tools.vmaf_check.check,
          menus: cancelledMenuNames.filter((name) => name.startsWith('tools.quality.model_option')),
        }),
      );
      await closeModelMenu();
      await ui.shot('e2e/vmaf/03-ui-cancelled');

      await ui.clickControl('tools.quality.model_refresh');
      state = await waitVmafState(
        (vmaf) => Boolean(
          vmaf.check
          && vmaf.check.finished === true
          && vmaf.check.cancelled === false
          && Array.isArray(vmaf.check.other_models)
          && vmaf.check.other_models.length === CANDIDATES.length
        ),
        { timeout: 30000, message: 'UI VMAF check did not complete with other models' },
      );
      check(
        'UI VMAF completion appends every other model and finalizes with no error',
        state.tools.vmaf_check.check.error == null
          && CANDIDATES.every((name) => state.tools.vmaf_check.check.other_models.includes(name))
          && CANDIDATES.every((name) => state.tools.capabilities.vmaf_models.includes(name)),
        JSON.stringify({ check: state.tools.vmaf_check.check, models: state.tools.capabilities.vmaf_models }),
      );
      await ui.waitForControlGone('tools.quality.model_cancel', { timeout: 5000 });
      await ui.waitForControl('tools.quality.status', { timeout: 5000 });
      await clickModelMenu();
      await waitFor(
        async () => {
          const names = (await ui.controls()).map((control) => control.name);
          return CANDIDATES.every((name) => names.includes(`tools.quality.model_option.${name}`));
        },
        { timeout: 10000, message: 'UI model menu did not append the validated other models' },
      );
      const optionNamesAfter = (await ui.controls()).map((control) => control.name);
      check(
        'model dropdown visibly appends the validated other_models',
        CANDIDATES.every((name) => optionNamesAfter.includes(`tools.quality.model_option.${name}`)),
        JSON.stringify(optionNamesAfter.filter((name) => name.startsWith('tools.quality.model_option'))),
      );
      await ui.shot('e2e/vmaf/04-ui-other-models');
      await closeModelMenu();
      const finishedEnvelope = await envelope();
      check(
        'server envelope mirrors the UI-completed fake check',
        finishedEnvelope.check
          && finishedEnvelope.check.finished === true
          && finishedEnvelope.check.other_models.length === CANDIDATES.length
          && !finishedEnvelope.check.error,
        JSON.stringify(finishedEnvelope.check),
      );

      step('no FFmpeg: POST returns 503 and the quality page shows an explicit error');
      const clearFfmpeg = await setFfmpegVersions({ custom_dirs: [], feature_assignments: {} });
      if ([200, 204].includes(clearFfmpeg.status)) ffmpegModified = true;
      check(
        'FFmpeg configuration is cleared for the VMAF 503 scenario',
        [200, 204].includes(clearFfmpeg.status),
        `${clearFfmpeg.status} ${String(clearFfmpeg.text).slice(0, 120)}`,
      );
      const noFfmpegPost = await api.request('POST', VMAF_PATH, { body: {} });
      check(
        'POST VMAF check without any FFmpeg returns 503 service_unavailable',
        noFfmpegPost.status === 503
          && errorCode(noFfmpegPost) === 'service_unavailable'
          && /无法检查其他 VMAF 模型|ffmpeg|FFmpeg/.test(String(noFfmpegPost.json && noFfmpegPost.json.error && noFfmpegPost.json.error.message)),
        `${noFfmpegPost.status} ${String(noFfmpegPost.text).slice(0, 200)}`,
      );
      await page.goto(`${baseUrl}/?page=tools/quality`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.route === 'tools/quality'
          && current.tools
          && current.tools.capabilities
          && (current.tools.capabilities.error || current.tools.capabilities.disabled_reason),
        ),
        { timeout: 30000, message: 'quality page did not show the no-FFmpeg capability error' },
      );
      await ui.clickControl('tools.quality.model_refresh');
      state = await waitVmafState(
        (vmaf) => Boolean(
          vmaf.check
          && vmaf.check.finished === true
          && typeof vmaf.check.error === 'string'
          && vmaf.check.error.length > 0,
        ),
        { timeout: 30000, message: 'UI VMAF refresh on a no-FFmpeg server did not finish with an error' },
      );
      await ui.waitForControl('tools.quality.status', { timeout: 5000 });
      await ui.waitForControl('tools.quality.start_disabled', { timeout: 5000 });
      const noFfmpegQualityControls = await ui.controls();
      const noFfmpegStartDisabled = noFfmpegQualityControls
        .some((control) => control.name === 'tools.quality.start_disabled');
      const noFfmpegStartEnabled = noFfmpegQualityControls
        .some((control) => control.name === 'tools.quality.start');
      check(
        'quality page displays a clear no-FFmpeg VMAF error without "Web unsupported" wording',
        /无法检查其他 VMAF 模型|ffmpeg|FFmpeg/.test(state.tools.vmaf_check.check.error)
          && noFfmpegStartDisabled
          && !noFfmpegStartEnabled
          && findBannedInJson(await stateNow()).length === 0
          && (await ui.controls()).every((control) => control.name !== 'tools.quality.model_refresh_disabled'),
        JSON.stringify({
          error: state.tools.vmaf_check.check.error,
          startDisabled: noFfmpegStartDisabled,
          startEnabled: noFfmpegStartEnabled,
          banned: findBannedInJson(await stateNow()),
        }),
      );
      await ui.shot('e2e/vmaf/05-no-ffmpeg-error');

      step('restore host FFmpeg, restart the service and verify check=null');
      const restore = await setFfmpegVersions(ffmpegBaseline);
      ffmpegModified = ![200, 204].includes(restore.status);
      check(
        'host FFmpeg configuration is restored before restart',
        [200, 204].includes(restore.status),
        `${restore.status} ${String(restore.text).slice(0, 120)}`,
      );
      const restored = await api.request('GET', '/api/v1/ffmpeg');
      check(
        'restored FFmpeg assignments match the baseline',
        restored.status === 200
          && JSON.stringify(restored.json.custom_dirs) === JSON.stringify(ffmpegBaseline.custom_dirs)
          && JSON.stringify(restored.json.feature_assignments) === JSON.stringify(ffmpegBaseline.feature_assignments),
        JSON.stringify({ dirs: restored.json.custom_dirs, assignments: restored.json.feature_assignments }),
      );
      fs.rmSync(fakeDir, { recursive: true, force: true });
      fakeDir = null;
      let nonNullBeforeRestart = await envelope();
      if (!(nonNullBeforeRestart.check && nonNullBeforeRestart.check.finished === true)) {
        const startForRestart = await api.request('POST', VMAF_PATH, { body: {} });
        check(
          'a fresh host check can be started before the restart reset probe',
          startForRestart.status === 202,
          String(startForRestart.status),
        );
        nonNullBeforeRestart = await waitEnvelope(
          (body) => body.check && body.check.finished === true,
          { timeout: 120000, message: 'pre-restart host VMAF check did not finish' },
        );
      }
      check(
        'a non-null finished check snapshot exists before restart',
        nonNullBeforeRestart.check
          && nonNullBeforeRestart.check.finished === true,
        JSON.stringify(nonNullBeforeRestart.check),
      );
      const restartInfo = await restartE2eServer(ctx);
      check(
        'VMAF service restarts in place with a new child process',
        Boolean(restartInfo.newPid) && restartInfo.newPid !== restartInfo.oldPid,
        JSON.stringify(restartInfo),
      );
      const oldSessionGet = await api.request('GET', VMAF_PATH);
      check(
        'service restart invalidates the previous VMAF API session',
        oldSessionGet.status === 401,
        String(oldSessionGet.status),
      );
      await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'login'
          && current.auth
          && current.auth.authenticated === false
          && current.auth.session_checked === true,
        ),
        { timeout: 30000, message: 'browser did not return to login after VMAF service restart' },
      );
      const apiRelogin = await api.login(ctx.password);
      check(
        'API relogin after VMAF restart succeeds',
        apiRelogin.status === 200 && Boolean(apiRelogin.json && apiRelogin.json.csrf_token),
        String(apiRelogin.status),
      );
      const afterRestartEnvelope = await envelope();
      check(
        'GET VMAF envelope returns check=null after service restart',
        Object.prototype.hasOwnProperty.call(afterRestartEnvelope, 'check')
          && afterRestartEnvelope.check === null
          && Array.isArray(afterRestartEnvelope.vmaf_models),
        JSON.stringify(afterRestartEnvelope),
      );
      state = await loginViaUi(ui, ctx.password, { expectRoute: 'tools/quality' });
      state = await ui.waitForState(
        (current) => Boolean(
          current
          && current.view === 'app'
          && current.route === 'tools/quality'
          && current.tools
          && current.tools.capabilities
          && current.tools.capabilities.loaded === true
          && current.tools.vmaf_check
          && current.tools.vmaf_check.supported === true
          && current.tools.vmaf_check.check === null,
        ),
        { timeout: 30000, message: 'quality page did not expose check=null after restart' },
      );
      check(
        'UI vmaf_check state is reset to check=null after restart',
        state.tools.vmaf_check.check === null
          && Object.prototype.hasOwnProperty.call(state.tools.vmaf_check, 'scan_error'),
        JSON.stringify(state.tools.vmaf_check),
      );
      await ui.waitForControl('tools.quality.model_refresh');
      await ui.shot('e2e/vmaf/06-restart-null');

      check(
        'VMAF quality page has no banned Web-only labels at the end',
        findBannedInJson(await stateNow()).length === 0,
        JSON.stringify(findBannedInJson(await stateNow())),
      );
    } finally {
      try {
        if (ffmpegModified) {
          let current = await api.request('GET', '/api/v1/ffmpeg');
          if (current.status === 401) {
            await api.login(ctx.password);
            current = await api.request('GET', '/api/v1/ffmpeg');
          }
          if (current.status === 200 && current.json && ffmpegBaseline) {
            await api.request('PUT', '/api/v1/ffmpeg/versions', {
              body: ffmpegBaseline,
              headers: { 'If-Match': current.json.revision },
            });
          }
        }
      } catch (error) { /* best effort */ }
      try {
        if (fakeDir) fs.rmSync(fakeDir, { recursive: true, force: true });
      } catch (error) { /* best effort */ }
    }
  },
};
