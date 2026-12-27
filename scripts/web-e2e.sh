#!/usr/bin/env bash
# Browser end-to-end tests for the WebUI.
#
# Uses the real `ffmpegfreeui-rs-web` service with the e2e WASM bundle, temporary
# data/media directories, a host FFmpeg fixture and the preinstalled Chromium
# (through `playwright-core`; nothing downloads a browser). The production
# bundle is smoke-tested in a second phase with its own data directory and port.
#
# Usage:
#   scripts/web-e2e.sh [--suites a,b] [--keep] [--shots]
#   scripts/web-e2e.sh --help
#
# Steps: build e2e + production WASM bundles and the web server -> generate test
# media with the host FFmpeg fixture -> start the e2e service on a free loopback
# port (password auth, temporary data/media, fixture mounted for the server) ->
# run scripts/webui-e2e/run.js -> stop the service -> run the production smoke
# suite against a separate service/data directory/port -> teardown.
#
# Evidence defaults to artifacts/web-e2e (logs/, results/, failures/, shots/,
# work/); set WEB_E2E_EVIDENCE_DIR to place it elsewhere. Server/build/run logs
# are always kept; temporary data/media are removed unless --keep is given.
#
# Environment:
#   WEB_E2E_EVIDENCE_DIR   evidence directory (default: <repo>/artifacts/web-e2e)
#   FFMPEG_FIXTURE_DIR     directory containing host ffmpeg/ffprobe (default:
#                          /usr/bin when present, else <repo>/../ffmpeg)
#   WEB_E2E_PASSWORD       service password (default: web-e2e-test-password)
#   WEB_E2E_SKIP_BUILD=1   reuse existing bundles/binary (local debugging)
#   WEB_E2E_SERVER_BIN     service binary (default: target/release/ffmpegfreeui-rs-web)
#   WEB_E2E_NO_BWRAP=1     run the service without bwrap (no FFmpeg isolation)
#   WEB_E2E_FORCE_NO_GPU=1 hide /sys/class/drm inside the bwrap service to
#                          exercise the monitor no-GPU degradation path
#   PLAYWRIGHT_BROWSERS_PATH / CHROMIUM_EXECUTABLE
#                          preinstalled browser location; when unset, the local
#                          .buildenv/ms-playwright cache is used if present
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd -P)"

SUITES_ARG=""
KEEP=0
SHOTS=0

usage() {
  cat <<'EOF'
用法：scripts/web-e2e.sh [--suites a,b] [--keep] [--shots]
      scripts/web-e2e.sh --help

用真实 ffmpegfreeui-rs-web 服务 + e2e WASM 构建 + 临时 data/media + 宿主 FFmpeg
fixture + 预装 Chromium（playwright-core；不下载浏览器）运行浏览器端到端测试；
随后用独立 data 目录与端口对生产构建运行 prod-smoke。

选项：
  --suites a,b   只运行指定套件（默认全部；prod-smoke 单独走生产阶段）
  --keep         保留临时 data/media/fixture 目录（失败排查）
  --shots        保存页面截图到 <证据目录>/shots
  -h, --help     显示本帮助

环境变量：
  WEB_E2E_EVIDENCE_DIR   证据目录（默认 <repo>/artifacts/web-e2e）
  FFMPEG_FIXTURE_DIR     宿主 ffmpeg/ffprobe 目录（默认 /usr/bin，其次 <repo>/../ffmpeg）
  WEB_E2E_PASSWORD       服务密码（默认 web-e2e-test-password）
  WEB_E2E_SKIP_BUILD=1   复用已有构建产物与二进制（本地调试）
  WEB_E2E_SERVER_BIN     服务二进制（默认 target/release/ffmpegfreeui-rs-web）
  WEB_E2E_NO_BWRAP=1     不使用 bwrap 隔离服务中的 FFmpeg
  WEB_E2E_FORCE_NO_GPU=1 在 bwrap 服务中隐藏 /sys/class/drm（验证监控无 GPU 降级）
  PLAYWRIGHT_BROWSERS_PATH / CHROMIUM_EXECUTABLE
                         预装浏览器位置；未设置时会尝试 .buildenv/ms-playwright

构建/运行/服务日志写入 <证据目录>/logs；结果 JSON 写入 <证据目录>/results；
失败产物写入 <证据目录>/failures；临时目录默认在退出时清理。
EOF
}

