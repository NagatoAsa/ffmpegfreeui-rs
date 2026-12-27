#!/usr/bin/env bash
# 开发工具链更新/校验（可重复运行、幂等）。
#
# 主工具链：$HOME/.rustup 的 stable 通道（由本脚本更新）；$HOME/.cargo 作为 CARGO_HOME。
# 项目内 .buildenv/rustup-home 仅作离线/回退来源，本脚本不会写入或复制到该目录。
#
# 用法：
#   scripts/dev-env/update-toolchain.sh            # 立即更新 stable、targets 并校验 wasm-bindgen
#   scripts/dev-env/update-toolchain.sh --check    # 只读检查当前/最新版本、targets、wasm-bindgen
#   scripts/dev-env/update-toolchain.sh --force    # 忽略 24h 节流，强制更新
#   scripts/dev-env/update-toolchain.sh --auto     # 自动模式：本地非 CI 且距上次尝试 >=24h 才更新；
#                                                  # 失败/跳过都不阻塞调用方（始终退出 0）
#
# 退出码（手动/--check）：
#   0 已是最新且所需 targets 与 wasm-bindgen 就绪（--auto 恒为 0）
#   1 有可用更新、缺少 targets/wasm-bindgen，或更新失败（已有可用工具链保留）
#   2 用法错误、找不到 rustup、或离线/无法完成检查
#
# 环境变量：
#   FFMPEGFREEUI_RS_AUTO_UPDATE_TOOLCHAIN=0  关闭自动更新（--auto 直接跳过）
#   FFMPEGFREEUI_RS_RUSTUP_HOME=...          默认 $HOME/.rustup
#   FFMPEGFREEUI_RS_CARGO_HOME=...           默认 $HOME/.cargo
#   FFMPEGFREEUI_RS_RUSTUP_BIN=...           默认 PATH 中的 rustup
#   FFMPEGFREEUI_RS_TOOLCHAIN_UPDATE_INTERVAL 自动更新间隔秒数，默认 86400
#   FFMPEGFREEUI_RS_TOOLCHAIN_STATE_DIR=...  stamp/日志/lock 目录，默认项目 .buildenv（测试可覆盖）
#   WASM_BINDGEN=...                         显式指定 wasm-bindgen CLI（必须与 Cargo.lock 版本一致）
#
# 说明：不打印/不落盘环境变量、镜像、凭据、URL 或外部命令原始输出；日志只追加脚本生成的
#       脱敏摘要（模式、退出码、版本、targets、wasm-bindgen 状态）。rustup/curl/tar 的
#       stdout/stderr 仅捕获到内存后丢弃（可能含 RUSTUP_DIST_SERVER 等环境中的 URL/userinfo/token）。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BUILDENV="$ROOT/.buildenv"
STATE_DIR="${FFMPEGFREEUI_RS_TOOLCHAIN_STATE_DIR:-$BUILDENV}"
STAMP="$STATE_DIR/toolchain-update.stamp"
LOG="$STATE_DIR/logs/toolchain-update.log"
LOCK="$STATE_DIR/toolchain-update.lock"
RUSTUP_HOME_DIR="${FFMPEGFREEUI_RS_RUSTUP_HOME:-${HOME}/.rustup}"
CARGO_HOME_DIR="${FFMPEGFREEUI_RS_CARGO_HOME:-${HOME}/.cargo}"
RUSTUP_BIN=""
interval_raw="${FFMPEGFREEUI_RS_TOOLCHAIN_UPDATE_INTERVAL:-86400}"
case "$interval_raw" in
  ''|*[!0-9]*) INTERVAL=86400 ;;
  *) INTERVAL="$interval_raw" ;;
esac

# 必须保持可用的 targets：Linux 本机基线 + Wasm + Windows x64/ARM64 + Linux ARM64。
REQUIRED_TARGETS=(
  x86_64-unknown-linux-gnu
  wasm32-unknown-unknown
  x86_64-pc-windows-msvc
  aarch64-pc-windows-msvc
  aarch64-unknown-linux-gnu
)

