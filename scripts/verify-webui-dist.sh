#!/usr/bin/env bash
# Verify a built WASM WebUI static bundle before it is served or uploaded as a
# CI artifact.
#
# Usage:
#   scripts/verify-webui-dist.sh [--dist DIR] [--e2e] [--manifest FILE]
#   scripts/verify-webui-dist.sh --self-test
#   scripts/verify-webui-dist.sh --help
#
# Defaults: production -> web/dist; --e2e -> web/dist-e2e. Relative --dist and
# --manifest paths resolve from the repository root (same convention as
# scripts/build-webui-wasm.sh). --manifest - prints only the JSON manifest to
# stdout (all diagnostics go to stderr), so it can be piped directly to
# jq/scripts.
#
# Checks (production and e2e unless noted):
#   - required layout: index.html, assets/app-<hash>.js,
#     assets/pkg/ffmpegfreeui_rs_ui_web-<hash>.js,
#     assets/pkg/ffmpegfreeui_rs_ui_web_bg-<hash>.wasm, no unhashed legacy names;
#   - filename hashes equal the first 16 hex characters of sha256(content);
#   - reference chain: index -> app -> glue JS -> wasm uses the hashed names;
#   - every plain file has a deterministic .gz sibling that decompresses to the
#     exact plain bytes;
#   - wasm starts with the \0asm magic (0061736d);
#   - index.html has no inline <script>, no on* event attributes, no external
#     URL, and references only the hashed app JS;
#   - production bundles contain no __ffmpegfreeuiE2E marker; e2e bundles must
#     contain it;
#   - JS/WASM contain no third-party origins other than an allowlist of
#     documentation/UI link hosts that are never loaded: an absolute URL must be
#     https with a plain allowlisted host authority (no userinfo @, port :,
#     backslash, brackets, percent-encoding or non-ASCII/control characters),
#     no protocol-relative URL (//host) is allowed, and JS has no network
#     load/import pattern targeting an absolute or protocol-relative URL;
#   - index/JS/WASM contain no local build-machine filesystem paths (e.g.
#     /var/home/<user>/, /home/<user>/, /Users/<user>/ or C:\Users\<user>\) and
#     no Cargo registry source path other than the standard crates.io source
#     (registry/src/<host>-<16hex>/ must be index.crates.io-* or the official
#     github.com-* crates.io git index); failure output redacts matched values;
#   - production size gates: wasm raw <= 20 MiB, wasm gzip <= 9.5 MiB; both
#     modes: JS raw (app + glue) <= 300 KiB, index <= 4 KiB (actual values are
#     printed; any overrun exits non-zero). The 9.5 MiB gzip limit is a
#     approved exception (2026-12-26): the measured production
#     wasm is 8.85 MiB gzip / 19.05 MiB raw, embedded fonts account for ~6.33 MB
#     gzip, wasm-opt/wasm-strip are unavailable without a new dependency,
#     opt-level=z is not adopted, and the first paint is within target. Raw
#     stays <= 20 MiB; font subsetting/removal is a follow-up outside 0.11.1.
#     Do not relax these limits without maintainer approval;
#   - machine-readable manifest with path/raw bytes/gzip bytes/sha256 (stdout
#     lines + optional JSON via --manifest) for CI artifacts and reports. With
#     `--manifest -` only the JSON manifest is written to stdout (diagnostics
#     go to stderr), so stdout is parseable by jq/scripts.
#
# --self-test builds temporary fake dists and asserts that the negative cases
# (missing wasm, over-size, e2e hook in production, inline script, ...) fail and
# that the valid production/e2e fixtures pass. It never touches web/dist.
#
# Only read-only standard Unix tools are used (bash, find, grep, sed, awk,
# sha256sum, gzip, cmp, od); the build never invokes Node.
set -uo pipefail
shopt -s nullglob
export LC_ALL=C

MAX_WASM_RAW=20971520   # 20 MiB
# 9.5 MiB, approved exception (2026-12-26; see header).
# Measured production wasm gzip is 8.85 MiB; the earlier 8 MiB limit was not
# reachable without new dependencies, opt-level=z (not adopted) or font
# subsetting (follow-up outside 0.11.1: subset/remove the embedded HarmonyOS SC
# font and default epaint fonts to bring gzip back under the original 8 MiB
# target). Do not change without maintainer approval.
MAX_WASM_GZIP=9961472   # 9.5 MiB
MAX_JS_RAW=307200       # 300 KiB
MAX_INDEX=4096          # 4 KiB

# External hosts that may appear as documentation or user-clickable UI links
# inside the compiled Rust strings / wasm-bindgen glue. They are never loaded by
# the page: the network-load patterns below and the CSP/network monitoring
# (web-e2e, first-paint script) cover actual third-party requests. Any other
# absolute URL (or any http:/ws: URL) fails the distribution check.
ALLOWED_EXTERNAL_HOSTS=(
  blog.demofox.org
  developer.mozilla.org
  ffmpeg.org
  github.com
  www.egui.rs
  www.shadertoy.com
)

# Absolute / protocol-relative URLs passed to network-loading APIs in JS.
JS_LOAD_PATTERNS=(
  'import[[:space:]]*\([[:space:]]*["'"'"'`](https?:)?//'
  'import[^;]*from[[:space:]]*["'"'"'](https?:)?//'
  '(fetch|importScripts|EventSource|WebSocket|Worker|SharedWorker|sendBeacon)[[:space:]]*\([[:space:]]*["'"'"'`](https?:|wss?:)?//'
  '\.open[[:space:]]*\([[:space:]]*["'"'"'][A-Z]+["'"'"'][[:space:]]*,[[:space:]]*["'"'"'](https?:)?//'
  '(src|href)[[:space:]]*=[[:space:]]*["'"'"'](https?:)?//'
  'setAttribute[[:space:]]*\([[:space:]]*["'"'"'](src|href)["'"'"'][[:space:]]*,[[:space:]]*["'"'"'](https?:)?//'
  'url\([[:space:]]*["'"'"']?//'
)

# Scheme:// authority token: everything after "://" up to the next URL authority
# terminator (/ ? #). The host is parsed from the leading host characters; the
# remaining authority text before a path/query/fragment must be printable ASCII
# without @ : \ [ ] % — otherwise a browser could resolve userinfo/port/percent/
# backslash/bracket smuggling to a different host (e.g. an allowlisted host
# followed by "@evil.example" or ":8443"). Quotes/spaces after a plain host are
# harmless source delimiters and stay allowed.
URL_AUTHORITY_RE='(https?|wss?)://[^/?#]*'
# Protocol-relative URL: //host.tld[/path...] not preceded by a scheme colon.
# Third-party protocol-relative references are never allowed; same-origin assets
# are referenced with relative or root-relative paths (./ or /).
PROTOCOL_RELATIVE_RE='(^|[^:])//[A-Za-z0-9-]+(\.[A-Za-z0-9-]+)*\.[A-Za-z]{2,}(/[^"'"'"' )<>[:space:]]*)?'

# Local build-machine paths that must never ship in a bundle. build-webui-wasm.sh
# remaps these prefixes; this check catches bundles built by other tools or with
# a non-default CARGO_HOME/RUSTUP_HOME. Match values are never printed (they may
# contain a local username).
LOCAL_PATH_RE='(/var/home|/home|/Users)/[A-Za-z0-9._-]+/|/root/[A-Za-z0-9._-]+|[A-Za-z]:[\\/]+Users[\\/]+[A-Za-z0-9._-]+'
# Directory name Cargo uses under registry/src/: "<registry-host>-<16hex>".
# Only the standard crates.io registry source is accepted (plus the official
# github.com crates.io git index if Cargo ever uses it). Any mirror host is a
# policy violation; the host itself is not printed.
REGISTRY_SRC_RE='registry/src/[A-Za-z0-9._-]+-[0-9a-f]{16}/'
ALLOWED_REGISTRY_SRC_PREFIXES=(
  index.crates.io-
  github.com-
)

