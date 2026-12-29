'use strict';

// Secondary, disposable service instance used by the quality persistence suite
// for the real quality-engine run/active-run/refresh scenarios.
//
// Why a second instance: the shared e2e service is started with the host's
// real /proc/meminfo. On hosts whose `CommitLimit - Committed_AS` headroom is
// below the Q-01 quality budget, every real quality run fails with
// `内存或显存可用量不足，无法启动该评测项` before FFmpeg is spawned, so the
// per-frame curve path (engine -> page sink -> QualityPage.json -> reload)
// cannot be exercised. This helper launches the same release binary, the same
// e2e WASM bundle and the same host FFmpeg fixture in a throwaway bubblewrap
// mount namespace with a synthetic /proc/meminfo that reports ample memory
// (test environment only; no product code or hooks are changed). The shared
// e2e service remains the target for the API/blocked/restart/404 scenarios.
//
// Everything lives under the suite's temporary root (inside the harness work
// directory when DATA_DIR is configured): a neutral media root with copies of
// the generated fixtures, a fresh data directory and a server log. The helper
// is only used by `specs/quality-persistence.spec.js` and never touches the
// shared e2e data directory or real user data.

const { spawn, spawnSync } = require('node:child_process');
const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');

const { waitForHealth } = require('./api');

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

// Fields read by the platform memory probe (`MemTotal`, `MemAvailable`,
// `CommitLimit`, `Committed_AS`) plus the common fields the monitor keeps.
// 16 GiB physical / 16 GiB commit with ~15 GiB free keeps the Q-01 budget well
// above the tiny 320x240 fixtures used by the suite.
const SYNTHETIC_MEMINFO = [
  'MemTotal:       16777216 kB',
  'MemFree:         8388608 kB',
  'MemAvailable:    8388608 kB',
  'Buffers:          131072 kB',
  'Cached:           524288 kB',
  'SwapCached:            0 kB',
  'Active:          1048576 kB',
  'Inactive:        1048576 kB',
  'SwapTotal:       4194304 kB',
  'SwapFree:        4194304 kB',
  'CommitLimit:    16777216 kB',
  'Committed_AS:    1048576 kB',
  '',
].join('\n');

function freePort() {
  return new Promise((resolve, reject) => {
    const server = net.createServer();
    server.on('error', reject);
    server.listen(0, '127.0.0.1', () => {
      const address = server.address();
      const port = address && typeof address === 'object' ? address.port : 0;
      server.close(() => resolve(port));
    });
  });
}

function canUseBwrap() {
  try {
    const result = spawnSync('bwrap', ['--bind', '/', '/', '--dev', '/dev', '/bin/true'], {
      stdio: 'ignore',
    });
    return result.status === 0;
  } catch (error) {
    return false;
  }
}

function signalGroup(pid, signal) {
  try {
    process.kill(-pid, signal);
  } catch (error) {
    try {
      process.kill(pid, signal);
    } catch (ignored) {
      // Process already gone.
    }
  }
}

function readLogTail(logPath, lines = 20) {
  try {
    const text = fs.readFileSync(logPath, 'utf8');
    return text.split('\n').filter(Boolean).slice(-lines).join('\n');
  } catch (error) {
    return '';
  }
}

async function startQualityFixtureServer({
  serverBin,
  staticDir,
  ffmpegFixtureDir,
  tempRoot,
  mediaRoot,
  dataDir,
  password,
}) {
  fs.mkdirSync(mediaRoot, { recursive: true });
  fs.mkdirSync(dataDir, { recursive: true });
  const logPath = path.join(tempRoot, 'fixture-server.log');
  const port = await freePort();
  const baseUrl = `http://127.0.0.1:${port}`;
  const useBwrap = canUseBwrap();
  const meminfoPath = path.join(tempRoot, 'meminfo');
  fs.writeFileSync(meminfoPath, SYNTHETIC_MEMINFO);
  const serverArgs = [
    '--data-dir', dataDir,
    '--bind', `127.0.0.1:${port}`,
    '--static-dir', staticDir,
  ];
  const env = {
    ...process.env,
    FFMPEGFREEUI_RS_WEB_PASSWORD: password,
    FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS: mediaRoot,
  };
  const logFd = fs.openSync(logPath, 'w');
  let child;
  if (useBwrap) {
    child = spawn(
      'bwrap',
      [
        '--bind', '/', '/',
        '--dev', '/dev',
        '--ro-bind', meminfoPath, '/proc/meminfo',
        '--',
        serverBin,
        ...serverArgs,
      ],
      { env, detached: true, stdio: ['ignore', logFd, logFd] },
    );
  } else {
    child = spawn(serverBin, serverArgs, {
      env,
      detached: true,
      stdio: ['ignore', logFd, logFd],
    });
  }
  fs.closeSync(logFd);
  let exited = false;
  child.once('exit', () => {
    exited = true;
  });
  const stop = async () => {
    if (exited) return;
    let exitResolve;
    const exitPromise = new Promise((resolve) => {
      exitResolve = resolve;
    });
    child.once('exit', exitResolve);
    signalGroup(child.pid, 'SIGTERM');
    await Promise.race([exitPromise, sleep(5000)]);
    if (!exited) {
      signalGroup(child.pid, 'SIGKILL');
      await Promise.race([exitPromise, sleep(2000)]);
    }
  };
  try {
    await waitForHealth(baseUrl, 30000);
  } catch (error) {
    await stop();
    const tail = readLogTail(logPath);
    throw new Error(
      `quality fixture service did not become healthy (${error.message})`
      + `; ffmpeg_fixture=${ffmpegFixtureDir}; bwrap=${useBwrap}`
      + `${tail ? `; log:\n${tail}` : ''}`,
    );
  }
  return {
    baseUrl,
    port,
    dataDir,
    mediaRoot,
    logPath,
    pid: child.pid,
    useBwrap,
    stop,
  };
}

module.exports = {
  SYNTHETIC_MEMINFO,
  startQualityFixtureServer,
  sleep,
};