info() { printf '[update-toolchain] %s\n' "$*" >&2; }
warn() { printf '[update-toolchain][警告] %s\n' "$*" >&2; }

usage() {
  cat <<'USAGE'
用法：
  scripts/dev-env/update-toolchain.sh            更新 HOME 的 stable 通道、安装 targets、校验 wasm-bindgen
  scripts/dev-env/update-toolchain.sh --check    只读检查状态（0=就绪，1=需更新/缺组件，2=离线/错误）
  scripts/dev-env/update-toolchain.sh --force    忽略 24h 节流强制更新
  scripts/dev-env/update-toolchain.sh --auto     自动模式（本地非 CI、24h 节流、fail-soft；恒退出 0）
  scripts/dev-env/update-toolchain.sh --help     显示本帮助

环境变量：FFMPEGFREEUI_RS_AUTO_UPDATE_TOOLCHAIN=0 关闭自动更新；CI=true 时 --auto 跳过；
FFMPEGFREEUI_RS_TOOLCHAIN_BIN 指向的工具链不受本脚本修改。详细说明见脚本头部注释。
USAGE
}

resolve_rustup() {
  if [ -n "${FFMPEGFREEUI_RS_RUSTUP_BIN:-}" ]; then
    [ -x "$FFMPEGFREEUI_RS_RUSTUP_BIN" ] || return 1
    printf '%s\n' "$FFMPEGFREEUI_RS_RUSTUP_BIN"
    return 0
  fi
  if command -v rustup >/dev/null 2>&1; then
    command -v rustup
    return 0
  fi
  if [ -x "${HOME}/.cargo/bin/rustup" ]; then
    printf '%s\n' "${HOME}/.cargo/bin/rustup"
    return 0
  fi
  return 1
}

run_rustup() {
  RUSTUP_HOME="$RUSTUP_HOME_DIR" CARGO_HOME="$CARGO_HOME_DIR" "$RUSTUP_BIN" "$@"
}

# 运行 rustup 并将合并输出仅保存在局部变量中丢弃：输出可能含 RUSTUP_DIST_SERVER 等环境中的
# URL/userinfo/token，绝不能写入日志、stamp 或回显。
run_rustup_quiet() {
  local discarded="" rc=0
  discarded="$(run_rustup "$@" 2>&1)" || rc=$?
  return "$rc"
}

# 日志只写脚本生成的脱敏摘要；调用方不得传入外部命令输出或环境变量值。
log_safe() {
  local mode_label="$1"
  shift
  mkdir -p "$(dirname "$LOG")" 2>/dev/null || true
  printf '%s [%s] %s\n' "$(date -Is)" "$mode_label" "$*" >>"$LOG" 2>/dev/null || true
}

stable_bin_path() {
  local d
  for d in "$RUSTUP_HOME_DIR"/toolchains/stable-*/bin; do
    if [ -x "$d/cargo" ] && [ -x "$d/rustc" ]; then
      printf '%s\n' "$d"
      return 0
    fi
  done
  printf '%s\n' "$RUSTUP_HOME_DIR/toolchains/stable-x86_64-unknown-linux-gnu/bin"
}

