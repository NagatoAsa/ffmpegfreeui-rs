#!/usr/bin/env bash
# Build the WASM WebUI (crates/ui-web) into a content-hashed, gzip-precompressed
# static bundle served by `ffmpegfreeui-rs-web --static-dir <dist>`.
#
# Usage:
#   scripts/build-webui-wasm.sh [--e2e] [--dist DIR]
#   scripts/build-webui-wasm.sh --help
#
# Output layout (every file also gets a deterministic `<file>.gz` sibling):
#   <dist>/index.html
#   <dist>/assets/app-<hash>.js
#   <dist>/assets/pkg/ffmpegfreeui_rs_ui_web-<hash>.js
#   <dist>/assets/pkg/ffmpegfreeui_rs_ui_web_bg-<hash>.wasm
#
# --e2e enables the `e2e` feature (test hooks) and defaults to `web/dist-e2e`;
# the production build defaults to `web/dist`, so the two never overwrite each
# other. `--dist DIR` overrides the output directory (relative paths resolve
# from the repository root); the legacy `WEB_WASM_DIST` environment variable is
# honored with lower precedence. Only safe output locations are accepted: the
# exact repository build directories `web/dist` and `web/dist-e2e`, or a new or
# empty directory outside the repository. Existing non-empty directories, the
# repository root/ancestors, repository sources and `/` are refused. Cleanup
# removes only known output entries (`index.html`, `index.html.gz`, `assets/`)
# inside the dist directory and never recursively deletes the dist path itself.
#
# Requirements: Rust toolchain with `wasm32-unknown-unknown` (HOME rustup stable,
# maintained by `scripts/dev-env/update-toolchain.sh`; project
# `.buildenv/rustup-home` is only an offline fallback), wasm-bindgen CLI exactly
# matching `Cargo.lock` (pinned 0.2.130; explicit `WASM_BINDGEN`, PATH, or the
# prebuilt under `.buildenv/wasm-tools-prebuilt` in the project or sibling
# workspace), and the system `gzip` + `sha256sum`. The build pre-compresses
# assets, so a missing `gzip` is a hard error. Only cargo/rustc, wasm-bindgen and
# standard Unix tools are used; no JavaScript toolchain is involved.
#
# Size: wasm-bindgen runs with `--remove-name-section --remove-producers-section`
# so the final wasm omits the (multi-megabyte) `name` custom section and the
# telemetry `producers` section; code/data sections are unchanged. The name
# section only affects symbolised wasm stack traces, so set
# WEB_WASM_KEEP_NAMES=1 to keep it while debugging (default: 0, stripped).
#
# Path hygiene: the build must use the standard crates.io source. A crates.io
# `[source.crates-io] replace-with` in the repository or effective CARGO_HOME
# config, or CARGO_SOURCE_CRATES_IO_REPLACE_WITH in the environment, is refused
# because a mirror registry host would be embedded in wasm source paths.
# Local build prefixes ($HOME, project root, CARGO_HOME, RUSTUP_HOME) are
# remapped to neutral `/build`, `/workspace`, `/cargo`, `/toolchain` paths via
# target-specific rustflags (existing CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS
# are preserved and extended), so shipped wasm/JS carry no local username/home
# path or registry/mirror host. scripts/verify-webui-dist.sh enforces the same
# artifact property.
set -euo pipefail

EXPECTED_BINDGEN_VERSION="0.2.130"
E2E=0
DIST_SET=0
DIST_ARG=""

usage() {
  printf '%s\n' \
    'Usage: scripts/build-webui-wasm.sh [--e2e] [--dist DIR]' \
    '' \
    'Builds crates/ui-web for wasm32-unknown-unknown with wasm-bindgen 0.2.130.' \
    '  --e2e        enable the e2e feature (window.__ffmpegfreeuiE2E); default dist web/dist-e2e' \
    '  --dist DIR   output directory (default web/dist; relative to the repo root)' \
    '  Env WEB_WASM_KEEP_NAMES=1 keeps the wasm name/producers sections (default: removed)' \
    '  -h, --help   show this help'
}

