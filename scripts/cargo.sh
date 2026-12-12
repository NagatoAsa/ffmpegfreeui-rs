#!/usr/bin/env bash
# 统一 cargo 包装脚本：自动准备构建环境，然后执行真实 cargo。
#
# 用法：
#   scripts/cargo.sh build
#   scripts/cargo.sh test -p ffmpegfreeui-rs-core settings
#   scripts/cargo.sh fmt --check
#   scripts/cargo.sh clippy -- -D warnings
#
# 环境约定（目标机 Fedora Kinoite：home 只读、无 gcc/glibc-devel、runup shim 损坏）：
#   - 直接使用 $HOME/.rustup/toolchains/.../bin 下的 cargo/rustc（可用 FFMPEGFREEUI_RS_TOOLCHAIN_BIN 覆盖）；
#   - CARGO_HOME 固定到项目内 .buildenv/cargo-home（rsproxy 镜像），构建缓存放项目内；
#   - 无系统 cc 时用自建链接器 .buildenv/bin/cc-glibc-min：
#       通过 CARGO_TARGET_<TRIPLE>_LINKER 传给 rustc（等价于 RUSTFLAGS="-C linker=..."，
#       但不改变所有 crate 的 RUSTFLAGS 指纹，能复用已有构建缓存）；
#   - 有系统 cc（普通开发机）时走标准构建环境，不需要 .buildenv。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TOOLCHAIN_BIN="${FFMPEGFREEUI_RS_TOOLCHAIN_BIN:-${HOME}/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin}"
BUILDENV="$ROOT/.buildenv"

if [ ! -x "$TOOLCHAIN_BIN/cargo" ]; then
  printf '[cargo.sh][错误] 未找到 cargo：%s/cargo\n' "$TOOLCHAIN_BIN" >&2
  printf '[cargo.sh] 可用 FFMPEGFREEUI_RS_TOOLCHAIN_BIN 指向工具链 bin 目录。\n' >&2
  exit 1
fi
export PATH="$TOOLCHAIN_BIN:$PATH"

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