# 从 Cargo.lock 读取 wasm-bindgen crate 版本（固定 CLI 版本必须与它一致）。
lockfile_bindgen_version() {
  awk '
    /^\[\[package\]\]/ { want = 0; next }
    /^name = "wasm-bindgen"$/ { want = 1; next }
    want && /^version = "/ {
      v = $0
      sub(/^version = "/, "", v)
      sub(/"$/, "", v)
      print v
      exit
    }
  ' "$ROOT/Cargo.lock"
}

bindgen_version_of() {
  "$1" --version 2>/dev/null | awk 'NR == 1 { print $2 }' || true
}

bindgen_candidates() {
  local ver="$1"
  command -v wasm-bindgen 2>/dev/null || true
  printf '%s\n' "$ROOT/.buildenv/wasm-tools-prebuilt/wasm-bindgen-${ver}-x86_64-unknown-linux-musl/wasm-bindgen"
  printf '%s\n' "$ROOT/../.buildenv/wasm-tools-prebuilt/wasm-bindgen-${ver}-x86_64-unknown-linux-musl/wasm-bindgen"
}

# 查找版本匹配的 wasm-bindgen；显式 WASM_BINDGEN 不匹配时直接失败（不静默回退）。
discover_bindgen() {
  local ver="$1" cand got
  if [ -n "${WASM_BINDGEN:-}" ]; then
    cand="$WASM_BINDGEN"
    if [ -x "$cand" ] && [ "$(bindgen_version_of "$cand")" = "$ver" ]; then
      printf '%s\n' "$cand"
      return 0
    fi
    info "WASM_BINDGEN 不可执行或版本不匹配（需要 $ver）"
    return 1
  fi
  while IFS= read -r cand; do
    [ -n "$cand" ] || continue
    [ -x "$cand" ] || continue
    got="$(bindgen_version_of "$cand")"
    if [ "$got" = "$ver" ]; then
      printf '%s\n' "$cand"
      return 0
    fi
  done < <(bindgen_candidates "$ver")
  return 1
}

# 仅当本机没有任何匹配的 wasm-bindgen 时，安装固定版本到项目 .buildenv（不触碰 HOME 工具链）。
install_wasm_bindgen() {
  local ver="$1"
  local dest_root="$ROOT/.buildenv/wasm-tools-prebuilt"
  local dest_dir="$dest_root/wasm-bindgen-${ver}-x86_64-unknown-linux-musl"
  local tarball="$ROOT/../.buildenv/wasm-tools-prebuilt/wasm-bindgen.tar.gz"
  if [ -f "$tarball" ] && command -v tar >/dev/null 2>&1; then
    mkdir -p "$dest_root"
    if tar -xzf "$tarball" -C "$dest_root" >/dev/null 2>&1 &&
      [ -x "$dest_dir/wasm-bindgen" ] &&
      [ "$(bindgen_version_of "$dest_dir/wasm-bindgen")" = "$ver" ]; then
      info "已从工作区预置压缩包安装 wasm-bindgen $ver"
      return 0
    fi
  fi

  # 固定 wasm-bindgen 0.2.130 x86_64 发布包校验值（与 Dockerfile 一致）；未知版本不自动下载。
  local sha=""
  case "$ver" in
    0.2.130) sha="9687f3bb551b9f66f37ed32a40d7913a00f7962db653054e56857bc306c3227f" ;;
  esac
  if [ -z "$sha" ]; then
    warn "没有 wasm-bindgen $ver 的固定校验值，拒绝自动下载；请安装匹配的 CLI 或设置 WASM_BINDGEN"
    return 1
  fi
  if ! command -v curl >/dev/null 2>&1 || ! command -v tar >/dev/null 2>&1 || ! command -v sha256sum >/dev/null 2>&1; then
    warn "缺少 curl/tar/sha256sum，无法自动安装 wasm-bindgen $ver"
    return 1
  fi

  local tmp asset url actual
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/ffmpegfreeui-bindgen.XXXXXX")"
  asset="wasm-bindgen-${ver}-x86_64-unknown-linux-musl.tar.gz"
  url="https://github.com/wasm-bindgen/wasm-bindgen/releases/download/${ver}/${asset}"
  if curl -fsSL --retry 3 --connect-timeout 20 -o "$tmp/$asset" "$url" >/dev/null 2>&1; then
    actual="$(sha256sum "$tmp/$asset" | awk '{print $1}')"
    if [ "$actual" != "$sha" ]; then
      warn "wasm-bindgen 压缩包 sha256 不匹配（期望 $sha，实际 $actual）；拒绝安装"
    elif tar -xzf "$tmp/$asset" -C "$tmp" >/dev/null 2>&1 &&
      [ -x "$tmp/wasm-bindgen-${ver}-x86_64-unknown-linux-musl/wasm-bindgen" ]; then
      mkdir -p "$dest_dir"
      cp -p "$tmp/wasm-bindgen-${ver}-x86_64-unknown-linux-musl/wasm-bindgen" "$dest_dir/wasm-bindgen"
      if [ "$(bindgen_version_of "$dest_dir/wasm-bindgen")" = "$ver" ]; then
        rm -rf -- "$tmp"
        info "已安装 wasm-bindgen $ver 到项目 .buildenv/wasm-tools-prebuilt"
        return 0
      fi
    fi
  else
    warn "下载 wasm-bindgen $ver 失败（离线？）"
  fi
  rm -rf -- "$tmp"
  return 1
}

