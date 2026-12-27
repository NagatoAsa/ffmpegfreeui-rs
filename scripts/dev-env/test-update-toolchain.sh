#!/usr/bin/env bash
# Regression tests for scripts/dev-env/update-toolchain.sh.
#
# Uses a mock `rustup` and a fake wasm-bindgen CLI under a private temp
# directory. No network access, no HOME rustup writes and no project .buildenv
# writes are required. Run with:
#   scripts/dev-env/test-update-toolchain.sh
set -u

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd -P)"
UPDATE="$ROOT/scripts/dev-env/update-toolchain.sh"
TMP="$(mktemp -d "${TMPDIR:-/tmp}/ffmpegfreeui-toolchain-test.XXXXXX")"
trap 'rm -rf -- "$TMP"' EXIT

PASS=0
FAIL=0
OUT="$TMP/out"
mkdir -p "$OUT" "$TMP/bin" "$TMP/homes"
unset CI FFMPEGFREEUI_RS_AUTO_UPDATE_TOOLCHAIN FFMPEGFREEUI_RS_TOOLCHAIN_BIN \
  FFMPEGFREEUI_RS_RUSTUP_HOME FFMPEGFREEUI_RS_CARGO_HOME FFMPEGFREEUI_RS_RUSTUP_BIN \
  FFMPEGFREEUI_RS_TOOLCHAIN_STATE_DIR FFMPEGFREEUI_RS_TOOLCHAIN_UPDATE_INTERVAL \
  FFMPEGFREEUI_RS_TOOLCHAIN_LOCK_WAIT WASM_BINDGEN MOCK_LATEST_VERSION \
  MOCK_FAIL_UPDATE MOCK_FAIL_TARGET MOCK_CHECK_OFFLINE MOCK_CHECK_SAME_VERSION

ok() { PASS=$((PASS + 1)); printf 'ok %s\n' "$1"; }
bad() { FAIL=$((FAIL + 1)); printf 'not ok %s -- %s\n' "$1" "$2"; }
eq() { if [ "$2" = "$3" ]; then ok "$1"; else bad "$1" "expected=[$2] actual=[$3]"; fi; }
contains() { if grep -qF -- "$2" "$3"; then ok "$1"; else bad "$1" "missing [$2]"; fi; }
not_contains() { if grep -qF -- "$2" "$3"; then bad "$1" "unexpected [$2]"; else ok "$1"; fi; }
assert_no_leak() { # $1=test name $2=file
  if grep -qE 'user:token|mirror\.invalid|https?://|static\.rust-lang\.org|RUSTUP_DIST_SERVER|mock raw diagnostics' "$2"; then
    bad "$1" "raw diagnostics or URL leaked into $2"
  else
    ok "$1"
  fi
}

EXPECTED_BINDGEN="$(awk '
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
[ -n "$EXPECTED_BINDGEN" ] || { printf 'cannot read wasm-bindgen version from Cargo.lock\n' >&2; exit 2; }

cat >"$TMP/bin/wasm-bindgen" <<EOF
#!/usr/bin/env bash
echo "wasm-bindgen $EXPECTED_BINDGEN"
EOF
chmod +x "$TMP/bin/wasm-bindgen"

cat >"$TMP/mock-rustup" <<'MOCK'
#!/usr/bin/env bash
set -euo pipefail
printf '%s\n' "$*" >> "${MOCK_RUSTUP_LOG:-/dev/null}"
# Emit raw diagnostics containing a default URL and any RUSTUP_DIST_SERVER value
# (which may include userinfo/tokens). The real rustup does this too; the wrapper
# must never persist or echo this output.
if [ "${MOCK_RAW_OUTPUT:-1}" = "1" ]; then
  echo "info: mock raw diagnostics from https://static.rust-lang.org/dist (server=${RUSTUP_DIST_SERVER:-default})" >&2
