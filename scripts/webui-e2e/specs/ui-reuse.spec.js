'use strict';

const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const { waitForLoginPage, loginViaUi } = require('../helpers/flows');
const { ensureFfmpegConfigured } = require('../helpers/api');
const { runConstraints } = require('../helpers/constraints');
const { findBanned, findBannedInJson } = require('../helpers/banned');
const { PAGE_SWEEP_ABORT_PATTERNS } = require('../helpers/network');

// Native reference screenshots shipped in the public tree. The Web pages are
// compared at a coarse, automatable level (existence, viewport, non-blank
// content and dark-theme luminance) and assembled into a side-by-side review
// sheet; pixel-exact comparison is not meaningful because the native desktop
// window chrome, viewport and sample data differ.
const SCREENSHOT_CASES = [
  { name: 'start', route: 'start', native: 'page-start.png' },
  { name: 'queue', route: 'queue', native: 'page-queue.png', anchor: 'queue.menu' },
  { name: 'probe', route: 'probe', native: 'page-probe.png', anchor: 'probe.open' },
  { name: 'player', route: 'player', native: 'page-player.png', anchor: 'player.open' },
  { name: 'monitor', route: 'monitor', native: 'page-monitor.png', anchor: 'monitor.pause' },
  { name: 'tools-quality', route: 'tools/quality', native: 'tools-quality.png', anchor: 'tools.quality.start' },
  { name: 'tools-concat', route: 'tools/concat', native: 'tools-concat.png', anchor: 'tools.concat.add_files' },
  {
    name: 'settings-ffmpeg',
    route: 'settings/ffmpeg-versions',
    native: 'settings-ffmpeg-versions.png',
    anchor: 'ffmpeg.add_dir',
  },
];

// Runs after login and API setup; compares the native PNGs with the Web views.
const IMAGE_SCRIPT = String.raw`
import json
import sys
from pathlib import Path
from PIL import Image, ImageDraw, ImageStat

pairs = json.loads(sys.argv[1])
out_dir = Path(sys.argv[2])
out_dir.mkdir(parents=True, exist_ok=True)
results = []
row_height = 520

def scaled(image, height):
    width = max(1, round(image.width * height / image.height))
    return image.resize((width, height))

def label(draw, xy, text):
    draw.rectangle([xy[0], xy[1] - 14, xy[0] + max(80, len(text) * 7), xy[1] + 2], fill=(18, 18, 18))
    draw.text((xy[0] + 2, xy[1] - 13), text, fill=(230, 230, 230))

rows = []
for pair in pairs:
    native_path = Path(pair['native'])
    web_path = Path(pair['web'])
    entry = {
        'name': pair['name'],
        'native': str(native_path),
        'web': str(web_path),
        'native_exists': native_path.is_file(),
        'web_exists': web_path.is_file(),
    }
    if not entry['native_exists'] or not entry['web_exists']:
        results.append(entry)
        continue
    native = Image.open(native_path).convert('RGB')
    web = Image.open(web_path).convert('RGB')
    native_stat = ImageStat.Stat(native)
    web_stat = ImageStat.Stat(web)
    native_luma = sum(native_stat.mean) / 3.0
    web_luma = sum(web_stat.mean) / 3.0
    entry.update({
        'native_size': list(native.size),
        'web_size': list(web.size),
        'native_luma': round(native_luma, 2),
        'web_luma': round(web_luma, 2),
        'luma_diff': round(abs(native_luma - web_luma), 2),
        'native_std': round(sum(native_stat.stddev) / 3.0, 2),
        'web_std': round(sum(web_stat.stddev) / 3.0, 2),
        'native_dark': native_luma < 128.0,
        'web_dark': web_luma < 128.0,
        'web_nonblank': (sum(web_stat.stddev) / 3.0) > 5.0,
    })
    native_small = scaled(native, row_height)
    web_small = scaled(web, row_height)
    gap = 14
    compare = Image.new('RGB', (native_small.width + web_small.width + gap, row_height + 34), (18, 18, 18))
    draw = ImageDraw.Draw(compare)
    label(draw, (4, 16), f"native {Path(pair['native']).name}")
    label(draw, (native_small.width + gap + 4, 16), f"web {Path(pair['web']).name}")
    compare.paste(native_small, (0, 30))
    compare.paste(web_small, (native_small.width + gap, 30))
    compare.save(out_dir / f"compare-{pair['name']}.png")
    rows.append(compare)
    results.append(entry)

if rows:
    width = max(row.width for row in rows)
    height = sum(row.height for row in rows) + 8 * (len(rows) - 1)
    sheet = Image.new('RGB', (width, height), (18, 18, 18))
    offset = 0
    for row in rows:
        sheet.paste(row, (0, offset))
        offset += row.height + 8
    sheet.save(out_dir / 'contact-sheet.png')

print(json.dumps(results, ensure_ascii=False))
`;

