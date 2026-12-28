'use strict';

const path = require('node:path');

const { waitForLoginPage, loginViaUi } = require('../helpers/flows');
const { ensureFfmpegConfigured } = require('../helpers/api');
const { findBanned, findBannedInJson } = require('../helpers/banned');
const { ROUTES, routeFileName } = require('../helpers/routes');
const { NAVIGATION_ABORT_PATTERNS } = require('../helpers/network');

const FORBIDDEN_ANCHOR = /^(window\.|titlebar\.|quit\.|exit\.|service[-_.]?stop|minimi|maximi|topbar\.(close|exit|quit|stop|minimize|maximize))/i;

function resultLine(output, section) {
  const line = output
    .split(/\r?\n/)
    .find((candidate) => candidate.startsWith('RESULT:') && candidate.includes(`(${section}:`));
  return line || '';
}

function allowlistHits(result, allowed) {
  return Boolean(
    result
    && result.includes('PASS')
    && result.includes('未处理残留 0')
    && result.includes(`已记录允许 ${allowed}`)
    && result.includes('允许列表未命中 0')
    && result.includes('允许列表错误 0'),
  );
}

module.exports = {
  name: 'no-web-labels',
  phase: 'e2e',
  order: 100,
  // The first unauthenticated visit checks /auth/session (401) to show the login page.
  allowedConsoleErrors: [/status of 401\b/],
  // Deep-link reloads abort the open EventSource and may abort an in-flight GET.
  allowedRequestFailures: [...NAVIGATION_ABORT_PATTERNS],
  async run(ctx) {
    const { ui, api, page, check, step, baseUrl, config } = ctx;

    step('login page and FFmpeg fixture setup');
    await page.goto(`${baseUrl}/?page=start`, { waitUntil: 'load', timeout: config.navigationTimeoutMs });
    await waitForLoginPage(ui);
    let state = await ui.state();
    check(
      'login page state has no banned Web-only labels',
      findBannedInJson(state).length === 0,
      JSON.stringify(findBannedInJson(state)),
    );
    const loginDom = await page.evaluate(() => document.body.innerText || '');
    check(
      'login page visible DOM text has no banned Web-only labels',
      findBanned(loginDom).length === 0,
      JSON.stringify(findBanned(loginDom)),
    );

    const apiLogin = await api.login(ctx.password);
    check(
      'API login succeeds for fixture setup',
      apiLogin.status === 200,
      `${apiLogin.status} csrf_present=${Boolean(apiLogin.json && apiLogin.json.csrf_token)}`,
    );
    const ffmpeg = await ensureFfmpegConfigured(api, ctx.ffmpegDir);
    check(
      'FFmpeg fixture is assigned to all seven Web feature slots',
      ffmpeg.configured === true,
      JSON.stringify(ffmpeg.state.feature_assignments || {}),
    );
    await loginViaUi(ui, ctx.password, { expectRoute: 'start' });
    state = await ui.state();
    const requiredPorts = [
      'browser_ops',
      'queue_bridge',
      'settings',
      'ffmpeg',
      'files',
      'presets',
      'probe',
      'monitor',
      'benchmark',
    ];
    check(
      'all browser-side ports are installed after login',
      Boolean(state.ports) && requiredPorts.every((name) => state.ports[name] === true),
      JSON.stringify(state.ports),
    );

    step('page sweep: state, DOM and notifications carry no banned labels');
    const observedNotices = new Map();
    const keepNotices = async () => {
      for (const notice of await ui.observedNotices()) {
        observedNotices.set(`${notice.level}\u0000${notice.text}`, notice);
      }
    };
    await keepNotices();

    let index = 0;
    for (const entry of ROUTES) {
      index += 1;
      await page.goto(`${baseUrl}/?page=${entry.route}`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      state = await ui.waitForState(
        (value) => Boolean(
          value
          && value.view === 'app'
          && value.auth
          && value.auth.authenticated === true
          && value.route === entry.route,
        ),
        { message: `page ${entry.route} did not render` },
      );
      await ui.waitForFrames(2);
      await ui.waitForState(
        (value) => Boolean(value && value.pending && value.pending.refresh === false),
        { message: `initial refresh did not settle on ${entry.route}` },
      );
      if (entry.route === 'settings/ffmpeg-versions') {
        // Wait for the fixture scan triggered by this page so leaving it does
        // not abort an in-flight POST and the screenshot shows the results.
        state = await ui.waitForState(
          (value) => Boolean(
            value
            && value.ffmpeg
            && value.ffmpeg.capabilities
            && value.ffmpeg.capabilities.loaded === true
            && value.ffmpeg.scan
            && value.ffmpeg.scan.scanning === false
            && Array.isArray(value.ffmpeg.scan.entries)
            && value.ffmpeg.scan.entries.length > 0,
          ),
          { message: 'FFmpeg version scan did not complete on settings/ffmpeg-versions' },
        );
      } else if (entry.route.startsWith('settings/')) {
        state = await ui.waitForState(
          (value) => Boolean(value && value.ffmpeg && value.ffmpeg.capabilities && value.ffmpeg.capabilities.loaded === true),
          { message: `FFmpeg state did not load on ${entry.route}` },
        );
      } else if (entry.route.startsWith('tools/')) {
        state = await ui.waitForState(
          (value) => Boolean(value && value.tools && value.tools.capabilities && value.tools.capabilities.loaded === true),
          { message: `tool capabilities did not load on ${entry.route}` },
        );
      }
      await keepNotices();
      const [controls, domText, title, health] = await Promise.all([
        ui.controls(),
        page.evaluate(() => document.body.innerText || ''),
        page.title(),
        ui.bootHealth(),
      ]);
      const stateBanned = findBannedInJson(state);
      const domBanned = findBanned(domText);
      const titleBanned = findBanned(title);
      check(
        `page ${entry.route}: state has no banned Web-only labels`,
        stateBanned.length === 0,
        JSON.stringify(stateBanned),
      );
      check(
        `page ${entry.route}: DOM and title have no banned Web-only labels`,
        domBanned.length === 0 && titleBanned.length === 0,
        JSON.stringify({ domBanned, titleBanned }),
      );
      const badAnchors = controls
        .map((control) => control.name)
        .filter((name) => FORBIDDEN_ANCHOR.test(name));
      check(
        `page ${entry.route}: no window/exit/service-stop anchors`,
        badAnchors.length === 0,
        badAnchors.join(','),
      );
      if (entry.route === 'prepare') {
        const prepareAnchorNames = controls.map((control) => control.name);
        const removedPrepareAnchors = prepareAnchorNames.filter((name) => (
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
          'prepare page: only the native toolbar/table/hint layout, no Web-only preset/auto-start/result controls or text',
          removedPrepareAnchors.length === 0
            && !!state.prepare
            && Object.keys(state.prepare).sort().join(',') === 'files,files_detail'
            && !JSON.stringify(state.prepare).includes('选择已保存预设')
            && !JSON.stringify(state.prepare).includes('该来源没有已保存预设')
            && !JSON.stringify(state.prepare).includes('允许自动开始')
            && findBannedInJson(state.prepare).length === 0,
          JSON.stringify({ removedPrepareAnchors, prepareKeys: state.prepare ? Object.keys(state.prepare) : null }),
        );
      }
      check(
        `page ${entry.route}: boot is healthy`,
        health.hasWeb
          && health.panicked === false
          && health.bootError === null
          && health.e2ePresent === true,
        JSON.stringify(health),
      );
      await ui.shot(`e2e/no-web-labels/${String(index).padStart(2, '0')}-${routeFileName(entry.route)}`);
    }
    await keepNotices();
    const noticeList = [...observedNotices.values()];
    check(
      'notifications observed during the page sweep have no banned Web-only labels',
      findBanned(JSON.stringify(noticeList)).length === 0,
      JSON.stringify({ banned: findBanned(JSON.stringify(noticeList)), notices: noticeList.slice(0, 8) }),
    );

    step('removed player deep link falls back silently to the default page');
    const noticesBeforeFallback = (await ui.observedNotices()).length;
    await page.goto(`${baseUrl}/?page=player`, {
      waitUntil: 'load',
      timeout: config.navigationTimeoutMs,
    });
    const fallbackState = await ui.waitForState(
      (value) => Boolean(
        value
          && value.view === 'app'
          && value.auth
          && value.auth.authenticated === true
          && ['start', 'queue'].includes(value.route),
      ),
      { timeout: 30000, message: '?page=player did not fall back to the default page' },
    );
    await ui.waitForFrames(2);
    const fallbackPage = await page.evaluate(() => ({
      queryPage: new URLSearchParams(location.search).get('page'),
      domText: document.body ? (document.body.innerText || '') : '',
    }));
    const fallbackTitle = await page.title();
    const fallbackControls = (await ui.controls()).map((control) => control.name);
    const fallbackNotices = (await ui.observedNotices()).slice(noticesBeforeFallback);
    const fallbackExpectedTitle = fallbackState.route === 'start' ? '起始页面' : '编码队列';
    check(
      '?page=player silently falls back to the default page without player UI or Web-only labels',
      ['start', 'queue'].includes(fallbackState.route)
        && fallbackPage.queryPage === fallbackState.route
        && fallbackTitle.startsWith(`${fallbackExpectedTitle} — `)
        && fallbackTitle.endsWith(' WebUI')
        && !fallbackControls.some((name) => name === 'player.open' || name === 'player.close' || name.startsWith('player.'))
        && findBannedInJson(fallbackState).length === 0
        && findBanned(fallbackPage.domText).length === 0
        && findBanned(fallbackTitle).length === 0
        && !fallbackNotices.some((notice) => /调试播放器|未知页面|无法.*页面|无效.*页面/.test(
          String(notice && notice.text ? notice.text : notice),
        )),
      JSON.stringify({
        route: fallbackState.route,
        queryPage: fallbackPage.queryPage,
        title: fallbackTitle,
        playerControls: fallbackControls.filter((name) => name.startsWith('player.')),
        banned: findBannedInJson(fallbackState),
        notices: fallbackNotices.slice(-5),
      }),
    );

    step('source and artifact constraint audits');
    const all = ctx.constraints.run(['--all'], 'all');
    check(
      'check-webui-constraints.py --all exits 0',
      all.status === 0,
      `status=${all.status} signal=${all.signal || ''} log=${all.logPath}`,
    );
    const wasmSource = resultLine(all.output, 'wasm-source');
    const shell = resultLine(all.output, 'shell');
    const webLabels = resultLine(all.output, 'web-labels');
    const uiReuse = resultLine(all.output, 'ui-reuse');
    check(
      'source audit results contain all four PASS sections',
      [wasmSource, shell, webLabels, uiReuse].every((line) => Boolean(line) && line.includes('PASS')),
      JSON.stringify({ wasmSource, shell, webLabels, uiReuse }),
    );
    check(
      'web-labels audit passes with no allowlist entries',
      allowlistHits(webLabels, 0),
      webLabels || 'missing web-labels result',
    );
    check(
      'ui-reuse audit passes with no allowlist entries',
      allowlistHits(uiReuse, 0),
      uiReuse || 'missing ui-reuse result',
    );
    check(
      'shell audit passes without stale or invalid allowlist entries',
      Boolean(shell)
        && shell.includes('PASS')
        && shell.includes('未处理残留 0')
        && shell.includes('允许列表未命中 0')
        && shell.includes('允许列表错误 0'),
      shell || 'missing shell result',
    );
    check(
      'wasm-source audit passes without stale or invalid allowlist entries',
      Boolean(wasmSource)
        && wasmSource.includes('PASS')
        && wasmSource.includes('未处理残留 0')
        && wasmSource.includes('允许列表未命中 0')
        && wasmSource.includes('允许列表错误 0'),
      wasmSource || 'missing wasm-source result',
    );
    const auditLines = all.output.split(/\r?\n/);
    const allowedLines = auditLines.filter((line) => line.trim().startsWith('ALLOWED '));
    check(
      'every remaining audit allowlist entry records an owning task label and a reason',
      allowedLines.every((line) => line.includes(' task=') && line.includes(' reason=')),
      JSON.stringify({ count: allowedLines.length, sample: allowedLines.slice(0, 3) }),
    );
    const badAllowlistLines = auditLines.filter(
      (line) => line.includes('STALE-ALLOWLIST') || line.includes('ALLOWLIST-ERROR'),
    );
    check(
      'constraint audit output has no stale or invalid allowlist markers',
      badAllowlistLines.length === 0,
      JSON.stringify(badAllowlistLines.slice(0, 5)),
    );

    const e2eDist = ctx.e2eDist || path.join(ctx.repoRoot, 'web', 'dist-e2e');
    const artifact = ctx.constraints.run(['--artifact-e2e', e2eDist], 'artifact-e2e');
    const artifactResult = resultLine(artifact.output, 'artifact-e2e');
    check(
      'e2e bundle artifact audit passes',
      artifact.status === 0 && Boolean(artifactResult) && artifactResult.includes('PASS'),
      `status=${artifact.status} ${artifactResult || artifact.output.slice(-200)}`,
    );
  },
};