fi
HOME_DIR="${RUSTUP_HOME:?}"
STABLE="$HOME_DIR/toolchains/stable-x86_64-unknown-linux-gnu/bin"
LATEST="${MOCK_LATEST_VERSION:-1.101.0}"
TARGETS_FILE="$HOME_DIR/mock-targets.txt"
case "${1:-}" in
  update)
    [ "${2:-}" = "stable" ] || { echo "mock: unexpected update args" >&2; exit 2; }
    if [ "${MOCK_FAIL_UPDATE:-0}" = "1" ]; then echo "error: mock update failure" >&2; exit 1; fi
    mkdir -p "$STABLE"
    printf '#!/usr/bin/env bash\necho "rustc %s (mock 2026-12-22)"\n' "$LATEST" > "$STABLE/rustc"
    printf '#!/usr/bin/env bash\necho "cargo %s (mock)"\n' "$LATEST" > "$STABLE/cargo"
    chmod +x "$STABLE/rustc" "$STABLE/cargo"
    echo "info: mock updated stable to $LATEST"
    ;;
  default)
    if [ "${MOCK_FAIL_DEFAULT:-0}" = "1" ]; then echo "error: mock default failure" >&2; exit 1; fi
    echo "stable-x86_64-unknown-linux-gnu (default)"
    ;;
  target)
    action="${2:-}"
    shift 2 || true
    if [ "$action" = "list" ]; then
      if [ "${1:-}" = "--installed" ]; then
        [ -f "$TARGETS_FILE" ] && cat "$TARGETS_FILE"
        exit 0
      fi
      echo "x86_64-unknown-linux-gnu"
      exit 0
    fi
    [ "$action" = "add" ] || { echo "mock: unexpected target action" >&2; exit 2; }
    t="${!#}"
    if [ "${MOCK_FAIL_TARGET:-}" = "$t" ]; then echo "error: mock target add failed: $t" >&2; exit 1; fi
    touch "$TARGETS_FILE"
    grep -qxF "$t" "$TARGETS_FILE" 2>/dev/null || echo "$t" >> "$TARGETS_FILE"
    echo "info: mock installed target $t"
    ;;
  check)
    if [ "${MOCK_CHECK_OFFLINE:-0}" = "1" ]; then echo "error: mock network unavailable" >&2; exit 1; fi
    if [ "${MOCK_CHECK_SAME_VERSION:-0}" = "1" ]; then
      echo "stable-x86_64-unknown-linux-gnu - update available: $LATEST (mock-a) -> $LATEST (mock-b)"
      echo "rustup - up to date : 1.29.4"
      exit 100
    fi
    cur="$("$STABLE/rustc" --version 2>/dev/null | awk '{print $2}' || true)"
    if [ -n "$cur" ] && [ "$cur" = "$LATEST" ]; then
      echo "stable-x86_64-unknown-linux-gnu - up to date : $LATEST (mock 2026-12-22)"
      echo "rustup - up to date : 1.29.4"
      exit 0
    fi
    echo "stable-x86_64-unknown-linux-gnu - update available: ${cur:-none} (mock) -> $LATEST (mock 2026-12-22)"
    echo "rustup - up to date : 1.29.4"
    exit 100
    ;;
  *)
    echo "mock rustup: unsupported args: $*" >&2
    exit 2
    ;;
esac
MOCK
chmod +x "$TMP/mock-rustup"

ALL_TARGETS='x86_64-unknown-linux-gnu
wasm32-unknown-unknown
x86_64-pc-windows-msvc
aarch64-pc-windows-msvc
aarch64-unknown-linux-gnu'

setup_home() { # $1=name [$2=current version]
  local name="$1" cur="${2:-1.99.1}" dir="$TMP/homes/$1"
  rm -rf "$dir"
  mkdir -p "$dir/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin" "$dir/.cargo" "$dir/state"
  printf 'x86_64-unknown-linux-gnu\n' >"$dir/.rustup/mock-targets.txt"
  printf '#!/usr/bin/env bash\necho "rustc %s (mock-old 2026-10-13)"\n' "$cur" >"$dir/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/rustc"
  printf '#!/usr/bin/env bash\necho "cargo %s (mock-old)"\n' "$cur" >"$dir/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/cargo"
  chmod +x "$dir/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/"*
  printf '%s\n' "$dir"
}

use_home() { # $1=home dir
  export FFMPEGFREEUI_RS_RUSTUP_HOME="$1/.rustup"
  export FFMPEGFREEUI_RS_CARGO_HOME="$1/.cargo"
  export FFMPEGFREEUI_RS_TOOLCHAIN_STATE_DIR="$1/state"
  export FFMPEGFREEUI_RS_RUSTUP_BIN="$TMP/mock-rustup"
  export MOCK_RUSTUP_LOG="$1/rustup.log"
  export WASM_BINDGEN="$TMP/bin/wasm-bindgen"
}

run_update() {
  "$UPDATE" "$@" >"$OUT/last.out" 2>"$OUT/last.err"
}

