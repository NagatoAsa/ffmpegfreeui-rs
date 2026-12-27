#!/usr/bin/env bash
# ffmpegfreeui-rs 开发环境引导（无 gcc / glibc-devel 的 Fedora Kinoite 等不可变系统）
#
# 作用：
#   1. 系统已有 C 编译器（cc/gcc）→ 无需任何操作，标准 Rust 构建即可。
#   2. 没有 C 编译器 → 在项目内 .buildenv/ 建立最小链接环境（只写项目目录，不写 $HOME、不写 /tmp）：
#        .buildenv/glibc-root/   glibc-devel RPM 解包：Scrt1.o/crt1.o/crti.o/crtn.o、libc.so 链接脚本等
#        .buildenv/gcc-root/     gcc RPM 解包：crtbeginS/crtendS 等（Rust 链接不需要 cc1）
#        .buildenv/libgcc-root/  libgcc RPM 解包：libgcc_s.so.1
#        .buildenv/lib/          供 ld -L 使用的 libgcc_s.so 符号链接
#        .buildenv/bin/cc-glibc-min   自建 cc 链接器替身（转换参数后调用 /usr/bin/ld）
#        .buildenv/cargo-home/   项目内 CARGO_HOME（默认标准 crates.io 源；镜像仅由环境变量注入，缓存可复用）
#   3. 若相邻工作区 .tools/ 已有本机验证过的参考产物，直接复制复用（快路径），不重复下载/解包。
#
# 用法：scripts/dev-env/bootstrap.sh   （scripts/cargo.sh 在需要时会自动调用）
# 重新生成：FFMPEGFREEUI_RS_FORCE_BOOTSTRAP=1 scripts/dev-env/bootstrap.sh
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
BUILDENV="$ROOT/.buildenv"
SHARED_TOOLS="$(cd "$ROOT/.." && pwd)/.tools"
if [ -n "${FFMPEGFREEUI_RS_TOOLCHAIN_BIN:-}" ]; then
  TOOLCHAIN_BIN="$FFMPEGFREEUI_RS_TOOLCHAIN_BIN"