log() { printf '[web-e2e] %s\n' "$*"; }
warn() { printf '[web-e2e][警告] %s\n' "$*" >&2; }
die() { printf '[web-e2e][错误] %s\n' "$*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --suites)
      [ $# -ge 2 ] || { printf '[web-e2e][错误] --suites 需要逗号分隔的套件名\n' >&2; exit 2; }
      SUITES_ARG="$2"
      shift
      ;;
    --suites=*)
      SUITES_ARG="${1#--suites=}"
      ;;
    --keep)
      KEEP=1
      ;;
    --shots)
      SHOTS=1
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      printf '[web-e2e][错误] 未知参数：%s\n' "$1" >&2
      usage >&2
      exit 2
      ;;
  esac
  shift
done

command -v node >/dev/null 2>&1 || die "未找到 node（仅测试使用 Node；产品运行不需要 Node）"
command -v python3 >/dev/null 2>&1 || die "未找到 python3（约束审计需要）"
command -v curl >/dev/null 2>&1 || die "未找到 curl（健康检查需要）"
command -v gzip >/dev/null 2>&1 || die "未找到 gzip（WASM 构建需要）"
command -v setsid >/dev/null 2>&1 || die "未找到 setsid（服务进程组管理需要）"

E2E_APP="$REPO_ROOT/scripts/webui-e2e"
[ -f "$E2E_APP/run.js" ] || die "缺少 $E2E_APP/run.js"
[ -f "$REPO_ROOT/scripts/build-webui-wasm.sh" ] || die "缺少 scripts/build-webui-wasm.sh"

if ! ( cd "$E2E_APP" && node -e "require('playwright-core')" ) >/dev/null 2>&1; then
  die "缺少测试依赖 playwright-core：请先在 scripts/webui-e2e 执行 npm ci（锁版本 1.66.1；不会下载浏览器）"
fi

if [ -z "${PLAYWRIGHT_BROWSERS_PATH:-}" ] && [ -d "$REPO_ROOT/.buildenv/ms-playwright" ]; then
  export PLAYWRIGHT_BROWSERS_PATH="$REPO_ROOT/.buildenv/ms-playwright"
fi

