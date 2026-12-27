'use strict';

// Shared browser and runner settings for the WebUI end-to-end suites.
//
// The suites use `playwright-core` with a preinstalled Chromium; this repository
// never downloads browser binaries. `run.js` is a small purpose-built runner
// (the suites drive a real server, temporary data/media and separate e2e and
// production service phases), so this module is the single source for viewport,
// timeout, polling and launch options instead of an `@playwright/test` config.
module.exports = {
  browser: 'chromium',
  headless: true,
  viewport: { width: 1440, height: 1100 },
  narrowViewports: [
    { width: 768, height: 900 },
    { width: 375, height: 812 },
  ],
  launchArgs: [
    '--no-sandbox',
    '--disable-dev-shm-usage',
    '--use-gl=angle',
    '--use-angle=swiftshader',
    '--enable-unsafe-swiftshader',
    '--ignore-gpu-blocklist',
    '--enable-webgl',
  ],
  navigationTimeoutMs: 60000,
  startupTimeoutMs: 45000,
  actionTimeoutMs: 30000,
  pollIntervalMs: 100,
};