module.exports = {
  name: 'ui-reuse',
  phase: 'e2e',
  order: 700,
  allowedConsoleErrors: [
    /status of 401\b/,
  ],
  allowedRequestFailures: [
    ...PAGE_SWEEP_ABORT_PATTERNS,
    // Deep-link navigation between screenshot pages can abort /healthz.
    /\bGET\b .*\/healthz fetch net::ERR_ABORTED/,
  ],
  async run(ctx) {
    const {
      ui, api, page, check, step, baseUrl, config, ffmpegDir, repoRoot, shotsDir,
    } = ctx;
    const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ffmpegfreeui-ui-reuse-'));
    const nativeDir = path.join(repoRoot, 'docs', 'screenshots');
    const shotsEnabled = Boolean(config.shots);

    try {
      step('native/Web UI reuse constraints and shared-source checks');
      const uiReuse = runConstraints(ctx, ['--ui-reuse'], 'ui-reuse');
      check(
        'constraints --ui-reuse passes with no React, parallel UI, duplicate controls or private styles',
        uiReuse.status === 0
          && /RESULT: PASS \(ui-reuse:/.test(uiReuse.output)
          && /未处理残留 0/.test(uiReuse.output)
          && /已记录允许 0/.test(uiReuse.output),
        JSON.stringify({
          status: uiReuse.status,
          log: uiReuse.logPath,
          tail: uiReuse.output.split('\n').slice(-6).join('\n'),
        }),
      );
      const webLabels = runConstraints(ctx, ['--web-labels'], 'ui-reuse-weblabels');
      check(
        'constraints --web-labels passes with no Web-only user-visible labels',
        webLabels.status === 0
          && /RESULT: PASS \(web-labels:/.test(webLabels.output)
          && /未处理残留 0/.test(webLabels.output),
        JSON.stringify({
          status: webLabels.status,
          log: webLabels.logPath,
          tail: webLabels.output.split('\n').slice(-5).join('\n'),
        }),
      );

      const read = (relative) => fs.readFileSync(path.join(repoRoot, relative), 'utf8');
      const playerWeb = read('crates/ui/src/pages/player_web.rs');
      const probePage = read('crates/ui/src/pages/probe_page.rs');
      const outputArea = read('crates/ui/src/components/output_area.rs');
      check(
        'player Web page reuses the native player shared tokens instead of parallel controls',
        playerWeb.includes('super::player_shared') && playerWeb.includes('OPEN_BUTTON_TEXT')
          && playerWeb.includes('EMPTY_HINT') && !playerWeb.includes('WEB_NOTICE'),
        JSON.stringify({ player_web_len: playerWeb.length }),
      );
      check(
        'probe raw page reuses the shared output area and native ffprobe wording constants',
        probePage.includes('components::output_area')
          && probePage.includes('OPEN_FILE_BUTTON_TEXT')
          && outputArea.includes('copy_all_label')
          && !probePage.includes('WEB_NOTICE'),
        JSON.stringify({ probe_len: probePage.length, output_area_len: outputArea.length }),
      );

      step('key pages: real Web screenshots, DOM reuse audit and banned-label scan');
      const apiLogin = await api.login(ctx.password);
      check(
        'API login succeeds for ui-reuse fixture setup',
        apiLogin.status === 200 && Boolean(apiLogin.json && apiLogin.json.csrf_token),
        String(apiLogin.status),
      );
      const ffmpegSetup = await ensureFfmpegConfigured(api, ffmpegDir);
      check(
        'host FFmpeg fixture is available for the screenshot pages',
        ffmpegSetup.configured === true,
        JSON.stringify(ffmpegSetup.state && ffmpegSetup.state.feature_assignments),
      );
      await page.goto(`${baseUrl}/?page=start`, {
        waitUntil: 'load',
        timeout: config.navigationTimeoutMs,
      });
      await waitForLoginPage(ui);
      await loginViaUi(ui, ctx.password, { expectRoute: 'start' });

      const pairs = [];
      const domAudits = [];
      for (const item of SCREENSHOT_CASES) {
        await page.goto(`${baseUrl}/?page=${item.route}`, {
          waitUntil: 'load',
          timeout: config.navigationTimeoutMs,
        });
        await ui.waitForState(
          (current) => Boolean(current && current.view === 'app' && current.route === item.route),
          { timeout: 30000, message: `ui-reuse page did not load: ${item.route}` },
        );
        if (item.anchor) {
          await ui.waitForControl(item.anchor, { timeout: 20000 });
        }
        if (item.route === 'monitor') {
          await ui.waitForState(
            (current) => Boolean(current && current.monitor && current.monitor.has_sample === true),
            { timeout: 30000, message: 'monitor page did not receive a sample for its screenshot' },
          );
        }
        await ui.waitForFrames(6);
        const state = await ui.state();
        const notices = await ui.observedNotices();
        const dom = await page.evaluate(() => {
          const bodyText = document.body ? (document.body.innerText || '') : '';
          const controls = Array.from(document.querySelectorAll('button,input,select,textarea,a[href]'));
          const visibleForms = controls.filter((el) => {
            const style = getComputedStyle(el);
            const rect = el.getBoundingClientRect();
            return style.display !== 'none'
              && style.visibility !== 'hidden'
              && Number(style.opacity) > 0.01
              && style.pointerEvents !== 'none'
              && rect.width > 2
              && rect.height > 2;
          }).length;
          const hiddenFrameworkInputs = Array.from(document.querySelectorAll('input[type=text]'))
            .filter((el) => {
              const style = getComputedStyle(el);
              const rect = el.getBoundingClientRect();
              return Number(style.opacity) <= 0.01
                && style.pointerEvents === 'none'
                && rect.width <= 16
                && rect.height <= 16;
            }).length;
          return {
            canvas: Boolean(document.getElementById('the_canvas_id')),
            rawForms: controls.length,
            visibleFormControls: visibleForms,
            hiddenFrameworkInputs,
            reactRoots: document.querySelectorAll('#root,#app,#react-root,[data-reactroot],.react-root').length,
            mediaElements: document.querySelectorAll('video,audio').length,
            bodyTags: Array.from(new Set(Array.from(document.body ? document.body.children : []).map((el) => el.tagName))).sort(),
            bodyText: bodyText.slice(0, 4000),
          };
        });
        const bannedState = findBannedInJson(state);
        const bannedDom = findBanned(dom.bodyText);
        const bannedNotices = findBanned(JSON.stringify(notices));
        const domAudit = {
          name: item.name,
          canvas: dom.canvas,
          rawForms: dom.rawForms,
          visibleFormControls: dom.visibleFormControls,
          hiddenFrameworkInputs: dom.hiddenFrameworkInputs,
          reactRoots: dom.reactRoots,
          mediaElements: dom.mediaElements,
          bodyTags: dom.bodyTags,
          banned: [...bannedState, ...bannedDom, ...bannedNotices],
        };
        domAudits.push(domAudit);
        if (shotsEnabled) {
          const relative = await ui.shot(`e2e/ui-reuse/web-${item.name}`);
          pairs.push({
            name: item.name,
            native: path.join(nativeDir, item.native),
            web: path.join(shotsDir, relative),
          });
        } else {
          const web = path.join(tempDir, `web-${item.name}.png`);
          await page.screenshot({ path: web, timeout: 20000 });
          pairs.push({
            name: item.name,
            native: path.join(nativeDir, item.native),
            web,
          });
        }
      }
      check(
        'all key pages render in a single egui canvas with no visible parallel React/DOM form controls',
        domAudits.every((audit) => audit.canvas === true
          && audit.visibleFormControls === 0
          && audit.rawForms === audit.hiddenFrameworkInputs
          && audit.reactRoots === 0
          && audit.mediaElements === 0),
        JSON.stringify(domAudits),
      );
      check(
        'all key pages and their notices contain no banned Web-only labels',
        domAudits.every((audit) => audit.banned.length === 0),
        JSON.stringify(domAudits.filter((audit) => audit.banned.length > 0)),
      );

      step('native vs Web screenshots: coarse visual/luminance comparison and review sheet');
      const compareOut = shotsEnabled ? path.join(shotsDir, 'e2e', 'ui-reuse') : tempDir;
      const comparison = spawnSync('python3', ['-c', IMAGE_SCRIPT, JSON.stringify(pairs), compareOut], {
        cwd: repoRoot,
        encoding: 'utf8',
        timeout: 120000,
        maxBuffer: 8 * 1024 * 1024,
      });
      check(
        'native/Web screenshot comparison script succeeds',
        comparison.status === 0 && !comparison.error,
        JSON.stringify({
          status: comparison.status,
          error: comparison.error ? comparison.error.message : null,
          stderr: String(comparison.stderr || '').slice(0, 800),
        }),
      );
      let metrics = [];
      try {
        const lines = String(comparison.stdout || '').trim().split(/\r?\n/).filter(Boolean);
        metrics = JSON.parse(lines[lines.length - 1] || '[]');
      } catch (error) {
        metrics = [];
      }
      check(
        'every native reference is 1920x1440 and every Web page image is 1440x1100, present and non-blank',
        metrics.length === SCREENSHOT_CASES.length
          && metrics.every((entry) => entry.native_exists
            && entry.web_exists
            && Array.isArray(entry.native_size)
            && entry.native_size[0] === 1920
            && entry.native_size[1] === 1440
            && Array.isArray(entry.web_size)
            && entry.web_size[0] === 1440
            && entry.web_size[1] === 1100
            && entry.web_nonblank === true),
        JSON.stringify(metrics),
      );
      const lumaTolerance = 25;
      check(
        'native and Web pages share the same dark visual tone within a coarse luminance tolerance',
        metrics.every((entry) => entry.native_dark === true
          && entry.web_dark === true
          && entry.luma_diff <= lumaTolerance),
        JSON.stringify(metrics.map((entry) => ({
          name: entry.name,
          native_luma: entry.native_luma,
          web_luma: entry.web_luma,
          luma_diff: entry.luma_diff,
        }))),
      );
      if (shotsEnabled) {
        check(
          'native/Web side-by-side contact sheet is written for visual review',
          fs.existsSync(path.join(compareOut, 'contact-sheet.png'))
            && SCREENSHOT_CASES.every((item) => fs.existsSync(path.join(compareOut, `compare-${item.name}.png`))),
          compareOut,
        );
      }
      check(
        'native/Web comparison keeps native references and Web screenshots as review evidence',
        metrics.every((entry) => fs.existsSync(entry.native) && fs.existsSync(entry.web)),
        JSON.stringify(metrics.map((entry) => ({ name: entry.name, native: entry.native, web: entry.web }))),
      );
    } finally {
      try {
        fs.rmSync(tempDir, { recursive: true, force: true });
      } catch (error) { /* best effort */ }
    }
  },
};
