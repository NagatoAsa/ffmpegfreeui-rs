#!/bin/sh
# 容器入口：默认非 root（镜像 USER 1000:1000）；只有显式以 root 启动时才按 PUID/PGID
# （默认 1000/1000）递归修正 /data 属主，再用 setpriv 降权后 exec 目标命令。
#
# 约定：
# - root 启动：校验 PUID/PGID 为十进制数字且非 0；chown -R /data 失败即非 0 退出；
#   exec setpriv --reuid/--regid/--clear-groups "$@"（保持 exec/PID1 信号链）。
# - 非 root 启动：设置 PUID/PGID 时告警忽略；校验 /data 可写（失败非 0 退出）；exec "$@"。
# - 只处理 /data；不 chown 媒体卷或 FFmpeg 挂载（其属主与可读可执行权限由宿主机负责）。
# - tini 是 PID 1；本脚本只做校验/降权后 exec，不吞信号。
set -eu

DATA_DIR=/data

is_uint() {
  case "$1" in
    '' | *[!0-9]*) return 1 ;;
    *) return 0 ;;
  esac
}

# 去掉十进制前导零（"001000" → "1000"；"0000" → 空串 = 0）。
normalize_uint() {
  printf '%s' "$1" | sed 's/^0*//'
}

if [ "$#" -eq 0 ]; then
  echo "[entrypoint] 错误：未提供要执行的命令" >&2
  exit 1
fi

if [ "$(id -u)" -eq 0 ]; then
  PUID="${PUID:-1000}"
  PGID="${PGID:-1000}"

  if ! is_uint "$PUID"; then
    echo "[entrypoint] 错误：PUID 必须是非负十进制数字（当前：${PUID}）" >&2
    exit 1
  fi
  if ! is_uint "$PGID"; then
    echo "[entrypoint] 错误：PGID 必须是非负十进制数字（当前：${PGID}）" >&2
    exit 1
  fi
  PUID="$(normalize_uint "$PUID")"
  PGID="$(normalize_uint "$PGID")"
  if [ -z "$PUID" ] || [ -z "$PGID" ]; then
    echo "[entrypoint] 错误：PUID/PGID 不能为 0（仅 root 启动时生效；默认 1000）" >&2
    exit 1
  fi

  if [ ! -d "$DATA_DIR" ]; then
    echo "[entrypoint] 错误：${DATA_DIR} 不存在或不是目录；请挂载可写卷（如 ./data:/data）" >&2
    exit 1
  fi

  # 只递归修正数据目录属主；媒体卷与 FFmpeg 挂载不在此处 chown。
  if ! chown -R -- "${PUID}:${PGID}" "$DATA_DIR"; then
    echo "[entrypoint] 错误：无法设置 ${DATA_DIR} 属主为 ${PUID}:${PGID}（chown -R 失败）；请检查数据卷挂载与读写权限" >&2
    exit 1
  fi

  if ! command -v setpriv >/dev/null 2>&1; then
    echo "[entrypoint] 错误：缺少 setpriv（util-linux），无法降权运行" >&2
    exit 1
  fi

  echo "[entrypoint] root 启动：${DATA_DIR} 属主已设为 ${PUID}:${PGID}，降权执行：$*" >&2
  exec setpriv --reuid "$PUID" --regid "$PGID" --clear-groups -- "$@"
fi

# 非 root：PUID/PGID 无意义（无法 chown），显式设置时告警并忽略。
if [ -n "${PUID:-}" ] || [ -n "${PGID:-}" ]; then
  echo "[entrypoint] 警告：当前以非 root 用户（uid=$(id -u)）启动，忽略 PUID/PGID（仅在显式 root 启动时生效）" >&2
fi

if [ ! -d "$DATA_DIR" ]; then
  echo "[entrypoint] 错误：${DATA_DIR} 不存在或不是目录；请挂载可写卷（如 ./data:/data）" >&2
  exit 1
fi

# 真正尝试写入（比 [ -w ] 更可靠：只读挂载/只读根下也会失败）。
WRITE_PROBE="${DATA_DIR}/.entrypoint-write-test.$$"
if ! ( : > "$WRITE_PROBE" ) 2>/dev/null; then
  echo "[entrypoint] 错误：${DATA_DIR} 不可写（当前 uid=$(id -u)）；请将宿主数据目录属主设为该用户，或以 root 启动并设置 PUID/PGID 修正属主" >&2
  exit 1
fi
rm -f -- "$WRITE_PROBE"

exec "$@"