EVIDENCE_DIR="${WEB_E2E_EVIDENCE_DIR:-$REPO_ROOT/artifacts/web-e2e}"
case "$EVIDENCE_DIR" in
  /*) ;;
  *) EVIDENCE_DIR="$REPO_ROOT/$EVIDENCE_DIR" ;;
esac
mkdir -p "$EVIDENCE_DIR"
EVIDENCE_DIR="$(cd "$EVIDENCE_DIR" && pwd -P)"
mkdir -p "$EVIDENCE_DIR/logs" "$EVIDENCE_DIR/results" "$EVIDENCE_DIR/failures" "$EVIDENCE_DIR/shots" "$EVIDENCE_DIR/work"

RUN_ID="${WEB_E2E_RUN_ID:-$(date +%Y%m%d-%H%M%S)-$$}"
WORK_DIR="$(mktemp -d "$EVIDENCE_DIR/work/run-${RUN_ID}.XXXXXX")"
SERVER_PID=""
E2E_SERVER_CHILD_PID_FILE="$WORK_DIR/e2e-server-child.pid"
E2E_SERVER_RESTART_FLAG="$WORK_DIR/e2e-server-restart.flag"

# --- suites selection -------------------------------------------------------
KNOWN_SUITES="$( cd "$E2E_APP" && node run.js --list | awk -F'\t' '{print $3}' )" \
  || die "无法列出 e2e 套件（scripts/webui-e2e/run.js --list 失败）"

E2E_SUITES=()
RUN_E2E=0
RUN_PROD=0
if [ -z "$SUITES_ARG" ]; then
  RUN_E2E=1
  RUN_PROD=1
else
  IFS=',' read -r -a REQUESTED_SUITES <<< "$SUITES_ARG"
  for raw in "${REQUESTED_SUITES[@]}"; do
    name="$(printf '%s' "$raw" | tr -d '[:space:]')"
    [ -n "$name" ] || die "--suites 包含空套件名"
    case "$name" in
      *[!a-zA-Z0-9_-]*) die "非法套件名：$name" ;;
    esac
    if ! printf '%s\n' "$KNOWN_SUITES" | grep -qxF "$name"; then
      die "未知套件：$name（可用：$(printf '%s' "$KNOWN_SUITES" | tr '\n' ' ')）"
    fi
    if [ "$name" = "prod-smoke" ]; then
      RUN_PROD=1
    else
      E2E_SUITES+=("$name")
      RUN_E2E=1
    fi
  done
fi
if [ "${#E2E_SUITES[@]}" -gt 0 ]; then
  E2E_SUITE_FILTER="$(IFS=','; printf '%s' "${E2E_SUITES[*]}")"
else
  E2E_SUITE_FILTER=""
fi

# --- host FFmpeg fixture ----------------------------------------------------
FFMPEG_FIXTURE_DIR="${FFMPEG_FIXTURE_DIR:-}"
if [ -z "$FFMPEG_FIXTURE_DIR" ]; then
  if [ -x /usr/bin/ffmpeg ] && [ -x /usr/bin/ffprobe ]; then
    FFMPEG_FIXTURE_DIR=/usr/bin
  elif [ -x "$REPO_ROOT/../ffmpeg/ffmpeg" ] && [ -x "$REPO_ROOT/../ffmpeg/ffprobe" ]; then
    FFMPEG_FIXTURE_DIR="$REPO_ROOT/../ffmpeg"
  else
    die "找不到宿主 ffmpeg/ffprobe：请设置 FFMPEG_FIXTURE_DIR"
  fi
fi
[ -d "$FFMPEG_FIXTURE_DIR" ] || die "FFMPEG_FIXTURE_DIR 不是目录：$FFMPEG_FIXTURE_DIR"
FFMPEG_FIXTURE_DIR="$(cd "$FFMPEG_FIXTURE_DIR" && pwd -P)"
[ -x "$FFMPEG_FIXTURE_DIR/ffmpeg" ] || die "缺少可执行文件：$FFMPEG_FIXTURE_DIR/ffmpeg"
[ -x "$FFMPEG_FIXTURE_DIR/ffprobe" ] || die "缺少可执行文件：$FFMPEG_FIXTURE_DIR/ffprobe"
MEDIA_FFMPEG="$FFMPEG_FIXTURE_DIR/ffmpeg"

# Run the service inside a mount namespace when bubblewrap is available: the
# fixture is exposed as /opt/ffmpeg and the host's ffmpeg/ffprobe/ffplay are
# masked, matching a deployment without a bundled FFmpeg. `/opt` may be a
# symlink (e.g. to var/opt on some distributions) or a real directory; the
# fixture is mounted under the resolved /opt directory so /opt/ffmpeg works
# in both layouts. Without bwrap the fixture directory is used directly and
# no isolation is claimed.
BWRAP=0
if [ "${WEB_E2E_NO_BWRAP:-0}" != "1" ] && command -v bwrap >/dev/null 2>&1; then
  if bwrap --bind / / true >/dev/null 2>&1; then
    BWRAP=1
  else
    warn "bwrap 不可用：关闭 FFmpeg 隔离"
  fi
fi
BWRAP_MOUNT=()
if [ "$BWRAP" = 1 ]; then
  if [ "$FFMPEG_FIXTURE_DIR" = "/usr/bin" ]; then
    # Copy only the fixture binaries so the server sees a dedicated directory.
    FIXTURE_FOR_SERVER="$WORK_DIR/fixture-ffmpeg"
    mkdir -p "$FIXTURE_FOR_SERVER"
    for bin in ffmpeg ffprobe ffplay; do
      if [ -x "$FFMPEG_FIXTURE_DIR/$bin" ]; then
        cp -f "$FFMPEG_FIXTURE_DIR/$bin" "$FIXTURE_FOR_SERVER/$bin"
        chmod 755 "$FIXTURE_FOR_SERVER/$bin"
      fi
    done
  else
    FIXTURE_FOR_SERVER="$FFMPEG_FIXTURE_DIR"
  fi
  # Mount an empty "opt root" at the real /opt target and bind the fixture as
  # <opt-root>/ffmpeg. With /opt as a symlink the same path stays reachable;
  # with /opt as a real directory (e.g. Ubuntu) the mount target is /opt itself.
  OPT_REAL="$(readlink -f /opt 2>/dev/null || true)"
  if [ -z "$OPT_REAL" ] || [ ! -d "$OPT_REAL" ]; then
    die "无法解析 /opt 目录（readlink -f /opt）；bwrap 无法提供 /opt/ffmpeg fixture"
  fi
  OPT_ROOT="$WORK_DIR/opt-root"
  mkdir -p "$OPT_ROOT/ffmpeg"
  BWRAP_MOUNT=(--bind "$OPT_ROOT" "$OPT_REAL" --ro-bind "$FIXTURE_FOR_SERVER" "$OPT_REAL/ffmpeg")
  for bin in ffmpeg ffprobe ffplay; do
    if [ -e "/usr/bin/$bin" ]; then
      BWRAP_MOUNT+=(--ro-bind /dev/null "/usr/bin/$bin")
    fi
  done
  if [ "${WEB_E2E_FORCE_NO_GPU:-0}" = "1" ] && [ -d /sys/class/drm ]; then
    BWRAP_MOUNT+=(--tmpfs /sys/class/drm)
  fi
  FFMPEG_DIR="/opt/ffmpeg"
  if ! bwrap --bind / / --dev /dev "${BWRAP_MOUNT[@]}" /bin/sh -c \
    'test -x /opt/ffmpeg/ffmpeg && test -x /opt/ffmpeg/ffprobe' >/dev/null 2>&1; then
    die "bwrap 内无法访问 /opt/ffmpeg/ffmpeg 或 /opt/ffmpeg/ffprobe（/opt 实际目录：$OPT_REAL）"
  fi
else
  FIXTURE_FOR_SERVER="$FFMPEG_FIXTURE_DIR"
  FFMPEG_DIR="$FFMPEG_FIXTURE_DIR"
fi

# --- service process helpers ------------------------------------------------
start_server() {
  local name="$1"
  local data_dir="$2"
  local port="$3"
  local static_dir="$4"
  local log_file="$5"
  mkdir -p "$data_dir"
  : > "$log_file"
  local -a command
  if [ "$BWRAP" = 1 ]; then
    command=(
      bwrap --bind / / --dev /dev
      "${BWRAP_MOUNT[@]}"
    )
    command+=(
      env "FFMPEGFREEUI_RS_WEB_PASSWORD=$PASSWORD"
      "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS=$MEDIA_DIR"
      "$SERVER_BIN"
      --data-dir "$data_dir"
      --bind "127.0.0.1:$port"
      --static-dir "$static_dir"
    )
  else
    command=(
      env "FFMPEGFREEUI_RS_WEB_PASSWORD=$PASSWORD"
      "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS=$MEDIA_DIR"
      "$SERVER_BIN"
      --data-dir "$data_dir"
      --bind "127.0.0.1:$port"
      --static-dir "$static_dir"
    )
  fi
  log "启动 $name 服务：127.0.0.1:$port static=$static_dir data=$data_dir"
  setsid "${command[@]}" >> "$log_file" 2>&1 &
  SERVER_PID=$!
}

# E2E service launcher used by the restart/fault-injection suites: a tiny
# supervisor starts each service child in its own session/process group,
# reaps it on teardown, and supports a graceful in-place restart requested by
# writing the restart flag and sending SIGTERM to the child group in
# `E2E_SERVER_CHILD_PID_FILE`. The restarted child keeps the same port, data
# directory and static bundle; sessions/logs are in-memory and disappear, as
# they do in a real service restart.
start_restartable_server() {
  local name="$1"
  local data_dir="$2"
  local port="$3"
  local static_dir="$4"
  local log_file="$5"
  mkdir -p "$data_dir"
  : > "$log_file"
  local -a command
  if [ "$BWRAP" = 1 ]; then
    command=(
      bwrap --bind / / --dev /dev
      "${BWRAP_MOUNT[@]}"
      env "FFMPEGFREEUI_RS_WEB_PASSWORD=$PASSWORD"
      "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS=$MEDIA_DIR"
      "$SERVER_BIN"
      --data-dir "$data_dir"
      --bind "127.0.0.1:$port"
      --static-dir "$static_dir"
    )
  else
    command=(
      env "FFMPEGFREEUI_RS_WEB_PASSWORD=$PASSWORD"
      "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS=$MEDIA_DIR"
      "$SERVER_BIN"
      --data-dir "$data_dir"
      --bind "127.0.0.1:$port"
      --static-dir "$static_dir"
    )
  fi
  local launcher="$WORK_DIR/e2e-server-loop.sh"
  local command_script="$WORK_DIR/e2e-server-command.sh"
  {
    printf '#!/usr/bin/env bash\n'
    printf 'exec'
    for arg in "${command[@]}"; do
      printf ' %q' "$arg"
    done
    printf '\n'
  } > "$command_script"
  chmod 755 "$command_script"
  cat > "$launcher" <<EOF
#!/usr/bin/env bash
set -u
child=""
cleanup() {
  if [ -n "\${child:-}" ] && kill -0 "\$child" 2>/dev/null; then
    kill -TERM -- "-\$child" 2>/dev/null || kill -TERM "\$child" 2>/dev/null || true
    wait "\$child" 2>/dev/null || true
  fi
  exit 0
}
trap cleanup TERM INT
while :; do
  setsid "$command_script" >> "$log_file" 2>&1 &
  child=\$!
  printf '%s\n' "\$child" > "$E2E_SERVER_CHILD_PID_FILE"
  wait "\$child"
  rc=\$?
  old_child="\$child"
  child=""
  if [ -f "$E2E_SERVER_RESTART_FLAG" ]; then
    rm -f "$E2E_SERVER_RESTART_FLAG"
    # bwrap can exit before the web server inside it finishes graceful
    # shutdown; wait for the whole old process group to disappear so the new
    # server can acquire the data-directory lock.
    waited=0
    while kill -0 -- "-\$old_child" 2>/dev/null && [ "\$waited" -lt 300 ]; do
      sleep 0.1
      waited=\$((waited + 1))
    done
    continue
  fi
  exit "\$rc"
done
EOF
  chmod 755 "$launcher"
  rm -f "$E2E_SERVER_RESTART_FLAG" "$E2E_SERVER_CHILD_PID_FILE"
  log "启动 $name 服务（可重启）：127.0.0.1:$port static=$static_dir data=$data_dir"
  setsid "$launcher" >> "$log_file" 2>&1 &
  SERVER_PID=$!
}

wait_health() {
  local name="$1"
  local port="$2"
  local pid="$3"
  local timeout="${4:-45}"
  local deadline=$((SECONDS + timeout))
  while [ "$SECONDS" -lt "$deadline" ]; do
    if ! kill -0 "$pid" 2>/dev/null; then
      warn "$name 服务进程提前退出"
      return 1
    fi
    if curl -fsS --max-time 2 "http://127.0.0.1:$port/healthz" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.2
  done
  warn "$name 服务健康检查超时（${timeout}s）"
  return 1
}

stop_server() {
  if [ -n "${SERVER_PID:-}" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
    kill -TERM -- "-$SERVER_PID" 2>/dev/null || kill -TERM "$SERVER_PID" 2>/dev/null || true
    local waited=0
    while kill -0 "$SERVER_PID" 2>/dev/null && [ "$waited" -lt 80 ]; do
      sleep 0.1
      waited=$((waited + 1))
    done
    if kill -0 "$SERVER_PID" 2>/dev/null; then
      kill -KILL -- "-$SERVER_PID" 2>/dev/null || kill -KILL "$SERVER_PID" 2>/dev/null || true
    fi
    wait "$SERVER_PID" 2>/dev/null || true
  fi
  SERVER_PID=""
}

cleanup() {
  local status=$?
  trap - EXIT INT TERM
  stop_server
  if [ "$KEEP" = 1 ]; then
    log "保留临时数据：$WORK_DIR"
  else
    case "$WORK_DIR" in
      "$EVIDENCE_DIR"/work/run-*) rm -rf -- "$WORK_DIR" ;;
      *) warn "拒绝清理非预期路径：$WORK_DIR" ;;
    esac
  fi
  if [ "$status" -ne 0 ]; then
    warn "失败；日志：$EVIDENCE_DIR/logs（失败产物：$EVIDENCE_DIR/failures）"
  fi
  exit "$status"
}
trap cleanup EXIT INT TERM

# --- build bundles + server -------------------------------------------------
SKIP_BUILD="${WEB_E2E_SKIP_BUILD:-0}"
BUILD_E2E_LOG="$EVIDENCE_DIR/logs/build-webui-e2e-$RUN_ID.log"
BUILD_PROD_LOG="$EVIDENCE_DIR/logs/build-webui-prod-$RUN_ID.log"
BUILD_SERVER_LOG="$EVIDENCE_DIR/logs/build-web-server-$RUN_ID.log"
if [ "$SKIP_BUILD" != "1" ]; then
  log "构建 e2e WASM 资源（web/dist-e2e）..."
  if ! "$REPO_ROOT/scripts/build-webui-wasm.sh" --e2e --dist web/dist-e2e > "$BUILD_E2E_LOG" 2>&1; then
    tail -n 30 "$BUILD_E2E_LOG" >&2 || true
    die "e2e WASM 构建失败（日志：$BUILD_E2E_LOG）"
  fi
  log "构建生产 WASM 资源（web/dist）..."
  if ! "$REPO_ROOT/scripts/build-webui-wasm.sh" --dist web/dist > "$BUILD_PROD_LOG" 2>&1; then
    tail -n 30 "$BUILD_PROD_LOG" >&2 || true
    die "生产 WASM 构建失败（日志：$BUILD_PROD_LOG）"
  fi
  log "构建 Web 服务（release）..."
  if ! "$REPO_ROOT/scripts/cargo.sh" build --release --locked -p ffmpegfreeui-rs-web > "$BUILD_SERVER_LOG" 2>&1; then
    tail -n 40 "$BUILD_SERVER_LOG" >&2 || true
    die "Web 服务构建失败（日志：$BUILD_SERVER_LOG）"
  fi
else
  log "跳过构建（WEB_E2E_SKIP_BUILD=1），复用现有产物"
fi

SERVER_BIN="${WEB_E2E_SERVER_BIN:-$REPO_ROOT/target/release/ffmpegfreeui-rs-web}"
[ -x "$SERVER_BIN" ] || die "缺少 Web 服务二进制：$SERVER_BIN"
[ -f "$REPO_ROOT/web/dist/index.html" ] || die "缺少生产构建：$REPO_ROOT/web/dist/index.html"
[ -f "$REPO_ROOT/web/dist-e2e/index.html" ] || die "缺少 e2e 构建：$REPO_ROOT/web/dist-e2e/index.html"

# --- test media -------------------------------------------------------------
MEDIA_DIR="$WORK_DIR/media"
mkdir -p "$MEDIA_DIR/in" "$MEDIA_DIR/out"
MEDIA_LOG="$EVIDENCE_DIR/logs/media-$RUN_ID.log"
{
  echo "[web-e2e] host ffmpeg fixture: $MEDIA_FFMPEG"
  "$MEDIA_FFMPEG" -version | head -n 1
  "$MEDIA_FFMPEG" -y -hide_banner -loglevel error \
    -f lavfi -i "testsrc2=size=320x240:rate=24" \
    -f lavfi -i "sine=frequency=440:sample_rate=48000" \
    -t 2 -c:v mpeg4 -q:v 6 -c:a aac -b:a 64k -shortest "$MEDIA_DIR/in/clip.mp4"
  "$MEDIA_FFMPEG" -y -hide_banner -loglevel error \
    -f lavfi -i "testsrc2=size=320x240:rate=24" \
    -f lavfi -i "sine=frequency=440:sample_rate=48000" \
    -t 2 -c:v libvpx -b:v 300k -c:a libopus -b:a 64k -shortest "$MEDIA_DIR/in/clip.webm"
  "$MEDIA_FFMPEG" -y -hide_banner -loglevel error \
    -f lavfi -i "sine=frequency=440:sample_rate=48000" \
    -t 2 -vn -c:a libopus -b:a 64k "$MEDIA_DIR/in/audio.ogg"
} > "$MEDIA_LOG" 2>&1 || {
  tail -n 30 "$MEDIA_LOG" >&2 || true
  die "测试媒体生成失败（日志：$MEDIA_LOG）"
}
printf 'not a media file\n' > "$MEDIA_DIR/in/invalid.mp4"
ls -l "$MEDIA_DIR/in" >> "$MEDIA_LOG" 2>&1 || true

PASSWORD="${WEB_E2E_PASSWORD:-web-e2e-test-password}"

free_port() {
  node -e 'const net = require("node:net"); const server = net.createServer(); server.on("error", (error) => { console.error(error.message); process.exit(1); }); server.listen(0, "127.0.0.1", () => { const address = server.address(); console.log(address.port); server.close(); });'
}

PORT_E2E="$(free_port)" || die "无法分配 e2e 服务端口"
PORT_PROD="$(free_port)" || die "无法分配生产服务端口"
if [ "$PORT_E2E" = "$PORT_PROD" ]; then
  PORT_PROD="$(free_port)" || die "无法分配生产服务端口"
fi
[ "$PORT_E2E" != "$PORT_PROD" ] || die "无法获得两个不同的空闲端口"

run_phase() {
  local phase="$1"
  local base_url="$2"
  local data_dir="$3"
  local suite_filter="$4"
  local server_log="$5"
  local run_log="$EVIDENCE_DIR/logs/run-$phase-$RUN_ID.log"
  local -a args=(--phase "$phase")
  if [ -n "$suite_filter" ]; then
    args+=(--suite "$suite_filter")
  fi
  if [ "$SHOTS" = 1 ]; then
    args+=(--shots)
  fi
  log "$phase 阶段：node scripts/webui-e2e/run.js ${args[*]}"
  set +e
  (
    cd "$REPO_ROOT"
    env \
      BASE_URL="$base_url" \
      PASSWORD="$PASSWORD" \
      MEDIA_DIR="$MEDIA_DIR" \
      DATA_DIR="$data_dir" \
      FFMPEG_DIR="$FFMPEG_DIR" \
      FFMPEG_FIXTURE_DIR="$FFMPEG_FIXTURE_DIR" \
      SHOTS_DIR="$EVIDENCE_DIR/shots" \
      PROD_DIST="$REPO_ROOT/web/dist" \
      E2E_DIST="$REPO_ROOT/web/dist-e2e" \
      E2E_LOGS_DIR="$EVIDENCE_DIR/logs" \
      E2E_RESULTS_DIR="$EVIDENCE_DIR/results" \
      E2E_FAILURES_DIR="$EVIDENCE_DIR/failures" \
      E2E_PHASE="$phase" \
      E2E_RUN_ID="$RUN_ID" \
      E2E_SHOTS="$SHOTS" \
      E2E_SERVER_CHILD_PID_FILE="$E2E_SERVER_CHILD_PID_FILE" \
      E2E_SERVER_RESTART_FLAG="$E2E_SERVER_RESTART_FLAG" \
      node "$E2E_APP/run.js" "${args[@]}"
  ) 2>&1 | tee "$run_log"
  local status=${PIPESTATUS[0]}
  set -e
  if [ "$status" -ne 0 ]; then
    warn "$phase 阶段失败（运行日志：$run_log；服务日志：$server_log）"
  fi
  return "$status"
}

# --- e2e phase --------------------------------------------------------------
if [ "$RUN_E2E" = 1 ]; then
  DATA_E2E="$WORK_DIR/data-e2e"
  mkdir -p "$DATA_E2E"
  SERVER_LOG_E2E="$EVIDENCE_DIR/logs/server-e2e-$RUN_ID.log"
  start_restartable_server e2e "$DATA_E2E" "$PORT_E2E" "$REPO_ROOT/web/dist-e2e" "$SERVER_LOG_E2E"
  if ! wait_health e2e "$PORT_E2E" "$SERVER_PID"; then
    tail -n 40 "$SERVER_LOG_E2E" >&2 || true
    die "e2e 服务未就绪（日志：$SERVER_LOG_E2E）"
  fi
  if ! run_phase e2e "http://127.0.0.1:$PORT_E2E" "$DATA_E2E" "$E2E_SUITE_FILTER" "$SERVER_LOG_E2E"; then
    stop_server
    exit 1
  fi
  stop_server
fi

# --- production smoke phase -------------------------------------------------
if [ "$RUN_PROD" = 1 ]; then
  DATA_PROD="$WORK_DIR/data-prod"
  mkdir -p "$DATA_PROD"
  SERVER_LOG_PROD="$EVIDENCE_DIR/logs/server-prod-$RUN_ID.log"
  start_server prod "$DATA_PROD" "$PORT_PROD" "$REPO_ROOT/web/dist" "$SERVER_LOG_PROD"
  if ! wait_health prod "$PORT_PROD" "$SERVER_PID"; then
    tail -n 40 "$SERVER_LOG_PROD" >&2 || true
    die "生产服务未就绪（日志：$SERVER_LOG_PROD）"
  fi
  if ! run_phase prod "http://127.0.0.1:$PORT_PROD" "$DATA_PROD" "prod-smoke" "$SERVER_LOG_PROD"; then
    stop_server
    exit 1
  fi
  stop_server
fi

log "全部通过（运行 ID：$RUN_ID；结果：$EVIDENCE_DIR/results；日志：$EVIDENCE_DIR/logs）"
if [ "$SHOTS" = 1 ]; then
  log "截图：$EVIDENCE_DIR/shots"
fi
