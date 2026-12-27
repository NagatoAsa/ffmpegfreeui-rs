'use strict';

// Reusable UI flows shared by the suites.
async function waitForLoginPage(ui) {
  return ui.waitForState(
    (state) => Boolean(state && state.auth && state.auth.session_checked === true && state.view === 'login'),
    { message: 'login page was not ready' },
  );
}

async function loginViaUi(ui, password, options = {}) {
  await waitForLoginPage(ui);
  await ui.typeIntoControl('login.password', password);
  await ui.clickControl('login.submit');
  await ui.waitForState(
    (state) => Boolean(state && state.view === 'app' && state.auth && state.auth.authenticated === true),
    { message: 'login did not reach the app view' },
  );
  if (options.expectRoute) {
    await ui.waitForState(
      (state) => Boolean(state && state.route === options.expectRoute),
      { message: `login did not restore route ${options.expectRoute}` },
    );
  }
  await ui.waitForState(
    (state) => Boolean(state && state.sse_status === 'open'),
    { message: 'SSE did not open after login' },
  );
  return ui.state();
}

async function logoutViaUi(ui) {
  await ui.waitForControl('topbar.logout');
  await ui.clickControl('topbar.logout');
  return ui.waitForState(
    (state) => Boolean(state && state.view === 'login' && state.auth && state.auth.session_checked === true),
    { message: 'logout did not return to the login page' },
  );
}

module.exports = { waitForLoginPage, loginViaUi, logoutViaUi };
