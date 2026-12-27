'use strict';

const fs = require('node:fs');
const path = require('node:path');

const { HARNESS_KEY } = require('./harness');

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// Page-level helpers around the e2e state hook and recorded control anchors.
// Coordinates are egui logical points converted to CSS pixels using
// `pixels_per_point` and the canvas position.
class Ui {
  constructor({ page, config, shotsDir, shotsEnabled }) {
    this.page = page;
    this.config = config;
    this.shotsDir = shotsDir;
    this.shotsEnabled = Boolean(shotsEnabled);
    this.screenshots = [];
  }

  async state() {
    return this.page.evaluate(() => {
      const hook = window.__ffmpegfreeuiE2E;
      return hook && typeof hook.state === 'function' ? hook.state() : null;
    });
  }

  async controls() {
    return this.page.evaluate(() => {
      const hook = window.__ffmpegfreeuiE2E;
      if (!hook || typeof hook.controls !== 'function') return [];
      const list = hook.controls() || [];
      return list.map((entry) => ({ name: entry.name, rect: entry.rect }));
    });
  }

  async waitForState(predicate, {
    timeout = this.config.actionTimeoutMs,
    interval = this.config.pollIntervalMs,
    message = 'state condition was not met',
  } = {}) {
    const started = Date.now();
    let last = null;
    let lastError = null;
    while (Date.now() - started < timeout) {
      try {
        last = await this.state();
      } catch (error) {
        lastError = error;
        last = null;
      }
      if (last !== null) {
        try {
          if (await predicate(last)) return last;
        } catch (error) {
          lastError = error;
        }
      }
      await sleep(interval);
    }
    const suffix = lastError ? `; last error: ${lastError.message}` : '';
    throw new Error(`${message} (timeout ${timeout}ms)${suffix}; last state: ${JSON.stringify(last)?.slice(0, 1200)}`);
  }

  async waitForControl(name, {
    timeout = this.config.actionTimeoutMs,
    interval = this.config.pollIntervalMs,
  } = {}) {
    const started = Date.now();
    let lastNames = [];
    while (Date.now() - started < timeout) {
      let list = [];
      try {
        list = await this.controls();
      } catch (error) {
        list = [];
      }
      lastNames = list.map((entry) => entry.name);
      const found = list.find((entry) => entry.name === name);
      if (found) return found;
      await sleep(interval);
    }
    throw new Error(`control "${name}" was not recorded within ${timeout}ms; controls: ${lastNames.join(',')}`);
  }

  async waitForControlGone(name, {
    timeout = this.config.actionTimeoutMs,
    interval = this.config.pollIntervalMs,
  } = {}) {
    const started = Date.now();
    while (Date.now() - started < timeout) {
      let list = [];
      try {
        list = await this.controls();
      } catch (error) {
        list = [];
      }
      if (!list.some((entry) => entry.name === name)) return;
      await sleep(interval);
    }
    throw new Error(`control "${name}" was still recorded after ${timeout}ms`);
  }

  async waitForFrames(count = 2) {
    await this.page.evaluate((frames) => new Promise((resolve) => {
      let remaining = frames;
      const tick = () => {
        remaining -= 1;
        if (remaining <= 0) resolve(null);
        else requestAnimationFrame(tick);
      };
      requestAnimationFrame(tick);
    }), count);
  }

  // CSS-pixel rectangle of a recorded control anchor.
  async controlRect(name) {
    await this.waitForControl(name);
    const [list, state] = await Promise.all([this.controls(), this.state()]);
    const target = list.find((entry) => entry.name === name);
    if (!target) throw new Error(`control "${name}" disappeared`);
    const info = await this.page.evaluate(() => {
      const canvas = document.getElementById('the_canvas_id');
      if (!canvas) throw new Error('canvas #the_canvas_id not found');
      const rect = canvas.getBoundingClientRect();
      return { left: rect.left, top: rect.top, dpr: window.devicePixelRatio || 1 };
    });
    const pixelsPerPoint = state && state.pixels_per_point ? state.pixels_per_point : info.dpr;
    const zoom = pixelsPerPoint / info.dpr;
    const [minX, minY, maxX, maxY] = target.rect;
    return {
      x: info.left + minX * zoom,
      y: info.top + minY * zoom,
      width: (maxX - minX) * zoom,
      height: (maxY - minY) * zoom,
    };
  }

  async controlPoint(name) {
    const rect = await this.controlRect(name);
    return { x: rect.x + rect.width / 2, y: rect.y + rect.height / 2 };
  }

  // Capture the current pixels around a control for later focus-ring diffs.
  async controlSnapshot(name, { pad = 8 } = {}) {
    const rect = await this.controlRect(name);
    const clip = {
      x: Math.max(0, Math.floor(rect.x - pad)),
      y: Math.max(0, Math.floor(rect.y - pad)),
    };
    clip.width = Math.max(1, Math.ceil(rect.x + rect.width + pad) - clip.x);
    clip.height = Math.max(1, Math.ceil(rect.y + rect.height + pad) - clip.y);
    const png = await this.page.screenshot({ clip });
    const local = {
      left: Math.round(rect.x - clip.x),
      top: Math.round(rect.y - clip.y),
      right: Math.round(rect.x + rect.width - clip.x),
      bottom: Math.round(rect.y + rect.height - clip.y),
    };
    return { control: name, rect, clip, local, png };
  }

