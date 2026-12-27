#!/usr/bin/env bash
# 统一 cargo 包装脚本：自动更新/准备构建环境，然后执行真实 cargo。
#
# 用法：
#   scripts/cargo.sh build
#   scripts/cargo.sh test -p ffmpegfreeui-rs-core settings
#   scripts/cargo.sh fmt --check
#   scripts/cargo.sh clippy -- -D warnings
#
# 环境约定（目标机 Fedora Kinoite：无 gcc/glibc-devel、runup shim 损坏）：
#   - 主工具链：$HOME/.rustup 的 stable 通道（可用 FFMPEGFREEUI_RS_TOOLCHAIN_BIN 覆盖）；
#     仅当 HOME stable 不可用时回退到项目 .buildenv/rustup-home 中已安装的可用工具链；
#   - 本地非 CI 时自动运行 scripts/dev-env/update-toolchain.sh --auto：
#     距上次尝试 >=24h 才更新、fail-soft（失败不阻塞已有工具链）、CI=true 跳过、
#     FFMPEGFREEUI_RS_AUTO_UPDATE_TOOLCHAIN=0 关闭；stamp 在 .buildenv/toolchain-update.stamp；
#   - CARGO_HOME：有系统 cc 时用 $HOME/.cargo；无 cc 时固定到项目内 .buildenv/cargo-home
#     （默认标准 crates.io 源；镜像由用户环境注入，可用 FFMPEGFREEUI_RS_CARGO_HOME 覆盖），
#     构建缓存放项目内；
#   - 无系统 cc 时用自建链接器 .buildenv/bin/cc-glibc-min：
#       通过 CARGO_TARGET_<TRIPLE>_LINKER 传给 rustc（等价于 RUSTFLAGS="-C linker=..."，
#       但不改变所有 crate 的 RUSTFLAGS 指纹，能复用已有构建缓存）；
#   - 有系统 cc（普通开发机）时走标准构建环境，不需要 .buildenv。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILDENV="$ROOT/.buildenv"

# 开工前自动更新工具链：仅本地、24h 节流、fail-soft；更新失败不阻塞已有可用工具链。
UPDATE_SCRIPT="$ROOT/scripts/dev-env/update-toolchain.sh"
if [ -x "$UPDATE_SCRIPT" ]; then
  "$UPDATE_SCRIPT" --auto >&2 || true
fi

# 主工具链为 HOME stable；显式 FFMPEGFREEUI_RS_TOOLCHAIN_BIN 优先；项目 .buildenv 仅作回退。
TOOLCHAIN_SOURCE="home"
if [ -n "${FFMPEGFREEUI_RS_TOOLCHAIN_BIN:-}" ]; then
  TOOLCHAIN_BIN="$FFMPEGFREEUI_RS_TOOLCHAIN_BIN"
  TOOLCHAIN_SOURCE="override"
else
  TOOLCHAIN_BIN="${HOME}/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin"
  if [ ! -x "$TOOLCHAIN_BIN/cargo" ]; then
    for candidate in "$BUILDENV/rustup-home/toolchains/stable-x86_64-unknown-linux-gnu/bin" \
      "$BUILDENV"/rustup-home/toolchains/*/bin; do
      if [ -x "$candidate/cargo" ]; then
        TOOLCHAIN_BIN="$candidate"
        TOOLCHAIN_SOURCE="project-fallback"
        break
      fi
    done
  fi
fi

if [ ! -x "$TOOLCHAIN_BIN/cargo" ]; then
  printf '[cargo.sh][错误] 未找到 cargo：%s/cargo\n' "$TOOLCHAIN_BIN" >&2
  printf '[cargo.sh] 请运行 scripts/dev-env/update-toolchain.sh，或用 FFMPEGFREEUI_RS_TOOLCHAIN_BIN 指向工具链 bin 目录。\n' >&2
  exit 1
fi
export PATH="$TOOLCHAIN_BIN:$PATH"

if [ "$TOOLCHAIN_SOURCE" = "project-fallback" ]; then
  export RUSTUP_HOME="${RUSTUP_HOME:-$BUILDENV/rustup-home}"
fi

if command -v cc >/dev/null 2>&1 || command -v gcc >/dev/null 2>&1; then
  # 标准开发机：有系统 C 工具链，用用户级 CARGO_HOME。
  export CARGO_HOME="${FFMPEGFREEUI_RS_CARGO_HOME:-$HOME/.cargo}"
else
  if [ ! -x "$BUILDENV/bin/cc-glibc-min" ] || [ ! -f "$BUILDENV/glibc-root/usr/lib64/Scrt1.o" ] ||
    [ ! -f "$BUILDENV/cargo-home/config.toml" ]; then
    "$ROOT/scripts/dev-env/bootstrap.sh"
  fi
  export CARGO_HOME="${FFMPEGFREEUI_RS_CARGO_HOME:-$BUILDENV/cargo-home}"
  export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$BUILDENV/bin/cc-glibc-min"
fi

exec cargo "$@"
