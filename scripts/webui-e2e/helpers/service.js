'use strict';

const fs = require('node:fs');

const { waitFor, waitForHealth } = require('./api');

function readPid(file) {
  try {
    const pid = Number(fs.readFileSync(file, 'utf8').trim());
    return Number.isInteger(pid) && pid > 0 ? pid : null;
  } catch (error) {
    return null;
  }
}

// Gracefully restart the e2e service in place (same port/data/static bundle)
// through the supervisor started by scripts/web-e2e.sh. The browser session
// cookie becomes invalid and the EventSource reconnects against fresh
// in-memory sessions, matching a real service restart. Suites must log the
// API client in again after this resolves.
async function restartE2eServer(ctx, { timeout = 45000 } = {}) {
  const flagFile = ctx.config.serverRestartFlag;
  const pidFile = ctx.config.serverChildPidFile;
  if (!flagFile || !pidFile) {
    throw new Error('E2E service restart control is not configured (run through scripts/web-e2e.sh)');
  }
  const oldPid = readPid(pidFile);
  if (!oldPid) throw new Error(`cannot read current e2e service PID from ${pidFile}`);
  fs.writeFileSync(flagFile, 'restart\n');
  try {
    // The supervisor starts each service child in its own session/process
    // group (setsid), so signal the whole group: bwrap and the web server
    // inside it receive the graceful SIGTERM together.
    try {
      process.kill(-oldPid, 'SIGTERM');
    } catch (groupError) {
      process.kill(oldPid, 'SIGTERM');
    }
  } catch (error) {
    try { fs.unlinkSync(flagFile); } catch (cleanupError) { /* best effort */ }
    throw new Error(`cannot signal e2e service PID ${oldPid}: ${error.message}`);
  }
  const newPid = await waitFor(() => {
    const pid = readPid(pidFile);
    return pid && pid !== oldPid ? pid : null;
  }, { timeout, interval: 100, message: 'e2e service did not restart' });
  await waitForHealth(ctx.baseUrl, timeout);
  return { oldPid, newPid };
}

module.exports = { restartE2eServer };