  // Measure pixels around a control, separating blue pixels from any painted
  // focus ring. `outsideBlue` counts blue-dominant pixels outside the control
  // rect (blue focus ring / blue outline). With a `baseline` snapshot captured
  // before the interaction, `changedOutside` counts changed pixels outside the
  // control rect (a ring in ANY color, neutral or blue), and `neutralChangedOutside`
  // counts changed non-blue low-saturation pixels specifically (neutral ring).
  // A focused control with no ring must therefore report 0 for all three.
  async blueRingPixels(name, { pad = 8, baseline = null } = {}) {
    const current = await this.controlSnapshot(name, { pad });
    const beforePng = baseline && baseline.png ? baseline.png : null;
    const local = current.local;
    const pixels = await this.page.evaluate(async ({ afterBytes, beforeBytes, local: bounds }) => {
      const decode = async (bytes) => {
        const blob = new Blob([new Uint8Array(bytes)], { type: 'image/png' });
        const bitmap = await createImageBitmap(blob);
        const canvas = new OffscreenCanvas(bitmap.width, bitmap.height);
        const ctx2d = canvas.getContext('2d');
        ctx2d.drawImage(bitmap, 0, 0);
        return {
          data: ctx2d.getImageData(0, 0, bitmap.width, bitmap.height).data,
          width: bitmap.width,
          height: bitmap.height,
        };
      };
      const after = await decode(afterBytes);
      const before = beforeBytes ? await decode(beforeBytes) : null;
      let blue = 0;
      let outsideBlue = 0;
      let changedOutside = before ? 0 : null;
      let blueChangedOutside = before ? 0 : null;
      let neutralChangedOutside = before ? 0 : null;
      for (let y = 0; y < after.height; y += 1) {
        for (let x = 0; x < after.width; x += 1) {
          const i = (y * after.width + x) * 4;
          const r = after.data[i];
          const g = after.data[i + 1];
          const b = after.data[i + 2];
          const a = after.data[i + 3];
          const inside = x >= bounds.left && x < bounds.right
            && y >= bounds.top && y < bounds.bottom;
          const isBlue = a >= 128 && b >= 140 && b - r >= 100 && b - g >= 40 && g >= 60;
          if (isBlue) {
            blue += 1;
            if (!inside) outsideBlue += 1;
          }
          if (before && x < before.width && y < before.height) {
            const j = (y * before.width + x) * 4;
            const delta = Math.max(
              Math.abs(r - before.data[j]),
              Math.abs(g - before.data[j + 1]),
              Math.abs(b - before.data[j + 2]),
              Math.abs(a - before.data[j + 3]),
            );
            if (delta > 12 && !inside) {
              changedOutside += 1;
              if (isBlue) {
                blueChangedOutside += 1;
              } else if (Math.max(r, g, b) - Math.min(r, g, b) <= 40) {
                neutralChangedOutside += 1;
              }
            }
          }
        }
      }
      return {
        blue,
        outsideBlue,
        changedOutside,
        blueChangedOutside,
        neutralChangedOutside,
        width: after.width,
        height: after.height,
      };
    }, {
      afterBytes: Array.from(current.png),
      beforeBytes: beforePng ? Array.from(beforePng) : null,
      local,
    });
    return {
      control: name,
      rect: current.rect,
      clip: current.clip,
      hasBaseline: Boolean(beforePng),
      ...pixels,
    };
  }

  // Wait until the control's anchor rect is stable across two frames and the
  // pointer has hovered it for a couple of frames, then return that point.
  // Egui layout/state transitions can move a control between the frame that
  // produced the anchor and the frame that handles the click; this settles the
  // target before pressing, without retrying the click itself.
  async settledControlPoint(name, { hoverFrames = 2, maxSettleFrames = 30 } = {}) {
    let previous = await this.controlPoint(name);
    for (let attempt = 0; attempt < maxSettleFrames; attempt += 1) {
      await this.waitForFrames(1);
      const current = await this.controlPoint(name);
      if (Math.abs(current.x - previous.x) < 0.5 && Math.abs(current.y - previous.y) < 0.5) {
        await this.page.mouse.move(current.x, current.y);
        await this.waitForFrames(hoverFrames);
        const hovered = await this.controlPoint(name);
        if (Math.abs(hovered.x - current.x) < 0.5 && Math.abs(hovered.y - current.y) < 0.5) {
          return hovered;
        }
        previous = hovered;
      } else {
        previous = current;
      }
    }
    throw new Error(`control "${name}" did not settle before click`);
  }

  async clickControl(name, { button = 'left', clickCount = 1 } = {}) {
    const point = await this.settledControlPoint(name);
    await this.page.mouse.click(point.x, point.y, { button, clickCount });
    return point;
  }

