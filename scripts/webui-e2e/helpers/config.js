'use strict';

const path = require('node:path');

const REPO_ROOT = path.resolve(__dirname, '..', '..', '..');
const E2E_ROOT = path.resolve(__dirname, '..');

function optionalPath(name) {
  const value = process.env[name];
  return value && value.trim() !== '' ? path.resolve(value) : '';
}

function evidenceRoot() {
  return optionalPath('WEB_E2E_EVIDENCE_DIR') || path.resolve(REPO_ROOT, 'artifacts', 'web-e2e');
}

function loadConfig() {
  const evidenceDir = evidenceRoot();
  return {
    repoRoot: REPO_ROOT,
    e2eRoot: E2E_ROOT,
    evidenceDir,
    logsDir: optionalPath('E2E_LOGS_DIR') || path.join(evidenceDir, 'logs'),
    resultsDir: optionalPath('E2E_RESULTS_DIR') || path.join(evidenceDir, 'results'),
    failuresDir: optionalPath('E2E_FAILURES_DIR') || path.join(evidenceDir, 'failures'),
    shotsDir: optionalPath('SHOTS_DIR') || path.join(evidenceDir, 'shots'),
    baseUrl: (process.env.BASE_URL || '').replace(/\/+$/, ''),
    password: process.env.PASSWORD || '',
    mediaDir: optionalPath('MEDIA_DIR'),
    dataDir: optionalPath('DATA_DIR'),
    ffmpegDir: process.env.FFMPEG_DIR || '',
    ffmpegFixtureDir: optionalPath('FFMPEG_FIXTURE_DIR'),
    prodDist: optionalPath('PROD_DIST'),
    e2eDist: optionalPath('E2E_DIST'),
    chromiumExecutable: process.env.CHROMIUM_EXECUTABLE || '',
    phase: process.env.E2E_PHASE || '',
    suiteFilter: process.env.SUITE || '',
    runId: process.env.E2E_RUN_ID || '',
    shots: process.env.E2E_SHOTS === '1',
    // E2E service restart control (set by scripts/web-e2e.sh for the e2e phase).
    // Suites use these paths to request an in-place graceful restart.
    serverChildPidFile: optionalPath('E2E_SERVER_CHILD_PID_FILE'),
    serverRestartFlag: optionalPath('E2E_SERVER_RESTART_FLAG'),
  };
}

module.exports = { loadConfig, REPO_ROOT, E2E_ROOT };