SCRIPT_PATH="${BASH_SOURCE[0]}"
SCRIPT_DIR="$(cd "$(dirname "$SCRIPT_PATH")" && pwd -P)"
SELF="$SCRIPT_DIR/$(basename "$SCRIPT_PATH")"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd -P)"

DIST_ARG=""
DIST_SET=0
E2E=0
MANIFEST_ARG=""
SELF_TEST=0
# Diagnostics go to stdout by default; --manifest - reserves stdout for the JSON
# manifest and sends every diagnostic line to stderr instead.
DIAG_FD=1

usage() {
  awk 'NR == 1 { next } /^#/ { sub(/^# ?/, ""); print; next } { exit }' "$SELF"
}

while [ $# -gt 0 ]; do
  case "$1" in
    --dist)
      if [ $# -lt 2 ]; then
        printf '[verify-webui-dist] --dist requires a directory argument\n' >&2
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
    --e2e) E2E=1 ;;
    --manifest)
      if [ $# -lt 2 ]; then
        printf '[verify-webui-dist] --manifest requires a file argument\n' >&2
        exit 2
      fi
      MANIFEST_ARG="$2"
      shift
      ;;
    --manifest=*) MANIFEST_ARG="${1#--manifest=}" ;;
    --self-test) SELF_TEST=1 ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      printf '[verify-webui-dist] unknown argument: %s\n' "$1" >&2
      usage >&2
      exit 2
      ;;
  esac
  shift
done

if ! command -v sha256sum >/dev/null 2>&1; then
  printf '[verify-webui-dist] sha256sum not found\n' >&2
  exit 2
fi
if ! command -v gzip >/dev/null 2>&1; then
  printf '[verify-webui-dist] gzip not found\n' >&2
  exit 2
fi
if ! command -v cmp >/dev/null 2>&1 || ! command -v od >/dev/null 2>&1; then
  printf '[verify-webui-dist] cmp/od not found\n' >&2
  exit 2
fi

if [ "$SELF_TEST" = 1 ] && [ -n "$MANIFEST_ARG" ]; then
  printf '[verify-webui-dist] --self-test cannot be combined with --manifest\n' >&2
  exit 2
fi
if [ "$MANIFEST_ARG" = "-" ]; then
  DIAG_FD=2
fi

info() { printf '[verify-webui-dist] %s\n' "$*" >&"$DIAG_FD"; }
pass() {
  PASSES=$((PASSES + 1))
  printf '[verify-webui-dist]   ok: %s\n' "$*" >&"$DIAG_FD"
}
fail() {
  FAILS=$((FAILS + 1))
  printf '[verify-webui-dist]   FAIL: %s\n' "$*" >&"$DIAG_FD"
}

size_of() { wc -c < "$1" | tr -d '[:space:]'; }
hash_of() { sha256sum "$1" | awk '{print $1}'; }
short_hash_of() { hash_of "$1" | cut -c1-16; }
human_bytes() {
  awk -v b="$1" 'BEGIN {
    if (b >= 1048576) printf "%d B (%.2f MiB)", b, b / 1048576;
    else if (b >= 1024) printf "%d B (%.2f KiB)", b, b / 1024;
    else printf "%d B", b;
  }'
}
json_escape() {
  printf '%s' "$1" | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' | tr '\n' ' '
}
rel_to_dist() { printf '%s' "${1#"$DIST"/}"; }

host_allowed() {
  local host="$1" allowed
  for allowed in "${ALLOWED_EXTERNAL_HOSTS[@]}"; do
    if [ "$host" = "$allowed" ]; then return 0; fi
  done
  return 1
}

registry_source_allowed() {
  local token="$1" allowed
  for allowed in "${ALLOWED_REGISTRY_SRC_PREFIXES[@]}"; do
    case "$token" in
      "$allowed"*) return 0 ;;
    esac
  done
  return 1
}