else
  # 主工具链为 HOME stable（由 scripts/dev-env/update-toolchain.sh 维护）；
  # 仅当 HOME stable 不存在时回退到项目 .buildenv/rustup-home 中已安装的可用工具链。
  TOOLCHAIN_BIN="${HOME}/.rustup/toolchains/stable-x86_64-unknown-linux-gnu/bin"
  if [ ! -x "$TOOLCHAIN_BIN/cargo" ]; then
    for candidate in "$BUILDENV/rustup-home/toolchains/stable-x86_64-unknown-linux-gnu/bin" \
      "$BUILDENV"/rustup-home/toolchains/*/bin; do
      if [ -x "$candidate/cargo" ]; then
        TOOLCHAIN_BIN="$candidate"
        break
      fi
    done
  fi
fi

# Fedora 44 官方 RPM 源（可用 FFMPEGFREEUI_RS_RPM_MIRROR / FFMPEGFREEUI_RS_RPM_REL 注入
# 用户自己的镜像/版本；本脚本不内置任何第三方镜像主机或 URL）
RPM_REL="${FFMPEGFREEUI_RS_RPM_REL:-releases/44/Everything/x86_64/os/Packages}"
RPM_MIRROR="${FFMPEGFREEUI_RS_RPM_MIRROR:-https://dl.fedoraproject.org/pub/fedora/linux}"
GLIBC_DEVEL_RPM="glibc-devel-2.43-2.fc44.x86_64.rpm"
GCC_RPM="gcc-16.0.1-0.10.fc44.x86_64.rpm"
LIBGCC_RPM="libgcc-16.0.1-0.10.fc44.x86_64.rpm"

log() { printf '[bootstrap] %s\n' "$*"; }
warn() { printf '[bootstrap][警告] %s\n' "$*" >&2; }
die() {
  printf '[bootstrap][错误] %s\n' "$*" >&2
  exit 1
}

# ---------------------------------------------------------------------------
# 1) 有系统 C 编译器：标准构建环境，直接返回
# ---------------------------------------------------------------------------
if command -v cc >/dev/null 2>&1 || command -v gcc >/dev/null 2>&1; then
  log "检测到系统 C 编译器：$(command -v cc 2>/dev/null || command -v gcc)"
  log "标准 Rust 构建环境可用，无需自建链接器；直接使用 scripts/cargo.sh 即可。"
  exit 0
fi

[ -x "$TOOLCHAIN_BIN/cargo" ] || die "未找到 Rust 工具链：$TOOLCHAIN_BIN/cargo（先运行 scripts/dev-env/update-toolchain.sh，或用 FFMPEGFREEUI_RS_TOOLCHAIN_BIN 覆盖）"

if [ -x "$BUILDENV/bin/cc-glibc-min" ] && [ -f "$BUILDENV/glibc-root/usr/lib64/Scrt1.o" ] &&
  [ -f "$BUILDENV/cargo-home/config.toml" ]; then
  if [ "${FFMPEGFREEUI_RS_FORCE_BOOTSTRAP:-0}" != "1" ]; then
    log "自建构建环境已就绪：$BUILDENV"
    exit 0
  fi
fi

for tool in curl rpm2cpio cpio sed find; do
  command -v "$tool" >/dev/null 2>&1 || die "缺少必需工具：$tool"
done
[ -x /usr/bin/ld ] || die "缺少 /usr/bin/ld"

mkdir -p "$BUILDENV"/{bin,lib,rpm,cargo-home}

# ---------------------------------------------------------------------------
# 2) cc 链接器替身（与已验证的 .tools/bin/cc-glibc-min 等价，路径动态指向 .buildenv）
# ---------------------------------------------------------------------------
write_cc_wrapper() {
  local out="$BUILDENV/bin/cc-glibc-min"
  cat >"$out" <<'CC_EOF'
#!/bin/bash
# Minimal gcc-driver replacement for linking Rust artifacts on hosts without gcc/glibc-devel.
# 已验证规则：
#  - 可执行文件：ld -pie + Scrt1.o/crti.o/crtn.o + -dynamic-linker（可省略 crtbeginS/crtendS）；
#  - 共享库（proc-macro dylib）：识别 -shared 走 ld -shared，且不能放 Scrt1.o，否则 .so 残留未定义 main；
#  - 参数转换：-m64→-m elf_x86_64、-Wl,a,b→a b，忽略 -B*/-fuse-ld=*/-nodefaultlibs/--sysroot=*。
TOOLS="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
GLIBC="$TOOLS/glibc-root/usr/lib64"
GCCLIB="$(dirname "$(find "$TOOLS/gcc-root" -name crtbeginS.o -type f -not -path '*/32/*' 2>/dev/null | head -n1)" 2>/dev/null || true)"
if [ -z "$GCCLIB" ] || [ "$GCCLIB" = "." ]; then
  GCCLIB="$TOOLS/gcc-root/usr/lib/gcc/x86_64-redhat-linux/16"
fi
SHARED=0
ARGS=()
for a in "$@"; do
  case "$a" in
    -m64) ARGS+=(-m elf_x86_64) ;;
    -shared) SHARED=1 ;;
    -Wl,*) IFS=',' read -ra p <<< "${a#-Wl,}"; ARGS+=("${p[@]}") ;;
    -B*|-fuse-ld=*|-nodefaultlibs|--sysroot=*) ;;
    *) ARGS+=("$a") ;;
  esac
done
if [ "$SHARED" = "1" ]; then
  exec /usr/bin/ld -shared --hash-style=gnu -m elf_x86_64 \
    -L"$GLIBC" -L"$GCCLIB" -L"$TOOLS/lib" -L/usr/lib64 \
    "$GLIBC/crti.o" "${ARGS[@]}" "$GLIBC/crtn.o"
else
  exec /usr/bin/ld -pie --hash-style=gnu --eh-frame-hdr -m elf_x86_64 \
    -dynamic-linker /usr/lib64/ld-linux-x86-64.so.2 \
    "$GLIBC/Scrt1.o" "$GLIBC/crti.o" \
    -L"$GLIBC" -L"$GCCLIB" -L"$TOOLS/lib" -L/usr/lib64 \
    "${ARGS[@]}" "$GLIBC/crtn.o"
