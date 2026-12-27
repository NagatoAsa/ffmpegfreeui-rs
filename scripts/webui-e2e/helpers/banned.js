'use strict';

// User-visible Web-only labels that must never appear in the WebUI or its
// notices, errors and status state. Keep in sync with the source-label audit in
// scripts/check-webui-constraints.py.
const BANNED_PHRASES = Object.freeze([
  'Web 端',
  'Web端',
  'Web 版',
  'Web 不支持',
  '仅桌面生效',
  '仅限桌面',
  '浏览器端',
  '服务端不支持',
  '服务端不提供',
  'Web 适配器未安装',
  '非 ffprobe 原始输出',
]);

function findBanned(text) {
  const value = typeof text === 'string' ? text : String(text === undefined || text === null ? '' : text);
  return BANNED_PHRASES.filter((phrase) => value.includes(phrase));
}

function findBannedInJson(value) {
  let text;
  try {
    text = JSON.stringify(value === undefined ? null : value) || '';
  } catch (error) {
    text = String(value);
  }
  return findBanned(text);
}

module.exports = { BANNED_PHRASES, findBanned, findBannedInJson };
