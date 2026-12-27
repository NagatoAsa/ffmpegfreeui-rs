'use strict';

// Every routable main page and secondary page of the WebUI. The title is the
// page title shown in the browser tab (secondary pages use their parent title);
// `route` is exactly what `?page=<route>` accepts and what the shell writes back.
const ROUTES = [
  { route: 'start', title: '起始页面' },
  { route: 'queue', title: '编码队列' },
  { route: 'prepare', title: '准备文件' },
  { route: 'preset-panel/overview', title: '参数面板' },
  { route: 'preset-panel/manager', title: '参数面板' },
  { route: 'preset-panel/output', title: '参数面板' },
  { route: 'preset-panel/decode', title: '参数面板' },
  { route: 'preset-panel/video-encoder', title: '参数面板' },
  { route: 'preset-panel/frame', title: '参数面板' },
  { route: 'preset-panel/quality', title: '参数面板' },
  { route: 'preset-panel/color', title: '参数面板' },
  { route: 'preset-panel/audio', title: '参数面板' },
  { route: 'preset-panel/clip', title: '参数面板' },
  { route: 'preset-panel/filter-order', title: '参数面板' },
  { route: 'preset-panel/custom-args', title: '参数面板' },
  { route: 'preset-panel/stream-control', title: '参数面板' },
  { route: 'preset-panel/extras', title: '参数面板' },
  { route: 'preset-panel/frame-server', title: '参数面板' },
  { route: 'probe', title: 'ffprobe 媒体信息' },
  { route: 'player', title: '调试播放器' },
  { route: 'monitor', title: '性能监控' },
  { route: 'tools/concat', title: '集成工具' },
  { route: 'tools/mux', title: '集成工具' },
  { route: 'tools/extract', title: '集成工具' },
  { route: 'tools/quality', title: '集成工具' },
  { route: 'tools/bitrate', title: '集成工具' },
  { route: 'tools/whisper', title: '集成工具' },
  { route: 'settings/ffmpeg-versions', title: '软件设置' },
  { route: 'settings/queue-recovery', title: '软件设置' },
  { route: 'settings/interface', title: '软件设置' },
  { route: 'settings/schedule', title: '软件设置' },
  { route: 'settings/behavior', title: '软件设置' },
  { route: 'settings/advanced', title: '软件设置' },
  { route: 'about', title: '关于' },
];

function routeFileName(route) {
  return String(route).replace(/[^a-z0-9-]+/gi, '-');
}

module.exports = { ROUTES, routeFileName };