ensure_wasm_bindgen() {
  local ver candidate
  ver="$(lockfile_bindgen_version)"
  if [ -z "$ver" ]; then
    warn "无法从 Cargo.lock 读取 wasm-bindgen 版本"
    return 1
  fi
  if candidate="$(discover_bindgen "$ver")"; then
    info "wasm-bindgen ${ver} 就绪"
    return 0
  fi
  if [ -n "${WASM_BINDGEN:-}" ]; then
    warn "WASM_BINDGEN 不可执行或与 Cargo.lock（${ver}）不匹配；不自动安装覆盖显式指定的 CLI"
    return 1
  fi
  if install_wasm_bindgen "$ver"; then
    return 0
  fi
  warn "缺少与 Cargo.lock（${ver}）匹配的 wasm-bindgen CLI；WASM 构建不可用（可设置 WASM_BINDGEN）"
  return 1
}

write_stamp() {
  local status="$1" version="${2:-}"
  mkdir -p "$STATE_DIR" 2>/dev/null || return 0
  local tmp="$STAMP.tmp.$$"
  if printf '%s %s %s\n' "$(date +%s)" "$status" "$version" >"$tmp" 2>/dev/null; then
    mv -f -- "$tmp" "$STAMP" 2>/dev/null || rm -f -- "$tmp"
  fi
}

# stamp 在间隔内（无论上次成功或失败）：自动模式据此节流，避免离线时每条 cargo 命令都重试。
stamp_fresh() {
  [ -f "$STAMP" ] || return 1
  local ts status ignored
  read -r ts status ignored <"$STAMP" || true
  case "${ts:-}" in ''|*[!0-9]*) return 1 ;; esac
  local now
  now="$(date +%s)"
  [ "$now" -ge "$ts" ] && [ $((now - ts)) -lt "$INTERVAL" ]
}

# stamp 在间隔内且上次成功：手动运行默认据此跳过；--force 忽略。
stamp_fresh_ok() {
  stamp_fresh || return 1
  local ts status ignored
  read -r ts status ignored <"$STAMP" || true
  [ "${status:-}" = "ok" ]
}

acquire_lock() {
  local wait_secs="$1"
  command -v flock >/dev/null 2>&1 || return 0
  mkdir -p "$STATE_DIR" 2>/dev/null || return 0
  : >>"$LOCK" 2>/dev/null || return 0
  exec 9>>"$LOCK"
  flock -w "$wait_secs" 9
}