# ---------------------------------------------------------------------------
# Verification
# ---------------------------------------------------------------------------
verify_dist() {
  local mode="$1" dist_input="$2"
  local dist
  case "$dist_input" in
    /*) dist="$dist_input" ;;
    *) dist="$ROOT/$dist_input" ;;
  esac
  # Resolve symlinks/.. like the build script so relative output paths are
  # stable; the directory must already exist.
  if [ -d "$dist" ]; then
    dist="$(cd "$dist" && pwd -P)"
  fi
  DIST="$dist"
  MODE="$mode"
  if [ "$MODE" = e2e ]; then
    DIST_DISPLAY="${DIST#"$ROOT"/}"
  else
    DIST_DISPLAY="${DIST#"$ROOT"/}"
  fi
  if [ "$DIST" = "$ROOT" ]; then DIST_DISPLAY="."; fi

  FAILS=0
  PASSES=0
  MANIFEST_ENTRIES=()
  APP_FILE=""
  APP_NAME=""
  GLUE_FILE=""
  GLUE_NAME=""
  WASM_FILE=""
  WASM_NAME=""
  INDEX_FILE=""
  WASM_RAW_VAL="null"
  WASM_GZIP_VAL="null"
  JS_RAW_VAL="null"
  INDEX_BYTES_VAL="null"

  info "mode=$MODE dist=$DIST_DISPLAY"

  if [ ! -d "$DIST" ]; then
    fail "dist directory does not exist: ${DIST_DISPLAY:-$DIST}"
    finish_verification
    return 1
  fi

  local index="$DIST/index.html"
  if [ -f "$index" ]; then
    INDEX_FILE="$index"
    pass "index.html exists"
  else
    fail "missing required file: index.html"
  fi

  # --- required hashed assets ----------------------------------------------
  local -a app_candidates=() glue_candidates=() wasm_candidates=() all_wasm=()
  local -a all_js=()
  while IFS= read -r f; do app_candidates+=("$f"); done < <(
    find "$DIST/assets" -maxdepth 1 -type f -name 'app-*.js' 2>/dev/null | sort
  )
  while IFS= read -r f; do glue_candidates+=("$f"); done < <(
    find "$DIST/assets/pkg" -maxdepth 1 -type f -name 'ffmpegfreeui_rs_ui_web-*.js' 2>/dev/null | sort
  )
  while IFS= read -r f; do all_wasm+=("$f"); done < <(
    find "$DIST" -type f -name '*.wasm' 2>/dev/null | sort
  )
  while IFS= read -r f; do all_js+=("$f"); done < <(
    find "$DIST/assets" -type f -name '*.js' 2>/dev/null | sort
  )

  if [ "${#app_candidates[@]}" -eq 1 ]; then
    local app_name
    app_name="$(basename "${app_candidates[0]}")"
    if [[ "$app_name" =~ ^app-[0-9a-f]{16}\.js$ ]]; then
      APP_FILE="${app_candidates[0]}"
      APP_NAME="$app_name"
      pass "required app JS present: assets/$APP_NAME"
    else
      fail "app JS filename is not content-hashed like app-<16hex>.js: $app_name"
    fi
  else
    fail "expected exactly one assets/app-<16hex>.js, found ${#app_candidates[@]}${app_candidates[*]:+ (${app_candidates[*]##*/})}"
  fi

  if [ "${#glue_candidates[@]}" -eq 1 ]; then
    local glue_name
    glue_name="$(basename "${glue_candidates[0]}")"
    if [[ "$glue_name" =~ ^ffmpegfreeui_rs_ui_web-[0-9a-f]{16}\.js$ ]]; then
      GLUE_FILE="${glue_candidates[0]}"
      GLUE_NAME="$glue_name"
      pass "required wasm-bindgen glue JS present: assets/pkg/$GLUE_NAME"
    else
      fail "wasm-bindgen glue JS filename is not content-hashed: $glue_name"
    fi
  else
    fail "expected exactly one assets/pkg/ffmpegfreeui_rs_ui_web-<16hex>.js, found ${#glue_candidates[@]}"
  fi

  if [ "${#all_wasm[@]}" -eq 1 ]; then
    local wasm_name
    wasm_name="$(basename "${all_wasm[0]}")"
    if [[ "$wasm_name" =~ ^ffmpegfreeui_rs_ui_web_bg-[0-9a-f]{16}\.wasm$ ]] \
      && [ "$(dirname "${all_wasm[0]}")" = "$DIST/assets/pkg" ]; then
      WASM_FILE="${all_wasm[0]}"
      WASM_NAME="$wasm_name"
      pass "required wasm present: assets/pkg/$WASM_NAME"
    else
      fail "wasm asset has an unexpected name/location: $(rel_to_dist "${all_wasm[0]}")"
    fi
  else
    fail "expected exactly one assets/pkg/ffmpegfreeui_rs_ui_web_bg-<16hex>.wasm, found ${#all_wasm[@]}"
  fi

  local legacy
  for legacy in "$DIST/assets/app.js" \
    "$DIST/assets/pkg/ffmpegfreeui_rs_ui_web.js" \
    "$DIST/assets/pkg/ffmpegfreeui_rs_ui_web_bg.wasm"; do
    if [ -e "$legacy" ]; then
      fail "unhashed legacy asset present: $(rel_to_dist "$legacy")"
    fi
  done

  local js_file rel
  for js_file in "${all_js[@]}"; do
    rel="$(rel_to_dist "$js_file")"
    if [ "$rel" != "assets/$APP_NAME" ] && [ "$rel" != "assets/pkg/$GLUE_NAME" ]; then
      fail "unexpected JavaScript asset in dist: $rel"
    fi
  done

  # --- content-hash filenames ----------------------------------------------
  local check_file kind embedded_hash actual_hash
  for check_file in "$APP_FILE" "$GLUE_FILE" "$WASM_FILE"; do
    [ -n "$check_file" ] || continue
    kind="file"
    case "$check_file" in
      "$DIST/assets/app-"*) kind="app JS" ;;
      */ffmpegfreeui_rs_ui_web_bg-*) kind="wasm" ;;
      */ffmpegfreeui_rs_ui_web-*) kind="glue JS" ;;
    esac
    embedded_hash=""
    if [[ "$(basename "$check_file")" =~ -([0-9a-f]{16})\.[A-Za-z0-9]+$ ]]; then
      embedded_hash="${BASH_REMATCH[1]}"
    fi
    actual_hash="$(short_hash_of "$check_file")"
    if [ -n "$embedded_hash" ] && [ "$embedded_hash" = "$actual_hash" ]; then
      pass "$kind filename hash matches content: ${embedded_hash}"
    else
      fail "$kind content hash does not match filename: $(rel_to_dist "$check_file") has sha256 prefix $actual_hash"
    fi
  done

  # --- gzip siblings --------------------------------------------------------
  local -a plain_files=()
  [ -n "$INDEX_FILE" ] && plain_files+=("$INDEX_FILE")
  [ -n "$APP_FILE" ] && plain_files+=("$APP_FILE")
  [ -n "$GLUE_FILE" ] && plain_files+=("$GLUE_FILE")
  [ -n "$WASM_FILE" ] && plain_files+=("$WASM_FILE")
  local plain gz rel_plain
  for plain in "${plain_files[@]}"; do
    gz="$plain.gz"
    rel_plain="$(rel_to_dist "$plain")"
    if [ ! -f "$gz" ]; then
      fail "missing pre-compressed sibling: $rel_plain.gz"
      continue
    fi
    if gzip -t < "$gz" 2>/dev/null; then
      pass ".gz integrity ok: $rel_plain.gz"
    else
      fail ".gz integrity check failed: $rel_plain.gz"
      continue
    fi
    if gzip -dc < "$gz" 2>/dev/null | cmp -s - "$plain"; then
      pass ".gz decompresses byte-identically: $rel_plain.gz"
    else
      fail ".gz does not decompress to the plain file bytes: $rel_plain.gz"
    fi
  done

  # --- wasm magic -----------------------------------------------------------
  if [ -n "$WASM_FILE" ]; then
    local magic
    magic="$(od -An -tx1 -N4 "$WASM_FILE" | tr -d ' \n')"
    if [ "$magic" = "0061736d" ]; then
      pass "wasm magic is \\0asm (0061736d)"
    else
      fail "wasm magic is '$magic', expected 0061736d (\\0asm)"
    fi
  fi

  # --- index checks ---------------------------------------------------------
  if [ -n "$INDEX_FILE" ]; then
    local index_bytes flat tag script_count inline_count ev_hits
    index_bytes="$(size_of "$INDEX_FILE")"
    INDEX_BYTES_VAL="$index_bytes"
    flat="$(tr '\n' ' ' < "$INDEX_FILE")"

    inline_count=0
    script_count=0
    while IFS= read -r tag; do
      [ -n "$tag" ] || continue
      script_count=$((script_count + 1))
      if ! printf '%s' "$tag" | grep -qiE 'src[[:space:]]*='; then
        inline_count=$((inline_count + 1))
        fail "index.html has an inline <script> tag (no src attribute): ${tag:0:120}"
      fi
    done < <(printf '%s' "$flat" | grep -oEi '<script\b[^>]*>')

    if [ "$script_count" -eq 0 ]; then
      fail "index.html has no <script> tag"
    elif [ "$inline_count" -eq 0 ]; then
      pass "index.html has no inline <script> ($script_count script tag(s), all with src)"
    fi

    ev_hits="$(grep -Eio '[[:space:]]on[a-z]+[[:space:]]*=' "$INDEX_FILE" | sort -u | tr '\n' ' ' || true)"
    if [ -z "$ev_hits" ]; then
      pass "index.html has no on* event handler attributes"
    else
      fail "index.html has event handler attribute(s): $ev_hits"
    fi

    local ext_hits proto_hits css_proto_hits
    ext_hits="$(grep -Eio 'https?://[^"'"'"'<> )]+' "$INDEX_FILE" | sort -u | tr '\n' ' ' || true)"
    proto_hits="$(grep -Eio '(src|href|action)[[:space:]]*=[[:space:]]*["'"'"']?//' "$INDEX_FILE" | sort -u | tr '\n' ' ' || true)"
    css_proto_hits="$(grep -Eio 'url\([[:space:]]*["'"'"']?//' "$INDEX_FILE" | sort -u | tr '\n' ' ' || true)"
    if [ -z "$ext_hits$proto_hits$css_proto_hits" ]; then
      pass "index.html references no external URL"
    else
      fail "index.html references external URL(s): ${ext_hits}${proto_hits}${css_proto_hits}"
    fi

    if [ -n "$APP_NAME" ]; then
      local js_refs ref_count expected_ref
      js_refs="$(grep -Eo '[A-Za-z0-9_./-]+\.js' "$INDEX_FILE" | sort -u || true)"
      ref_count="$(printf '%s\n' "$js_refs" | grep -c . || true)"
      expected_ref="/assets/$APP_NAME"
      if [ "$ref_count" = "1" ] && [ "$js_refs" = "$expected_ref" ]; then
        pass "index.html references exactly the hashed app JS: $expected_ref"
      else
        fail "index.html JS references are not exactly $expected_ref: ${js_refs:-<none>}"
      fi
    fi
  fi

  # --- reference chain ------------------------------------------------------
  if [ -n "$APP_FILE" ] && [ -n "$GLUE_NAME" ]; then
    local glue_refs
    glue_refs="$(grep -Eo 'ffmpegfreeui_rs_ui_web-[0-9a-f]{16}\.js' "$APP_FILE" | sort -u || true)"
    if [ "$glue_refs" = "$GLUE_NAME" ]; then
      pass "app JS imports the hashed glue module: $GLUE_NAME"
    else
      fail "app JS glue import references are not exactly $GLUE_NAME: ${glue_refs:-<none>}"
    fi
    if grep -Fq 'ffmpegfreeui_rs_ui_web.js' "$APP_FILE"; then
      fail "app JS references the unhashed glue module name"
    fi
  fi
  if [ -n "$GLUE_FILE" ] && [ -n "$WASM_NAME" ]; then
    local wasm_refs
    wasm_refs="$(grep -Eo 'ffmpegfreeui_rs_ui_web_bg-[0-9a-f]{16}\.wasm' "$GLUE_FILE" | sort -u || true)"
    if [ "$wasm_refs" = "$WASM_NAME" ]; then
      pass "glue JS references the hashed wasm: $WASM_NAME"
    else
      fail "glue JS wasm references are not exactly $WASM_NAME: ${wasm_refs:-<none>}"
    fi
    if grep -Fq 'ffmpegfreeui_rs_ui_web_bg.wasm' "$GLUE_FILE"; then
      fail "glue JS references the unhashed wasm name"
    fi
  fi

  # --- e2e hook marker ------------------------------------------------------
  local -a marker_hits=()
  local marker_file
  while IFS= read -r marker_file; do
    [ -n "$marker_file" ] && marker_hits+=("$(rel_to_dist "$marker_file")")
  done < <(grep -rlF -- '__ffmpegfreeuiE2E' "$DIST" 2>/dev/null | sort)
  if [ "$MODE" = e2e ]; then
    if [ "${#marker_hits[@]}" -gt 0 ]; then
      pass "e2e dist contains the e2e hook marker (${marker_hits[*]})"
    else
      fail "e2e dist does not contain the __ffmpegfreeuiE2E hook marker"
    fi
  else
    if [ "${#marker_hits[@]}" -eq 0 ]; then
      pass "production dist contains no __ffmpegfreeuiE2E hook marker"
    else
      fail "production dist contains the e2e hook marker in: ${marker_hits[*]}"
    fi
  fi

  # --- third-party sources --------------------------------------------------
  local scan_file label urls url scheme host rest tail bad_urls host_list proto_hits
  local invalid_authority
  for scan_file in "$APP_FILE" "$GLUE_FILE" "$WASM_FILE"; do
    [ -n "$scan_file" ] || continue
    label="$(rel_to_dist "$scan_file")"
    # Tightened absolute-URL scan: parse the authority explicitly instead of
    # stopping at the first @/: (which let allowlisted@evil.example and
    # allowlisted:8443 slip through as "allowlisted").
    urls="$(grep -ahoiE "$URL_AUTHORITY_RE" "$scan_file" | sort -u || true)"
    if [ -z "$urls" ]; then
      pass "$label contains no absolute external URLs"
    else
      bad_urls=""
      host_list=""
      while IFS= read -r url; do
        [ -n "$url" ] || continue
        scheme="$(printf '%s' "${url%%://*}" | tr 'A-Z' 'a-z')"
        rest="${url#*://}"
        host="${rest%%[!A-Za-z0-9.-]*}"
        tail="${rest#"$host"}"
        host_list+="${host:-<empty>} "
        invalid_authority=""
        case "$tail" in
          *@*|*:*|*\\*|*%*|*\[*|*\]*) invalid_authority="userinfo/port/percent/backslash/bracket characters in authority" ;;
        esac
        if [ -n "$tail" ] && [ -z "$invalid_authority" ] \
          && ! printf '%s' "$tail" | LC_ALL=C grep -qE '^[ -~]*$'; then
          invalid_authority="non-printable/non-ASCII characters in authority"
        fi
        if [ "$scheme" != "https" ]; then
          bad_urls+="$url (scheme must be https) "
        elif [ -z "$host" ]; then
          bad_urls+="$url (missing host) "
        elif [ -n "$invalid_authority" ]; then
          bad_urls+="$url (invalid authority: $invalid_authority) "
        elif ! host_allowed "$(printf '%s' "$host" | tr 'A-Z' 'a-z')"; then
          bad_urls+="$url "
        fi
      done <<< "$urls"
      if [ -z "$bad_urls" ]; then
        pass "$label external URL hosts are documentation/UI-link allowlisted: ${host_list% }"
      else
        fail "$label references non-allowlisted/insecure external URL(s): ${bad_urls% }"
      fi
    fi

    # Protocol-relative references are always third-party (same-origin assets use
    # ./ or / paths); the leading [^:] excludes the "//" of https://.
    proto_hits="$(grep -ahoE "$PROTOCOL_RELATIVE_RE" "$scan_file" | sort -u | head -10 || true)"
    if [ -z "$proto_hits" ]; then
      pass "$label contains no protocol-relative external URL"
    else
      fail "$label references protocol-relative external URL(s): $(printf '%s' "$proto_hits" | tr '\n' ' ')"
    fi
  done

  local load_file pattern hits load_bad
  for load_file in "$APP_FILE" "$GLUE_FILE"; do
    [ -n "$load_file" ] || continue
    label="$(rel_to_dist "$load_file")"
    load_bad=""
    for pattern in "${JS_LOAD_PATTERNS[@]}"; do
      hits="$(grep -aoiE "$pattern" "$load_file" | sort -u | head -5 || true)"
      if [ -n "$hits" ]; then
        load_bad+="$hits; "
      fi
    done
    if [ -z "$load_bad" ]; then
      pass "$label has no third-party load/import reference (absolute/protocol-relative)"
    else
      fail "$label has third-party load/import reference(s): ${load_bad% }"
    fi
  done

  # --- local build paths / Cargo registry sources ---------------------------
  local hygiene_file hygiene_label hygiene_hits registry_token registry_bad
  for hygiene_file in "$APP_FILE" "$GLUE_FILE" "$WASM_FILE" "$INDEX_FILE"; do
    [ -n "$hygiene_file" ] || continue
    hygiene_label="$(rel_to_dist "$hygiene_file")"
    hygiene_hits="$(LC_ALL=C grep -aoE "$LOCAL_PATH_RE" "$hygiene_file" 2>/dev/null | wc -l | tr -d ' ' || true)"
    if [ "$hygiene_hits" -eq 0 ]; then
      pass "$hygiene_label contains no local filesystem path"
    else
      fail "$hygiene_label contains $hygiene_hits local filesystem path match(es) (value redacted; rebuild with scripts/build-webui-wasm.sh)"
    fi
  done
  for hygiene_file in "$APP_FILE" "$GLUE_FILE" "$WASM_FILE"; do
    [ -n "$hygiene_file" ] || continue
    hygiene_label="$(rel_to_dist "$hygiene_file")"
    registry_bad=0
    while IFS= read -r registry_token; do
      [ -n "$registry_token" ] || continue
      registry_token="${registry_token#registry/src/}"
      registry_token="${registry_token%/}"
      if ! registry_source_allowed "$registry_token"; then
        registry_bad=$((registry_bad + 1))
      fi
    done < <(LC_ALL=C grep -aoE "$REGISTRY_SRC_RE" "$hygiene_file" 2>/dev/null | sort -u || true)
    if [ "$registry_bad" -eq 0 ]; then
      pass "$hygiene_label has no non-crates.io Cargo registry source path"
    else
      fail "$hygiene_label contains $registry_bad non-crates.io Cargo registry source path(s) (host redacted; build with the standard crates.io source)"
    fi
  done

  # --- size gates -----------------------------------------------------------
  local app_bytes="" glue_bytes="" js_raw=""
  if [ -n "$APP_FILE" ]; then app_bytes="$(size_of "$APP_FILE")"; fi
  if [ -n "$GLUE_FILE" ]; then glue_bytes="$(size_of "$GLUE_FILE")"; fi
  if [ -n "$app_bytes" ] && [ -n "$glue_bytes" ]; then
    js_raw=$((app_bytes + glue_bytes))
    JS_RAW_VAL="$js_raw"
    if [ "$js_raw" -le "$MAX_JS_RAW" ]; then
      pass "JS raw size $js_raw B (app $app_bytes + glue $glue_bytes) <= $(human_bytes "$MAX_JS_RAW")"
    else
      fail "JS raw size exceeds limit: $js_raw B (app $app_bytes + glue $glue_bytes) > $(human_bytes "$MAX_JS_RAW")"
    fi
  fi

  if [ -n "$INDEX_BYTES_VAL" ] && [ "$INDEX_BYTES_VAL" != null ]; then
    if [ "$INDEX_BYTES_VAL" -le "$MAX_INDEX" ]; then
      pass "index size $INDEX_BYTES_VAL B <= $(human_bytes "$MAX_INDEX")"
    else
      fail "index size exceeds limit: $INDEX_BYTES_VAL B > $(human_bytes "$MAX_INDEX")"
    fi
  fi

  if [ -n "$WASM_FILE" ]; then
    local wasm_raw wasm_gz=""
    wasm_raw="$(size_of "$WASM_FILE")"
    WASM_RAW_VAL="$wasm_raw"
    if [ -f "$WASM_FILE.gz" ]; then
      wasm_gz="$(size_of "$WASM_FILE.gz")"
      WASM_GZIP_VAL="$wasm_gz"
    fi
    if [ "$MODE" = e2e ]; then
      info "e2e wasm size (gates are production-only): raw=$wasm_raw B gzip=${wasm_gz:-?} B"
    else
      if [ "$wasm_raw" -le "$MAX_WASM_RAW" ]; then
        pass "production wasm raw size $(human_bytes "$wasm_raw") <= $(human_bytes "$MAX_WASM_RAW")"
      else
        fail "production wasm raw size exceeds limit: $(human_bytes "$wasm_raw") > $(human_bytes "$MAX_WASM_RAW")"
      fi
      if [ -n "$wasm_gz" ]; then
        if [ "$wasm_gz" -le "$MAX_WASM_GZIP" ]; then
          pass "production wasm gzip size $(human_bytes "$wasm_gz") <= $(human_bytes "$MAX_WASM_GZIP")"
        else
          fail "production wasm gzip size exceeds limit: $(human_bytes "$wasm_gz") > $(human_bytes "$MAX_WASM_GZIP")"
        fi
      fi
    fi
  fi

  finish_verification
}

