'use strict';

const { waitForLoginPage, loginViaUi, logoutViaUi } = require('../helpers/flows');
const { ApiClient, ensureFfmpegConfigured, enqueuePendingTask, waitFor } = require('../helpers/api');
const { findBanned, findBannedInJson } = require('../helpers/banned');
const { EVENTSOURCE_ABORT_PATTERN } = require('../helpers/network');

const DRAFT_PRESET_NAME = 'session-expiry-draft-preset';
const WRONG_PASSWORD = 'not-the-service-password';

// Window/app-exit/service-stop anchors must never be recorded by the browser
// shell. Other pages may legitimately have dialogs or close buttons, so match
// only shell-level prefixes and the top bar.
const FORBIDDEN_ANCHOR = /^(window\.|titlebar\.|quit\.|exit\.|service[-_.]?stop|minimi|maximi|topbar\.(close|exit|quit|stop|minimize|maximize))/i;

function anchorNames(controls) {
  return controls.map((entry) => entry.name);
}

module.exports = {
  name: 'login-session',
  phase: 'e2e',
  order: 9000,
  // Wrong-password and rate-limited form submissions produce expected network
  // console entries for 401/429. Everything else must stay clean.
  allowedConsoleErrors: [/status of 401\b/, /status of 429\b/],
  // Logout and 401 expiry intentionally close the shell's EventSource.
  allowedRequestFailures: [EVENTSOURCE_ABORT_PATTERN],
  async run(ctx) {
    const { ui, api, page, context, check, step, baseUrl } = ctx;
    const timeout = ctx.config.navigationTimeoutMs;

    step('unauthenticated: only the login page is visible');
    await page.goto(`${baseUrl}/?page=queue`, { waitUntil: 'load', timeout });
    await waitForLoginPage(ui);
    let state = await ui.state();
    check(
      'unauthenticated view is login after the session check',
      state.view === 'login' && state.auth.session_checked === true,
      JSON.stringify(state.auth),
    );
    check(
      'the queue deep link is kept for after login',
      state.route === 'queue' && state.page === 'queue',
      `${state.page}/${state.route}`,
    );
    let names = anchorNames(await ui.controls());
    check(
      'unauthenticated page records only the login controls',
      names.length === 2 && names.includes('login.password') && names.includes('login.submit'),
      names.join(','),
    );
    check(
      'unauthenticated page records no navigation or top bar anchors',
      !names.some((name) => name.startsWith('nav.') || name.startsWith('topbar.')),
      names.join(','),
    );
    const loginHealth = await ui.bootHealth();
    check(
      'login page boot is healthy (no Rust panic or boot overlay)',
      loginHealth.hasWeb
        && loginHealth.panicked === false
        && loginHealth.bootError === null
        && loginHealth.bootStatusHidden === true,
      JSON.stringify(loginHealth),
    );
    check(
      'login page state has no banned Web-only labels',
      findBannedInJson(state).length === 0,
      JSON.stringify(findBannedInJson(state)),
    );
    await ui.shot('e2e/login-01-page');

    step('Tab onto the login controls paints no focus ring while keyboard focus still moves');
    await ui.waitForControl('login.password');
    await ui.waitForControl('login.submit');
    await ui.waitForFrames(4);
    await page.mouse.click(100, 900);
    await ui.waitForFrames(4);
    const loginInputBefore = await ui.controlSnapshot('login.password');
    await page.keyboard.press('Tab');
    await ui.waitForFrames(6);
    const loginInputRing = await ui.blueRingPixels('login.password', { baseline: loginInputBefore });
    check(
      'Tab onto the login password input paints no focus ring (blue or neutral)',
      loginInputRing.outsideBlue === 0 && loginInputRing.changedOutside === 0,
      JSON.stringify(loginInputRing),
    );
    const loginSubmitBefore = await ui.controlSnapshot('login.submit');
    await page.keyboard.press('Tab');
    await ui.waitForFrames(6);
    const loginSubmitRing = await ui.blueRingPixels('login.submit', { baseline: loginSubmitBefore });
    check(
      'Tab onto the login button paints no focus ring (blue or neutral)',
      loginSubmitRing.outsideBlue === 0 && loginSubmitRing.changedOutside === 0,
      JSON.stringify(loginSubmitRing),
    );

    step('configure the host FFmpeg fixture before signing in');
    const apiLogin = await api.login(ctx.password);
    check(
      'API login succeeds with the same password',
      apiLogin.status === 200 && Boolean(apiLogin.json && apiLogin.json.csrf_token),
      `${apiLogin.status} csrf_present=${Boolean(apiLogin.json && apiLogin.json.csrf_token)}`,
    );
    const ffmpeg = await ensureFfmpegConfigured(api, ctx.ffmpegDir);
    check(
      'FFmpeg fixture is assigned to all seven Web feature slots',
      ffmpeg.configured === true,
      JSON.stringify(ffmpeg.state.feature_assignments || {}),
    );

    step('wrong password shows the server error on the login form');
    await ui.typeIntoControl('login.password', WRONG_PASSWORD);
    await ui.clickControl('login.submit');
    state = await ui.waitForState(
      (value) => Boolean(
        value
        && value.view === 'login'
        && value.auth
        && typeof value.auth.error === 'string'
        && value.auth.error.includes('invalid_credentials'),
      ),
      { message: 'wrong password did not surface invalid_credentials' },
    );
    check(
      'wrong password error carries the server Chinese message',
      state.auth.error.includes('密码错误'),
      state.auth.error,
    );
    check('wrong password keeps the login view', state.view === 'login', state.view);
    names = anchorNames(await ui.controls());
    check(
      'wrong password still records only login controls',
      names.length === 2
        && names.includes('login.password')
        && names.includes('login.submit')
        && !names.some((name) => name.startsWith('nav.') || name.startsWith('topbar.')),
      names.join(','),
    );
    check(
      'wrong password state has no banned Web-only labels',
      findBannedInJson(state).length === 0,
      JSON.stringify(findBannedInJson(state)),
    );
    await ui.shot('e2e/login-02-wrong-password');

    step('correct password opens the app on the deep-linked queue page');
    state = await loginViaUi(ui, ctx.password, { expectRoute: 'queue' });
    check(
      'login keeps the queue deep link',
      state.route === 'queue' && state.page === 'queue',
      `${state.page}/${state.route}`,
    );
    check(
      'login opens SSE and installs the queue bridge',
      state.sse_status === 'open' && state.ports.queue_bridge === true,
      JSON.stringify({ sse: state.sse_status, ports: state.ports }),
    );
    names = anchorNames(await ui.controls());
    check(
      'app shell records the top bar and navigation anchors',
      ['topbar.refresh', 'topbar.reconnect', 'topbar.logout', 'nav.start', 'nav.queue', 'nav.prepare'].every(
        (name) => names.includes(name),
      ),
      names.join(','),
    );
    check(
      'app shell records no window/exit/service-stop anchors',
      !names.some((name) => FORBIDDEN_ANCHOR.test(name)),
      names.join(','),
    );
    check(
      'app state has no banned Web-only labels',
      findBannedInJson(state).length === 0,
      JSON.stringify(findBannedInJson(state)),
    );
    await ui.shot('e2e/login-03-queue');

    step('enqueue one pending task via the API');
    const task = await enqueuePendingTask(api, ctx.mediaDir);
    check(
      'pending task appears in the server queue',
      Boolean(task && task.id) && task.state === 'pending',
      JSON.stringify({ id: task && task.id, state: task && task.state, input: task && task.input }),
    );
    await ui.clickControl('topbar.refresh');
    state = await ui.waitForState(
      (value) => Boolean(
        value
        && value.queue_summary
        && value.queue_summary.loaded === true
        && value.queue_summary.count >= 1
        && value.queue_summary.error === null,
      ),
      { message: 'the queue page did not refresh the pending task' },
    );
    check(
      'the UI queue shows the pending task without an error',
      state.queue_summary.count >= 1 && state.queue_summary.error === null,
      JSON.stringify(state.queue_summary),
    );

    step('shell pages expose no window, exit or service-stop controls');
    await ui.clickControl('nav.settings');
    state = await ui.waitForState(
      (value) => Boolean(value && value.view === 'app' && value.route === 'settings/interface'),
      { message: 'settings page did not open' },
    );
    await ui.waitForControl('settings.tab.interface');
    names = anchorNames(await ui.controls());
    check(
      'settings page records no window/exit/service-stop anchors',
      !names.some((name) => FORBIDDEN_ANCHOR.test(name)),
      names.join(','),
    );
    check(
      'settings page records no window/titlebar setting anchors',
      !names.some((name) => /window_chrome|titlebar|close_behavior/i.test(name)),
      names.filter((name) => /window|titlebar|close/i.test(name)).join(','),
    );
    await ui.shot('e2e/login-04-settings');
    await ui.clickControl('nav.about');
    state = await ui.waitForState(
      (value) => Boolean(value && value.view === 'app' && value.route === 'about'),
      { message: 'about page did not open' },
    );
    await ui.waitForControl('about.overview');
    names = anchorNames(await ui.controls());
    check(
      'about page records no window/exit/service-stop anchors',
      !names.some((name) => FORBIDDEN_ANCHOR.test(name)),
      names.join(','),
    );
    await ui.shot('e2e/login-05-about');

    step('CSRF is enforced for browser-style API mutations');
    const noCsrf = await api.request('POST', '/api/v1/queue/actions', {
      body: { action: 'pause', ids: ['missing-e2e-task'] },
      csrf: 'omit',
    });
    check(
      'a mutation without X-CSRF-Token is 403 csrf_failed',
      noCsrf.status === 403 && noCsrf.json && noCsrf.json.error && noCsrf.json.error.code === 'csrf_failed',
      `${noCsrf.status} ${noCsrf.text.slice(0, 200)}`,
    );
    const wrongCsrf = await api.request('POST', '/api/v1/queue/actions', {
      body: { action: 'pause', ids: ['missing-e2e-task'] },
      csrf: 'wrong',
    });
    check(
      'a mutation with a wrong X-CSRF-Token is 403 csrf_failed',
      wrongCsrf.status === 403 && wrongCsrf.json && wrongCsrf.json.error && wrongCsrf.json.error.code === 'csrf_failed',
      `${wrongCsrf.status} ${wrongCsrf.text.slice(0, 200)}`,
    );
    const okCsrf = await api.request('POST', '/api/v1/queue/actions', {
      body: { action: 'pause', ids: ['missing-e2e-task'] },
    });
    check(
      'a mutation with the session CSRF token reaches the handler',
      okCsrf.status === 200 && okCsrf.json && okCsrf.json.accepted === 1,
      `${okCsrf.status} ${okCsrf.text.slice(0, 200)}`,
    );
    const anonymous = new ApiClient(baseUrl);
    const anonymousQueue = await anonymous.request('GET', '/api/v1/queue');
    check(
      'an unauthenticated queue API call is 401 unauthenticated',
      anonymousQueue.status === 401
        && anonymousQueue.json
        && anonymousQueue.json.error
        && anonymousQueue.json.error.code === 'unauthenticated',
      `${anonymousQueue.status} ${anonymousQueue.text.slice(0, 200)}`,
    );

    step('session expiry returns to login and keeps in-memory input');
    await ui.clickControl('nav.preset-panel');
    state = await ui.waitForState(
      (value) => Boolean(value && value.view === 'app' && value.route === 'preset-panel/overview'),
      { message: 'preset panel did not open' },
    );
    await ui.clickControl('subnav.预设管理');
    state = await ui.waitForState(
      (value) => Boolean(value && value.view === 'app' && value.route === 'preset-panel/manager'),
      { message: 'preset manager did not open' },
    );
    state = await ui.state();
    if (!state.preset_manager || state.preset_manager.source !== 'User') {
      await ui.waitForControl('preset.sources');
      await ui.clickControl('preset.sources');
      await ui.waitForControl('preset.sources.user');
      await ui.clickControl('preset.sources.user');
      state = await ui.waitForState(
        (value) => Boolean(value && value.preset_manager && value.preset_manager.source === 'User'),
        { message: 'preset source did not switch to user presets' },
      );
    }
    await ui.waitForControl('preset.name');
    await ui.typeIntoControl('preset.name', DRAFT_PRESET_NAME);
    state = await ui.waitForState(
      (value) => Boolean(
        value
        && value.preset_manager
        && value.preset_manager.name_input === DRAFT_PRESET_NAME,
      ),
      { message: 'preset name input did not record the typed draft' },
    );
    check(
      'preset manager keeps the typed draft before expiry',
      state.preset_manager.name_input === DRAFT_PRESET_NAME && state.preset_manager.source === 'User',
      JSON.stringify({ source: state.preset_manager.source, name: state.preset_manager.name_input }),
    );
    await ui.shot('e2e/login-06-manager-draft');

    const csrf = await page.evaluate(async () => {
      const response = await fetch('/api/v1/auth/session', { credentials: 'include' });
      if (!response.ok) return null;
      const data = await response.json();
      return data.csrf_token || null;
    });
    const cookies = await context.cookies(baseUrl);
    const session = cookies.find((cookie) => cookie.name === 'ffmpegfreeui_session');
    check(
      'the browser holds a session cookie and CSRF token',
      Boolean(csrf) && Boolean(session && session.value),
      JSON.stringify({ csrf: Boolean(csrf), cookie: Boolean(session) }),
    );
    const invalidated = await fetch(`${baseUrl}/api/v1/auth/logout`, {
      method: 'POST',
      headers: {
        'Content-Type': 'application/json',
        Cookie: `ffmpegfreeui_session=${session.value}`,
        'X-CSRF-Token': csrf,
      },
      body: '{}',
    });
    check(
      'server-side session invalidation returns 204 (the browser keeps the stale cookie)',
      invalidated.status === 204,
      String(invalidated.status),
    );
    // The shell may already have detected the expired session through its
    // background queue refresh before this click; accept either path, but keep
    // the same expired-session assertions below.
    let expiryPath = 'auto-detected';
    const beforeExpiry = await ui.state();
    if (beforeExpiry && beforeExpiry.view !== 'login') {
      const target = (await ui.controls()).find((entry) => entry.name === 'topbar.refresh');
      if (target) {
        // Click the already-recorded refresh rect directly: a background 401 may
        // switch the shell to login while a settle/wait helper is polling.
        const info = await page.evaluate(() => {
          const canvas = document.getElementById('the_canvas_id');
          const rect = canvas.getBoundingClientRect();
          return { left: rect.left, top: rect.top, dpr: window.devicePixelRatio || 1 };
        });
        const ppp = beforeExpiry.pixels_per_point ? beforeExpiry.pixels_per_point : info.dpr;
        const zoom = ppp / info.dpr;
        const [minX, minY, maxX, maxY] = target.rect;
        await page.mouse.click(
          info.left + ((minX + maxX) / 2) * zoom,
          info.top + ((minY + maxY) / 2) * zoom,
        );
        expiryPath = 'refresh-click';
      }
    }
    state = await ui.waitForState(
      (value) => Boolean(
        value
        && value.view === 'login'
        && value.auth
        && value.auth.session_checked === true,
      ),
      { message: 'expired session did not return to the login page' },
    );
    check(
      'expired session returns to the login view with the server error',
      state.view === 'login'
        && typeof state.auth.error === 'string'
        && state.auth.error.includes('会话已失效'),
      JSON.stringify({ auth: state.auth, expiryPath }),
    );
    check(
      'in-memory preset name draft and source survive session expiry',
      Boolean(
        state.preset_manager
        && state.preset_manager.name_input === DRAFT_PRESET_NAME
        && state.preset_manager.source === 'User',
      ),
      JSON.stringify(state.preset_manager),
    );
    check(
      'the current page route survives session expiry',
      state.route === 'preset-panel/manager' && state.page === 'preset-panel/manager',
      `${state.page}/${state.route}`,
    );
    names = anchorNames(await ui.controls());
    check(
      'expired session records only login controls',
      names.length === 2 && names.includes('login.password') && names.includes('login.submit'),
      names.join(','),
    );
    const expiredNotice = await waitFor(async () => {
      const notices = await ui.observedNotices();
      return notices.find((notice) => typeof notice.text === 'string' && notice.text.includes('登录已过期')) || null;
    }, { timeout: 5000, message: 'the expired-session notice was not observed' });
    check(
      'expired session shows the 登录已过期 notice',
      Boolean(expiredNotice),
      JSON.stringify(expiredNotice),
    );
    check(
      'expired-session notices and state have no banned Web-only labels',
      findBanned(JSON.stringify(expiredNotice)).length === 0 && findBannedInJson(state).length === 0,
      JSON.stringify({ notice: findBanned(JSON.stringify(expiredNotice)), state: findBannedInJson(state) }),
    );
    await ui.shot('e2e/login-07-session-expired');

    state = await loginViaUi(ui, ctx.password, { expectRoute: 'preset-panel/manager' });
    check(
      're-login restores the page and the in-memory preset draft',
      state.route === 'preset-panel/manager'
        && state.preset_manager
        && state.preset_manager.name_input === DRAFT_PRESET_NAME
        && state.preset_manager.source === 'User',
      JSON.stringify({ route: state.route, preset: state.preset_manager }),
    );
    await ui.shot('e2e/login-08-relogin-manager');

    step('logout ends only the browser session');
    state = await logoutViaUi(ui);
    check(
      'logout returns to the login view with only login controls',
      state.view === 'login'
        && anchorNames(await ui.controls()).length === 2,
      JSON.stringify({ view: state.view, route: state.route }),
    );
    check(
      'logout resets the page to start',
      state.route === 'start' && state.page === 'start',
      `${state.page}/${state.route}`,
    );
    const healthResponse = await fetch(`${baseUrl}/healthz`);
    check(
      'the service health endpoint stays reachable after logout',
      healthResponse.status === 200,
      String(healthResponse.status),
    );
    const queueAfterLogout = await api.request('GET', '/api/v1/queue');
    check(
      'the server queue stays reachable after logout',
      queueAfterLogout.status === 200
        && queueAfterLogout.json
        && queueAfterLogout.json.snapshot.tasks.length >= 1,
      JSON.stringify({
        status: queueAfterLogout.status,
        count: queueAfterLogout.json && queueAfterLogout.json.snapshot
          ? queueAfterLogout.json.snapshot.tasks.length
          : null,
      }),
    );
    await ui.shot('e2e/login-09-logged-out');

    state = await loginViaUi(ui, ctx.password, { expectRoute: 'start' });
    state = await ui.waitForState(
      (value) => Boolean(
        value
        && value.queue_summary
        && value.queue_summary.loaded === true
        && value.queue_summary.count >= 1,
      ),
      { message: 'the queue was not restored after re-login' },
    );
    check(
      're-login lands on start and restores the server queue',
      state.route === 'start' && state.queue_summary.count >= 1,
      JSON.stringify({ route: state.route, queue: state.queue_summary }),
    );
    await ui.shot('e2e/login-10-relogin-start');

    step('login rate limiting is surfaced on the login form');
    await logoutViaUi(ui);
    const wrongClient = new ApiClient(baseUrl);
    const wrongStatuses = [];
    for (let attempt = 0; attempt < 10; attempt += 1) {
      const response = await wrongClient.request('POST', '/api/v1/auth/login', {
        body: { password: `${WRONG_PASSWORD}-${attempt}` },
        csrf: 'omit',
      });
      wrongStatuses.push(response.status);
    }
    check(
      'ten wrong API logins are rejected with 401 before the limit',
      wrongStatuses.every((status) => status === 401),
      JSON.stringify(wrongStatuses),
    );
    await ui.typeIntoControl('login.password', WRONG_PASSWORD);
    await ui.clickControl('login.submit');
    state = await ui.waitForState(
      (value) => Boolean(
        value
        && value.view === 'login'
        && value.auth
        && typeof value.auth.error === 'string'
        && value.auth.error.includes('rate_limited'),
      ),
      { message: 'the rate limit was not surfaced on the login form' },
    );
    check(
      'rate-limited login shows the server Chinese message',
      state.auth.error.includes('请求过于频繁'),
      state.auth.error,
    );
    names = anchorNames(await ui.controls());
    check(
      'rate-limited login page still records only login controls',
      names.length === 2 && names.includes('login.password') && names.includes('login.submit'),
      names.join(','),
    );
    check(
      'rate-limited login state has no banned Web-only labels',
      findBannedInJson(state).length === 0,
      JSON.stringify(findBannedInJson(state)),
    );
    await ui.shot('e2e/login-11-rate-limited');
  },
};