do_update() {
  local mode_label="$1"
  local before_full="" before_ver="" after_full="" after_ver="" update_ok=0 targets_ok=0 bindgen_ok=0
  local update_rc=0 default_rc=-1 add_rc=0
  local sb
  sb="$(stable_bin_path)"
  if [ -x "$sb/rustc" ]; then
    before_full="$("$sb/rustc" --version 2>/dev/null || true)"
    before_ver="$(printf '%s\n' "$before_full" | awk '{print $2}')"
  fi

  log_safe "$mode_label" "start"

  if [ -d "$RUSTUP_HOME_DIR" ] && [ ! -w "$RUSTUP_HOME_DIR" ]; then
    warn "RUSTUP_HOME 不可写（当前会话可能只读）；保留现有工具链"
    write_stamp failed "$before_ver"
    return 1
  fi
  if [ ! -d "$RUSTUP_HOME_DIR" ] && ! mkdir -p "$RUSTUP_HOME_DIR" 2>/dev/null; then
    warn "无法创建 RUSTUP_HOME；保留现有工具链"
    write_stamp failed "$before_ver"
    return 1
  fi
  if [ ! -d "$CARGO_HOME_DIR" ]; then mkdir -p "$CARGO_HOME_DIR" 2>/dev/null || true; fi

  info "更新 stable..."
  if run_rustup_quiet update stable --no-self-update; then
    update_ok=1
    update_rc=0
  else
    update_rc=$?
    warn "rustup update stable 失败（exit ${update_rc}）；保留现有可用工具链（日志：$LOG）"
  fi

  sb="$(stable_bin_path)"
  if [ "$update_ok" = 1 ]; then
    if [ ! -x "$sb/cargo" ] || [ ! -x "$sb/rustc" ]; then
      warn "更新后未找到可用的 stable 工具链；保留旧工具链"
      update_ok=0
    fi
  fi
  if [ -x "$sb/rustc" ]; then
    after_full="$("$sb/rustc" --version 2>/dev/null || true)"
    after_ver="$(printf '%s\n' "$after_full" | awk '{print $2}')"
  else
    after_ver="$before_ver"
  fi
  log_safe "$mode_label" "rustup update stable exit=${update_rc} old=${before_ver:-none} new=${after_ver:-none}"

  if [ "$update_ok" = 1 ]; then
    if run_rustup_quiet default stable; then
      default_rc=0
    else
      default_rc=$?
      warn "rustup default stable 失败（exit ${default_rc}）；保留现有默认工具链"
      update_ok=0
    fi
    log_safe "$mode_label" "rustup default stable exit=${default_rc}"
  fi

  if [ "$update_ok" = 1 ]; then
    local installed t
    local missing=()
    installed="$(run_rustup target list --installed --toolchain stable 2>/dev/null || true)"
    for t in "${REQUIRED_TARGETS[@]}"; do
      if printf '%s\n' "$installed" | grep -qxF "$t"; then
        continue
      fi
      info "安装 target：$t"
      if run_rustup_quiet target add --toolchain stable "$t"; then
        add_rc=0
      else
        add_rc=$?
        warn "安装 target 失败：$t（exit ${add_rc}；继续处理其余 target）"
      fi
    done
    installed="$(run_rustup target list --installed --toolchain stable 2>/dev/null || true)"
    for t in "${REQUIRED_TARGETS[@]}"; do
      if ! printf '%s\n' "$installed" | grep -qxF "$t"; then missing+=("$t"); fi
    done
    if [ "${#missing[@]}" -eq 0 ]; then
      targets_ok=1
      log_safe "$mode_label" "targets installed=${#REQUIRED_TARGETS[@]}/${#REQUIRED_TARGETS[@]}"
    else
      warn "缺少 targets：${missing[*]}（现有可用工具链保留；网络恢复后重跑本脚本）"
      log_safe "$mode_label" "targets missing=${missing[*]}"
    fi
  fi

  if ensure_wasm_bindgen; then bindgen_ok=1; fi
  log_safe "$mode_label" "wasm-bindgen expected=$(lockfile_bindgen_version) ok=${bindgen_ok}"

  if [ "$update_ok" = 1 ] && [ "$targets_ok" = 1 ] && [ "$bindgen_ok" = 1 ]; then
    write_stamp ok "$after_ver"
    log_safe "$mode_label" "result=ok stable=${after_ver:-unknown} targets=${#REQUIRED_TARGETS[@]}/${#REQUIRED_TARGETS[@]} wasm-bindgen=$(lockfile_bindgen_version)"
    info "stable ${before_full:-未安装} -> ${after_full:-未知}"
    info "targets：${#REQUIRED_TARGETS[@]}/${#REQUIRED_TARGETS[@]} 已安装；wasm-bindgen $(lockfile_bindgen_version) 已校验"
    info "完成（日志：$LOG）"
    return 0
  fi

  write_stamp failed "$after_ver"
  local failures=()
  [ "$update_ok" = 1 ] || failures+=("stable 更新")
  [ "$targets_ok" = 1 ] || failures+=("targets 安装")
  [ "$bindgen_ok" = 1 ] || failures+=("wasm-bindgen 校验")
  log_safe "$mode_label" "result=failed stable=${after_ver:-none} failures=${failures[*]}"
  warn "更新未全部完成：${failures[*]}；现有可用工具链保留（stable=${after_full:-无}）"
  return 1
}

