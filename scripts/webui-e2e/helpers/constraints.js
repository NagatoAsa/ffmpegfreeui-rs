'use strict';

const fs = require('node:fs');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

// Run scripts/check-webui-constraints.py and keep its full output under
// <logsDir>/constraints-<phase>-<runId>-<label>.log.
function runConstraints(ctx, args, label) {
  const script = path.join(ctx.repoRoot, 'scripts', 'check-webui-constraints.py');
  const result = spawnSync('python3', [script, ...args, '--root', ctx.repoRoot], {
    cwd: ctx.repoRoot,
    encoding: 'utf8',
    timeout: 300000,
    maxBuffer: 32 * 1024 * 1024,
  });
  const output = `${result.stdout || ''}${result.stderr || ''}`;
  const safeRun = String(ctx.runId || 'local').replace(/[^a-zA-Z0-9._-]+/g, '-');
  fs.mkdirSync(ctx.logsDir, { recursive: true });
  const logPath = path.join(ctx.logsDir, `constraints-${ctx.phase}-${safeRun}-${label}.log`);
  fs.writeFileSync(logPath, output);
  return {
    status: result.status,
    signal: result.signal,
    error: result.error ? String(result.error.message || result.error) : null,
    output,
    logPath,
  };
}

module.exports = { runConstraints };