finish_verification() {
  # --- machine-readable manifest --------------------------------------------
  local entry
  MANIFEST_ENTRIES=()
  if [ -n "$INDEX_FILE" ]; then
    entry="{\"path\": \"index.html\", \"bytes\": $(size_of "$INDEX_FILE"), \"gzip_bytes\": $([ -f "$INDEX_FILE.gz" ] && size_of "$INDEX_FILE.gz" || printf null), \"sha256\": \"$(hash_of "$INDEX_FILE")\"}"
    MANIFEST_ENTRIES+=("$entry")
  fi
  if [ -n "$APP_FILE" ]; then
    entry="{\"path\": \"assets/$APP_NAME\", \"bytes\": $(size_of "$APP_FILE"), \"gzip_bytes\": $([ -f "$APP_FILE.gz" ] && size_of "$APP_FILE.gz" || printf null), \"sha256\": \"$(hash_of "$APP_FILE")\"}"
    MANIFEST_ENTRIES+=("$entry")
  fi
  if [ -n "$GLUE_FILE" ]; then
    entry="{\"path\": \"assets/pkg/$GLUE_NAME\", \"bytes\": $(size_of "$GLUE_FILE"), \"gzip_bytes\": $([ -f "$GLUE_FILE.gz" ] && size_of "$GLUE_FILE.gz" || printf null), \"sha256\": \"$(hash_of "$GLUE_FILE")\"}"
    MANIFEST_ENTRIES+=("$entry")
  fi
  if [ -n "$WASM_FILE" ]; then
    entry="{\"path\": \"assets/pkg/$WASM_NAME\", \"bytes\": $(size_of "$WASM_FILE"), \"gzip_bytes\": $([ -f "$WASM_FILE.gz" ] && size_of "$WASM_FILE.gz" || printf null), \"sha256\": \"$(hash_of "$WASM_FILE")\"}"
    MANIFEST_ENTRIES+=("$entry")
  fi

  if [ "${#MANIFEST_ENTRIES[@]}" -gt 0 ]; then
    info "manifest (path raw_bytes gzip_bytes sha256):"
    local m
    for m in "${MANIFEST_ENTRIES[@]}"; do
      printf '[verify-webui-dist]   %s\n' "$m" >&"$DIAG_FD"
    done
  fi

  local manifest_json=""
  manifest_json="$(build_manifest_json)"
  if [ -n "$MANIFEST_ARG" ]; then
    if [ "$MANIFEST_ARG" = "-" ]; then
      printf '%s\n' "$manifest_json"
    else
      local target
      case "$MANIFEST_ARG" in
        /*) target="$MANIFEST_ARG" ;;
        *) target="$ROOT/$MANIFEST_ARG" ;;
      esac
      if mkdir -p -- "$(dirname -- "$target")" 2>/dev/null \
        && printf '%s\n' "$manifest_json" > "$target" 2>/dev/null; then
        pass "manifest written: ${target#"$ROOT"/}"
      else
        fail "cannot write manifest: $target"
      fi
    fi
  fi

  if [ "$FAILS" -ne 0 ]; then
    printf '[verify-webui-dist] RESULT: FAIL (%d check(s) failed, %d passed) mode=%s dist=%s\n' \
      "$FAILS" "$PASSES" "$MODE" "${DIST_DISPLAY:-$DIST}" >&"$DIAG_FD"
    return 1
  fi
  printf '[verify-webui-dist] RESULT: PASS (%d checks) mode=%s dist=%s\n' \
    "$PASSES" "$MODE" "${DIST_DISPLAY:-$DIST}" >&"$DIAG_FD"
  return 0
}

build_manifest_json() {
  local json
  json="{"$'\n'
  json+="  \"mode\": \"$MODE\","$'\n'
  json+="  \"dist\": \"$(json_escape "${DIST_DISPLAY:-$DIST}")\","$'\n'
  json+="  \"thresholds\": {\"wasm_raw_bytes\": $MAX_WASM_RAW, \"wasm_gzip_bytes\": $MAX_WASM_GZIP, \"js_raw_bytes\": $MAX_JS_RAW, \"index_bytes\": $MAX_INDEX},"$'\n'
  json+="  \"files\": ["$'\n'
  local i=0 m
  for m in "${MANIFEST_ENTRIES[@]}"; do
    if [ "$i" -gt 0 ]; then json+=","$'\n'; fi
    json+="    $m"
    i=$((i + 1))
  done
  if [ "$i" -gt 0 ]; then json+=$'\n'; fi
  json+="  ],"$'\n'
  json+="  \"totals\": {\"wasm_raw_bytes\": ${WASM_RAW_VAL:-null}, \"wasm_gzip_bytes\": ${WASM_GZIP_VAL:-null}, \"js_raw_bytes\": ${JS_RAW_VAL:-null}, \"index_bytes\": ${INDEX_BYTES_VAL:-null}}"$'\n'
  json+="}"
  printf '%s' "$json"
}

# ---------------------------------------------------------------------------
# Self-test: temporary fake dists, positive baseline + negative cases
# ---------------------------------------------------------------------------
selftest_pass() { printf '[verify-webui-dist][self-test] ok: %s\n' "$1"; }
selftest_fail() {
  SELFTEST_FAILS=$((SELFTEST_FAILS + 1))
  printf '[verify-webui-dist][self-test] FAIL: %s\n' "$1"
  if [ -n "${2:-}" ]; then
    printf '%s\n' "$2" | sed 's/^/    | /' | head -40
  fi
}

# Generate a minimal but fully valid production/e2e fixture at $1.
selftest_make_fixture() {
  local dir="$1" mode="$2"
  rm -rf "$dir"
  mkdir -p "$dir/assets/pkg"
  local wasm_payload="$dir/wasm.tmp"
  printf '\000asm\001\000\000\000selftest wasm payload' > "$wasm_payload"
  local whash wname
  whash="$(short_hash_of "$wasm_payload")"
  wname="ffmpegfreeui_rs_ui_web_bg-$whash.wasm"
  mv "$wasm_payload" "$dir/assets/pkg/$wname"

  local glue_payload="$dir/glue.tmp"
  {
    printf 'export default async function init() {\n'
    printf '  const wasm = "./%s";\n' "$wname"
    printf '  return { wasm };\n'
    printf '}\n'
    if [ "$mode" = e2e ]; then
      printf 'window.__ffmpegfreeuiE2E = { controls() { return []; }, state() { return {}; } };\n'
    fi
  } > "$glue_payload"
  local ghash gname
  ghash="$(short_hash_of "$glue_payload")"
  gname="ffmpegfreeui_rs_ui_web-$ghash.js"
  mv "$glue_payload" "$dir/assets/pkg/$gname"

  local app_payload="$dir/app.tmp"
  {
    printf 'import init from "./pkg/%s";\n' "$gname"
    printf 'window.__ffmpegfreeuiWeb = { has_panicked() { return false; } };\n'
    printf 'init();\n'
  } > "$app_payload"
  local ahash aname
  ahash="$(short_hash_of "$app_payload")"
  aname="app-$ahash.js"
  mv "$app_payload" "$dir/assets/$aname"

  cat > "$dir/index.html" <<EOF
<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8">
  <title>selftest</title>
  <style>html, body { margin: 0; }</style>
</head>
<body>
  <canvas id="the_canvas_id"></canvas>
  <script type="module" src="/assets/$aname"></script>
</body>
</html>
EOF
  selftest_regenerate_gz "$dir"
}

selftest_regenerate_gz() {
  local dir="$1" f
  find "$dir" -type f -name '*.gz' -delete
  while IFS= read -r f; do
    gzip -n -9 -c "$f" > "$f.gz"
  done < <(find "$dir" -type f ! -name '*.gz' | sort)
}

# Recompute the whole hash chain after mutating fixture content so a negative
# case fails for its intended reason, not for a stale filename hash.
selftest_reseal() {
  local dir="$1"
  local -a wasms glues apps
  wasms=("$dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm)
  glues=("$dir"/assets/pkg/ffmpegfreeui_rs_ui_web-*.js)
  apps=("$dir"/assets/app-*.js)
  if [ "${#wasms[@]}" -ne 1 ] || [ "${#glues[@]}" -ne 1 ] || [ "${#apps[@]}" -ne 1 ]; then
    return 1
  fi
  local old_wasm new_wasm new_wasm_hash
  old_wasm="$(basename "${wasms[0]}")"
  new_wasm_hash="$(short_hash_of "${wasms[0]}")"
  new_wasm="ffmpegfreeui_rs_ui_web_bg-$new_wasm_hash.wasm"
  if [ "$new_wasm" != "$old_wasm" ]; then
    mv "${wasms[0]}" "$dir/assets/pkg/$new_wasm"
    sed -i "s/${old_wasm//./\\.}/$new_wasm/g" "${glues[0]}"
  fi

  local old_glue new_glue new_glue_hash
  old_glue="$(basename "${glues[0]}")"
  new_glue_hash="$(short_hash_of "${glues[0]}")"
  new_glue="ffmpegfreeui_rs_ui_web-$new_glue_hash.js"
  if [ "$new_glue" != "$old_glue" ]; then
    mv "${glues[0]}" "$dir/assets/pkg/$new_glue"
    sed -i "s/${old_glue//./\\.}/$new_glue/g" "${apps[0]}"
  fi

  local old_app new_app new_app_hash
  old_app="$(basename "${apps[0]}")"
  new_app_hash="$(short_hash_of "${apps[0]}")"
  new_app="app-$new_app_hash.js"
  if [ "$new_app" != "$old_app" ]; then
    mv "${apps[0]}" "$dir/assets/$new_app"
    sed -i "s/${old_app//./\\.}/$new_app/g" "$dir/index.html"
  fi
  selftest_regenerate_gz "$dir"
}

selftest_expect_pass() {
  local name="$1"; shift
  local out rc
  out="$(bash "$SELF" "$@" 2>&1)"; rc=$?
  if [ "$rc" -eq 0 ]; then
    selftest_pass "$name"
  else
    selftest_fail "$name (expected PASS, got rc=$rc)" "$out"
  fi
}

selftest_expect_fail() {
  local name="$1" pattern="$2"; shift 2
  local out rc
  out="$(bash "$SELF" "$@" 2>&1)"; rc=$?
  if [ "$rc" -eq 0 ]; then
    selftest_fail "$name (expected failure, got PASS)" "$out"
  elif printf '%s' "$out" | grep -qF -- "$pattern"; then
    selftest_pass "$name"
  else
    selftest_fail "$name (failed as expected but without '$pattern')" "$out"
  fi
}

selftest_clone() {
  cp -a "$1" "$2"
}

run_self_test() {
  if ! command -v mktemp >/dev/null 2>&1; then
    printf '[verify-webui-dist] mktemp not found\n' >&2
    return 2
  fi
  SELFTEST_FAILS=0
  local tmp
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/verify-webui-dist-selftest.XXXXXX")" || {
    printf '[verify-webui-dist] cannot create self-test temp dir\n' >&2
    return 2
  }
  # Global owner for the EXIT trap: a function-local variable would be out of
  # scope when the trap runs after this function returns.
  SELFTEST_TMP="$tmp"
  # Ensure the temp dir is cleaned up on any exit path of this shell.
  trap 'rm -rf -- "${SELFTEST_TMP:?}"' EXIT

  local base_prod="$tmp/base-prod" base_e2e="$tmp/base-e2e"
  selftest_make_fixture "$base_prod" production
  selftest_make_fixture "$base_e2e" e2e
  info "self-test fixtures in temporary directory"

  selftest_expect_pass "valid production fixture passes" --dist "$base_prod"
  selftest_expect_pass "valid e2e fixture passes with --e2e" --dist "$base_e2e" --e2e
  selftest_expect_fail "e2e fixture fails without --e2e (hook in production)" \
    "production dist contains the e2e hook marker" --dist "$base_e2e"
  selftest_expect_fail "production fixture fails with --e2e (hook missing)" \
    "does not contain the __ffmpegfreeuiE2E hook marker" --dist "$base_prod" --e2e

  # Manifest output on a valid fixture.
  local manifest="$tmp/manifest.json"
  if bash "$SELF" --dist "$base_prod" --manifest "$manifest" >/dev/null 2>&1 \
    && [ -f "$manifest" ] \
    && grep -qF '"mode": "production"' "$manifest" \
    && grep -qF '"path": "index.html"' "$manifest" \
    && grep -qF '"path": "assets/app-' "$manifest" \
    && grep -qF '"sha256":' "$manifest"; then
    selftest_pass "--manifest writes a JSON manifest (mode/files/sha256)"
  else
    selftest_fail "--manifest did not write the expected JSON manifest" "$(cat "$manifest" 2>/dev/null || true)"
  fi

  # --manifest - must keep stdout pure JSON so it can be piped to jq/scripts:
  # diagnostics (ok/FAIL/RESULT lines) belong on stderr.
  local stdout_json="$tmp/manifest-stdout.json" stderr_log="$tmp/manifest-stderr.log"
  local manifest_rc=0
  bash "$SELF" --dist "$base_prod" --manifest - >"$stdout_json" 2>"$stderr_log" || manifest_rc=$?
  if [ "$manifest_rc" -eq 0 ] \
    && [ "$(head -c 1 "$stdout_json")" = "{" ] \
    && [ "$(sed -n '$p' "$stdout_json")" = "}" ] \
    && ! grep -qF '[verify-webui-dist]' "$stdout_json" \
    && ! grep -qF 'RESULT:' "$stdout_json" \
    && grep -qF '"mode": "production"' "$stdout_json" \
    && grep -qF '"files": [' "$stdout_json" \
    && grep -qF '"sha256":' "$stdout_json" \
    && grep -qF 'RESULT: PASS' "$stderr_log" \
    && grep -qF '[verify-webui-dist]' "$stderr_log" \
    && grep -qF 'ok: ' "$stderr_log"; then
    selftest_pass "--manifest - writes only JSON to stdout (diagnostics on stderr)"
  else
    selftest_fail "--manifest - stdout is not pure JSON or diagnostics missing on stderr" \
      "rc=$manifest_rc stdout=$(head -c 400 "$stdout_json" 2>/dev/null) stderr=$(tail -5 "$stderr_log" 2>/dev/null)"
  fi

  local case_dir

  # missing wasm
  case_dir="$tmp/missing-wasm"
  selftest_clone "$base_prod" "$case_dir"
  rm -f "$case_dir"/assets/pkg/*.wasm "$case_dir"/assets/pkg/*.wasm.gz
  selftest_expect_fail "missing wasm fails" "expected exactly one assets/pkg/ffmpegfreeui_rs_ui_web_bg-<16hex>.wasm" \
    --dist "$case_dir"

  # wasm raw over 20 MiB
  case_dir="$tmp/wasm-raw-oversize"
  selftest_clone "$base_prod" "$case_dir"
  head -c 20971520 /dev/zero >> "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm
  selftest_reseal "$case_dir"
  selftest_expect_fail "wasm raw over 20 MiB fails" "production wasm raw size exceeds limit" \
    --dist "$case_dir"

  # wasm gzip over 9.5 MiB while raw stays under 20 MiB (incompressible payload)
  case_dir="$tmp/wasm-gzip-oversize"
  selftest_clone "$base_prod" "$case_dir"
  head -c 10485760 /dev/urandom >> "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm
  selftest_reseal "$case_dir"
  selftest_expect_fail "wasm gzip over 9.5 MiB fails" "production wasm gzip size exceeds limit" \
    --dist "$case_dir"

  # JS raw over 300 KiB
  case_dir="$tmp/js-oversize"
  selftest_clone "$base_prod" "$case_dir"
  head -c 320000 /dev/zero | tr '\0' ' ' >> "$case_dir"/assets/app-*.js
  selftest_reseal "$case_dir"
  selftest_expect_fail "JS raw over 300 KiB fails" "JS raw size exceeds limit" \
    --dist "$case_dir"

  # index over 4 KiB
  case_dir="$tmp/index-oversize"
  selftest_clone "$base_prod" "$case_dir"
  head -c 5000 /dev/zero | tr '\0' ' ' >> "$case_dir/index.html"
  selftest_reseal "$case_dir"
  selftest_expect_fail "index over 4 KiB fails" "index size exceeds limit" \
    --dist "$case_dir"

  # e2e hook leaked into production
  case_dir="$tmp/hook-leak"
  selftest_clone "$base_prod" "$case_dir"
  printf '\nwindow.__ffmpegfreeuiE2E = { controls() { return []; }, state() { return {}; } };\n' \
    >> "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web-*.js
  selftest_reseal "$case_dir"
  selftest_expect_fail "e2e hook in production fails" "production dist contains the e2e hook marker" \
    --dist "$case_dir"

  # inline script in index
  case_dir="$tmp/inline-script"
  selftest_clone "$base_prod" "$case_dir"
  sed -i 's#</body>#<script>console.log("inline")</script>\n</body>#' "$case_dir/index.html"
  selftest_reseal "$case_dir"
  selftest_expect_fail "inline script in index fails" "inline <script> tag" \
    --dist "$case_dir"

  # event-handler attribute in index
  case_dir="$tmp/event-attr"
  selftest_clone "$base_prod" "$case_dir"
  sed -i 's#<canvas id="the_canvas_id">#<canvas id="the_canvas_id" onload="boom()">#' "$case_dir/index.html"
  selftest_reseal "$case_dir"
  selftest_expect_fail "on* attribute in index fails" "event handler attribute" \
    --dist "$case_dir"

  # external URL in index
  case_dir="$tmp/index-external"
  selftest_clone "$base_prod" "$case_dir"
  sed -i 's#</head>#<link rel="stylesheet" href="https://evil.example/x.css">\n</head>#' "$case_dir/index.html"
  selftest_reseal "$case_dir"
  selftest_expect_fail "external URL in index fails" "index.html references external URL" \
    --dist "$case_dir"

  # third-party URL in JS
  case_dir="$tmp/js-external"
  selftest_clone "$base_prod" "$case_dir"
  printf '\n// https://evil.example/payload.js\n' >> "$case_dir"/assets/app-*.js
  selftest_reseal "$case_dir"
  selftest_expect_fail "non-allowlisted third-party URL in JS fails" "non-allowlisted/insecure external URL" \
    --dist "$case_dir"

  # third-party URL in wasm
  case_dir="$tmp/wasm-external"
  selftest_clone "$base_prod" "$case_dir"
  printf 'https://evil.example/payload' >> "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm
  selftest_reseal "$case_dir"
  selftest_expect_fail "non-allowlisted third-party URL in wasm fails" "non-allowlisted/insecure external URL" \
    --dist "$case_dir"

  # local build-machine paths and non-crates.io Cargo registry sources
  case_dir="$tmp/js-local-path"
  selftest_clone "$base_prod" "$case_dir"
  printf '\nconst src = "/var/home/alice/projects/ffmpegfreeui-rs/crates/ui/src/lib.rs";\n' \
    >> "$case_dir"/assets/app-*.js
  selftest_reseal "$case_dir"
  selftest_expect_fail "JS local home path fails" "local filesystem path" \
    --dist "$case_dir"

  case_dir="$tmp/wasm-local-path"
  selftest_clone "$base_prod" "$case_dir"
  printf '%s' '/home/alice/.cargo/registry/src/index.crates.io-0123456789abcdef/serde-1.0.0/src/lib.rs' \
    >> "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm
  selftest_reseal "$case_dir"
  selftest_expect_fail "WASM local home path fails" "local filesystem path" \
    --dist "$case_dir"

  case_dir="$tmp/wasm-windows-user-path"
  selftest_clone "$base_prod" "$case_dir"
  printf '%s' 'C:\Users\alice\project\src\lib.rs' \
    >> "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm
  selftest_reseal "$case_dir"
  selftest_expect_fail "WASM Windows user path fails" "local filesystem path" \
    --dist "$case_dir"

  case_dir="$tmp/wasm-mirror-registry"
  selftest_clone "$base_prod" "$case_dir"
  printf '%s' 'registry/src/mirror.invalid-0123456789abcdef/serde-1.0.0/src/lib.rs' \
    >> "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm
  selftest_reseal "$case_dir"
  selftest_expect_fail "WASM non-crates.io registry source fails" "non-crates.io Cargo registry source path" \
    --dist "$case_dir"

  case_dir="$tmp/wasm-crates-io-registry"
  selftest_clone "$base_prod" "$case_dir"
  printf '%s' 'registry/src/index.crates.io-0123456789abcdef/serde-1.0.0/src/lib.rs' \
    >> "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm
  selftest_reseal "$case_dir"
  selftest_expect_pass "WASM standard crates.io registry path still passes" \
    --dist "$case_dir"

  # network load to an allowlisted host still fails
  case_dir="$tmp/js-load-allowlisted"
  selftest_clone "$base_prod" "$case_dir"
  printf '\nfetch("https://developer.mozilla.org/x.js");\n' >> "$case_dir"/assets/app-*.js
  selftest_reseal "$case_dir"
  selftest_expect_fail "JS fetch to absolute URL fails even for an allowlisted host" "third-party load/import reference" \
    --dist "$case_dir"

  # tightened URL authority parsing: userinfo / port / percent / backslash /
  # non-ASCII smuggling and protocol-relative URLs must all fail.
  case_dir="$tmp/js-userinfo"
  selftest_clone "$base_prod" "$case_dir"
  printf '\nconst badUrl = "https://developer.mozilla.org@evil.example/x";\n' \
    >> "$case_dir"/assets/app-*.js
  selftest_reseal "$case_dir"
  selftest_expect_fail "JS URL with userinfo (@) fails" "invalid authority" \
    --dist "$case_dir"

  case_dir="$tmp/js-port"
  selftest_clone "$base_prod" "$case_dir"
  printf '\nconst badUrl = "https://developer.mozilla.org:8443/x";\n' \
    >> "$case_dir"/assets/app-*.js
  selftest_reseal "$case_dir"
  selftest_expect_fail "JS URL with a non-default port fails" "invalid authority" \
    --dist "$case_dir"

  case_dir="$tmp/js-protocol-relative"
  selftest_clone "$base_prod" "$case_dir"
  printf '\nconst badUrl = "//developer.mozilla.org/x";\n' \
    >> "$case_dir"/assets/app-*.js
  selftest_reseal "$case_dir"
  selftest_expect_fail "JS protocol-relative URL fails (even for an allowlisted host)" "protocol-relative external URL" \
    --dist "$case_dir"

  case_dir="$tmp/wasm-userinfo"
  selftest_clone "$base_prod" "$case_dir"
  printf 'https://developer.mozilla.org@evil.example/x' \
    >> "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm
  selftest_reseal "$case_dir"
  selftest_expect_fail "WASM URL with userinfo (@) fails" "invalid authority" \
    --dist "$case_dir"

  case_dir="$tmp/wasm-port"
  selftest_clone "$base_prod" "$case_dir"
  printf 'https://developer.mozilla.org:8443/x' \
    >> "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm
  selftest_reseal "$case_dir"
  selftest_expect_fail "WASM URL with a non-default port fails" "invalid authority" \
    --dist "$case_dir"

  case_dir="$tmp/wasm-protocol-relative"
  selftest_clone "$base_prod" "$case_dir"
  printf '//evil.example/x' >> "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm
  selftest_reseal "$case_dir"
  selftest_expect_fail "WASM protocol-relative URL fails" "protocol-relative external URL" \
    --dist "$case_dir"

  case_dir="$tmp/index-protocol-relative"
  selftest_clone "$base_prod" "$case_dir"
  sed -i 's#</body>#<script src="//evil.example/x.js"></script>\n</body>#' "$case_dir/index.html"
  selftest_reseal "$case_dir"
  selftest_expect_fail "index protocol-relative script URL fails" "index.html references external URL" \
    --dist "$case_dir"

  # missing .gz sibling
  case_dir="$tmp/missing-gz"
  selftest_clone "$base_prod" "$case_dir"
  rm -f "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web-*.js.gz
  selftest_expect_fail "missing .gz sibling fails" "missing pre-compressed sibling" \
    --dist "$case_dir"

  # corrupt .gz
  case_dir="$tmp/corrupt-gz"
  selftest_clone "$base_prod" "$case_dir"
  printf 'this is not gzip' > "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm.gz
  selftest_expect_fail "corrupt .gz fails" ".gz integrity check failed" \
    --dist "$case_dir"

  # stale content hash in filename
  case_dir="$tmp/hash-mismatch"
  selftest_clone "$base_prod" "$case_dir"
  printf '\n// stale bytes after naming\n' >> "$case_dir"/assets/app-*.js
  selftest_expect_fail "filename/content hash mismatch fails" "content hash does not match filename" \
    --dist "$case_dir"

  # bad wasm magic
  case_dir="$tmp/bad-magic"
  selftest_clone "$base_prod" "$case_dir"
  printf 'NOPE-not-wasm' > "$case_dir"/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm
  selftest_reseal "$case_dir"
  selftest_expect_fail "bad wasm magic fails" "wasm magic is" \
    --dist "$case_dir"

  # broken index -> app reference (hash matches the renamed file, index still old)
  case_dir="$tmp/broken-ref"
  selftest_clone "$base_prod" "$case_dir"
  printf '\n// renamed without index update\n' >> "$case_dir"/assets/app-*.js
  local old_app_file new_app_hash new_app_name
  old_app_file="$(ls "$case_dir"/assets/app-*.js)"
  new_app_hash="$(short_hash_of "$old_app_file")"
  new_app_name="app-$new_app_hash.js"
  mv "$old_app_file" "$case_dir/assets/$new_app_name"
  rm -f "$case_dir"/assets/app-*.js.gz
  gzip -n -9 -c "$case_dir/assets/$new_app_name" > "$case_dir/assets/$new_app_name.gz"
  selftest_expect_fail "stale index reference fails" "index.html JS references are not exactly" \
    --dist "$case_dir"

  if [ "$SELFTEST_FAILS" -ne 0 ]; then
    printf '[verify-webui-dist] SELF-TEST FAIL (%d case(s) failed)\n' "$SELFTEST_FAILS"
    return 1
  fi
  printf '[verify-webui-dist] SELF-TEST PASS\n'
  return 0
}

if [ "$SELF_TEST" = 1 ]; then
  run_self_test
  exit $?
fi

if [ "$DIST_SET" = 1 ]; then
  if [ -z "$DIST_ARG" ]; then
    printf '[verify-webui-dist] refusing empty --dist path\n' >&2
    exit 2
  fi
  DIST_INPUT="$DIST_ARG"
elif [ "$E2E" = 1 ]; then
  DIST_INPUT="$ROOT/web/dist-e2e"
else
  DIST_INPUT="$ROOT/web/dist"
fi

if [ "$E2E" = 1 ]; then
  MODE="e2e"
else
  MODE="production"
fi

verify_dist "$MODE" "$DIST_INPUT"
exit $?
