'use strict';

const fs = require('node:fs');
const path = require('node:path');

const SESSION_COOKIE = 'ffmpegfreeui_session';
const FFMPEG_FEATURES = Object.freeze([
  'primary_encode',
  'media_info',
  'debug_player',
  'concat',
  'mux',
  'extract',
  'quality',
  'bitrate',
]);

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function waitFor(predicate, { timeout = 30000, interval = 100, message = 'condition not met' } = {}) {
  const started = Date.now();
  let lastError = null;
  while (Date.now() - started < timeout) {
    try {
      const value = await predicate();
      if (value) return value;
    } catch (error) {
      lastError = error;
    }
    await sleep(interval);
  }
  throw new Error(`${message} (timeout ${timeout}ms)${lastError ? `: ${lastError.message}` : ''}`);
}

// Minimal cookie/CSRF-aware client for the same /api/v1 endpoints the browser
// uses. Kept independent from Playwright so specs can observe server state.
class ApiClient {
  constructor(baseUrl) {
    this.baseUrl = String(baseUrl || '').replace(/\/+$/, '');
    this.cookies = new Map();
    this.csrf = null;
  }

  cookieHeader() {
    return [...this.cookies.entries()].map(([name, value]) => `${name}=${value}`).join('; ');
  }

  cookie(name) {
    return this.cookies.get(name) || null;
  }

  sessionCookie() {
    return this.cookie(SESSION_COOKIE);
  }

  async request(method, apiPath, { body, headers = {}, csrf = 'auto', timeoutMs = 30000 } = {}) {
    const requestHeaders = { ...headers };
    if (body !== undefined) requestHeaders['Content-Type'] = 'application/json';
    const cookie = this.cookieHeader();
    if (cookie) requestHeaders.Cookie = cookie;
    const upper = method.toUpperCase();
    if (!['GET', 'HEAD', 'OPTIONS'].includes(upper) && csrf !== 'omit' && !('X-CSRF-Token' in requestHeaders)) {
      if (csrf === 'wrong') requestHeaders['X-CSRF-Token'] = 'invalid-csrf-token';
      else if (this.csrf) requestHeaders['X-CSRF-Token'] = this.csrf;
    }
    const response = await fetch(`${this.baseUrl}${apiPath}`, {
      method: upper,
      headers: requestHeaders,
      body: body === undefined ? undefined : JSON.stringify(body),
      signal: AbortSignal.timeout(timeoutMs),
    });
    const setCookies = typeof response.headers.getSetCookie === 'function'
      ? response.headers.getSetCookie()
      : (response.headers.get('set-cookie') ? [response.headers.get('set-cookie')] : []);
    for (const line of setCookies) {
      const pair = line.split(';', 1)[0];
      const index = pair.indexOf('=');
      if (index <= 0) continue;
      const name = pair.slice(0, index).trim();
      const value = pair.slice(index + 1).trim();
      if (!value || /max-age=0/i.test(line)) this.cookies.delete(name);
      else this.cookies.set(name, value);
    }
    const text = await response.text();
    let json = null;
    try {
      json = text ? JSON.parse(text) : null;
    } catch (error) {
      json = null;
    }
    if (json && typeof json.csrf_token === 'string') this.csrf = json.csrf_token;
    return { status: response.status, ok: response.ok, json, text, headers: response.headers };
  }

  async login(password) {
    return this.request('POST', '/api/v1/auth/login', { body: { password }, csrf: 'omit' });
  }

  async logout() {
    return this.request('POST', '/api/v1/auth/logout', { body: {} });
  }
}

async function waitForHealth(baseUrl, timeout = 30000) {
  const base = String(baseUrl).replace(/\/+$/, '');
  await waitFor(async () => {
    try {
      const response = await fetch(`${base}/healthz`, { signal: AbortSignal.timeout(3000) });
      return response.ok;
    } catch (error) {
      return false;
    }
  }, { timeout, interval: 150, message: 'service did not become healthy' });
}