# ---------- --check states ----------
H="$(setup_home check-initial)"
use_home "$H"
run_update --check; rc=$?
eq "check initial exit 1" "1" "${rc:-0}"
cp "$OUT/last.out" "$OUT/check-initial.out"
contains "check reports current version" "当前 stable：rustc 1.99.1" "$OUT/check-initial.out"
contains "check reports available update" "最新 stable：update available" "$OUT/check-initial.out"
contains "check reports missing targets" "targets：缺少 wasm32-unknown-unknown" "$OUT/check-initial.out"
contains "check reports wasm-bindgen" "wasm-bindgen：$EXPECTED_BINDGEN" "$OUT/check-initial.out"
[ ! -e "$H/state/toolchain-update.stamp" ] && ok "check writes no stamp" || bad "check writes no stamp" "stamp exists"

# Same-version "update available" must be treated as ready (regression).
S="$(setup_home check-same-version 1.101.0)"
use_home "$S"
printf '%s\n' "$ALL_TARGETS" >"$S/.rustup/mock-targets.txt"
MOCK_CHECK_SAME_VERSION=1 run_update --check; rc=$?
eq "check same-version update-available exit 0" "0" "${rc:-0}"
cp "$OUT/last.out" "$OUT/check-same-version.out"
contains "check same-version reports ready" "视为就绪" "$OUT/check-same-version.out"
contains "check same-version final status" "状态：就绪" "$OUT/check-same-version.out"
MOCK_CHECK_SAME_VERSION=1 MOCK_LATEST_VERSION=1.100.0 run_update --check; rc=$?
eq "check older channel target exit 0" "0" "${rc:-0}"
contains "check older target reports ready" "视为就绪" "$OUT/last.out"

T="$(setup_home check-newer 1.100.0)"
use_home "$T"
printf '%s\n' "$ALL_TARGETS" >"$T/.rustup/mock-targets.txt"
run_update --check; rc=$?
eq "check newer target exit 1" "1" "${rc:-0}"
contains "check newer target reports update" "update available" "$OUT/last.out"

O="$(setup_home check-offline)"
use_home "$O"
printf '%s\n' "$ALL_TARGETS" >"$O/.rustup/mock-targets.txt"
MOCK_CHECK_OFFLINE=1 run_update --check; rc=$?
eq "check offline exit 2" "2" "${rc:-0}"
contains "check offline message" "无法检查更新" "$OUT/last.out"

# ---------- --auto gates ----------
A="$(setup_home auto-ci)"
use_home "$A"
CI=true run_update --auto; rc=$?
eq "auto CI exit 0" "0" "${rc:-0}"
[ ! -e "$A/rustup.log" ] && ok "auto CI skips rustup" || bad "auto CI skips rustup" "rustup called"
[ ! -e "$A/state/toolchain-update.stamp" ] && ok "auto CI writes no stamp" || bad "auto CI writes no stamp" "stamp exists"

D="$(setup_home auto-disabled)"
use_home "$D"
FFMPEGFREEUI_RS_AUTO_UPDATE_TOOLCHAIN=0 run_update --auto; rc=$?
eq "auto disabled exit 0" "0" "${rc:-0}"
[ ! -e "$D/rustup.log" ] && ok "auto disabled skips rustup" || bad "auto disabled skips rustup" "rustup called"

# ---------- auto update + throttle + force ----------
N="$(setup_home auto-normal)"
use_home "$N"
run_update --auto; rc=$?
eq "auto update exit 0" "0" "${rc:-0}"
eq "auto update installs stable" "1.101.0" "$("$N/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/rustc" --version | awk '{print $2}')"
eq "auto update installs all targets" "$(printf '%s\n' "$ALL_TARGETS" | tr '\n' ' ' | sed 's/ $//')" "$(tr '\n' ' ' <"$N/.rustup/mock-targets.txt" | sed 's/ $//')"
contains "auto update writes ok stamp" " ok 1.101.0" "$N/state/toolchain-update.stamp"
contains "auto update summary on stderr" "stable rustc 1.99.1" "$OUT/last.err"
contains "auto update calls rustup update" "update stable --no-self-update" "$N/rustup.log"
contains "auto update calls rustup default" "default stable" "$N/rustup.log"
not_contains "auto update leaves stdout clean" "update-toolchain" "$OUT/last.out"
# same-version report after a successful update must still be ready
MOCK_CHECK_SAME_VERSION=1 run_update --check; rc=$?
eq "check same-version after update exit 0" "0" "$rc"
contains "check same-version after update ready" "状态：就绪" "$OUT/last.out"
lines_before="$(wc -l <"$N/rustup.log")"
run_update --auto; rc=$?
eq "auto within interval exit 0" "0" "${rc:-0}"
eq "auto within interval skips rustup" "$lines_before" "$(wc -l <"$N/rustup.log")"
run_update; rc=$?
eq "manual fresh ok exit 0" "0" "${rc:-0}"
eq "manual fresh ok skips rustup" "$lines_before" "$(wc -l <"$N/rustup.log")"
contains "manual fresh ok suggests force" "--force" "$OUT/last.err"
run_update --force; rc=$?
eq "manual force exit 0" "0" "${rc:-0}"
[ "$(wc -l <"$N/rustup.log")" -gt "$lines_before" ] && ok "manual force calls rustup" || bad "manual force calls rustup" "no new calls"

