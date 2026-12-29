'use strict';

const fs = require('node:fs');
const path = require('node:path');

const { waitForLoginPage, loginViaUi } = require('../helpers/flows');
const { ensureFfmpegConfigured, waitFor } = require('../helpers/api');
const { findBanned, findBannedInJson } = require('../helpers/banned');

const SAVE_NEW_NAME = 'e2e-params-preset';
const RENAMED_NAME = 'e2e-renamed-preset';
const IMPORT_STEM = 'e2e-imported-preset';
const IMPORT_NOTE = 'e2e-imported-note';

function normalizedContainer(value) {
  return String(value || '').replace(/^\./, '');
}

module.exports = {
  name: 'presets-params',
  phase: 'e2e',
  order: 200,
  // The initial unauthenticated visit checks /auth/session (401); the symlink
  // escape test intentionally receives a 400 from /fs/list.
  allowedConsoleErrors: [/status of 400\b/, /status of 401\b/],
  async run(ctx) {
    const { ui, api, page, check, step, baseUrl, config, mediaDir } = ctx;
    const logsRoot = path.dirname(ctx.logsDir);
    const downloadsDir = path.join(logsRoot, 'downloads');
    const fixturesDir = path.join(path.dirname(mediaDir), 'presets-params-fixtures');
    const inDir = path.join(mediaDir, 'in');
    const escapePath = path.join(mediaDir, 'escape-e2e');
    const apiLog = [];

    page.on('request', (request) => {
      try {
        const url = new URL(request.url());
        if (!url.pathname.startsWith('/api/v1/')) return;
        apiLog.push({
          kind: 'request',
          method: request.method(),
          path: url.pathname,
          query: url.search,
          body: request.postData() || '',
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
          contentType: response.headers()['content-type'] || '',
        });
      } catch (error) {
        // Ignore unparsable URLs.
      }
    });
    const fsListRequests = () => apiLog.filter((entry) => entry.kind === 'request' && entry.path === '/api/v1/fs/list');
    const responsesFor = (pathname, method) => apiLog.filter(
      (entry) => entry.kind === 'response'
        && entry.path === pathname
        && (!method || entry.method === method),
    );
    const builtinResponses = (name) => apiLog.filter((entry) => {
      if (entry.kind !== 'response' || entry.status !== 200) return false;
      if (!entry.path.startsWith('/api/v1/presets/builtin/')) return false;
      try {
        return decodeURIComponent(entry.path) === `/api/v1/presets/builtin/${name}`;
      } catch (error) {
        return false;
      }
    }).length;

    const stateNow = () => ui.state();
    const pickerNow = async () => {
      const current = await stateNow();
      return current ? current.file_picker : null;
    };
    const waitPickerGone = () => ui.waitForState(
      (state) => Boolean(state && state.file_picker === null),
      { message: 'file picker did not close' },
    );
    const waitPickerReady = async () => {
      const state = await ui.waitForState(
        (current) => {
          const picker = current && current.file_picker;
          return Boolean(picker && picker.loading === false && picker.error === null && picker.entries.length > 0);
        },
        { message: 'file picker did not become ready' },
      );
      return state.file_picker;
    };
    const pickerEntries = async () => {
      const picker = await pickerNow();
      return picker ? picker.entries : [];
    };
    const pickerRowIndex = async (name) => {
      const entries = await pickerEntries();
      const index = entries.indexOf(name);
      if (index < 0) throw new Error(`file picker entry not found: ${name}; entries=${JSON.stringify(entries)}`);
      return index;
    };
    const clickPickerRow = async (name) => {
      await ui.clickControl(`file_picker.row.${await pickerRowIndex(name)}`);
    };
    const waitPickerDir = async (dir, expectedEntries = null, timeout = 8000) => {
      const state = await ui.waitForState(
        (current) => {
          const picker = current && current.file_picker;
          return Boolean(
            picker
            && picker.current_dir === dir
            && picker.loading === false
            && picker.error === null
            && (!expectedEntries || expectedEntries.every((name) => picker.entries.includes(name))),
          );
        },
        { timeout, message: `file picker is not ready in ${dir}` },
      );
      // The picker applies navigation results before its next input frame; let
      // the rendered dialog settle before clicking/typing in it. This is a
      // frame-based settle, not a retry of the preceding input.
      await ui.waitForFrames(4);
      return state;
    };
    const gotoPickerDir = async (dir) => {
      await ui.typeIntoControl('file_picker.path', dir);
      await ui.clickControl('file_picker.goto');
      return waitPickerDir(dir, ['clip.mp4', 'audio.ogg'], 10000);
    };
    const openFilePickerFrom = async (controlName) => {
      await ui.waitForFrames(2);
      await ui.clickControl(controlName);
      // The crop dialog keeps its picker in egui temp data, so it is not part
      // of `state.file_picker`; detect the shared dialog anchors instead.
      await ui.waitForControl('file_picker.window', { timeout: 5000 });
      await ui.waitForControl('file_picker.path', { timeout: 5000 });
      await ui.waitForControl('file_picker.row.0', { timeout: 5000 });
      await ui.waitForFrames(8);
    };

    step('fixture setup: FFmpeg fixture, login and prepare page');
    const apiLogin = await api.login(ctx.password);
    check(
      'API login succeeds for preset/params setup',
      apiLogin.status === 200 && Boolean(apiLogin.json && apiLogin.json.csrf_token),
      `${apiLogin.status} csrf_present=${Boolean(apiLogin.json && apiLogin.json.csrf_token)}`,
    );
    const ffmpegSetup = await ensureFfmpegConfigured(api, ctx.ffmpegDir);
    check(
      'FFmpeg fixture is assigned to all seven Web feature slots',
      ffmpegSetup.configured === true,
      JSON.stringify(ffmpegSetup.state.feature_assignments || {}),
    );
    const presetListRes = await api.request('GET', '/api/v1/presets');
    check(
      'preset list API responds with builtin presets',
      presetListRes.status === 200
        && presetListRes.json
        && Array.isArray(presetListRes.json.builtin)
        && Array.isArray(presetListRes.json.user),
      `${presetListRes.status}`,
    );
    const builtinNames = presetListRes.json.builtin.map((entry) => entry.name);
    const initialUserNames = presetListRes.json.user.map((entry) => entry.name);

    await page.goto(`${baseUrl}/?page=prepare`, {
      waitUntil: 'load',
      timeout: config.navigationTimeoutMs,
    });
    await waitForLoginPage(ui);
    await loginViaUi(ui, ctx.password, { expectRoute: 'prepare' });
    let state = await ui.state();
    check(
      'prepare page renders as a deep link after login',
      state.page === 'prepare' && state.route === 'prepare',
      `${state.page}/${state.route}`,
    );
    check('files port is installed', Boolean(state.ports && state.ports.files === true), JSON.stringify(state.ports));
    await ui.waitForControl('prepare.add_files');
    await ui.waitForControl('prepare.add_folder');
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
      'prepare page keeps only the native toolbar/table controls (no Web-only preset/auto-start controls)',
      removedPrepareControls.length === 0
        && ['prepare.enqueue', 'prepare.add_files', 'prepare.add_folder', 'prepare.remove_selected', 'prepare.remove_all']
          .every((name) => prepareControls.includes(name))
        && Object.keys(state.prepare).sort().join(',') === 'files,files_detail'
        && !JSON.stringify(state.prepare).includes('选择已保存预设')
        && !JSON.stringify(state.prepare).includes('该来源没有已保存预设'),
      JSON.stringify({ removedPrepareControls, prepareKeys: Object.keys(state.prepare) }),
    );

    step('file picker: browse media root, filter and multi-select');
    await openFilePickerFrom('prepare.add_files');
    let picker = await waitPickerReady();
    check(
      'file picker opens remotely at the media root',
      picker.remote === true
        && picker.current_dir === mediaDir
        && picker.save_mode === false
        && picker.error === null,
      JSON.stringify({ remote: picker.remote, current: picker.current_dir, save: picker.save_mode, error: picker.error }),
    );
    check(
      'file picker lists the media root directories',
      picker.entries.includes('in') && picker.entries.includes('out'),
      JSON.stringify(picker.entries),
    );
    check(
      'file picker starts without a selection',
      picker.selected.length === 0 && picker.confirm_enabled === false,
      JSON.stringify(picker.selected),
    );
    await ui.shot('e2e/presets-params/01-picker-root');
    state = await gotoPickerDir(inDir);
    picker = state.file_picker;
    check(
      'file picker navigates into in/ through the path input',
      ['clip.mp4', 'clip.webm', 'audio.ogg', 'invalid.mp4'].every((name) => picker.entries.includes(name)),
      JSON.stringify(picker.entries),
    );
    await ui.clickControl('file_picker.up');
    const upState = await waitPickerDir(mediaDir, ['in', 'out'], 10000);
    check(
      'file picker up returns to the media root',
      Boolean(
        upState
        && upState.file_picker.current_dir === mediaDir
        && upState.file_picker.loading === false
        && upState.file_picker.error === null
        && upState.file_picker.entries.includes('in')
        && upState.file_picker.entries.includes('out'),
      ),
      JSON.stringify(upState && upState.file_picker),
    );
    await gotoPickerDir(inDir);

    await ui.chooseOption('file_picker.filter', 'file_picker.filter_option.1');
    state = await ui.waitForState(
      (current) => {
        const currentPicker = current && current.file_picker;
        return Boolean(
          currentPicker
          && currentPicker.current_dir === inDir
          && currentPicker.entries.includes('clip.mp4')
          && currentPicker.entries.includes('clip.webm')
          && !currentPicker.entries.includes('audio.ogg'),
        );
      },
      { message: 'video filter did not hide non-video files' },
    );
    check(
      'file picker video filter keeps video files and hides audio',
      state.file_picker.entries.includes('clip.mp4')
        && state.file_picker.entries.includes('clip.webm')
        && !state.file_picker.entries.includes('audio.ogg'),
      JSON.stringify(state.file_picker.entries),
    );
    await ui.chooseOption('file_picker.filter', 'file_picker.filter_option.0');
    state = await ui.waitForState(
      (current) => {
        const currentPicker = current && current.file_picker;
        return Boolean(
          currentPicker
          && currentPicker.current_dir === inDir
          && currentPicker.entries.includes('audio.ogg')
          && currentPicker.entries.includes('clip.mp4'),
        );
      },
      { message: 'all-files filter did not restore audio.ogg' },
    );

    await clickPickerRow('clip.mp4');
    state = await ui.waitForState(
      (current) => {
        const currentPicker = current && current.file_picker;
        return Boolean(
          currentPicker
          && currentPicker.selected.length === 1
          && currentPicker.selected.includes(path.join(inDir, 'clip.mp4')),
        );
      },
      { message: 'first picker row was not selected' },
    );
    // Selecting the first row switches the footer to the taller one-selected
    // detail (path/size/extension), so the centered dialog grows and re-centers
    // on the following frames, moving every row up. Read the row anchor only
    // after it has settled (and hovered); a stale center can fall into the gap
    // between rows after the recenter and be treated as a blank-body click,
    // which clears the selection.
    const webmPoint = await ui.settledControlPoint(`file_picker.row.${await pickerRowIndex('clip.webm')}`);
    await page.keyboard.down('Control');
    try {
      await page.mouse.click(webmPoint.x, webmPoint.y);
    } finally {
      await page.keyboard.up('Control');
    }
    state = await ui.waitForState(
      (current) => {
        const currentPicker = current && current.file_picker;
        return Boolean(
          currentPicker
          && currentPicker.selected.length === 2
          && currentPicker.selected.includes(path.join(inDir, 'clip.mp4'))
          && currentPicker.selected.includes(path.join(inDir, 'clip.webm'))
          && currentPicker.confirm_enabled === true,
        );
      },
      { message: 'Ctrl-click multi-select did not select two files' },
    );
    check(
      'file picker multi-select marks two media files and enables confirm',
      state.file_picker.selected.length === 2 && state.file_picker.confirm_enabled === true,
      JSON.stringify(state.file_picker.selected),
    );
    await ui.shot('e2e/presets-params/02-picker-multiselect');
    await ui.clickControl('file_picker.confirm');
    await waitPickerGone();
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.prepare
        && current.prepare.files.includes('clip.mp4')
        && current.prepare.files.includes('clip.webm'),
      ),
      { message: 'picked files did not reach the prepare list' },
    );
    const pickedDetails = state.prepare.files_detail.filter(
      (entry) => entry.name === 'clip.mp4' || entry.name === 'clip.webm',
    );
    check(
      'prepare list receives both picked files with real sizes',
      pickedDetails.length === 2 && pickedDetails.every((entry) => entry.size > 0 && entry.path.startsWith(inDir)),
      JSON.stringify(pickedDetails),
    );
    await ui.shot('e2e/presets-params/03-prepare-files');

    step('file picker: out-of-bounds paths are rejected locally and by the server');
    await openFilePickerFrom('prepare.add_files');
    picker = await waitPickerReady();
    check('second picker opens at the media root', picker.current_dir === mediaDir, picker.current_dir);
    const fsListBeforeLocal = fsListRequests().length;
    await ui.typeIntoControl('file_picker.path', '/etc');
    await ui.clickControl('file_picker.goto');
    state = await ui.waitForState(
      (current) => {
        const currentPicker = current && current.file_picker;
        return Boolean(
          currentPicker
          && currentPicker.current_dir === mediaDir
          && currentPicker.error
          && currentPicker.error.includes('路径不在允许的媒体根内'),
        );
      },
      { timeout: 10000, message: '/etc was not rejected locally' },
    );
    check(
      'local /etc rejection shows a Chinese path-outside error',
      state.file_picker.error.includes('/etc'),
      state.file_picker.error,
    );
    check(
      'local rejection does not call /fs/list',
      fsListRequests().length === fsListBeforeLocal,
      JSON.stringify(fsListRequests().slice(fsListBeforeLocal)),
    );
    await ui.shot('e2e/presets-params/04-picker-outside');
    let escapeCreated = false;
    try {
      fs.symlinkSync('/etc', escapePath, 'dir');
      escapeCreated = true;
      const fsListBeforeServer = fsListRequests().length;
      await ui.typeIntoControl('file_picker.path', escapePath);
      const fsListResponsePromise = page.waitForResponse(
        (response) => {
          try {
            const url = new URL(response.url());
            return url.pathname === '/api/v1/fs/list' && url.searchParams.get('path') === escapePath;
          } catch (error) {
            return false;
          }
        },
        { timeout: 15000 },
      );
      await ui.clickControl('file_picker.goto');
      const fsListResponse = await fsListResponsePromise;
      state = await ui.waitForState(
        (current) => {
          const currentPicker = current && current.file_picker;
          return Boolean(
            currentPicker
            && currentPicker.current_dir === mediaDir
            && currentPicker.error
            && currentPicker.error.includes('路径不在允许的媒体根内'),
          );
        },
        { message: 'symlink escape was not rejected by the server' },
      );
      check(
        'server 400 for symlink escape maps to a Chinese error with the path',
        fsListResponse.status() === 400
          && state.file_picker.error.includes(escapePath)
          && state.file_picker.current_dir === mediaDir,
        JSON.stringify({ status: fsListResponse.status(), error: state.file_picker.error }),
      );
      check(
        'server 400 attempt issues one /fs/list request',
        fsListRequests().length === fsListBeforeServer + 1,
        JSON.stringify(fsListRequests().slice(fsListBeforeServer)),
      );
    } finally {
      if (escapeCreated) {
        try {
          fs.unlinkSync(escapePath);
        } catch (error) {
          // The suite may already have failed before cleanup.
        }
      }
    }
    await ui.clickControl('file_picker.root.0');
    state = await ui.waitForState(
      (current) => {
        const currentPicker = current && current.file_picker;
        return Boolean(
          currentPicker
          && currentPicker.current_dir === mediaDir
          && currentPicker.loading === false
          && currentPicker.error === null
          && currentPicker.entries.includes('in')
          && currentPicker.entries.includes('out'),
        );
      },
      { message: 'root shortcut did not clear the picker error' },
    );
    check(
      'picker root shortcut clears the error',
      state.file_picker.error === null
        && state.file_picker.current_dir === mediaDir
        && state.file_picker.loading === false
        && state.file_picker.entries.includes('in')
        && state.file_picker.entries.includes('out'),
      JSON.stringify(state.file_picker),
    );
    await ui.clickControl('file_picker.cancel');
    await waitPickerGone();
    state = await ui.state();
    check(
      'picker cancel keeps the previously prepared files',
      state.prepare.files.includes('clip.mp4') && state.prepare.files.includes('clip.webm'),
      JSON.stringify(state.prepare.files),
    );

    step('preset manager: source list, builtin load and parameter editing');
    await ui.clickControl('nav.preset-panel');
    await ui.waitForState(
      (current) => Boolean(current && current.view === 'app' && current.route && current.route.startsWith('preset-panel/')),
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
      { message: 'preset manager did not open' },
    );
    await ui.waitForControl('preset.sources');
    const initialManager = state.preset_manager;
    check(
      'manager starts on the user source matching the server list',
      initialManager.source === 'User'
        && [...initialManager.list].sort().join('|') === [...initialUserNames].sort().join('|'),
      JSON.stringify({ source: initialManager.source, list: initialManager.list, server: initialUserNames }),
    );
    const sourceCombo = await ui.chooseOption('preset.sources', 'preset.sources.builtin', {
      expectedOptions: [
        'preset.sources.builtin',
        'preset.sources.user',
        'preset.sources.community',
      ],
    });
    const sourceOptionAnchors = sourceCombo.observed.filter((name) => name.startsWith('preset.sources.'));
    check(
      'preset source dropdown exposes builtin/user/community',
      ['preset.sources.builtin', 'preset.sources.user', 'preset.sources.community']
        .every((name) => sourceOptionAnchors.includes(name)),
      JSON.stringify(sourceOptionAnchors),
    );
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.source === 'Builtin'
        && current.preset_manager.list_dirty === false
        && current.preset_manager.list.length === builtinNames.length,
      ),
      { message: 'builtin presets did not load' },
    );
    const builtinList = state.preset_manager.list;
    check(
      'builtin source lists the server builtin presets',
      [...builtinList].sort().join('|') === [...builtinNames].sort().join('|'),
      JSON.stringify(builtinList),
    );
    const builtinName = builtinList[0];
    const otherBuiltinName = builtinList[1];
    const loadedBuiltinDetail = await api.request(
      'GET',
      `/api/v1/presets/builtin/${encodeURIComponent(builtinName)}`,
    );
    check(
      'builtin detail for load verification is available',
      loadedBuiltinDetail.status === 200 && Boolean(loadedBuiltinDetail.json && loadedBuiltinDetail.json.preset),
      String(loadedBuiltinDetail.status),
    );
    const expectedEncoderCodec = String(loadedBuiltinDetail.json.preset['视频参数_编码器_具体编码'] || '');
    await ui.clickControl('preset.row.1');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.selected === otherBuiltinName
        && current.preset_manager.name_input === otherBuiltinName,
      ),
      { message: 'a single click did not select the builtin row' },
    );
    check(
      'single click selects a builtin row for preview without loading the panel',
      state.preset_manager.selected === otherBuiltinName
        && state.param.preset.video_encoder_codec === '',
      JSON.stringify({
        selected: state.preset_manager.selected,
        encoder: state.param.preset.video_encoder_codec,
      }),
    );
    const previewResponsesBefore = builtinResponses(builtinName);
    await ui.clickControl('preset.row.0');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.selected === builtinName
        && current.preset_manager.name_input === builtinName,
      ),
      { message: 'the builtin row to load was not selected' },
    );
    check(
      'the target builtin row is selected and previews without loading the panel',
      state.preset_manager.selected === builtinName
        && state.param.preset.video_encoder_codec === '',
      JSON.stringify({
        selected: state.preset_manager.selected,
        encoder: state.param.preset.video_encoder_codec,
      }),
    );
    await ui.waitForControl('preset.load');
    await waitFor(
      () => builtinResponses(builtinName) > previewResponsesBefore,
      { timeout: 10000, message: 'builtin preview response did not complete before double-click' },
    );
    await ui.waitForFrames(4);
    // The row is already selected by a click; keep that click outside egui's
    // double-click window so the next gesture is recognized as a clean double
    // click. This is input-gesture disambiguation, not an async UI wait.
    await page.waitForTimeout(400);
    const loadPredicate = (current) => Boolean(
      current
      && current.param
      && current.param.selected_preset === builtinName
      && current.param.modified === false
      && current.param.preset.video_encoder_codec === expectedEncoderCodec
      && normalizedContainer(current.param.preset.output_container)
        === normalizedContainer(loadedBuiltinDetail.json.preset['输出容器']),
    );
    await ui.doubleClickControl('preset.load');
    state = await ui.waitForState(loadPredicate, {
      timeout: 10000,
      message: 'builtin preset did not load into the parameter panel',
    });
    check(
      'double-clicking the selected builtin row loads its content without modifications',
      state.param.selected_preset === builtinName
        && state.param.modified === false
        && state.param.preset.video_encoder_codec === expectedEncoderCodec
        && normalizedContainer(state.param.preset.output_container)
          === normalizedContainer(loadedBuiltinDetail.json.preset['输出容器']),
      JSON.stringify({
        selected: state.param.selected_preset,
        modified: state.param.modified,
        encoder: state.param.preset.video_encoder_codec,
        expected: expectedEncoderCodec,
        container: state.param.preset.output_container,
      }),
    );
    const userAfterBuiltinLoad = (await api.request('GET', '/api/v1/presets')).json.user.map((entry) => entry.name);
    check(
      'loading a builtin does not write user presets',
      JSON.stringify(userAfterBuiltinLoad) === JSON.stringify(initialUserNames),
      JSON.stringify(userAfterBuiltinLoad),
    );
    await ui.shot('e2e/presets-params/05-builtin-loaded');

    await ui.clickControl('subnav.输出文件设置');
    state = await ui.waitForState(
      (current) => Boolean(current && current.route === 'preset-panel/output'),
      { message: 'output page did not open' },
    );
    await ui.waitForControl('param.output_container');
    const originalContainer = normalizedContainer(state.param.preset.output_container);
    const newContainer = originalContainer === 'mkv' ? 'mp4' : 'mkv';
    await ui.typeIntoControl('param.output_container', newContainer);
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.param
        && current.param.preset.output_container === newContainer
        && current.param.modified === true,
      ),
      { message: 'output container edit did not update the preset' },
    );
    check(
      'editing output container updates the preset and marks it modified',
      state.param.preset.output_container === newContainer && state.param.modified === true,
      JSON.stringify({ container: state.param.preset.output_container, modified: state.param.modified }),
    );
    await ui.shot('e2e/presets-params/06-param-edited');
    await ui.clickControl('subnav.参数总览');
    state = await ui.waitForState(
      (current) => Boolean(current && current.route === 'preset-panel/overview'),
      { message: 'overview page did not open' },
    );
    await ui.waitForControl('param.overview');
    await ui.waitForControl('param.command');
    const encoderCodec = state.param.preset.video_encoder_codec;
    check(
      'overview preview reflects the edited container and encoder',
      Array.isArray(state.param.overview)
        && state.param.overview.some((line) => String(line).includes(newContainer))
        && state.param.overview.some((line) => String(line).includes(encoderCodec)),
      JSON.stringify(state.param.overview.slice(0, 8)),
    );
    check(
      'command preview is local core output with ffmpeg, placeholders and encoder',
      String(state.param.command).includes('ffmpeg')
        && String(state.param.command).includes('<输入文件>')
        && String(state.param.command).includes('<输出文件>')
        && String(state.param.command).includes(encoderCodec),
      state.param.command,
    );
    await ui.shot('e2e/presets-params/07-overview-command');

    step('crop dialog: remote clip preview PNG');
    await ui.clickControl('subnav.视频参数 | 画面帧');
    state = await ui.waitForState(
      (current) => Boolean(current && current.route === 'preset-panel/frame'),
      { message: 'frame page did not open' },
    );
    await ui.waitForControl('param.frame.crop');
    await ui.clickControl('param.frame.crop');
    await ui.waitForControl('param.crop.open');
    await ui.waitForFrames(8);
    await ui.clickControl('param.crop.timestamp');
    await ui.waitForFrames(8);
    await page.keyboard.press('Control+A');
    await ui.waitForFrames(2);
    await page.keyboard.type('第一帧', { delay: 12 });
    await ui.waitForFrames(8);
    await openFilePickerFrom('param.crop.open');
    // The crop picker is not mirrored into e2e state; the fourth row only
    // exists after the in/ fixture directory (four files) has loaded.
    await ui.typeIntoControl('file_picker.path', inDir);
    await ui.clickControl('file_picker.goto');
    await ui.waitForControl('file_picker.row.3', { timeout: 10000 });
    await ui.waitForFrames(4);
    await ui.clickControl('file_picker.row.1');
    await ui.waitForFrames(2);
    const clipResponsePromise = page.waitForResponse(
      (response) => {
        try {
          const url = new URL(response.url());
          return url.pathname === '/api/v1/presets/clip-preview' && response.request().method() === 'POST';
        } catch (error) {
          return false;
        }
      },
      { timeout: 30000 },
    );
    await ui.clickControl('file_picker.confirm');
    const clipResponse = await clipResponsePromise;
    await ui.waitForControlGone('file_picker.window');
    let clipRequest = {};
    try {
      clipRequest = JSON.parse(clipResponse.request().postData() || '{}');
    } catch (error) {
      clipRequest = {};
    }
    check(
      'crop preview POST returns a PNG',
      clipResponse.status() === 200 && (clipResponse.headers()['content-type'] || '').includes('image/png'),
      JSON.stringify({
        status: clipResponse.status(),
        type: clipResponse.headers()['content-type'],
        request: clipRequest,
      }),
    );
    check(
      'crop preview request carries the fixture file and first-frame timestamp',
      clipRequest.input_path === path.join(inDir, 'clip.mp4') && clipRequest.timestamp === '0',
      JSON.stringify(clipRequest),
    );
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.param
        && current.param.crop
        && current.param.crop.has_image === true
        && current.param.crop.loading === false
        && current.param.crop.error === null
        && current.param.crop.width === 320
        && current.param.crop.height === 240,
      ),
      { message: 'crop preview image did not render' },
    );
    check(
      'crop preview displays a 320x240 image from clip.mp4',
      state.param.crop.width === 320
        && state.param.crop.height === 240
        && String(state.param.crop.source).includes('clip.mp4'),
      JSON.stringify(state.param.crop),
    );
    await ui.waitForControl('param.crop.preview');
    await ui.shot('e2e/presets-params/08-crop-preview');
    await ui.clickControl('param.crop.done');
    await ui.waitForControlGone('param.crop.done');
    const cropControlsAfterClose = (await ui.controls())
      .map((entry) => entry.name)
      .filter((name) => name.startsWith('param.crop.'));
    check(
      'crop dialog closes with the 完成 control',
      cropControlsAfterClose.length === 0,
      JSON.stringify(cropControlsAfterClose),
    );

    step('stream selector: remote probe and selection writeback');
    await ui.clickControl('subnav.流控制');
    state = await ui.waitForState(
      (current) => Boolean(current && current.route === 'preset-panel/stream-control'),
      { message: 'stream control page did not open' },
    );
    await ui.waitForControl('param.stream_control.open');
    await ui.clickControl('param.stream_control.open');
    await ui.waitForControl('param.stream.open');
    await openFilePickerFrom('param.stream.open');
    picker = await waitPickerReady();
    check('stream selector file picker belongs to the selector', picker.owner === 'StreamSelector', picker.owner);
    await gotoPickerDir(inDir);
    await clickPickerRow('clip.mp4');
    state = await ui.waitForState(
      (current) => {
        const currentPicker = current && current.file_picker;
        return Boolean(
          currentPicker
          && currentPicker.selected.length === 1
          && currentPicker.selected[0] === path.join(inDir, 'clip.mp4')
          && currentPicker.confirm_enabled === true,
        );
      },
      { message: 'stream probe file was not selected' },
    );
    const probeResponsePromise = page.waitForResponse(
      (response) => {
        try {
          const url = new URL(response.url());
          return url.pathname === '/api/v1/tools/probe' && response.request().method() === 'POST';
        } catch (error) {
          return false;
        }
      },
      { timeout: 30000 },
    );
    await ui.clickControl('file_picker.confirm');
    const probeResponse = await probeResponsePromise;
    check('stream selector probe returns 200', probeResponse.status() === 200, String(probeResponse.status()));
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.param
        && current.param.stream_selector
        && current.param.stream_selector.status === 'ready'
        && current.param.stream_selector.video >= 1
        && current.param.stream_selector.audio >= 1,
      ),
      { message: 'stream selector probe did not become ready' },
    );
    check(
      'stream selector finds video and audio streams',
      state.param.stream_selector.video >= 1 && state.param.stream_selector.audio >= 1,
      JSON.stringify(state.param.stream_selector),
    );
    await ui.shot('e2e/presets-params/09-stream-selector');
    await ui.clickControl('param.stream.select_all_video');
    await ui.clickControl('param.stream.select_all_audio');
    await ui.clickControl('param.stream.confirm');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.param
        && current.param.stream_selector.open === false
        && current.param.preset.stream_video_map.includes('0:v:0')
        && current.param.preset.stream_audio_map.includes('0:a:0')
        && current.param.modified === true,
      ),
      { message: 'stream selection was not written back to the preset' },
    );
    check(
      'stream selection writes 0:v:0 and 0:a:0 back to the preset',
      state.param.preset.stream_video_map.includes('0:v:0')
        && state.param.preset.stream_audio_map.includes('0:a:0')
        && state.param.modified === true,
      JSON.stringify({
        video: state.param.preset.stream_video_map,
        audio: state.param.preset.stream_audio_map,
        modified: state.param.modified,
      }),
    );

    step('preset manager: save new, overwrite, copy, rename, sort, delete');
    await ui.clickControl('subnav.预设管理');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.route === 'preset-panel/manager'
        && current.preset_manager
        && current.preset_manager.list_dirty === false,
      ),
      { message: 'preset manager did not reopen' },
    );
    check(
      'parameter edits remain pending before saving',
      state.param && state.param.modified === true,
      JSON.stringify({ modified: state.param && state.param.modified, source: state.preset_manager.source }),
    );
    await ui.chooseOption('preset.sources', 'preset.sources.user');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.source === 'User'
        && current.preset_manager.list_dirty === false,
      ),
      { message: 'user source did not load' },
    );
    check(
      'switching to user presets keeps the edited panel pending',
      state.param && state.param.modified === true,
      JSON.stringify({ modified: state.param && state.param.modified, selected: state.param && state.param.selected_preset }),
    );
    await ui.typeIntoControl('preset.name', SAVE_NEW_NAME);
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.name_input === SAVE_NEW_NAME,
      ),
      { message: 'preset name input did not update' },
    );
    await ui.waitForFrames(4);
    await ui.clickControl('preset.save_new');
    await ui.waitForControl('preset.save_new.confirm');
    await ui.clickControl('preset.save_new.confirm');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.selected
        && current.preset_manager.list.includes(current.preset_manager.selected)
        && current.preset_manager.modified === false
        && current.param
        && current.param.modified === false,
      ),
      { message: 'save-new did not persist and select a user preset' },
    );
    const savedName = state.preset_manager.selected;
    check(
      'save-new creates and selects a user preset',
      Boolean(savedName) && state.preset_manager.list.includes(savedName) && state.preset_manager.modified === false,
      JSON.stringify({ savedName, list: state.preset_manager.list }),
    );
    await waitFor(
      async () => {
        const res = await api.request('GET', '/api/v1/presets');
        return res.status === 200 && res.json.user.some((entry) => entry.name === savedName);
      },
      { timeout: 10000, message: 'saved preset missing from the server list' },
    );
    const savedDetail = await api.request('GET', `/api/v1/presets/user/${encodeURIComponent(savedName)}`);
    check(
      'saved preset exists on the server with the edited container',
      savedDetail.status === 200
        && savedDetail.json
        && normalizedContainer(savedDetail.json.preset['输出容器']) === newContainer,
      JSON.stringify({
        status: savedDetail.status,
        container: savedDetail.json && savedDetail.json.preset && savedDetail.json.preset['输出容器'],
      }),
    );
    await ui.shot('e2e/presets-params/10-save-new');

    await ui.clickControl('subnav.输出文件设置');
    state = await ui.waitForState(
      (current) => Boolean(current && current.route === 'preset-panel/output'),
      { message: 'output page did not reopen' },
    );
    await ui.waitForControl('param.output_container');
    const secondContainer = newContainer === 'mkv' ? 'mp4' : 'mkv';
    await ui.typeIntoControl('param.output_container', secondContainer);
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.param
        && current.param.preset.output_container === secondContainer
        && current.param.modified === true,
      ),
      { message: 'second output edit did not update the preset' },
    );
    await ui.clickControl('subnav.预设管理');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.route === 'preset-panel/manager'
        && current.preset_manager
        && current.preset_manager.selected === savedName
        && current.preset_manager.modified === true,
      ),
      { message: 'overwrite preconditions were not met' },
    );
    await ui.clickControl('preset.overwrite');
    await ui.waitForControl('preset.overwrite.confirm');
    await ui.clickControl('preset.overwrite.confirm');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.modified === false
        && current.param
        && current.param.modified === false,
      ),
      { message: 'overwrite did not clear the modified flag' },
    );
    const overwrittenDetail = await waitFor(
      async () => {
        const res = await api.request('GET', `/api/v1/presets/user/${encodeURIComponent(savedName)}`);
        return res.status === 200 && normalizedContainer(res.json.preset['输出容器']) === secondContainer
          ? res.json
          : null;
      },
      { timeout: 10000, message: 'overwrite did not persist the new container' },
    );
    const overwriteUiState = await ui.state();
    check(
      'overwrite saves the edited container and clears the modified flag',
      overwriteUiState.preset_manager.modified === false
        && overwriteUiState.param.modified === false
        && overwriteUiState.preset_manager.selected === savedName
        && normalizedContainer(overwrittenDetail.preset['输出容器']) === secondContainer,
      JSON.stringify({
        selected: overwriteUiState.preset_manager.selected,
        modified: overwriteUiState.preset_manager.modified,
        paramModified: overwriteUiState.param.modified,
        serverContainer: overwrittenDetail.preset['输出容器'],
      }),
    );
    state = overwriteUiState;
    await ui.shot('e2e/presets-params/11-overwrite');

    const listBeforeCopy = state.preset_manager.list.slice();
    await ui.clickControl('preset.copy');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.selected
        && current.preset_manager.selected !== savedName
        && current.preset_manager.list.length === listBeforeCopy.length + 1,
      ),
      { message: 'copy did not create and select a new preset' },
    );
    const copyName = state.preset_manager.selected;
    check(
      'copy creates a distinct user preset selected in the list',
      copyName !== savedName && state.preset_manager.list.includes(copyName),
      JSON.stringify({ copyName, list: state.preset_manager.list }),
    );
    await waitFor(
      async () => {
        const res = await api.request('GET', '/api/v1/presets');
        return res.status === 200 && res.json.user.some((entry) => entry.name === copyName);
      },
      { timeout: 10000, message: 'copied preset missing on the server' },
    );

    // Notifications are foreground, click-to-dismiss overlays that stack from
    // the top-right and can cover the rename button after several rapid
    // operations. Dismiss them with the UI's Escape shortcut, then click the
    // rename button exactly once.
    await page.keyboard.press('Escape');
    const noticesCleared = await ui.waitForState(
      (current) => Boolean(current && Array.isArray(current.notices) && current.notices.length === 0),
      { message: 'Escape did not clear stacked notifications before rename' },
    );
    check(
      'Escape clears stacked notifications that can cover toolbars',
      noticesCleared.notices.length === 0,
      JSON.stringify(noticesCleared.notices),
    );

    await ui.typeIntoControl('preset.name', RENAMED_NAME);
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.name_input === RENAMED_NAME,
      ),
      { message: 'rename input did not update' },
    );
    await ui.waitForFrames(4);
    await ui.clickControl('preset.rename');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.selected === RENAMED_NAME
        && current.preset_manager.list.includes(RENAMED_NAME)
        && !current.preset_manager.list.includes(copyName),
      ),
      { message: 'rename did not update the user preset name' },
    );
    await waitFor(
      async () => {
        const res = await api.request('GET', '/api/v1/presets');
        return res.status === 200
          && res.json.user.some((entry) => entry.name === RENAMED_NAME)
          && !res.json.user.some((entry) => entry.name === copyName);
      },
      { timeout: 10000, message: 'rename was not persisted on the server' },
    );
    const oldAfterRename = await api.request('GET', `/api/v1/presets/user/${encodeURIComponent(copyName)}`);
    const newAfterRename = await api.request('GET', `/api/v1/presets/user/${encodeURIComponent(RENAMED_NAME)}`);
    check(
      'rename moves the user preset file on the server',
      oldAfterRename.status === 404 && newAfterRename.status === 200,
      JSON.stringify({ old: oldAfterRename.status, new: newAfterRename.status }),
    );

    let listBeforeSort = state.preset_manager.list.slice();
    check('user list has at least two presets for sorting', listBeforeSort.length >= 2, JSON.stringify(listBeforeSort));
    const firstBeforeSort = listBeforeSort[0];
    await ui.clickControl(`preset.row.${listBeforeSort.indexOf(firstBeforeSort)}`);
    await ui.waitForState(
      (current) => Boolean(
        current && current.preset_manager && current.preset_manager.selected === firstBeforeSort,
      ),
      { message: 'sort row was not selected' },
    );
    await page.keyboard.down('Alt');
    await page.keyboard.press('ArrowDown');
    await page.keyboard.up('Alt');
    state = await ui.waitForState(
      (current) => {
        const list = current && current.preset_manager ? current.preset_manager.list : null;
        return Boolean(list && list[0] === listBeforeSort[1] && list[1] === listBeforeSort[0]);
      },
      { message: 'Alt+ArrowDown did not reorder user presets' },
    );
    const serverOrderAfterSort = (await api.request('GET', '/api/v1/presets')).json.user.map((entry) => entry.name);
    check(
      'reorder persists through PUT /presets/order',
      JSON.stringify(serverOrderAfterSort) === JSON.stringify(state.preset_manager.list)
        && responsesFor('/api/v1/presets/order', 'PUT').some((entry) => entry.status === 204),
      JSON.stringify({
        server: serverOrderAfterSort,
        ui: state.preset_manager.list,
        responses: responsesFor('/api/v1/presets/order', 'PUT'),
      }),
    );

    const deleteName = RENAMED_NAME;
    const deleteIndex = state.preset_manager.list.indexOf(deleteName);
    await ui.clickControl(`preset.row.${deleteIndex}`);
    await ui.waitForState(
      (current) => Boolean(
        current && current.preset_manager && current.preset_manager.selected === deleteName,
      ),
      { message: 'delete target was not selected' },
    );
    await page.keyboard.press('Delete');
    await ui.waitForControl('preset.delete');
    const deleteAnchors = (await ui.controls())
      .filter((entry) => entry.name === 'preset.delete')
      .map((entry) => entry.name);
    check(
      'Delete key opens the delete confirmation',
      deleteAnchors.length > 0,
      JSON.stringify(deleteAnchors),
    );
    await ui.shot('e2e/presets-params/12-delete-confirm');
    await ui.clickControl('preset.delete');
    state = await ui.waitForState(
      (current) => {
        const manager = current && current.preset_manager;
        return Boolean(manager && !manager.list.includes(deleteName));
      },
      { message: 'delete did not remove the preset from the list' },
    );
    const serverAfterDelete = await waitFor(
      async () => {
        const res = await api.request('GET', '/api/v1/presets');
        return res.status === 200 && !res.json.user.some((entry) => entry.name === deleteName)
          ? res.json
          : null;
      },
      { timeout: 10000, message: 'delete was not persisted on the server' },
    );
    const deleteUiState = await ui.state();
    check(
      'delete removes the preset from UI and server',
      !deleteUiState.preset_manager.list.includes(deleteName)
        && deleteUiState.preset_manager.selected !== deleteName
        && !serverAfterDelete.user.some((entry) => entry.name === deleteName),
      JSON.stringify({
        selected: deleteUiState.preset_manager.selected,
        uiList: deleteUiState.preset_manager.list,
        serverUser: serverAfterDelete.user.map((entry) => entry.name),
      }),
    );
    state = deleteUiState;

    step('preset import via file input and export download');
    const importPath = path.join(fixturesDir, `${IMPORT_STEM}.json`);
    fs.mkdirSync(fixturesDir, { recursive: true });
    const builtinDetailRes = await api.request(
      'GET',
      `/api/v1/presets/builtin/${encodeURIComponent(builtinName)}`,
    );
    check(
      'builtin detail fetch supplies the import fixture',
      builtinDetailRes.status === 200 && Boolean(builtinDetailRes.json && builtinDetailRes.json.preset),
      String(builtinDetailRes.status),
    );
    const importPreset = builtinDetailRes.json.preset;
    importPreset['预设备注'] = IMPORT_NOTE;
    fs.writeFileSync(importPath, `${JSON.stringify(importPreset, null, 2)}\n`);
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.source === 'User'
        && current.preset_manager.list_dirty === false,
      ),
      { message: 'user source was not ready for import' },
    );
    await ui.waitForControl('preset.import');
    const [chooser] = await Promise.all([
      page.waitForEvent('filechooser'),
      ui.clickControl('preset.import'),
    ]);
    await chooser.setFiles(importPath);
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.selected
        && current.preset_manager.list.includes(current.preset_manager.selected)
        && current.preset_manager.list.some((name) => name.startsWith(IMPORT_STEM)),
      ),
      { message: 'imported preset did not appear' },
    );
    const importedName = state.preset_manager.selected;
    check(
      'import via file input adds and selects a user preset',
      importedName.startsWith(IMPORT_STEM) && state.preset_manager.list.includes(importedName),
      JSON.stringify({ importedName, list: state.preset_manager.list }),
    );
    const importedDetail = await waitFor(
      async () => {
        const res = await api.request('GET', `/api/v1/presets/user/${encodeURIComponent(importedName)}`);
        return res.status === 200 ? res.json : null;
      },
      { timeout: 10000, message: 'imported preset missing on the server' },
    );
    check(
      'imported preset content comes from the chosen file',
      importedDetail.preset && importedDetail.preset['预设备注'] === IMPORT_NOTE,
      JSON.stringify(importedDetail.preset && importedDetail.preset['预设备注']),
    );
    check(
      'import request reached the server',
      responsesFor('/api/v1/presets/import', 'POST').some((entry) => entry.status === 200),
      JSON.stringify(responsesFor('/api/v1/presets/import', 'POST')),
    );
    await ui.shot('e2e/presets-params/13-imported');
    state = await ui.waitForState(
      (current) => Boolean(
        current
        && current.preset_manager
        && current.preset_manager.selected === importedName,
      ),
      { message: 'imported preset was not selected for export' },
    );
    const downloadPromise = page.waitForEvent('download', { timeout: 15000 });
    await ui.clickControl('preset.export');
    const download = await downloadPromise;
    check(
      'export triggers a browser download named after the selected preset',
      download.suggestedFilename() === `${importedName}.json`,
      `${download.suggestedFilename()} vs ${importedName}.json`,
    );
    const downloadPath = await download.path();
    const exportText = fs.readFileSync(downloadPath, 'utf8');
    let exported = null;
    try {
      exported = JSON.parse(exportText);
    } catch (error) {
      exported = null;
    }
    check(
      'exported JSON contains the preset note and output container',
      Boolean(exported)
        && exported['预设备注'] === IMPORT_NOTE
        && Object.prototype.hasOwnProperty.call(exported, '输出容器'),
      exportText.slice(0, 120),
    );
    fs.mkdirSync(downloadsDir, { recursive: true });
    fs.copyFileSync(downloadPath, path.join(downloadsDir, download.suggestedFilename()));
    await ui.shot('e2e/presets-params/14-exported');

    step('cleanup: remove test-created user presets');
    const createdNames = [...new Set([savedName, copyName, RENAMED_NAME, importedName].filter(Boolean))];
    for (const name of createdNames) {
      const removed = await api.request('DELETE', `/api/v1/presets/user/${encodeURIComponent(name)}`);
      check(
        `cleanup test preset ${name}`,
        removed.status === 204 || removed.status === 404,
        `${removed.status}`,
      );
    }
    const afterCleanup = await api.request('GET', '/api/v1/presets');
    const remainingCreated = afterCleanup.json.user
      .map((entry) => entry.name)
      .filter((name) => createdNames.includes(name));
    check(
      'test-created user presets are removed from the shared data directory',
      remainingCreated.length === 0,
      JSON.stringify(remainingCreated),
    );

    const observed = await ui.observedNotices();
    check(
      'notices collected during the presets/params flow contain no banned Web-only labels',
      findBanned(JSON.stringify(observed)).length === 0,
      JSON.stringify(findBanned(JSON.stringify(observed))),
    );
    state = await ui.state();
    check(
      'final presets/params state contains no banned Web-only labels',
      findBannedInJson(state).length === 0,
      JSON.stringify(findBannedInJson(state)),
    );
  },
};