while [ $# -gt 0 ]; do
  case "$1" in
    --e2e) E2E=1 ;;
    --dist)
      if [ $# -lt 2 ]; then
        printf '[build-webui-wasm] --dist requires a directory argument\n' >&2
        exit 2
      fi
      DIST_SET=1
      DIST_ARG="$2"
      shift
      ;;
    --dist=*)
      DIST_SET=1
      DIST_ARG="${1#--dist=}"
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      printf '[build-webui-wasm] unknown argument: %s\n' "$1" >&2
      usage >&2
      exit 2
      ;;
  esac
  shift
done

# Assets are always pre-compressed; fail early with an actionable hint.
if ! command -v gzip >/dev/null 2>&1; then
  printf '[build-webui-wasm] gzip not found: the WASM build pre-compresses every asset (.gz) and has no --no-gzip fallback; install gzip or add it to PATH\n' >&2
  exit 1
fi
if ! command -v sha256sum >/dev/null 2>&1; then
  printf '[build-webui-wasm] sha256sum not found: required for content-hashed asset names\n' >&2
  exit 1
fi

START_EPOCH="$(date +%s)"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"

# wasm-bindgen CLI version must stay pinned to Cargo.lock.
LOCK_BINDGEN_VERSION="$(awk '
  /^\[\[package\]\]/ { want = 0; next }
  /^name = "wasm-bindgen"$/ { want = 1; next }
  want && /^version = "/ {
    v = $0
    sub(/^version = "/, "", v)
    sub(/"$/, "", v)
    print v
    exit
  }
' "$ROOT/Cargo.lock")"
if [ "$LOCK_BINDGEN_VERSION" != "$EXPECTED_BINDGEN_VERSION" ]; then
  printf '[build-webui-wasm] Cargo.lock pins wasm-bindgen %s but EXPECTED_BINDGEN_VERSION is %s; keep them in sync\n' "${LOCK_BINDGEN_VERSION:-missing}" "$EXPECTED_BINDGEN_VERSION" >&2
  exit 1
fi

# Resolve an absolute physical path without creating it (existing symlinks and
# `..` are resolved; non-existing trailing components are appended). Used so
# dist validation cannot be bypassed with symlinks or `..` segments.
resolve_path() {
  if command -v realpath >/dev/null 2>&1; then
    realpath -m -- "$1"
    return
  fi
  local dir="$1" suffix=""
  while [ -n "$dir" ] && [ "$dir" != "/" ] && [ ! -d "$dir" ]; do
    suffix="/$(basename "$dir")$suffix"
    dir="$(dirname "$dir")"
  done
  [ -n "$dir" ] || dir="/"
  dir="$(cd "$dir" 2>/dev/null && pwd -P)" || return 1
  printf '%s%s\n' "${dir%/}" "$suffix"
}

if [ "$E2E" = 1 ]; then
  DEFAULT_DIST="$ROOT/web/dist-e2e"
  MODE="e2e"
else
  DEFAULT_DIST="$ROOT/web/dist"
  MODE="production"
fi

if [ "$DIST_SET" = 1 ]; then
  if [ -z "$DIST_ARG" ]; then
    printf '[build-webui-wasm] refusing empty --dist path\n' >&2
    exit 1
  fi
  DIST_INPUT="$DIST_ARG"
elif [ -n "${WEB_WASM_DIST:-}" ]; then
  DIST_INPUT="$WEB_WASM_DIST"
else
  DIST_INPUT="$DEFAULT_DIST"
fi

case "$DIST_INPUT" in
  /*) DIST="$DIST_INPUT" ;;
  *) DIST="$ROOT/$DIST_INPUT" ;;
esac
if ! DIST="$(resolve_path "$DIST")" || [ -z "$DIST" ]; then
  printf '[build-webui-wasm] refusing invalid dist path: %s\n' "$DIST_INPUT" >&2
  exit 1
fi

refuse_dist() {
  printf '[build-webui-wasm] refusing unsafe --dist path: %s (%s)\n' "$DIST_INPUT" "$1" >&2
  exit 1
}

ALLOWED_PROD_DIST="$(resolve_path "$ROOT/web/dist")"
ALLOWED_E2E_DIST="$(resolve_path "$ROOT/web/dist-e2e")"

if [ "$DIST" = "/" ]; then
  refuse_dist "filesystem root"
fi
if [ "$DIST" = "$ROOT" ] || [ "${ROOT#"$DIST"/}" != "$ROOT" ]; then
  refuse_dist "repository root or ancestor"
fi
if [ -e "$DIST" ] && [ ! -d "$DIST" ]; then
  refuse_dist "existing path is not a directory"
fi
case "$DIST" in
  "$ROOT"/*)
    if [ "$DIST" != "$ALLOWED_PROD_DIST" ] && [ "$DIST" != "$ALLOWED_E2E_DIST" ]; then
      refuse_dist "inside repository; only web/dist and web/dist-e2e are allowed"
    fi
    ;;
  *)
    if [ -e "$DIST" ]; then
      if ! dist_entries="$(ls -A "$DIST" 2>/dev/null)"; then
        refuse_dist "cannot inspect existing directory"
      fi
      if [ -n "$dist_entries" ]; then
        refuse_dist "existing non-empty directory outside repository; use web/dist, web/dist-e2e, or a new/empty directory"
      fi
    fi
    ;;
esac

# Toolchain selection. Primary: HOME rustup stable (updated by
# scripts/dev-env/update-toolchain.sh). Project `.buildenv/rustup-home` is only an
# offline fallback when HOME stable is absent or lacks wasm32-unknown-unknown;
# cargo from PATH (system/Docker) is the last resort. The helper script is not
# copied into the Docker builder, so auto-update is a no-op there.
UPDATE_SCRIPT="$ROOT/scripts/dev-env/update-toolchain.sh"
if [ -x "$UPDATE_SCRIPT" ]; then
  "$UPDATE_SCRIPT" --auto >&2 || true
fi

has_wasm_target() {
  [ -d "${1%/bin}/lib/rustlib/wasm32-unknown-unknown" ]
}

TOOLCHAIN_SELECTED=""
TOOLCHAIN_SOURCE=""
if [ -n "${FFMPEGFREEUI_RS_TOOLCHAIN_BIN:-}" ]; then
  if [ ! -x "$FFMPEGFREEUI_RS_TOOLCHAIN_BIN/cargo" ]; then
    printf '[build-webui-wasm] FFMPEGFREEUI_RS_TOOLCHAIN_BIN has no executable cargo: %s\n' "$FFMPEGFREEUI_RS_TOOLCHAIN_BIN" >&2
    exit 1
  fi
  TOOLCHAIN_SELECTED="$FFMPEGFREEUI_RS_TOOLCHAIN_BIN"
  TOOLCHAIN_SOURCE="override"
else
  HOME_STABLE="$HOME/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin"
  if [ -x "$HOME_STABLE/cargo" ] && has_wasm_target "$HOME_STABLE"; then
    TOOLCHAIN_SELECTED="$HOME_STABLE"
    TOOLCHAIN_SOURCE="home"
  else
    for candidate in "$ROOT"/.buildenv/rustup-home/toolchains/*/bin; do
      [ -x "$candidate/cargo" ] || continue
      if has_wasm_target "$candidate"; then
        TOOLCHAIN_SELECTED="$candidate"
        TOOLCHAIN_SOURCE="project-fallback"
        break
      fi
    done
  fi
fi
if [ -n "$TOOLCHAIN_SELECTED" ]; then
  export PATH="$TOOLCHAIN_SELECTED:$PATH"
  if [ "$TOOLCHAIN_SOURCE" = "project-fallback" ]; then
    export RUSTUP_HOME="${RUSTUP_HOME:-$ROOT/.buildenv/rustup-home}"
  fi
fi
if [ -z "${CARGO_HOME:-}" ]; then
  if [ "$TOOLCHAIN_SOURCE" = "project-fallback" ] ||
    { ! command -v cc >/dev/null 2>&1 && ! command -v gcc >/dev/null 2>&1 && [ -f "$ROOT/.buildenv/cargo-home/config.toml" ]; }; then
    export CARGO_HOME="$ROOT/.buildenv/cargo-home"
  fi
fi
# Clean-source guard: wasm source paths must not embed a crates.io mirror host.
config_replaces_crates_io() {
  local cfg="$1"
  [ -f "$cfg" ] || return 1
  awk '
    /^[[:space:]]*\[source\.crates-io\]/ { insec = 1; next }
    /^[[:space:]]*\[/ { insec = 0 }
    insec && /^[[:space:]]*replace-with[[:space:]]*=/ { found = 1 }
    END { exit(found ? 0 : 1) }
  ' "$cfg"
}
if [ -n "${CARGO_SOURCE_CRATES_IO_REPLACE_WITH:-}" ] ||
  config_replaces_crates_io "$ROOT/.cargo/config.toml" ||
  config_replaces_crates_io "${CARGO_HOME:-$HOME/.cargo}/config.toml" ||
  config_replaces_crates_io "${CARGO_HOME:-$HOME/.cargo}/config"; then
  printf '[build-webui-wasm] ERROR: crates.io source replacement is configured (repo/CARGO_HOME config or CARGO_SOURCE_CRATES_IO_REPLACE_WITH); the WASM build must use the standard crates.io source so no mirror registry host is embedded. Remove the replacement or point CARGO_HOME at a clean Cargo home, then retry.\n' >&2
  exit 1
fi
# Remap local build prefixes out of the shipped wasm (most specific last;
# rustc uses the last matching remap prefix).
WASM_REMAP_FLAGS=""
append_remap() {
  local from="$1" to="$2"
  case "$from" in "" | "/") return 0 ;; esac
  WASM_REMAP_FLAGS="${WASM_REMAP_FLAGS}${WASM_REMAP_FLAGS:+ }--remap-path-prefix=$from=$to"
}
append_remap "$HOME" "/build"
append_remap "$(dirname "$ROOT")" "/workspace"
append_remap "$ROOT" "/workspace/ffmpegfreeui-rs"
append_remap "${CARGO_HOME:-$HOME/.cargo}" "/cargo"
append_remap "${RUSTUP_HOME:-$HOME/.rustup}" "/toolchain"
WASM_RUSTFLAGS="${CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS:-}"
WASM_RUSTFLAGS="${WASM_RUSTFLAGS}${WASM_RUSTFLAGS:+ }${WASM_REMAP_FLAGS}"
if [ -n "$WASM_RUSTFLAGS" ]; then
  export CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUSTFLAGS="$WASM_RUSTFLAGS"
fi
if [ -z "${CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER:-}" ] \
  && [ -x "$ROOT/.buildenv/bin/cc-glibc-min" ] \
  && ! command -v cc >/dev/null 2>&1 && ! command -v gcc >/dev/null 2>&1; then
  export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$ROOT/.buildenv/bin/cc-glibc-min"
fi
if ! command -v cargo >/dev/null 2>&1; then
  printf '[build-webui-wasm] cargo not found; install Rust with the wasm32-unknown-unknown target or set FFMPEGFREEUI_RS_TOOLCHAIN_BIN\n' >&2
  exit 1
fi

# wasm-bindgen CLI must match Cargo.lock. Explicit WASM_BINDGEN is authoritative
# (and must match); otherwise use the first matching candidate: PATH, project
# prebuilt, sibling workspace prebuilt.
BINDGEN_MISMATCHES=""
BINDGEN_VERSION=""
bindgen_version_of() {
  "$1" --version 2>/dev/null | awk 'NR == 1 {print $2}' || true
}
try_bindgen() {
  local candidate="$1" got
  [ -n "$candidate" ] || return 1
  [ -x "$candidate" ] || return 1
  got="$(bindgen_version_of "$candidate")"
  if [ "$got" = "$EXPECTED_BINDGEN_VERSION" ]; then
    WASM_BINDGEN="$candidate"
    BINDGEN_VERSION="$got"
    return 0
  fi
  if [ -n "$got" ]; then
    BINDGEN_MISMATCHES="${BINDGEN_MISMATCHES}${BINDGEN_MISMATCHES:+; }$candidate ($got)"
  fi
  return 1
}
if [ -n "${WASM_BINDGEN:-}" ]; then
  EXPLICIT_BINDGEN="$WASM_BINDGEN"
  WASM_BINDGEN=""
  if ! try_bindgen "$EXPLICIT_BINDGEN"; then
    printf '[build-webui-wasm] WASM_BINDGEN is missing or not version %s: %s\n' "$EXPECTED_BINDGEN_VERSION" "$EXPLICIT_BINDGEN" >&2
    exit 1
  fi
else
  WASM_BINDGEN=""
  try_bindgen "$(command -v wasm-bindgen || true)" || true
  if [ -z "$WASM_BINDGEN" ]; then
    for candidate in "$ROOT/.buildenv/wasm-tools-prebuilt/wasm-bindgen-${EXPECTED_BINDGEN_VERSION}-x86_64-unknown-linux-musl/wasm-bindgen" \
      "$ROOT/../.buildenv/wasm-tools-prebuilt/wasm-bindgen-${EXPECTED_BINDGEN_VERSION}-x86_64-unknown-linux-musl/wasm-bindgen"; do
      if try_bindgen "$candidate"; then break; fi
    done
  fi
fi
if [ -z "$WASM_BINDGEN" ]; then
  if [ -n "$BINDGEN_MISMATCHES" ]; then
    printf '[build-webui-wasm] wasm-bindgen version mismatch: found %s, need %s matched to Cargo.lock; set WASM_BINDGEN to the matching CLI\n' "$BINDGEN_MISMATCHES" "$EXPECTED_BINDGEN_VERSION" >&2
  else
    printf '[build-webui-wasm] missing wasm-bindgen CLI (required version %s, matching Cargo.lock); install it or set WASM_BINDGEN\n' "$EXPECTED_BINDGEN_VERSION" >&2
  fi
  exit 1
fi

KEEP_WASM_NAMES="${WEB_WASM_KEEP_NAMES:-0}"
if [ "$KEEP_WASM_NAMES" != "0" ] && [ "$KEEP_WASM_NAMES" != "1" ]; then
  printf '[build-webui-wasm] WEB_WASM_KEEP_NAMES must be 0 or 1 (got %s)\n' "$KEEP_WASM_NAMES" >&2
  exit 2
fi

printf '[build-webui-wasm] mode=%s target=wasm32-unknown-unknown dist=%s\n' "$MODE" "$DIST"
printf '[build-webui-wasm] %s | wasm-bindgen %s\n' "$(cargo --version)" "$BINDGEN_VERSION"
printf '[build-webui-wasm] source=crates.io path-remap prefixes=%s cargo-home=%s\n' \
  "$(printf '%s' "$WASM_REMAP_FLAGS" | tr ' ' '\n' | grep -c '^--remap-path-prefix=')" \
  "$([ -n "${CARGO_HOME:-}" ] && printf 'project' || printf 'default')"

FEATURE_ARGS=()
if [ "$E2E" = 1 ]; then
  FEATURE_ARGS=(--features e2e)
fi
printf '[build-webui-wasm] cargo build --locked --release -p ffmpegfreeui-rs-ui-web --target wasm32-unknown-unknown %s\n' "${FEATURE_ARGS[*]:-}"
cargo build --locked --release -p ffmpegfreeui-rs-ui-web --target wasm32-unknown-unknown "${FEATURE_ARGS[@]}"

WASM_IN="$ROOT/target/wasm32-unknown-unknown/release/ffmpegfreeui_rs_ui_web.wasm"
if [ ! -f "$WASM_IN" ]; then
  printf '[build-webui-wasm] cargo did not produce %s\n' "$WASM_IN" >&2
  exit 1
fi

# Only replace our own known outputs after cargo succeeded, so a failed build
# keeps the last good bundle intact and unrelated files in the dist directory
# are never touched.
PKG="$DIST/assets/pkg"
rm -rf "$DIST/assets"
rm -f "$DIST/index.html" "$DIST/index.html.gz"
mkdir -p "$PKG"
BINDGEN_ARGS=(--target web --out-name ffmpegfreeui_rs_ui_web --out-dir "$PKG")
if [ "$KEEP_WASM_NAMES" != "1" ]; then
  BINDGEN_ARGS+=(--remove-name-section --remove-producers-section)
fi
"$WASM_BINDGEN" "${BINDGEN_ARGS[@]}" "$WASM_IN"
rm -f "$PKG"/*.d.ts

WASM_FILE="$PKG/ffmpegfreeui_rs_ui_web_bg.wasm"
JS_FILE="$PKG/ffmpegfreeui_rs_ui_web.js"
for required in "$WASM_FILE" "$JS_FILE"; do
  if [ ! -f "$required" ]; then
    printf '[build-webui-wasm] wasm-bindgen did not produce %s\n' "$required" >&2
    exit 1
  fi
done

WASM_MAGIC="$(od -An -tx1 -N4 "$WASM_FILE" | tr -d ' \n')"
if [ "$WASM_MAGIC" != "0061736d" ]; then
  printf '[build-webui-wasm] unexpected wasm magic (expected 0061736d): %s\n' "$WASM_MAGIC" >&2
  exit 1
fi

# Content-hash the emitted wasm-bindgen JS/WASM and the app entry so the existing
# `/assets/*` immutable cache policy is safe across upgrades.
WASM_HASH="$(sha256sum "$WASM_FILE" | cut -c1-16)"
WASM_HASHED="ffmpegfreeui_rs_ui_web_bg-$WASM_HASH.wasm"
mv "$WASM_FILE" "$PKG/$WASM_HASHED"
sed -i "s/ffmpegfreeui_rs_ui_web_bg\.wasm/$WASM_HASHED/g" "$JS_FILE"
JS_HASH="$(sha256sum "$JS_FILE" | cut -c1-16)"
JS_HASHED="ffmpegfreeui_rs_ui_web-$JS_HASH.js"
mv "$JS_FILE" "$PKG/$JS_HASHED"

sed "s/ffmpegfreeui_rs_ui_web\.js/$JS_HASHED/g" "$ROOT/crates/ui-web/web/app.js" > "$DIST/assets/app.js"
APP_HASH="$(sha256sum "$DIST/assets/app.js" | cut -c1-16)"
APP_HASHED="app-$APP_HASH.js"
mv "$DIST/assets/app.js" "$DIST/assets/$APP_HASHED"
sed "s#/assets/app\.js#/assets/$APP_HASHED#g" "$ROOT/crates/ui-web/web/index.html" > "$DIST/index.html"

# Deterministic pre-compressed siblings (no timestamp/name in the gzip header).
for plain in "$DIST/index.html" "$DIST/assets/$APP_HASHED" "$PKG/$JS_HASHED" "$PKG/$WASM_HASHED"; do
  gzip -n -9 -c "$plain" > "$plain.gz"
done

size_of() { wc -c < "$1" | tr -d '[:space:]'; }
printf '[build-webui-wasm] manifest: path raw_bytes gzip_bytes sha256\n'
for file in "$DIST/index.html" "$DIST/assets/$APP_HASHED" "$PKG/$JS_HASHED" "$PKG/$WASM_HASHED"; do
  raw="$(size_of "$file")"
  gz="$(size_of "$file.gz")"
  sha="$(sha256sum "$file" | awk '{print $1}')"
  printf '[build-webui-wasm]   %s %s %s %s\n' "${file#"$DIST"/}" "$raw" "$gz" "$sha"
done
printf '[build-webui-wasm] wasm magic=%s wasm-bindgen=%s\n' "$WASM_MAGIC" "$BINDGEN_VERSION"
if [ "$KEEP_WASM_NAMES" = "1" ]; then
  printf '[build-webui-wasm] wasm custom sections: kept (WEB_WASM_KEEP_NAMES=1; name section present for debugging)\n'
else
  printf '[build-webui-wasm] wasm custom sections: name+producers removed (set WEB_WASM_KEEP_NAMES=1 to keep debug names)\n'
fi
printf '[build-webui-wasm] built %s in %ss\n' "$DIST" "$(( $(date +%s) - START_EPOCH ))"