# stale ok stamp triggers auto again
printf '1 ok 1.101.0\n' >"$N/state/toolchain-update.stamp"
lines_before="$(wc -l <"$N/rustup.log")"
run_update --auto; rc=$?
eq "auto stale stamp exit 0" "0" "${rc:-0}"
[ "$(wc -l <"$N/rustup.log")" -gt "$lines_before" ] && ok "auto stale stamp reruns rustup" || bad "auto stale stamp reruns rustup" "no new calls"
[ "$(awk '{print $1}' "$N/state/toolchain-update.stamp")" -gt 1 ] && ok "auto stale stamp refreshed" || bad "auto stale stamp refreshed" "not refreshed"

# ---------- failure modes are fail-soft and preserve usable toolchains ----------
E="$(setup_home target-failure)"
use_home "$E"
MOCK_FAIL_TARGET=wasm32-unknown-unknown run_update; rc=$?
eq "target failure manual exit 1" "1" "${rc:-0}"
eq "target failure stable stays usable" "1.101.0" "$("$E/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/rustc" --version | awk '{print $2}')"
contains "target failure writes failed stamp" " failed 1.101.0" "$E/state/toolchain-update.stamp"
contains "target failure lists targets" "targets 安装" "$OUT/last.err"
contains "target failure keeps other targets" "aarch64-unknown-linux-gnu" "$E/.rustup/mock-targets.txt"
not_contains "target failure leaves failed target absent" "wasm32-unknown-unknown" "$E/.rustup/mock-targets.txt"
run_update --auto; rc=$?
eq "auto after failed stamp exit 0" "0" "${rc:-0}"
cp "$E/rustup.log" "$OUT/target-fail-rustup.log"
run_update --auto; rc=$?
eq "auto skips fresh failed stamp" "$(wc -l <"$OUT/target-fail-rustup.log")" "$(wc -l <"$E/rustup.log")"
MOCK_FAIL_TARGET= run_update; rc=$?
eq "manual retries fresh failed stamp exit 0" "0" "${rc:-0}"
contains "retry writes ok stamp" " ok 1.101.0" "$E/state/toolchain-update.stamp"

F="$(setup_home update-failure)"
use_home "$F"
MOCK_FAIL_UPDATE=1 run_update; rc=$?
eq "update failure manual exit 1" "1" "${rc:-0}"
eq "update failure keeps old stable" "1.99.1" "$("$F/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin/rustc" --version | awk '{print $2}')"
contains "update failure writes failed stamp" " failed 1.99.1" "$F/state/toolchain-update.stamp"
contains "update failure message" "rustup update stable 失败" "$OUT/last.err"
rm -f "$F/state/toolchain-update.stamp"
MOCK_FAIL_UPDATE=1 run_update --auto; rc=$?
eq "auto failure is fail-soft" "0" "${rc:-0}"
contains "auto failure warning" "自动更新未完成" "$OUT/last.err"
contains "auto failure writes failed stamp" " failed 1.99.1" "$F/state/toolchain-update.stamp"

# ---------- wasm-bindgen pinning ----------
J="$(setup_home bindgen-mismatch)"
use_home "$J"
printf '%s\n' "$ALL_TARGETS" >"$J/.rustup/mock-targets.txt"
WASM_BINDGEN=/bin/true run_update --check; rc=$?
eq "check explicit bindgen mismatch exit 1" "1" "${rc:-0}"
contains "check reports bindgen mismatch" "WASM_BINDGEN 不可执行或版本不匹配" "$OUT/last.err"
WASM_BINDGEN=/bin/true run_update; rc=$?
eq "manual explicit bindgen mismatch exit 1" "1" "${rc:-0}"
contains "bindgen mismatch failure summary" "wasm-bindgen 校验" "$OUT/last.err"