# 仅比较 x.y.z 数字版本：$1 >= $2 时返回 0。用于把 rustup 报告的
# “update available: 1.101.0 -> 1.101.0” 同版本重建误报视为就绪。
version_ge() {
  [ "$1" = "$2" ] && return 0
  local top
  top="$(printf '%s\n%s\n' "$1" "$2" | sort -V | tail -n 1)"
  [ "$top" = "$1" ]
}

check_all() {
  local needs=0 incomplete=0 current_ver=""
  printf '工具链：stable（HOME rustup）\n'
  if ! RUSTUP_BIN="$(resolve_rustup)"; then
    printf 'rustup：未找到\n'
    return 2
  fi
  local sb
  sb="$(stable_bin_path)"
  if [ -x "$sb/rustc" ]; then
    local current_full
    current_full="$("$sb/rustc" --version 2>/dev/null || true)"
    current_ver="$(printf '%s\n' "$current_full" | awk '{print $2}')"
    printf '当前 stable：%s\n' "${current_full:-未知}"
  else
    printf '当前 stable：未安装\n'
    needs=1
  fi

  if [ -d "$RUSTUP_HOME_DIR" ] && [ ! -w "$RUSTUP_HOME_DIR" ]; then
    printf '最新 stable：无法检查（RUSTUP_HOME 只读，当前会话无写权限）\n'
    incomplete=1
  elif [ ! -d "$RUSTUP_HOME_DIR" ]; then
    printf '最新 stable：未安装（运行 update-toolchain.sh）\n'
    needs=1
  else
    local out rc=0 stable_line=""
    # out 可能含镜像 URL/userinfo/token；只在其内解析版本信息，绝不原样打印或落盘。
    out="$(run_rustup check 2>&1)" || rc=$?
    stable_line="$(printf '%s\n' "$out" | grep -E '^stable-[^ ]+ - (update available|up to date)' | head -n 1 || true)"
    if [ -z "$stable_line" ]; then
      printf '最新 stable：无法检查更新（离线或 rustup 错误，退出码 %s）\n' "$rc"
      incomplete=1
    elif printf '%s\n' "$stable_line" | grep -q 'update available'; then
      local target_ver
      target_ver="$(printf '%s\n' "$stable_line" | sed -n 's/.* -> \([^ ][^ ]*\).*/\1/p')"
      case "$target_ver" in ''|*[!A-Za-z0-9._+-]*) target_ver="" ;; esac
      case "$current_ver" in ''|*[!A-Za-z0-9._+-]*) current_ver="" ;; esac
      if [ -n "$target_ver" ] && [ -n "$current_ver" ] && version_ge "$current_ver" "$target_ver"; then
        printf '最新 stable：已是最新（当前 %s；rustup 报告同版本/较旧目标 %s，视为就绪）\n' "$current_ver" "$target_ver"
      elif [ -n "$target_ver" ]; then
        printf '最新 stable：update available（目标 %s）\n' "$target_ver"
        needs=1
      else
        printf '最新 stable：有可用更新（版本解析失败）\n'
        needs=1
      fi
    else
      printf '最新 stable：已是最新\n'
    fi
  fi

  local installed t
  installed="$(run_rustup target list --installed --toolchain stable 2>/dev/null || true)"
  local missing=()
  for t in "${REQUIRED_TARGETS[@]}"; do
    if ! printf '%s\n' "$installed" | grep -qxF "$t"; then missing+=("$t"); fi
  done
  if [ "${#missing[@]}" -eq 0 ]; then
    printf 'targets：%s/%s 已安装\n' "${#REQUIRED_TARGETS[@]}" "${#REQUIRED_TARGETS[@]}"
  else
    printf 'targets：缺少 %s\n' "${missing[*]}"
    needs=1
  fi

  local ver path
  ver="$(lockfile_bindgen_version)"
  if [ -z "$ver" ]; then
    printf 'wasm-bindgen：无法从 Cargo.lock 读取版本\n'
    needs=1
  elif path="$(discover_bindgen "$ver")"; then
    printf 'wasm-bindgen：%s（与 Cargo.lock 一致）\n' "$ver"
  else
    printf 'wasm-bindgen：缺少与 Cargo.lock 匹配的 %s CLI\n' "$ver"
    needs=1
  fi

  if [ "$incomplete" = 1 ]; then return 2; fi
  if [ "$needs" = 1 ]; then return 1; fi
  printf '状态：就绪（stable 已是最新；targets 与 wasm-bindgen 完整）\n'
  return 0
}