// Assign the mounted host FFmpeg fixture directory to every feature slot. The
// helper is idempotent so suites can share the service data directory.
async function ensureFfmpegConfigured(api, ffmpegDir) {
  if (!ffmpegDir) throw new Error('FFMPEG_DIR is required to configure the FFmpeg fixture');
  const current = await api.request('GET', '/api/v1/ffmpeg');
  if (current.status !== 200 || !current.json) {
    throw new Error(`GET /api/v1/ffmpeg failed: ${current.status} ${current.text.slice(0, 200)}`);
  }
  const state = current.json;
  const dirs = Array.isArray(state.custom_dirs) ? state.custom_dirs : [];
  const assignments = state.feature_assignments || {};
  const configured = dirs.length === 1
    && dirs[0] === ffmpegDir
    && FFMPEG_FEATURES.every((feature) => assignments[feature] === ffmpegDir);
  if (configured) return { configured: true, changed: false, state };
  const desiredAssignments = Object.fromEntries(FFMPEG_FEATURES.map((feature) => [feature, ffmpegDir]));
  const updated = await api.request('PUT', '/api/v1/ffmpeg/versions', {
    body: { custom_dirs: [ffmpegDir], feature_assignments: desiredAssignments },
    headers: { 'If-Match': state.revision },
  });
  if (![200, 204].includes(updated.status)) {
    throw new Error(`PUT /api/v1/ffmpeg/versions failed: ${updated.status} ${updated.text.slice(0, 300)}`);
  }
  let after = updated.json;
  if (!after || !after.revision) {
    const refreshed = await api.request('GET', '/api/v1/ffmpeg');
    after = refreshed.json;
  }
  if (!after) throw new Error('GET /api/v1/ffmpeg after update returned no body');
  const dirsAfter = Array.isArray(after.custom_dirs) ? after.custom_dirs : [];
  const assignmentsAfter = after.feature_assignments || {};
  const ok = dirsAfter.length === 1
    && dirsAfter[0] === ffmpegDir
    && FFMPEG_FEATURES.every((feature) => assignmentsAfter[feature] === ffmpegDir);
  if (!ok) {
    throw new Error(`FFmpeg settings did not persist: ${JSON.stringify({ dirs: dirsAfter, assignments: assignmentsAfter })}`);
  }
  return { configured: true, changed: true, state: after };
}

async function nextBuiltinPreset(api) {
  const list = await api.request('GET', '/api/v1/presets');
  if (list.status !== 200 || !list.json) {
    throw new Error(`GET /api/v1/presets failed: ${list.status} ${list.text.slice(0, 200)}`);
  }
  const builtins = Array.isArray(list.json.builtin) ? list.json.builtin : [];
  const chosen = builtins.find((entry) => entry.name.includes('x264'))
    || builtins.find((entry) => entry.name.includes('SVT-AV1'))
    || builtins[0];
  if (!chosen) throw new Error('no builtin preset is available');
  const detail = await api.request('GET', `/api/v1/presets/builtin/${encodeURIComponent(chosen.name)}`);
  if (detail.status !== 200 || !detail.json || !detail.json.preset) {
    throw new Error(`GET builtin preset failed: ${detail.status} ${detail.text.slice(0, 200)}`);
  }
  const preset = detail.json.preset;
  // Make the command runnable with a common host FFmpeg build; nothing is
  // encoded by this helper, the caller decides what to do with the task.
  preset['输出容器'] = '.mp4';
  preset['视频参数_编码器_具体编码'] = 'mpeg4';
  preset['视频参数_编码器_编码预设'] = '';
  preset['视频参数_比特率_控制方式'] = '未选择';
  preset['视频参数_质量控制_参数名'] = '';
  preset['视频参数_质量控制_值'] = '';
  preset['视频参数_色彩管理_像素格式'] = 'yuv420p';
  return { name: chosen.name, preset };
}

async function enqueuePendingTask(api, mediaDir, options = {}) {
  const input = options.input || path.join(mediaDir, 'in', 'clip.mp4');
  if (!fs.existsSync(input)) throw new Error(`media fixture missing: ${input}`);
  const { preset } = await nextBuiltinPreset(api);
  const before = await api.request('GET', '/api/v1/queue');
  const beforeCount = before.status === 200 && before.json ? before.json.snapshot.tasks.length : 0;
  const response = await api.request('POST', '/api/v1/queue/files', {
    body: { preset_json: JSON.stringify(preset), inputs: [input], allow_auto_start: false },
  });
  if (response.status !== 202) {
    throw new Error(`POST /api/v1/queue/files failed: ${response.status} ${response.text.slice(0, 300)}`);
  }
  const task = await waitFor(async () => {
    const queue = await api.request('GET', '/api/v1/queue');
    if (queue.status !== 200 || !queue.json) return null;
    const tasks = queue.json.snapshot.tasks;
    if (tasks.length <= beforeCount) return null;
    return tasks.find((entry) => entry.input === input) || tasks[tasks.length - 1];
  }, { timeout: 15000, message: 'enqueued task did not appear in the queue' });
  return task;
}

module.exports = {
  ApiClient,
  SESSION_COOKIE,
  FFMPEG_FEATURES,
  sleep,
  waitFor,
  waitForHealth,
  ensureFfmpegConfigured,
  nextBuiltinPreset,
  enqueuePendingTask,
};