fi
CC_EOF
  chmod +x "$out"
}

# ---------------------------------------------------------------------------
# 3) Cargo 配置：默认标准 crates.io 源；不写死任何镜像源/凭据。
#    需要用户自己的镜像时，仅通过环境变量注入（两个变量必须同时设置）：
#      FFMPEGFREEUI_RS_CARGO_SOURCE_REPLACE=<源名称，如 my-mirror>
#      FFMPEGFREEUI_RS_CARGO_REGISTRY_URL=<用户自建镜像的 registry/sparse URL>
#    脚本不读取/不打印/不落盘任何凭据；值只写入项目内 .buildenv/cargo-home/config.toml。
# ---------------------------------------------------------------------------
generate_cargo_config() {
  {
    cat <<'CARGO_EOF'
# 由 scripts/dev-env/bootstrap.sh 生成：默认使用标准 crates.io 源（不写死任何镜像/URL/凭据）。
CARGO_EOF
    if [ -n "${FFMPEGFREEUI_RS_CARGO_SOURCE_REPLACE:-}" ] ||
      [ -n "${FFMPEGFREEUI_RS_CARGO_REGISTRY_URL:-}" ]; then
      [ -n "${FFMPEGFREEUI_RS_CARGO_SOURCE_REPLACE:-}" ] &&
        [ -n "${FFMPEGFREEUI_RS_CARGO_REGISTRY_URL:-}" ] ||
        die "FFMPEGFREEUI_RS_CARGO_SOURCE_REPLACE 与 FFMPEGFREEUI_RS_CARGO_REGISTRY_URL 必须同时设置"
      case "$FFMPEGFREEUI_RS_CARGO_SOURCE_REPLACE" in
        *[!A-Za-z0-9_-]*) die "FFMPEGFREEUI_RS_CARGO_SOURCE_REPLACE 只能包含字母/数字/_/-" ;;
      esac
      case "$FFMPEGFREEUI_RS_CARGO_REGISTRY_URL" in
        *'"'* | *$'\n'* | *$'\r'*) die "FFMPEGFREEUI_RS_CARGO_REGISTRY_URL 含非法字符" ;;
      esac
      cat <<CARGO_EOF
# 以下替换源由环境变量注入（值来自用户环境，不写入仓库/日志）。
[source.crates-io]
replace-with = "${FFMPEGFREEUI_RS_CARGO_SOURCE_REPLACE}"

[source.${FFMPEGFREEUI_RS_CARGO_SOURCE_REPLACE}]
registry = "${FFMPEGFREEUI_RS_CARGO_REGISTRY_URL}"

CARGO_EOF
    fi
    cat <<'CARGO_EOF'

[net]
retry = 5

[http]
timeout = 60
CARGO_EOF
  } >"$BUILDENV/cargo-home/config.toml"
}

# ---------------------------------------------------------------------------
# 4) RPM 下载 / 解包与补丁
# ---------------------------------------------------------------------------
download_rpm() {
  local relpath="$1" out="$BUILDENV/rpm/$(basename "$relpath")"
  if [ -s "$out" ]; then
    log "已下载：$(basename "$out")"
    return 0
  fi
  local rc=0
  log "下载 $(basename "$out")...（源地址不打印；可用 FFMPEGFREEUI_RS_RPM_MIRROR 注入自有镜像）"
  # 隐藏 curl 的 stderr，避免把用户注入镜像的主机名/凭据/代理写进日志。
  curl -fsSL --retry 3 --connect-timeout 20 -o "$out.part" "$RPM_MIRROR/$RPM_REL/$relpath" >/dev/null 2>&1 || rc=$?
  if [ "$rc" -eq 0 ] && [ -s "$out.part" ]; then
    mv "$out.part" "$out"
    return 0
  fi
  rm -f "$out.part"
  warn "下载失败（curl exit=$rc；源地址/输出已隐藏）：$(basename "$out")"
  die "无法下载 $relpath；可用 FFMPEGFREEUI_RS_RPM_MIRROR 指定镜像"
}

