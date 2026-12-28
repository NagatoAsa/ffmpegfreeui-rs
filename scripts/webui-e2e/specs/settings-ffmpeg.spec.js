'use strict';

const { waitForLoginPage, loginViaUi } = require('../helpers/flows');
const { waitFor } = require('../helpers/api');
const { findBanned, findBannedInJson } = require('../helpers/banned');
const { NAVIGATION_ABORT_PATTERNS } = require('../helpers/network');

const FEATURES = [
  'primary_encode',
  'media_info',
  'concat',
  'mux',
  'extract',
  'quality',
  'bitrate',
];
const HINT = '未配置或未检测到 FFmpeg：请在容器内挂载 FFmpeg 目录（如 /opt/ffmpeg）并在本页添加、扫描并分配';
const UI_KEY = 'ffmpegfreeui.web.ui.v1';
const LOCAL_FONT = 'E2E Local Font';

module.exports = {
  name: 'settings-ffmpeg',
  phase: 'e2e',
  order: 300,
  // The flow deliberately visits the unauthenticated login page (401), clears
  // FFmpeg so capability probes return 503, and exercises settings 422/409.
  allowedConsoleErrors: [/status of (401|409|422|503)\b/],
  // Interface preference persistence needs one real page reload.
  allowedRequestFailures: [...NAVIGATION_ABORT_PATTERNS],
  async run(ctx) {
    const { ui, api, page, check, step, baseUrl, config } = ctx;
    const HINT_PATH = `${ctx.ffmpegDir}/ffmpeg`;
    const HINT_PROBE_PATH = `${ctx.ffmpegDir}/ffprobe`;

    step('fixture setup: API login and clear FFmpeg configuration');
    const records = [];
    page.on('response', async (response) => {
      try {
        const url = new URL(response.url());
        if (!['/api/v1/settings', '/api/v1/queue/recovery', '/api/v1/ffmpeg/versions'].includes(url.pathname)) {
          return;
        }
        const request = response.request();
        if (!['PATCH', 'PUT'].includes(request.method())) return;
        let body = null;
        try {
          const raw = request.postData();
          if (raw) body = JSON.parse(raw);
        } catch (error) {
          body = null;
        }
        let json = null;
        try {
          json = await response.json();
        } catch (error) {
          json = null;
        }
        records.push({
          method: request.method(),
          path: url.pathname,
          status: response.status(),
          ifMatch: request.headers()['if-match'] || null,
          body,
          revision: json && typeof json.revision === 'string' ? json.revision : null,
          json,
        });
      } catch (error) {
        // Ignore unparsable URLs or bodies.
      }
    });
    const settingsPatches = () => records.filter(
      (entry) => entry.path === '/api/v1/settings' && entry.method === 'PATCH',
    );
    const ffmpegPuts = () => records.filter(
      (entry) => entry.path === '/api/v1/ffmpeg/versions' && entry.method === 'PUT',
    );
    const recoveryPuts = () => records.filter(
      (entry) => entry.path === '/api/v1/queue/recovery' && entry.method === 'PUT',
    );

    const apiLogin = await api.login(ctx.password);
    check(
      'API login succeeds for settings/FFmpeg setup',
      apiLogin.status === 200 && Boolean(apiLogin.json && apiLogin.json.csrf_token),
      `${apiLogin.status} csrf_present=${Boolean(apiLogin.json && apiLogin.json.csrf_token)}`,
    );
    const beforeClear = await api.request('GET', '/api/v1/ffmpeg');
    check(
      'GET /api/v1/ffmpeg responds before clearing',
      beforeClear.status === 200 && Boolean(beforeClear.json),
      String(beforeClear.status),
    );
    const hadCustomDirs = (beforeClear.json.custom_dirs || []).length > 0;
    const hadAssignments = Object.keys(beforeClear.json.feature_assignments || {}).length > 0;
    if (hadCustomDirs || hadAssignments) {
      const cleared = await api.request('PUT', '/api/v1/ffmpeg/versions', {
        body: { custom_dirs: [], feature_assignments: {} },
        headers: { 'If-Match': beforeClear.json.revision },
      });
      check(
        'clearing the FFmpeg fixture through the API succeeds',
        cleared.status === 200 || cleared.status === 204,
        `${cleared.status} ${String(cleared.text).slice(0, 120)}`,
      );
    }
    const emptyFfmpeg = await api.request('GET', '/api/v1/ffmpeg');
    check(
      'FFmpeg starts unconfigured for the no-mount coverage',
      emptyFfmpeg.status === 200
        && (emptyFfmpeg.json.custom_dirs || []).length === 0
        && Object.keys(emptyFfmpeg.json.feature_assignments || {}).length === 0,
      JSON.stringify({
        status: emptyFfmpeg.status,
        dirs: emptyFfmpeg.json && emptyFfmpeg.json.custom_dirs,
        assignments: emptyFfmpeg.json && emptyFfmpeg.json.feature_assignments,
      }),
    );
    const ffmpegBaseRevision = emptyFfmpeg.json.revision;

    step('login: no-mount FFmpeg hint on the settings page');
    await page.goto(`${baseUrl}/?page=settings/interface`, {
      waitUntil: 'load',
      timeout: config.navigationTimeoutMs,
    });
    await waitForLoginPage(ui);
    await loginViaUi(ui, ctx.password, { expectRoute: 'settings/interface' });
    let state = await ui.state();
    check(
      'settings and FFmpeg ports are installed',
      Boolean(state.ports && state.ports.settings === true && state.ports.ffmpeg === true),
      JSON.stringify(state.ports),
    );
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && typeof current.settings_revision === 'string'
        && current.settings_revision.length === 64,
      ),
      { message: 'settings baseline did not load' },
    );
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.ffmpeg
        && current.ffmpeg.available === false
        && current.ffmpeg.unavailable_message === HINT
        && current.ffmpeg.custom_dirs.length === 0
        && current.ffmpeg.resolved.every((row) => row.available === false),
      ),
      { message: 'no-mount FFmpeg state was not shown' },
    );
    check(
      'no-mount FFmpeg hint is exact while all resolved paths are empty',
      state.ffmpeg.unavailable_message === HINT
        && state.ffmpeg.resolved.every((row) => !row.available)
        && state.ffmpeg.resolved.every((row) => row.ffmpeg === '' && row.ffprobe === ''),
      JSON.stringify({ message: state.ffmpeg.unavailable_message, resolved: state.ffmpeg.resolved }),
    );
    await ui.clickControl('settings.tab.ffmpeg-versions');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.route === 'settings/ffmpeg-versions'
        && current.ffmpeg
        && current.ffmpeg.available === false
        && current.ffmpeg.unavailable_message === HINT,
      ),
      { message: 'FFmpeg page did not show the no-mount hint' },
    );
    await ui.waitForControl('ffmpeg.add_dir');
    await ui.waitForControl('ffmpeg.scan');
    await ui.shot('e2e/settings-ffmpeg/01-ffmpeg-no-mount');

    step('FFmpeg page: container path validation, scan, seven Web assignments and capabilities');
    const putsBeforeInvalid = ffmpegPuts().length;
    await ui.typeIntoControl('ffmpeg.add_dir', 'opt/ffmpeg');
    await ui.clickControl('ffmpeg.scan');
    await waitFor(
      async () => {
        const notices = await ui.observedNotices();
        return notices.some((entry) => String(entry.text).includes('请输入容器内的绝对路径'));
      },
      { timeout: 5000, message: 'relative FFmpeg path was not rejected' },
    );
    state = await ui.state();
    check(
      'relative FFmpeg path is rejected without adding a directory or sending a save',
      state.ffmpeg.custom_dirs.length === 0
        && state.ffmpeg.unavailable_message === HINT
        && ffmpegPuts().length === putsBeforeInvalid,
      JSON.stringify({ dirs: state.ffmpeg.custom_dirs, puts: ffmpegPuts().length }),
    );
    check(
      'path validation does not open a local file picker',
      state.file_picker === null,
      JSON.stringify(state.file_picker),
    );

    await ui.typeIntoControl('ffmpeg.add_dir', ctx.ffmpegDir);
    await ui.clickControl('ffmpeg.scan');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.ffmpeg
        && current.ffmpeg.custom_dirs.includes(ctx.ffmpegDir)
        && current.ffmpeg.scan
        && current.ffmpeg.scan.scanning === false
        && current.ffmpeg.scan.entries.some((entry) => entry.folder === ctx.ffmpegDir),
      ),
      { message: 'FFmpeg fixture scan did not finish' },
    );
    const fixtureEntry = state.ffmpeg.scan.entries.find((entry) => entry.folder === ctx.ffmpegDir);
    check(
      'scan lists the fixture directory with ffmpeg and ffprobe',
      Boolean(fixtureEntry)
        && fixtureEntry.available === true
        && fixtureEntry.components.includes('ffmpeg')
        && fixtureEntry.components.includes('ffprobe'),
      JSON.stringify(fixtureEntry),
    );
    check(
      'newly added fixture directory is selected',
      state.ffmpeg.selected === ctx.ffmpegDir,
      String(state.ffmpeg.selected),
    );
    await ui.waitForControl('ffmpeg.assign.primary_encode', { timeout: 10000 });
    const assignmentControls = (await ui.controls())
      .map((control) => control.name)
      .filter((name) => name.startsWith('ffmpeg.assign.'));
    check(
      'FFmpeg page exposes exactly the seven Web feature assignments',
      assignmentControls.length === FEATURES.length
        && FEATURES.every((feature) => assignmentControls.includes(`ffmpeg.assign.${feature}`)),
      JSON.stringify(assignmentControls),
    );
    await waitFor(
      async () => {
        const res = await api.request('GET', '/api/v1/ffmpeg');
        return res.status === 200 && res.json.custom_dirs.includes(ctx.ffmpegDir);
      },
      { timeout: 15000, message: 'server did not persist the added FFmpeg directory' },
    );
    await waitFor(
      () => ffmpegPuts().length >= 1,
      { timeout: 10000, message: 'no FFmpeg save PUT was recorded for the added directory' },
    );
    const firstFfmpegPut = ffmpegPuts()[0];
    check(
      'first FFmpeg PUT succeeds with only custom_dirs and feature_assignments',
      firstFfmpegPut.status === 200
        && firstFfmpegPut.body
        && Object.keys(firstFfmpegPut.body).sort().join(',') === 'custom_dirs,feature_assignments'
        && firstFfmpegPut.body.custom_dirs.includes(ctx.ffmpegDir)
        && Object.keys(firstFfmpegPut.body.feature_assignments).length === 0,
      JSON.stringify({ status: firstFfmpegPut.status, body: firstFfmpegPut.body }),
    );
    check(
      'first FFmpeg PUT uses the loaded If-Match revision',
      firstFfmpegPut.ifMatch === ffmpegBaseRevision,
      `${firstFfmpegPut.ifMatch} vs ${ffmpegBaseRevision}`,
    );
    await ui.shot('e2e/settings-ffmpeg/02-ffmpeg-scanned');

    for (const feature of FEATURES) {
      await ui.waitForControl(`ffmpeg.assign.${feature}`);
      const putsBefore = ffmpegPuts().length;
      await ui.clickControlInView(`ffmpeg.assign.${feature}`);
      await waitFor(
        async () => {
          const res = await api.request('GET', '/api/v1/ffmpeg');
          return res.status === 200 && res.json.feature_assignments[feature] === ctx.ffmpegDir;
        },
        { timeout: 20000, message: `assignment of ${feature} was not persisted` },
      );
      await ui.waitForState(
        (current) => {
          const row = current
            && current.ffmpeg
            && current.ffmpeg.resolved
            ? current.ffmpeg.resolved.find((entry) => entry.feature === feature)
            : null;
          return Boolean(
            row
            && row.available === true
            && row.ffmpeg === HINT_PATH
            && row.ffprobe === HINT_PROBE_PATH,
          );
        },
        { message: `resolved paths did not update for ${feature}` },
      );
      await waitFor(
        () => ffmpegPuts().length > putsBefore,
        { timeout: 10000, message: `no FFmpeg PUT was recorded for ${feature}` },
      );
    }
    await waitFor(
      () => ffmpegPuts().every((entry) => entry.revision),
      { timeout: 10000, message: 'FFmpeg PUT responses are missing revisions' },
    );
    const allFfmpegPuts = ffmpegPuts();
    check(
      'all FFmpeg PUTs succeed with only custom_dirs and feature_assignments',
      allFfmpegPuts.every(
        (entry) => entry.status === 200
          && entry.body
          && Object.keys(entry.body).sort().join(',') === 'custom_dirs,feature_assignments',
      ),
      JSON.stringify(allFfmpegPuts.map((entry) => ({
        status: entry.status,
        keys: entry.body && Object.keys(entry.body),
      }))),
    );
    check(
      'every FFmpeg save uses only valid feature ids',
      allFfmpegPuts.every(
        (entry) => Object.keys((entry.body && entry.body.feature_assignments) || {})
          .every((key) => FEATURES.includes(key)),
      ),
      'invalid feature key in an FFmpeg save',
    );
    let chainOk = true;
    let chainDetail = '';
    for (let index = 1; index < allFfmpegPuts.length; index += 1) {
      if (allFfmpegPuts[index].ifMatch !== allFfmpegPuts[index - 1].revision) {
        chainOk = false;
        chainDetail = `index ${index}: ${allFfmpegPuts[index].ifMatch} != ${allFfmpegPuts[index - 1].revision}`;
        break;
      }
    }
    check(
      'FFmpeg If-Match chain follows each saved revision',
      chainOk && allFfmpegPuts.length >= 8,
      chainDetail || `puts=${allFfmpegPuts.length}`,
    );
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.ffmpeg
        && current.ffmpeg.available === true
        && current.ffmpeg.unavailable_message === null
        && current.ffmpeg.capabilities
        && current.ffmpeg.capabilities.loaded === true
        && current.ffmpeg.capabilities.error === null
        && current.ffmpeg.capabilities.probing === false
        && current.ffmpeg.capabilities.disabled_reason === null
        && FEATURES.every((feature) => {
          const row = current.ffmpeg.resolved.find((entry) => entry.feature === feature);
          return Boolean(
            row
            && row.available === true
            && row.ffmpeg === HINT_PATH
            && row.ffprobe === HINT_PROBE_PATH,
          );
        }),
      ),
      { timeout: 30000, message: 'FFmpeg did not become available with resolved paths and loaded capabilities' },
    );
    check(
      'UI: all seven Web features resolve to the fixture and capabilities are loaded',
      state.ffmpeg.available === true
        && state.ffmpeg.unavailable_message === null
        && state.ffmpeg.capabilities
        && state.ffmpeg.capabilities.loaded === true
        && state.ffmpeg.capabilities.error === null
        && state.ffmpeg.capabilities.probing === false
        && state.ffmpeg.capabilities.disabled_reason === null
        && FEATURES.every((feature) => {
          const row = state.ffmpeg.resolved.find((entry) => entry.feature === feature);
          return Boolean(
            row
            && row.available === true
            && row.ffmpeg === HINT_PATH
            && row.ffprobe === HINT_PROBE_PATH,
          );
        }),
      JSON.stringify({
        available: state.ffmpeg.available,
        capabilities: state.ffmpeg.capabilities,
        resolved: state.ffmpeg.resolved,
      }),
    );
    check(
      'no-mount hint is cleared once FFmpeg is configured',
      state.ffmpeg.unavailable_message === null && state.ffmpeg.available === true,
      JSON.stringify({ message: state.ffmpeg.unavailable_message, available: state.ffmpeg.available }),
    );
    const serverFfmpeg = await api.request('GET', '/api/v1/ffmpeg');
    check(
      'server: all seven Web feature assignments persist',
      FEATURES.every(
        (feature) => serverFfmpeg.json.feature_assignments[feature] === ctx.ffmpegDir,
      ),
      JSON.stringify(serverFfmpeg.json.feature_assignments),
    );
    check(
      'server: all seven Web resolved paths point to the fixture ffmpeg/ffprobe',
      serverFfmpeg.json.resolved.every(
        (row) => row.ffmpeg === HINT_PATH && row.ffprobe === HINT_PROBE_PATH,
      ),
      JSON.stringify(serverFfmpeg.json.resolved),
    );
    const capabilitiesRes = await api.request(
      'GET',
      '/api/v1/ffmpeg/capabilities?feature=primary_encode',
    );
    check(
      'server: capabilities endpoint returns 200 with encoders',
      capabilitiesRes.status === 200
        && capabilitiesRes.json
        && Array.isArray(capabilitiesRes.json.encoders)
        && capabilitiesRes.json.encoders.length > 0,
      JSON.stringify({
        status: capabilitiesRes.status,
        ffmpeg: capabilitiesRes.json && capabilitiesRes.json.ffmpeg,
        encoders: capabilitiesRes.json && capabilitiesRes.json.encoders && capabilitiesRes.json.encoders.slice(0, 3),
      }),
    );
    const putsBeforeSaveClick = ffmpegPuts().length;
    await ui.clickControlInView('ffmpeg.save');
    await ui.waitForFrames(2);
    check(
      'ffmpeg.save is a safe no-op after the auto-saved assignments',
      ffmpegPuts().length === putsBeforeSaveClick && (await ui.state()).ffmpeg.available === true,
      JSON.stringify({ before: putsBeforeSaveClick, after: ffmpegPuts().length }),
    );
    await ui.shot('e2e/settings-ffmpeg/03-ffmpeg-assigned');

    step('settings save, 422 field error and 409 conflict');
    let serverSettings = await api.request('GET', '/api/v1/settings');
    check(
      'GET /api/v1/settings baseline is available after FFmpeg setup',
      serverSettings.status === 200 && Boolean(serverSettings.json && serverSettings.json.settings),
      String(serverSettings.status),
    );
    state = await ui.waitForState(
      (current) => Boolean(current && current.settings_revision === serverSettings.json.revision),
      { message: 'UI settings revision did not follow the FFmpeg saves' },
    );
    const settingsBaseline = serverSettings.json.settings;
    await ui.clickControl('settings.tab.schedule');
    state = await ui.waitForState(
      (current) => Boolean(current && current.route === 'settings/schedule'),
      { message: 'schedule page did not open' },
    );
    await ui.waitForControl('schedule.processor_affinity');
    await ui.waitForControl('settings.save');
    state = await ui.waitForState(
      (current) => Boolean(current && current.settings_revision === serverSettings.json.revision),
      { message: 'schedule page settings baseline is not current' },
    );
    const revisionBeforeSave = serverSettings.json.revision;
    const patchesBeforeSave = settingsPatches().length;
    await ui.typeIntoControl('schedule.processor_affinity', '0,2');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.settings
        && current.settings.queue
        && current.settings.queue.processor_affinity === '0,2',
      ),
      { message: 'schedule affinity edit did not update state' },
    );
    await ui.waitForFrames(2);
    await ui.clickControl('settings.save');
    const savedPatch = await waitFor(
      () => {
        const entries = settingsPatches().slice(patchesBeforeSave);
        return entries.find(
          (entry) => entry.status === 200
            && entry.body
            && entry.body.queue
            && entry.body.queue.processor_affinity === '0,2',
        ) || null;
      },
      { timeout: 15000, message: 'settings save PATCH 200 was not observed' },
    );
    check(
      'settings save sends PATCH with the loaded If-Match revision',
      savedPatch.ifMatch === revisionBeforeSave,
      `${savedPatch.ifMatch} vs ${revisionBeforeSave}`,
    );
    check(
      'settings save body is a whitelisted queue-only diff',
      JSON.stringify(Object.keys(savedPatch.body)) === JSON.stringify(['queue'])
        && Object.keys(savedPatch.body.queue).join(',') === 'processor_affinity'
        && !/"(ui|self_recovery_enabled|failed_output_delete|task_name_obfuscation)"/.test(
          JSON.stringify(savedPatch.body),
        ),
      JSON.stringify(savedPatch.body),
    );
    const savedRevision = await waitFor(
      async () => {
        const current = await ui.state();
        const res = await api.request('GET', '/api/v1/settings');
        return res.status === 200
          && res.json.revision === current.settings_revision
          && res.json.revision !== revisionBeforeSave
          && res.json.settings.queue.processor_affinity === '0,2'
          ? res.json
          : null;
      },
      { timeout: 12000, message: 'server settings revision did not match the UI after save' },
    );
    check(
      'server persists the processor affinity and advances the revision',
      savedRevision.settings.queue.processor_affinity === '0,2'
        && savedRevision.revision !== revisionBeforeSave,
      JSON.stringify({ revision: savedRevision.revision, affinity: savedRevision.settings.queue.processor_affinity }),
    );
    await ui.shot('e2e/settings-ffmpeg/04-settings-saved');

    const patchesBefore422 = settingsPatches().length;
    await ui.typeIntoControl('schedule.processor_affinity', 'bad');
    state = await ui.waitForState(
      (current) => Boolean(
        current && current.settings && current.settings.queue && current.settings.queue.processor_affinity === 'bad',
      ),
      { message: 'invalid affinity was not entered' },
    );
    await ui.waitForFrames(2);
    await ui.clickControl('settings.save');
    const fieldErrorPatch = await waitFor(
      () => {
        const entries = settingsPatches().slice(patchesBefore422);
        return entries.find((entry) => entry.status === 422) || null;
      },
      { timeout: 15000, message: '422 PATCH was not observed' },
    );
    const fieldErrorNotice = await waitFor(
      async () => {
        const notices = await ui.observedNotices();
        return notices.find(
          (entry) => typeof entry.text === 'string' && entry.text.includes('设置保存失败'),
        ) || null;
      },
      { timeout: 5000, message: '422 notice was not shown' },
    );
    check(
      '422 field error notice names queue.processor_affinity and the reason',
      fieldErrorNotice.text.includes('queue.processor_affinity')
        && fieldErrorNotice.text.includes('CPU 序号'),
      fieldErrorNotice.text,
    );
    check(
      '422 PATCH uses the current If-Match revision with the invalid value',
      fieldErrorPatch.ifMatch === savedRevision.revision
        && fieldErrorPatch.body
        && fieldErrorPatch.body.queue
        && fieldErrorPatch.body.queue.processor_affinity === 'bad',
      JSON.stringify({ ifMatch: fieldErrorPatch.ifMatch, body: fieldErrorPatch.body }),
    );
    const after422 = await api.request('GET', '/api/v1/settings');
    state = await ui.state();
    check(
      '422 keeps the server baseline and the UI revision unchanged',
      after422.json.revision === savedRevision.revision
        && after422.json.settings.queue.processor_affinity === '0,2'
        && state.settings_revision === savedRevision.revision
        && state.settings.queue.processor_affinity === 'bad',
      JSON.stringify({
        serverRevision: after422.json.revision,
        serverAffinity: after422.json.settings.queue.processor_affinity,
        uiRevision: state.settings_revision,
        uiAffinity: state.settings.queue.processor_affinity,
      }),
    );
    await ui.shot('e2e/settings-ffmpeg/05-settings-422');
    const patchesBeforeFix = settingsPatches().length;
    await ui.typeIntoControl('schedule.processor_affinity', '0,2,4');
    state = await ui.waitForState(
      (current) => Boolean(
        current && current.settings && current.settings.queue && current.settings.queue.processor_affinity === '0,2,4',
      ),
      { message: 'affinity fix did not update state' },
    );
    await ui.waitForFrames(2);
    await ui.clickControl('settings.save');
    const fixedPatch = await waitFor(
      () => {
        const entries = settingsPatches().slice(patchesBeforeFix);
        return entries.find(
          (entry) => entry.status === 200
            && entry.body
            && entry.body.queue
            && entry.body.queue.processor_affinity === '0,2,4',
        ) || null;
      },
      { timeout: 15000, message: 'fixed affinity PATCH was not observed' },
    );
    check(
      'fixing the invalid field saves with the same baseline revision',
      fixedPatch.ifMatch === savedRevision.revision,
      `${fixedPatch.ifMatch} vs ${savedRevision.revision}`,
    );
    const fixedState = await waitFor(
      async () => {
        const current = await ui.state();
        const res = await api.request('GET', '/api/v1/settings');
        return res.status === 200
          && res.json.revision === current.settings_revision
          && res.json.settings.queue.processor_affinity === '0,2,4'
          ? { state: current, server: res.json }
          : null;
      },
      { timeout: 12000, message: 'fixed settings did not persist' },
    );
    check(
      'UI revision matches the server after the fixed save',
      fixedState.state.settings_revision === fixedState.server.revision,
      JSON.stringify({ ui: fixedState.state.settings_revision, server: fixedState.server.revision }),
    );

    const beforeConflict = await api.request('GET', '/api/v1/settings');
    state = await ui.waitForState(
      (current) => Boolean(current && current.settings_revision === beforeConflict.json.revision),
      { message: 'UI baseline is not current before the conflict test' },
    );
    const conflictFrom = beforeConflict.json.settings.queue.concurrency;
    const nextConcurrency = conflictFrom === 7 ? 6 : 7;
    const concurrentPatch = await api.request('PATCH', '/api/v1/settings', {
      body: { queue: { concurrency: nextConcurrency } },
      headers: { 'If-Match': beforeConflict.json.revision },
    });
    check(
      'concurrent API PATCH moves the server revision',
      concurrentPatch.status === 200
        && concurrentPatch.json
        && concurrentPatch.json.revision !== beforeConflict.json.revision
        && concurrentPatch.json.settings.queue.concurrency === nextConcurrency,
      JSON.stringify({
        status: concurrentPatch.status,
        revision: concurrentPatch.json && concurrentPatch.json.revision,
        concurrency: concurrentPatch.json && concurrentPatch.json.settings.queue.concurrency,
      }),
    );
    const staleState = await ui.state();
    check(
      'UI still holds the stale revision and concurrency',
      staleState.settings_revision === beforeConflict.json.revision
        && staleState.settings.queue.concurrency === conflictFrom,
      JSON.stringify({
        revision: staleState.settings_revision,
        concurrency: staleState.settings.queue.concurrency,
      }),
    );
    const patchesBeforeConflict = settingsPatches().length;
    await ui.typeIntoControl('schedule.processor_affinity', '0,2,4,6');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.settings
        && current.settings.queue
        && current.settings.queue.processor_affinity === '0,2,4,6',
      ),
      { message: 'conflict edit did not update state' },
    );
    await ui.waitForFrames(2);
    await ui.clickControl('settings.save');
    const conflictPatch = await waitFor(
      () => {
        const entries = settingsPatches().slice(patchesBeforeConflict);
        return entries.find((entry) => entry.status === 409) || null;
      },
      { timeout: 15000, message: '409 conflict PATCH was not observed' },
    );
    const conflictNotice = await waitFor(
      async () => {
        const notices = await ui.observedNotices();
        return notices.find(
          (entry) => typeof entry.text === 'string' && entry.text.includes('设置已被其他会话修改'),
        ) || null;
      },
      { timeout: 5000, message: '409 conflict notice was not shown' },
    );
    check(
      '409 conflict PATCH uses the stale If-Match and reports the conflict',
      conflictPatch.ifMatch === beforeConflict.json.revision
        && conflictPatch.body
        && conflictPatch.body.queue
        && conflictPatch.body.queue.processor_affinity === '0,2,4,6'
        && conflictNotice.text.includes('当前版本'),
      JSON.stringify({
        ifMatch: conflictPatch.ifMatch,
        body: conflictPatch.body,
        notice: conflictNotice.text,
      }),
    );
    const reloaded = await waitFor(
      async () => {
        const current = await ui.state();
        const res = await api.request('GET', '/api/v1/settings');
        return res.status === 200
          && current.settings_revision === concurrentPatch.json.revision
          && current.settings.queue.concurrency === nextConcurrency
          && current.settings.queue.processor_affinity === '0,2,4'
          ? { state: current, server: res.json }
          : null;
      },
      { timeout: 12000, message: '409 did not reload the server baseline into the UI' },
    );
    check(
      '409 reloads the server baseline without auto-overwriting it',
      reloaded.server.revision === concurrentPatch.json.revision
        && reloaded.server.settings.queue.concurrency === nextConcurrency
        && reloaded.server.settings.queue.processor_affinity === '0,2,4'
        && reloaded.state.settings.queue.processor_affinity === '0,2,4',
      JSON.stringify({ server: reloaded.server.settings.queue, ui: reloaded.state.settings.queue }),
    );
    await ui.shot('e2e/settings-ffmpeg/06-settings-409');

    step('queue self-recovery toggle, Web-hidden rows and local UI preference persistence');
    const recoveryBefore = await waitFor(
      async () => {
        const current = await ui.state();
        const res = await api.request('GET', '/api/v1/queue/recovery');
        return res.status === 200
          && current.settings_revision === res.json.revision
          && current.settings.queue.self_recovery_enabled === res.json.enabled
          ? { state: current, server: res.json }
          : null;
      },
      { timeout: 10000, message: 'recovery baseline is not current' },
    );
    await ui.clickControl('settings.tab.queue-recovery');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.route === 'settings/queue-recovery'
        && current.settings_revision === recoveryBefore.server.revision,
      ),
      { message: 'queue-recovery page did not open' },
    );
    await ui.waitForControl('recovery.toggle');
    const recoveryPutsBeforeDisable = recoveryPuts().length;
    await ui.chooseOption('recovery.toggle', 'recovery.toggle.option.1');
    const disablePut = await waitFor(
      () => {
        const entries = recoveryPuts().slice(recoveryPutsBeforeDisable);
        return entries.find(
          (entry) => entry.status === 200 && entry.body && entry.body.enabled === false,
        ) || null;
      },
      { timeout: 10000, message: 'self-recovery disable PUT was not observed' },
    );
    check(
      'self-recovery disable sends PUT with the loaded If-Match and enabled=false',
      disablePut.ifMatch === recoveryBefore.server.revision
        && disablePut.body
        && disablePut.body.enabled === false,
      JSON.stringify({ ifMatch: disablePut.ifMatch, body: disablePut.body }),
    );
    const disabledState = await waitFor(
      async () => {
        const current = await ui.state();
        const res = await api.request('GET', '/api/v1/queue/recovery');
        return res.status === 200
          && res.json.enabled === false
          && res.json.revision === current.settings_revision
          && current.settings.queue.self_recovery_enabled === false
          ? { state: current, server: res.json }
          : null;
      },
      { timeout: 10000, message: 'self-recovery disable was not applied' },
    );
    check(
      'self-recovery toggle persists and updates the UI',
      disabledState.server.enabled === false
        && disabledState.state.settings.queue.self_recovery_enabled === false,
      JSON.stringify(disabledState.server),
    );
    await ui.shot('e2e/settings-ffmpeg/07-recovery-disabled');
    const recoveryPutsBeforeEnable = recoveryPuts().length;
    await ui.chooseOption('recovery.toggle', 'recovery.toggle.option.0');
    const enablePut = await waitFor(
      () => {
        const entries = recoveryPuts().slice(recoveryPutsBeforeEnable);
        return entries.find(
          (entry) => entry.status === 200 && entry.body && entry.body.enabled === true,
        ) || null;
      },
      { timeout: 10000, message: 'self-recovery enable PUT was not observed' },
    );
    check(
      'self-recovery enable follows the new If-Match revision',
      enablePut.ifMatch === disabledState.server.revision
        && enablePut.body
        && enablePut.body.enabled === true,
      JSON.stringify({ ifMatch: enablePut.ifMatch, body: enablePut.body }),
    );
    const enabledState = await waitFor(
      async () => {
        const current = await ui.state();
        const res = await api.request('GET', '/api/v1/queue/recovery');
        return res.status === 200
          && res.json.enabled === true
          && res.json.revision === current.settings_revision
          && current.settings.queue.self_recovery_enabled === true
          ? { state: current, server: res.json }
          : null;
      },
      { timeout: 10000, message: 'self-recovery enable was not applied' },
    );
    check('self-recovery is restored to enabled', enabledState.server.enabled === true, JSON.stringify(enabledState.server));

    const interfaceRevision = enabledState.server.revision;
    await ui.clickControl('settings.tab.interface');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.route === 'settings/interface'
        && current.settings_revision === interfaceRevision,
      ),
      { message: 'interface page did not open' },
    );
    for (const anchor of ['settings.ui.theme', 'settings.ui.font', 'settings.ui.scale', 'settings.ui.animations']) {
      await ui.waitForControl(anchor);
    }
    let controlNames = (await ui.controls()).map((control) => control.name);
    check(
      'interface page exposes UI preference anchors only (no window/titlebar/backend controls)',
      ['settings.ui.theme', 'settings.ui.font', 'settings.ui.scale', 'settings.ui.animations'].every(
        (name) => controlNames.includes(name),
      )
        && !controlNames.some((name) => /window|titlebar|linux_backend|close_behavior/i.test(name)),
      JSON.stringify({
        unexpectedWindowControls: controlNames.filter(
          (name) => /window|titlebar|linux_backend|close_behavior/i.test(name),
        ),
      }),
    );

    step('no focus ring is painted for mouse/text editing/Tab; keyboard focus still works');
    state = await ui.state();
    if (!(state && state.settings && state.settings.ui && state.settings.ui.theme === 'dark')) {
      await ui.chooseOption('settings.ui.theme', 'settings.ui.theme.option.0');
      state = await ui.waitForState(
        (current) => Boolean(current && current.settings && current.settings.ui && current.settings.ui.theme === 'dark'),
        { message: 'theme did not return to dark for focus-ring checks' },
      );
    }
    const fontBeforeClick = await ui.controlSnapshot('settings.ui.font');
    await ui.clickControl('settings.ui.font');
    await ui.waitForFrames(8);
    let focusRing = await ui.blueRingPixels('settings.ui.font', { baseline: fontBeforeClick });
    check(
      'mouse click on a text input paints no focus ring (blue or neutral)',
      focusRing.outsideBlue === 0 && focusRing.changedOutside === 0,
      JSON.stringify(focusRing),
    );
    const fontBeforeTyping = await ui.controlSnapshot('settings.ui.font');
    await ui.typeIntoControl('settings.ui.font', LOCAL_FONT);
    state = await ui.waitForState(
      (current) => Boolean(current && current.settings && current.settings.ui && current.settings.ui.font === LOCAL_FONT),
      { message: 'font preference did not update before focus-ring assertion' },
    );
    focusRing = await ui.blueRingPixels('settings.ui.font', { baseline: fontBeforeTyping });
    check(
      'typing text with spaces in a focused input paints no focus ring (blue or neutral)',
      focusRing.outsideBlue === 0 && focusRing.changedOutside === 0,
      JSON.stringify(focusRing),
    );
    const themeBeforeTab = await ui.controlSnapshot('settings.ui.theme');
    await page.keyboard.press('Tab');
    await ui.waitForFrames(8);
    const tabFocusRing = await ui.blueRingPixels('settings.ui.theme', { baseline: themeBeforeTab });
    check(
      'keyboard Tab paints no focus ring (blue or neutral) on the next control',
      tabFocusRing.outsideBlue === 0
        && tabFocusRing.changedOutside === 0
        && tabFocusRing.neutralChangedOutside === 0,
      JSON.stringify(tabFocusRing),
    );
    let themeOpenedByKeyboard = false;
    await page.keyboard.press('Enter');
    try {
      await ui.waitForControl('settings.ui.theme.option.1', { timeout: 3000 });
      themeOpenedByKeyboard = true;
    } catch (error) {
      themeOpenedByKeyboard = false;
    }
    check(
      'keyboard Tab still moves focus to the next control (Enter opens the theme dropdown)',
      themeOpenedByKeyboard,
      JSON.stringify({ controls: (await ui.controls()).map((control) => control.name) }),
    );
    if (themeOpenedByKeyboard) {
      await page.keyboard.press('Escape');
      await ui.waitForControlGone('settings.ui.theme.option.1', { timeout: 3000 }).catch(() => {});
    }

    const serverBeforeUiPrefs = await api.request('GET', '/api/v1/settings');
    const patchesBeforeUiPrefs = settingsPatches().length;
    await ui.chooseOption('settings.ui.theme', 'settings.ui.theme.option.1');
    state = await ui.waitForState(
      (current) => Boolean(current && current.settings && current.settings.ui && current.settings.ui.theme === 'light'),
      { message: 'theme did not switch to light' },
    );
    await ui.clickControl('settings.ui.animations');
    state = await ui.waitForState(
      (current) => Boolean(current && current.settings.ui.animations === false),
      { message: 'animations did not switch off' },
    );
    const lightFontBeforeTyping = await ui.controlSnapshot('settings.ui.font');
    await ui.typeIntoControl('settings.ui.font', LOCAL_FONT);
    state = await ui.waitForState(
      (current) => Boolean(current && current.settings.ui.font === LOCAL_FONT),
      { message: 'font preference did not update' },
    );
    const readLocalUi = () => page.evaluate(
      (key) => {
        const raw = localStorage.getItem(key);
        let parsed = null;
        try {
          parsed = raw ? JSON.parse(raw) : null;
        } catch (error) {
          parsed = null;
        }
        return { raw, parsed, keys: Object.keys(localStorage) };
      },
      UI_KEY,
    );
    const localUi = await waitFor(
      async () => {
        const current = await readLocalUi();
        return current.parsed
          && current.parsed.theme === 'light'
          && current.parsed.animations === false
          && current.parsed.font === LOCAL_FONT
          ? current
          : null;
      },
      { timeout: 5000, message: 'localStorage UI prefs were not written' },
    );
    check(
      'browser-local UI prefs store theme/scale/font/animations only',
      localUi.keys.every((key) => key === UI_KEY)
        && ['animations', 'font', 'scale', 'theme'].every(
          (key) => Object.prototype.hasOwnProperty.call(localUi.parsed, key),
        )
        && Object.keys(localUi.parsed).length === 4,
      JSON.stringify({ keys: localUi.keys, parsed: localUi.parsed }),
    );
    check(
      'local UI prefs contain no password, token or server settings',
      ['processor_affinity', 'failed_output_delete', 'concurrency', 'self_recovery', 'password', 'csrf', 'token', '/data', 'Settings.json']
        .every((needle) => !String(localUi.raw).includes(needle)),
      JSON.stringify(localUi.raw),
    );
    check(
      'changing UI prefs does not immediately send a settings PATCH',
      settingsPatches().length === patchesBeforeUiPrefs,
      JSON.stringify({ added: settingsPatches().length - patchesBeforeUiPrefs }),
    );
    focusRing = await ui.blueRingPixels('settings.ui.font', { baseline: lightFontBeforeTyping });
    check(
      'light theme text editing paints no focus ring or focus border around the input',
      focusRing.outsideBlue === 0 && focusRing.changedOutside === 0,
      JSON.stringify(focusRing),
    );
    await ui.shot('e2e/settings-ffmpeg/08-interface-light');

    await ui.clickControl('settings.tab.behavior');
    state = await ui.waitForState(
      (current) => Boolean(current && current.route === 'settings/behavior'),
      { message: 'behavior page did not open' },
    );
    await ui.waitForControl('behavior.auto_start');
    controlNames = (await ui.controls()).map((control) => control.name);
    const visibleBehavior = [
      'behavior.auto_start',
      'behavior.task_name_obfuscation',
      'behavior.failed_output_delete',
      'behavior.show_latest_log',
      'behavior.log_keep',
      'behavior.progress_log_keep',
      'behavior.log_performance',
    ];
    const hiddenBehavior = [
      'behavior.system_state_while_running',
      'behavior.play_finished_sound',
      'behavior.reset_panel_on_return',
      'behavior.open_standalone_panel_in_preset_manager',
    ];
    check(
      'behavior page exposes Web-effective rows',
      visibleBehavior.every((name) => controlNames.includes(name)),
      JSON.stringify(visibleBehavior.filter((name) => !controlNames.includes(name))),
    );
    check(
      'desktop-only behavior rows are silently hidden on Web',
      hiddenBehavior.every((name) => !controlNames.includes(name)),
      JSON.stringify(hiddenBehavior.filter((name) => controlNames.includes(name))),
    );
    check(
      'behavior page has no window/exit anchors',
      !controlNames.some((name) => /window|titlebar|close_behavior|exit|quit/i.test(name)),
      controlNames.filter((name) => /window|titlebar|close_behavior|exit|quit/i.test(name)).join(','),
    );
    await ui.shot('e2e/settings-ffmpeg/09-behavior-web-rows');

    await ui.clickControl('settings.tab.advanced');
    state = await ui.waitForState(
      (current) => Boolean(current && current.route === 'settings/advanced'),
      { message: 'advanced page did not open' },
    );
    await ui.waitForFrames(2);
    controlNames = (await ui.controls()).map((control) => control.name);
    check(
      'advanced page exposes no desktop-only edit, cache or data-dir anchors',
      !controlNames.some(
        (name) => name.startsWith('advanced.')
          || /encoder/i.test(name)
          || /clear_cache|data_dir|cache/i.test(name),
      ),
      JSON.stringify(
        controlNames.filter(
          (name) => name.startsWith('advanced.')
            || /encoder|clear_cache|data_dir|cache/i.test(name),
        ),
      ),
    );
    await ui.shot('e2e/settings-ffmpeg/10-advanced-web');

    await ui.clickControl('settings.tab.interface');
    state = await ui.waitForState(
      (current) => Boolean(current && current.route === 'settings/interface'),
      { message: 'interface page did not reopen before reload' },
    );
    await ui.waitForControl('settings.ui.theme');
    check(
      'no settings PATCH was sent after local UI preference changes',
      settingsPatches().length === patchesBeforeUiPrefs,
      JSON.stringify(
        settingsPatches().slice(patchesBeforeUiPrefs).map(
          (entry) => ({ path: entry.path, status: entry.status, bodyKeys: entry.body && Object.keys(entry.body) }),
        ),
      ),
    );
    const serverBeforeReload = await api.request('GET', '/api/v1/settings');
    check(
      'server settings and revision remain unchanged by local UI prefs',
      JSON.stringify(serverBeforeReload.json) === JSON.stringify(serverBeforeUiPrefs.json),
      JSON.stringify({
        beforeRevision: serverBeforeUiPrefs.json.revision,
        afterRevision: serverBeforeReload.json.revision,
      }),
    );
    await page.reload({ waitUntil: 'load', timeout: config.navigationTimeoutMs });
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.view === 'app'
        && current.auth
        && current.auth.authenticated === true
        && current.route === 'settings/interface',
      ),
      { timeout: 30000, message: 'interface page did not restore after reload' },
    );
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.settings
        && current.settings.ui
        && current.settings.ui.theme === 'light'
        && current.settings.ui.animations === false
        && current.settings.ui.font === LOCAL_FONT
        && current.settings_revision === serverBeforeReload.json.revision
        && current.settings.queue.concurrency === nextConcurrency
        && current.settings.queue.processor_affinity === '0,2,4'
        && current.settings.queue.self_recovery_enabled === true
        && current.ffmpeg
        && current.ffmpeg.available === true
        && current.ffmpeg.capabilities
        && current.ffmpeg.capabilities.loaded === true
        && current.ffmpeg.capabilities.error === null,
      ),
      { timeout: 30000, message: 'reload did not restore local UI prefs, server settings and FFmpeg' },
    );
    check(
      'local UI preferences survive a reload while server UI settings stay unchanged',
      state.settings.ui.theme === 'light'
        && state.settings.ui.animations === false
        && state.settings.ui.font === LOCAL_FONT
        && state.settings.queue.concurrency === nextConcurrency
        && state.settings.queue.processor_affinity === '0,2,4'
        && state.settings.queue.self_recovery_enabled === true
        && state.settings_revision === serverBeforeReload.json.revision
        && state.ffmpeg.available === true
        && state.ffmpeg.capabilities
        && state.ffmpeg.capabilities.loaded === true,
      JSON.stringify({
        ui: state.settings.ui,
        queue: state.settings.queue,
        revision: state.settings_revision,
        ffmpeg: { available: state.ffmpeg.available, capabilities: state.ffmpeg.capabilities },
      }),
    );
    const serverAfterReload = await api.request('GET', '/api/v1/settings');
    const serverUi = serverAfterReload.json.settings.ui;
    check(
      'reload keeps server UI settings at their previous values',
      serverUi.theme === serverBeforeUiPrefs.json.settings.ui.theme
        && serverUi.animations === serverBeforeUiPrefs.json.settings.ui.animations
        && serverUi.font === serverBeforeUiPrefs.json.settings.ui.font
        && serverAfterReload.json.revision === serverBeforeReload.json.revision,
      JSON.stringify({
        serverUi,
        baselineUi: serverBeforeUiPrefs.json.settings.ui,
        revision: serverAfterReload.json.revision,
      }),
    );
    const localUiAfterReload = await readLocalUi();
    check(
      'localStorage UI prefs are still present and only the UI key',
      localUiAfterReload.parsed
        && localUiAfterReload.parsed.theme === 'light'
        && localUiAfterReload.parsed.animations === false
        && localUiAfterReload.parsed.font === LOCAL_FONT
        && localUiAfterReload.keys.every((key) => key === UI_KEY),
      JSON.stringify(localUiAfterReload),
    );
    await ui.shot('e2e/settings-ffmpeg/11-interface-after-reload');

    const observed = await ui.observedNotices();
    check(
      'collected notices contain no banned Web-only labels',
      findBanned(JSON.stringify(observed)).length === 0,
      JSON.stringify(findBanned(JSON.stringify(observed))),
    );
    state = await ui.state();
    check(
      'final settings/FFmpeg state contains no banned Web-only labels',
      findBannedInJson(state).length === 0,
      JSON.stringify(findBannedInJson(state)),
    );

    step('cleanup: restore shared queue settings');
    const cleanupBefore = await api.request('GET', '/api/v1/settings');
    check(
      'cleanup settings baseline is available',
      cleanupBefore.status === 200 && Boolean(cleanupBefore.json),
      String(cleanupBefore.status),
    );
    const restoreBody = {
      queue: {
        concurrency: settingsBaseline.queue.concurrency,
        processor_affinity: settingsBaseline.queue.processor_affinity,
      },
    };
    const restored = await api.request('PATCH', '/api/v1/settings', {
      body: restoreBody,
      headers: { 'If-Match': cleanupBefore.json.revision },
    });
    check(
      'restoring the shared queue settings succeeds',
      restored.status === 200,
      `${restored.status} ${String(restored.text).slice(0, 120)}`,
    );
    const serverRestored = await api.request('GET', '/api/v1/settings');
    check(
      'shared queue settings are restored for later suites',
      JSON.stringify(serverRestored.json.settings.queue) === JSON.stringify(settingsBaseline.queue),
      JSON.stringify({ before: settingsBaseline.queue, after: serverRestored.json.settings.queue }),
    );
  },
};
