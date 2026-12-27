'use strict';

class CheckFailure extends Error {
  constructor(name, detail) {
    super(`check failed: ${name}${detail ? ` :: ${detail}` : ''}`);
    this.name = 'CheckFailure';
    this.checkName = name;
    this.detail = detail || '';
  }
}

function truncate(text, limit) {
  const chars = [...String(text)];
  return chars.length > limit ? `${chars.slice(0, limit).join('')}…` : chars.join('');
}

class Checker {
  constructor(suiteName) {
    this.suiteName = suiteName;
    this.checks = [];
    this.currentStep = '';
  }

  step(name) {
    this.currentStep = name;
    console.log(`[step] ${name}`);
  }

  check(name, condition, detail) {
    const ok = Boolean(condition);
    const detailText = detail === undefined || detail === null ? '' : String(detail);
    this.checks.push({
      name,
      ok,
      detail: truncate(detailText, 4000),
      step: this.currentStep,
    });
    console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detailText ? ` :: ${truncate(detailText, 600)}` : ''}`);
    if (!ok) throw new CheckFailure(name, truncate(detailText, 600));
  }

  get passed() {
    return this.checks.filter((entry) => entry.ok).length;
  }

  get failed() {
    return this.checks.filter((entry) => !entry.ok).length;
  }
}

module.exports = { Checker, CheckFailure, truncate };
