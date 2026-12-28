'use strict';

const fs = require('node:fs');
const path = require('node:path');

const { ensureFfmpegConfigured } = require('../helpers/api');
const { findBanned } = require('../helpers/banned');
const { ROUTES, routeFileName } = require('../helpers/routes');
const { PAGE_SWEEP_ABORT_PATTERNS } = require('../helpers/network');

const E2E_MARKER = '__ffmpegfreeuiE2E';
const SHELL_MARKER = '__ffmpegfreeuiWeb';
const NARROW_ROUTES = [
  'start',
  'queue',
  'preset-panel/overview',
  'tools/quality',
  'probe',
  'settings/interface',
];

function listFiles(dir) {
  const files = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) files.push(...listFiles(full));
    else if (entry.isFile()) files.push(full);
  }
  return files;
}

module.exports = {
  name: 'prod-smoke',
  phase: 'prod',
  order: 10,
  // Deep-link reloads abort the open EventSource and may abort an in-flight GET.
  // The FFmpeg page's read-only scan POST is also cancelled when leaving it.
  allowedRequestFailures: [...PAGE_SWEEP_ABORT_PATTERNS],
  async run(ctx) {
    const { ui, api, page, context, check, step, baseUrl, config } = ctx;
    const prodDist = ctx.prodDist || path.join(ctx.repoRoot, 'web', 'dist');
    check(
      'production dist exists',
      fs.existsSync(path.join(prodDist, 'index.html')),
      prodDist,
    );

    step('production bundle and browser expose no e2e hook');
    const files = listFiles(prodDist);
    check('production dist contains built files', files.length > 0, `${files.length} files`);
    const markerHits = files.filter((file) => fs.readFileSync(file).includes(E2E_MARKER));
    check(
      'production bundle contains no e2e hook marker',
      markerHits.length === 0,
      markerHits.map((file) => path.relative(prodDist, file)).join(','),
    );
    const shellHits = files.filter((file) => fs.readFileSync(file).includes(SHELL_MARKER));
    check(
      'production bundle contains the browser boot shell',
      shellHits.length > 0,
      shellHits.map((file) => path.relative(prodDist, file)).join(','),
    );

    step('API login cookie and FFmpeg fixture configuration');
    const apiLogin = await api.login(ctx.password);
    check(
      'API login succeeds',
      apiLogin.status === 200 && Boolean(apiLogin.json && apiLogin.json.csrf_token),
      `${apiLogin.status} csrf_present=${Boolean(apiLogin.json && apiLogin.json.csrf_token)}`,
    );
    const ffmpeg = await ensureFfmpegConfigured(api, ctx.ffmpegDir);
    check(
      'FFmpeg fixture is assigned to all seven Web feature slots',
      ffmpeg.configured === true,
      JSON.stringify(ffmpeg.state.feature_assignments || {}),
    );
    const sessionCookie = api.sessionCookie();
    check(
      'API login returns a session cookie',
      Boolean(sessionCookie),
      sessionCookie ? 'present' : 'missing',
    );
    await context.addCookies([{
      name: 'ffmpegfreeui_session',
      value: sessionCookie,
      url: baseUrl,
      httpOnly: true,
      sameSite: 'Strict',
    }]);

    const openRoute = async (entry) => {
      await page.goto(`${baseUrl}/?page=${entry.route}`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await page.waitForFunction(
        ({ title }) => {
          const current = document.title || '';
          return current.startsWith(`${title} — `) && current.endsWith(' WebUI');
        },
        { title: entry.title },
        { timeout: config.startupTimeoutMs, polling: config.pollIntervalMs },
      );
      await ui.waitForFrames(2);
      return {
        title: await page.title(),
        urlPage: await page.evaluate(() => new URLSearchParams(location.search).get('page')),
        health: await ui.bootHealth(),
        domText: await page.evaluate(() => document.body.innerText || ''),
      };
    };

    step('deep-linked pages render from the production bundle');
    let index = 0;
    for (const entry of ROUTES) {
      index += 1;
      const result = await openRoute(entry);
      check(
        `prod ${entry.route}: tab title shows "${entry.title}"`,
        result.title.startsWith(`${entry.title} — `) && result.title.endsWith(' WebUI'),
        result.title,
      );
      check(
        `prod ${entry.route}: deep link stays in the URL`,
        result.urlPage === entry.route,
        `${result.urlPage}`,
      );
      check(
        `prod ${entry.route}: page exposes no e2e hook`,
        result.health.e2ePresent === false,
        JSON.stringify(result.health),
      );
      check(
        `prod ${entry.route}: boot is healthy`,
        result.health.hasWeb
          && result.health.panicked === false
          && result.health.bootError === null
          && result.health.bootStatusHidden === true,
        JSON.stringify(result.health),
      );
      check(
        `prod ${entry.route}: visible DOM text has no banned Web-only labels`,
        findBanned(result.domText).length === 0,
        JSON.stringify(findBanned(result.domText)),
      );
      await ui.shot(`prod/${String(index).padStart(2, '0')}-${routeFileName(entry.route)}`);
    }
    step('removed player deep link falls back silently to the default page');
    await page.goto(`${baseUrl}/?page=player`, {
      waitUntil: 'load',
      timeout: config.navigationTimeoutMs,
    });
    await page.waitForFunction(
      () => {
        const title = document.title || '';
        return (title.startsWith('起始页面 — ') || title.startsWith('编码队列 — '))
          && title.endsWith(' WebUI');
      },
      undefined,
      { timeout: config.startupTimeoutMs, polling: config.pollIntervalMs },
    );
    await ui.waitForFrames(2);
    const fallbackTitle = await page.title();
    const fallbackPage = await page.evaluate(() => ({
      queryPage: new URLSearchParams(location.search).get('page'),
      domText: document.body ? (document.body.innerText || '') : '',
    }));
    const fallbackHealth = await ui.bootHealth();
    const fallbackExpectedTitle = fallbackPage.queryPage === 'queue' ? '编码队列' : '起始页面';
    check(
      'prod ?page=player silently falls back to start/queue without player UI or banned labels',
      ['start', 'queue'].includes(fallbackPage.queryPage)
        && fallbackTitle.startsWith(`${fallbackExpectedTitle} — `)
        && fallbackTitle.endsWith(' WebUI')
        && fallbackHealth.hasWeb === true
        && fallbackHealth.e2ePresent === false
        && fallbackHealth.panicked === false
        && fallbackHealth.bootError === null
        && findBanned(fallbackPage.domText).length === 0
        && findBanned(fallbackTitle).length === 0,
      JSON.stringify({
        title: fallbackTitle,
        queryPage: fallbackPage.queryPage,
        health: fallbackHealth,
        banned: findBanned(fallbackPage.domText),
      }),
    );
    const finalHealth = await ui.bootHealth();
    check(
      'production boot stays free of the e2e hook after all deep links',
      finalHealth.hasWeb && finalHealth.e2ePresent === false && finalHealth.panicked === false,
      JSON.stringify(finalHealth),
    );

    step('narrow viewport pages stay healthy');
    const routeByPath = new Map(ROUTES.map((entry) => [entry.route, entry]));
    for (const viewport of config.narrowViewports) {
      await page.setViewportSize(viewport);
      for (const route of NARROW_ROUTES) {
        const entry = routeByPath.get(route);
        const result = await openRoute(entry);
        check(
          `prod narrow ${viewport.width}px ${route}: page renders`,
          result.title.startsWith(`${entry.title} — `) && result.urlPage === route,
          `${result.title} / ${result.urlPage}`,
        );
        check(
          `prod narrow ${viewport.width}px ${route}: boot is healthy without the e2e hook`,
          result.health.hasWeb
            && result.health.panicked === false
            && result.health.bootError === null
            && result.health.e2ePresent === false,
          JSON.stringify(result.health),
        );
        await ui.shot(`prod/narrow-${viewport.width}-${routeFileName(route)}`);
      }
    }
    await page.setViewportSize(config.viewport);

    step('production artifact constraint audit');
    const artifact = ctx.constraints.run(['--artifact', prodDist], 'artifact');
    const artifactLine = artifact.output
      .split(/\r?\n/)
      .find((line) => line.startsWith('RESULT:') && line.includes('(artifact:'));
    check(
      'production bundle artifact audit passes',
      artifact.status === 0 && Boolean(artifactLine) && artifactLine.includes('PASS'),
      `status=${artifact.status} ${artifactLine || artifact.output.slice(-200)}`,
    );
  },
};