unpack_rpm() {
  local rpm="$1" dest="$2"
  mkdir -p "$dest"
  (cd "$dest" && rpm2cpio "$rpm" | cpio -idm --quiet 2>/dev/null)
  log "解包 $(basename "$rpm") -> $dest"
}

# 把 libc.so 链接脚本中的 libc_nonshared.a 绝对路径改为本项目解包路径。
# 注意顺序：先把快路径复制的 .tools/glibc-root 前缀换成本项目前缀；
# 再只替换「空格 + /usr/lib64/libc_nonshared.a」这种独立绝对路径（避免把已有绝对路径打断）。
patch_libc_script() {
  local libc_so="$BUILDENV/glibc-root/usr/lib64/libc.so"
  [ -f "$libc_so" ] || die "解包结果缺少 $libc_so"
  sed -i \
    -e "s|$SHARED_TOOLS/glibc-root|$BUILDENV/glibc-root|g" \
    -e "s| /usr/lib64/libc_nonshared.a| $BUILDENV/glibc-root/usr/lib64/libc_nonshared.a|g" \
    "$libc_so"
}

# 建立 libgcc_s.so 符号链接（ld -lgcc_s 需要无版本号的名字）
patch_libgcc_symlink() {
  local real=""
  real="$(find "$BUILDENV/libgcc-root" "$BUILDENV/gcc-root" -name 'libgcc_s*.so.1' -type f 2>/dev/null | head -n1)"
  [ -n "$real" ] || die "未找到 libgcc_s.so.1"
  ln -sfn "$real" "$BUILDENV/lib/libgcc_s.so"
  ln -sfn /usr/lib64/libgcc_s.so.1 "$BUILDENV/lib/libgcc_s.so.1"
}

# ---------------------------------------------------------------------------
# 5) 快路径：.tools/ 已有验证产物 → 复制复用；否则从 Fedora 源下载构建
# ---------------------------------------------------------------------------
if [ -x "$SHARED_TOOLS/bin/cc-glibc-min" ] && [ -d "$SHARED_TOOLS/glibc-root" ]; then
  log "检测到已验证的参考产物：$SHARED_TOOLS（复制复用，快路径）"
  for dir in glibc-root gcc-root libgcc-root; do
    [ -d "$SHARED_TOOLS/$dir" ] || continue
    mkdir -p "$BUILDENV/$dir"
    cp -a --reflink=auto "$SHARED_TOOLS/$dir/." "$BUILDENV/$dir/"
  done
  if [ -d "$SHARED_TOOLS/cargo-home" ]; then
    log "复用 Cargo 依赖缓存（$SHARED_TOOLS/cargo-home）..."
    cp -a --reflink=auto "$SHARED_TOOLS/cargo-home/." "$BUILDENV/cargo-home/"
  fi
else
  log "未找到参考产物，从 Fedora 44 源下载并解包 RPM（首次约 20MB）..."
  download_rpm "g/$GLIBC_DEVEL_RPM"
  download_rpm "g/$GCC_RPM"
  download_rpm "l/$LIBGCC_RPM"
  unpack_rpm "$BUILDENV/rpm/$GLIBC_DEVEL_RPM" "$BUILDENV/glibc-root"
  unpack_rpm "$BUILDENV/rpm/$GCC_RPM" "$BUILDENV/gcc-root"
  unpack_rpm "$BUILDENV/rpm/$LIBGCC_RPM" "$BUILDENV/libgcc-root"
fi

write_cc_wrapper
generate_cargo_config
patch_libc_script
patch_libgcc_symlink

log "自建链接器：$BUILDENV/bin/cc-glibc-min"
log "Cargo 缓存：  $BUILDENV/cargo-home（默认标准 crates.io 源）"
log "完成。用 scripts/cargo.sh 构建；重新生成请设置 FFMPEGFREEUI_RS_FORCE_BOOTSTRAP=1。"
