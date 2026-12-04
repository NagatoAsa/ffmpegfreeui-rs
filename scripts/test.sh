#!/usr/bin/env bash
# 全量静态检查 + 测试（每个任务完成前运行）。
#
# 用法：scripts/test.sh            # fmt + clippy + 全部测试
#       scripts/test.sh --quick    # 跳过 clippy（快速迭代）
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
QUICK=0
[ "${1:-}" = "--quick" ] && QUICK=1

step() { printf '\n==> %s\n' "$*"; }

step "cargo fmt --check"
"$ROOT/scripts/cargo.sh" fmt --check

if [ "$QUICK" = "0" ]; then
  step "cargo clippy -D warnings"
  "$ROOT/scripts/cargo.sh" clippy --workspace --all-targets -- -D warnings
fi

step "cargo test --workspace"
"$ROOT/scripts/cargo.sh" test --workspace

printf '\n全部检查通过。\n'