MODE_AUTO=0
MODE_CHECK=0
MODE_FORCE=0
while [ "$#" -gt 0 ]; do
  case "$1" in
    --auto) MODE_AUTO=1 ;;
    --check) MODE_CHECK=1 ;;
    --force) MODE_FORCE=1 ;;
    -h|--help) usage; exit 0 ;;
    *)
      printf '[update-toolchain] 未知参数：%s\n' "$1" >&2
      usage >&2
      exit 2
      ;;
  esac
  shift
done

if [ "$MODE_CHECK" = 1 ] && { [ "$MODE_AUTO" = 1 ] || [ "$MODE_FORCE" = 1 ]; }; then
  printf '[update-toolchain] --check 不能与 --auto/--force 同时使用\n' >&2
  exit 2
fi

if [ "$MODE_CHECK" = 1 ]; then
  set +e
  check_all
  rc=$?
  set -e
  exit "$rc"
fi

if [ "$MODE_AUTO" = 1 ]; then
  # 自动模式：本地非 CI、开关可关闭、24h 节流、fail-soft（任何失败都退出 0）。
  if [ "${FFMPEGFREEUI_RS_AUTO_UPDATE_TOOLCHAIN:-1}" = "0" ]; then exit 0; fi
  case "${CI:-}" in
    ""|0|false|FALSE|no|NO) ;;
    *) exit 0 ;;
  esac
  if stamp_fresh; then exit 0; fi
  if ! RUSTUP_BIN="$(resolve_rustup)"; then
    info "未找到 rustup，跳过自动更新（继续使用现有工具链）"
    exit 0
  fi
  if ! acquire_lock "${FFMPEGFREEUI_RS_TOOLCHAIN_LOCK_WAIT:-300}"; then
    info "另一个工具链更新正在进行，跳过本次自动更新（继续使用现有工具链）"
    exit 0
  fi
  if stamp_fresh; then exit 0; fi
  set +e
  if do_update auto; then
    :
  else
    info "自动更新未完成；继续使用现有可用工具链（日志：$LOG）"
  fi
  set -e
  exit 0
fi

if ! RUSTUP_BIN="$(resolve_rustup)"; then
  printf '[update-toolchain][错误] 未找到 rustup；可用 FFMPEGFREEUI_RS_RUSTUP_BIN 指定\n' >&2
  exit 2
fi
if [ "$MODE_FORCE" != 1 ] && stamp_fresh_ok; then
  info "最近 24h 内已成功更新；使用 --force 可强制重新更新"
  exit 0
fi
if ! acquire_lock "${FFMPEGFREEUI_RS_TOOLCHAIN_LOCK_WAIT:-600}"; then
  warn "另一个工具链更新正在进行且等待超时"
  exit 1
fi
if [ "$MODE_FORCE" != 1 ] && stamp_fresh_ok; then
  info "最近 24h 内已成功更新；使用 --force 可强制重新更新"
  exit 0
fi
if [ "$MODE_FORCE" = 1 ]; then
  do_update force
else
  do_update manual
fi