  async scrollControlIntoView(name, {
    topMargin = 70,
    bottomMargin = 80,
    maxSteps = 20,
    wheelDelta = 450,
  } = {}) {
    const canvas = await this.page.evaluate(() => {
      const element = document.getElementById('the_canvas_id');
      if (!element) throw new Error('canvas #the_canvas_id not found');
      const rect = element.getBoundingClientRect();
      return { left: rect.left, top: rect.top, width: rect.width, height: rect.height };
    });
    let point = await this.controlPoint(name);
    for (let step = 0; step < maxSteps; step += 1) {
      const inside = point.y >= canvas.top + topMargin
        && point.y <= canvas.top + canvas.height - bottomMargin
        && point.x >= canvas.left
        && point.x <= canvas.left + canvas.width;
      if (inside) return point;
      await this.page.mouse.move(canvas.left + canvas.width / 2, canvas.top + canvas.height / 2);
      const direction = point.y > canvas.top + canvas.height / 2 ? 1 : -1;
      await this.page.mouse.wheel(0, direction * wheelDelta);
      await this.waitForFrames(3);
      point = await this.controlPoint(name);
    }
    throw new Error(`control "${name}" could not be scrolled into view; last point=${JSON.stringify(point)}`);
  }

  async clickControlInView(name, options = {}) {
    await this.scrollControlIntoView(name);
    return this.clickControl(name, options);
  }

  async doubleClickControl(name) {
    const point = await this.settledControlPoint(name);
    await this.page.mouse.dblclick(point.x, point.y);
    return point;
  }

  // Open a combo popup, click one of its recorded option anchors, then wait
  // until the popup has closed before returning. No click is retried: a
  // missing popup or option fails with the recorded control list instead of
  // being masked. Returns the controls observed while the popup was open.
  async chooseOption(comboName, optionName, {
    expectedOptions = null,
    openTimeout = 5000,
    closeTimeout = 3000,
  } = {}) {
    const optionNames = expectedOptions || [optionName];
    await this.waitForFrames(2);
    await this.clickControl(comboName);
    for (const name of optionNames) {
      await this.waitForControl(name, { timeout: openTimeout });
    }
    const observed = (await this.controls()).map((entry) => entry.name);
    await this.waitForFrames(2);
    await this.clickControl(optionName);
    for (const name of optionNames) {
      await this.waitForControlGone(name, { timeout: closeTimeout });
    }
    await this.waitForFrames(2);
    return { observed };
  }

  // Text entry needs the click/focus to be handled by a rendered egui frame
  // before key events are queued; otherwise a click and the first key events can
  // land in the same frame and the text is dropped. Wait a fixed number of
  // animation frames (not a retry) before and after typing.
  async typeIntoControl(name, text, {
    clear = true,
    delay = 5,
    focusFrames = 8,
    commitFrames = 6,
  } = {}) {
    await this.clickControl(name);
    await this.waitForFrames(focusFrames);
    if (clear) await this.page.keyboard.press('Control+A');
    await this.page.keyboard.type(text, { delay });
    await this.waitForFrames(commitFrames);
  }

  async bootHealth() {
    return this.page.evaluate(() => {
      const web = window.__ffmpegfreeuiWeb;
      const boot = document.getElementById('boot-error');
      const status = document.getElementById('boot-status');
      let panicked = false;
      let panic = null;
      try {
        if (web && typeof web.has_panicked === 'function') panicked = Boolean(web.has_panicked());
        if (web && typeof web.panic_message === 'function') {
          const value = web.panic_message();
          panic = value === undefined || value === null ? null : String(value);
        }
      } catch (error) {
        panicked = true;
        panic = String(error);
      }
      return {
        hasWeb: Boolean(web),
        panicked,
        panic,
        bootError: boot && !boot.hidden ? (boot.textContent || '') : null,
        bootStatusHidden: !status || Boolean(status.hidden),
        e2ePresent: typeof window.__ffmpegfreeuiE2E !== 'undefined',
        title: document.title || '',
      };
    });
  }

  async harness() {
    return this.page.evaluate((key) => {
      try {
        return JSON.parse(sessionStorage.getItem(key) || '{}') || {};
      } catch (error) {
        return {};
      }
    }, HARNESS_KEY);
  }

  async cspViolations() {
    const store = await this.harness();
    return Array.isArray(store.csp) ? store.csp : [];
  }

  async observedNotices() {
    const store = await this.harness();
    return Array.isArray(store.notices) ? store.notices : [];
  }

  async rejections() {
    const store = await this.harness();
    return Array.isArray(store.rejections) ? store.rejections : [];
  }

  async shot(name) {
    if (!this.shotsEnabled) return null;
    const safe = String(name)
      .replace(/\\/g, '/')
      .replace(/^\/+/, '')
      .replace(/\.\./g, '')
      .replace(/[^a-zA-Z0-9._/-]+/g, '-');
    const relative = safe.endsWith('.png') ? safe : `${safe}.png`;
    const target = path.join(this.shotsDir, relative);
    fs.mkdirSync(path.dirname(target), { recursive: true });
    await this.waitForFrames(2);
    await this.page.screenshot({ path: target, timeout: 20000 });
    this.screenshots.push(relative);
    return relative;
  }
}

module.exports = { Ui, sleep };