# ---------- credential / URL redaction (RUSTUP_DIST_SERVER with userinfo) ----------
SECRET_DIST="https://user:token@mirror.invalid/dist"
R1="$(setup_home redact-auto)"
use_home "$R1"
export RUSTUP_DIST_SERVER="$SECRET_DIST"
run_update --auto; rc=$?
eq "redaction auto success exit 0" "0" "$rc"
contains "redaction auto logs sanitized summary" "rustup update stable exit=0" "$R1/state/logs/toolchain-update.log"
contains "redaction auto logs targets summary" "targets installed=5/5" "$R1/state/logs/toolchain-update.log"
contains "redaction auto logs wasm-bindgen summary" "wasm-bindgen expected=$EXPECTED_BINDGEN ok=1" "$R1/state/logs/toolchain-update.log"
contains "redaction auto logs result" "result=ok stable=1.101.0" "$R1/state/logs/toolchain-update.log"
assert_no_leak "redaction auto log clean" "$R1/state/logs/toolchain-update.log"
assert_no_leak "redaction auto stderr clean" "$OUT/last.err"
assert_no_leak "redaction auto stdout clean" "$OUT/last.out"

R2="$(setup_home redact-failure)"
use_home "$R2"
export RUSTUP_DIST_SERVER="$SECRET_DIST"
MOCK_FAIL_UPDATE=1 run_update; rc=$?
eq "redaction manual failure exit 1" "1" "$rc"
contains "redaction failure logs exit code" "rustup update stable exit=1" "$R2/state/logs/toolchain-update.log"
contains "redaction failure logs result" "result=failed" "$R2/state/logs/toolchain-update.log"
contains "redaction failure stderr shows exit code" "exit 1" "$OUT/last.err"
assert_no_leak "redaction failure log clean" "$R2/state/logs/toolchain-update.log"
assert_no_leak "redaction failure stderr clean" "$OUT/last.err"
rm -f "$R2/state/toolchain-update.stamp"
MOCK_FAIL_UPDATE=1 run_update --auto; rc=$?
eq "redaction auto failure is fail-soft" "0" "$rc"
assert_no_leak "redaction auto failure log clean" "$R2/state/logs/toolchain-update.log"
assert_no_leak "redaction auto failure stderr clean" "$OUT/last.err"
unset MOCK_FAIL_UPDATE

R3="$(setup_home redact-target-failure)"
use_home "$R3"
export RUSTUP_DIST_SERVER="$SECRET_DIST"
MOCK_FAIL_TARGET=wasm32-unknown-unknown run_update; rc=$?
eq "redaction target failure exit 1" "1" "$rc"
contains "redaction target failure logs missing target" "targets missing=wasm32-unknown-unknown" "$R3/state/logs/toolchain-update.log"
assert_no_leak "redaction target failure log clean" "$R3/state/logs/toolchain-update.log"
assert_no_leak "redaction target failure stderr clean" "$OUT/last.err"
unset MOCK_FAIL_TARGET

R4="$(setup_home redact-check 1.101.0)"
use_home "$R4"
printf '%s\n' "$ALL_TARGETS" >"$R4/.rustup/mock-targets.txt"
export RUSTUP_DIST_SERVER="$SECRET_DIST"
MOCK_CHECK_SAME_VERSION=1 run_update --check; rc=$?
eq "redaction check same-version exit 0" "0" "$rc"
contains "redaction check reports ready" "状态：就绪" "$OUT/last.out"
assert_no_leak "redaction check stdout clean" "$OUT/last.out"
assert_no_leak "redaction check stderr clean" "$OUT/last.err"
MOCK_CHECK_OFFLINE=1 run_update --check; rc=$?
eq "redaction check offline exit 2" "2" "$rc"
assert_no_leak "redaction check offline stdout clean" "$OUT/last.out"
assert_no_leak "redaction check offline stderr clean" "$OUT/last.err"
[ ! -e "$R4/state/logs/toolchain-update.log" ] && ok "redaction check writes no log" || bad "redaction check writes no log" "log exists"
unset RUSTUP_DIST_SERVER MOCK_CHECK_SAME_VERSION MOCK_CHECK_OFFLINE MOCK_FAIL_TARGET

# ---------- usage ----------
run_update --check --force 2>"$OUT/usage.err"; rc=$?
eq "check with force rejected" "2" "${rc:-0}"
run_update --unknown 2>"$OUT/usage.err"; rc=$?
eq "unknown argument rejected" "2" "${rc:-0}"
"$UPDATE" --help >"$OUT/help.out" 2>&1; rc=$?
eq "help exit 0" "0" "${rc:-0}"
contains "help documents auto" "--auto" "$OUT/help.out"

printf '\nRESULT: %s ok, %s fail\n' "$PASS" "$FAIL"
[ "$FAIL" -eq 0 ]
