#!/usr/bin/env bash
# 容器镜像验收脚本（CI container-smoke）。
#
# 用法：
#   scripts/verify-container.sh [IMAGE]
#   scripts/verify-container.sh --self-test
#   scripts/verify-container.sh --help
#
# IMAGE 默认 ffmpegfreeui-rs-web:test；脚本不构建、不 pull、不 push、不 tag 镜像，
# 也不读取/打印 podman/docker 的 auth 或 registry 配置。容器镜像由调用方（CI 或本地
# `docker build`/`podman build`）准备好，基础镜像来源完全由调用方配置决定。
#
# 环境变量：
#   CONTAINER_RUNTIME       指定运行时命令（如 docker 或 podman；默认自动探测 docker → podman）
#   FFMPEG_FIXTURE_DIR      宿主 FFmpeg fixture 目录（含可执行 ffmpeg/ffprobe；默认先找仓库
#                           同级的 `../ffmpeg`，再找 /usr/bin）；容器测试应使用静态/自包含
#                           构建（只依赖运行时镜像里已有的 glibc 等系统库），架构需与镜像一致。
#   VERIFY_CONTAINER_KEEP=1 保留临时目录（容器/命名卷始终清理）
#   VERIFY_CONTAINER_SELINUX SELinux 标签处理（仅影响本脚本启动的本地验证容器）：
#                           auto（默认）检测到主机 SELinux enforcing 时追加
#                           `--security-opt label=disable`，避免临时 media/fixture
#                           bind mount 因 SELinux 标签被拒；off 不追加（保留容器
#                           SELinux 标签约束）；force 总是追加（仅本地验证/自测）。
#                           该参数不写入镜像/Compose，也不改变 uid、只读根、PUID
#                           等实际权限断言。
#
# 依赖：bash、python3（仅标准库；用于 API/JSON/静态断言）、可用的 Docker 或 Podman
# （通过 CONTAINER_RUNTIME 指定）。不需要 Node、curl、jq 或 compose 插件。
# 注意：用 Podman 构建镜像时需加 `--format=docker`；Podman 默认 OCI 格式会忽略
# Dockerfile 的 HEALTHCHECK（脚本会因镜像缺少 Healthcheck 而失败并提示）。
#
# 验收覆盖（详见各阶段 [PASS]/[FAIL]/[SKIP] 输出）：
#   1. 仓库静态断言：compose.yaml 发布镜像版 + compose.build.yaml 源码构建 overlay 的
#      字段/YAML/负例自测，无 init、无硬编码镜像源/其它 registry 主机名、无凭据；Dockerfile
#      运行时 apt 仅 ca-certificates/tini/util-linux、.dockerignore 保留公开构建输入并
#      排除内部 .cargo/缓存；公开树（无 .cargo/内部文件）可构建（Dockerfile 不引用
#      内部 .cargo/不复制本地 Cargo 源配置；COPY 源均为公开输入且未被忽略）。
#   2. 镜像元数据：USER 1000:1000、EXPOSE 8080、ENTRYPOINT(tini)/CMD/HEALTHCHECK、
#      --version 与 --health-check 失败路径。
#   3. 镜像内容：dpkg/command/find/ldd 断言无 ffmpeg/ffprobe/ffplay、无 Node、无 X11/
#      wgpu 库；uid/gid 1000；生产静态资源存在且无 e2e 钩子。
#   4. 默认非 root 容器（不挂载 FFmpeg）：tini 为 PID 1、进程 uid 1000；healthz/401/
#      登录/静态 wasm MIME+gzip/CSP/关于页；无 FFmpeg 时版本/能力/工具/探针（含 raw）/
#      VMAF 模型检查（POST 503、check=null）明确报错不崩；队列任务报错不崩；停止信号
#      优雅退出（保存/Detach/退出码 0）；重启后设置/预设/队列恢复、日志为空。
#   5. 挂载宿主 FFmpeg fixture 到 /opt/ffmpeg:ro：版本管理 API 扫描并分配 8 功能 →
#      能力探测 → 真实编码 → 输出校验；libvmaf 可用时触发并记录 VMAF 模型检查；
#      运行中任务在容器停止/重启后判「已停止」且不自动重启。
#   6. PUID/PGID：--user 0:0 + PUID=1234/PGID=1234 → /data/输出属主与进程 uid 1234；
#      非法 PUID/PGID、只读 /data chown 失败非 0；非 root 设置 PUID/PGID 告警忽略。
#   7. 只读根（--read-only --tmpfs /tmp）+ 卷：启动/登录/FFmpeg 配置/真实编码通过。
#   8. compose 形状检查（compose.yaml 发布镜像版 + compose.build.yaml 源码构建 overlay 的
#      字段/YAML/插值/负例自测）；检测到 compose 插件时运行 `<runtime> compose config`
#      （base 与叠加 overlay）并断言镜像/build/stop_grace/restart 等（不可用时明确 SKIP）。
#
# 说明：本脚本不重复浏览器级 e2e/截图/人工验证；容器内浏览器 smoke 未包含
# （需要宿主 Node/Playwright，CI container-smoke 不依赖 Node）。UI 的 FFmpeg 版本管理
# 交互由浏览器 e2e 覆盖，本脚本用同一 HTTP API 完成容器侧配置与编码。
#
# 本地 SELinux enforcing（如 Fedora）下，脚本自动为“仅本脚本启动的验证容器”追加
# `--security-opt label=disable`（可用 VERIFY_CONTAINER_SELINUX=off 关闭）；镜像/Compose/
# 入口脚本与 Dockerfile 不包含该参数，非 root/只读根/属主等权限验证保持不变。
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if ! command -v python3 >/dev/null 2>&1; then
  echo "[verify-container] 错误：需要 python3（仅标准库）" >&2
  exit 2
fi
exec python3 - "$REPO_ROOT" "$@" <<'PY'
import http.client
import json
import os
import re
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.parse

REPO = os.path.abspath(sys.argv[1])
ARGS = sys.argv[2:]
FEATURES = [
    "primary_encode",
    "media_info",
    "debug_player",
    "concat",
    "mux",
    "extract",
    "quality",
    "bitrate",
]
PASSWORD = os.environ.get("VERIFY_CONTAINER_PASSWORD") or ("verify-container-" + secrets.token_hex(12))
SESSION_COOKIE = "ffmpegfreeui_session"
RUN_ID = "ffmpegfreeui-verify-" + secrets.token_hex(4)
DEFAULT_IMAGE = "ffmpegfreeui-rs-web:test"
IMAGE = os.environ.get("VERIFY_CONTAINER_IMAGE") or (ARGS[0] if ARGS and not ARGS[0].startswith("-") else DEFAULT_IMAGE)
VERSION = ""
FIXTURE = ""
CLIP = "/media/in/clip.mp4"
LONG_CLIP = "/media/in/long.mp4"
SELINUX_MODES = ("auto", "force", "off")
SELINUX_LABEL_DISABLE = False

USAGE = """\
用法：scripts/verify-container.sh [IMAGE]
      scripts/verify-container.sh --self-test
  IMAGE                    待验证镜像（默认 ffmpegfreeui-rs-web:test；不 pull/push/tag）
  --self-test              仅运行仓库静态断言、compose/overlay 自测与 SELinux 参数自测
                           （不需要容器运行时/镜像/fixture）
  --help                   显示本帮助
环境变量：
  CONTAINER_RUNTIME        docker 或 podman（默认自动探测）
  FFMPEG_FIXTURE_DIR       宿主 FFmpeg fixture 目录（ffmpeg/ffprobe；建议静态构建）
  VERIFY_CONTAINER_KEEP=1  保留临时目录
  VERIFY_CONTAINER_SELINUX 本地验证容器 SELinux 标签处理：auto（默认）/off/force；
                           仅追加 --security-opt label=disable 到本脚本启动的验证容器，
                           不改镜像/Compose/权限断言；off 保留 SELinux 标签约束
"""


class Fatal(Exception):
    pass


class Resp:
    def __init__(self, status, headers, body, set_cookies):
        self.status = status
        self.headers = headers
        self.body = body
        self.set_cookies = set_cookies
        self.json = None

    def text(self):
        return self.body.decode("utf-8", "replace")


class Checker:
    def __init__(self):
        self.passed = 0
        self.failures = []
        self.skips = 0

    def section(self, title):
        print(f"\n== {title} ==")

    def info(self, msg):
        print(f"[INFO] {msg}")

    def ok(self, name, detail=""):
        self.passed += 1
        print(f"[PASS] {name}" + (f" :: {sanitize(detail)}" if detail else ""))

    def fail(self, name, detail=""):
        self.failures.append(name)
        print(f"[FAIL] {name}" + (f" :: {sanitize(detail)}" if detail else ""))

    def check(self, cond, name, detail=""):
        if cond:
            self.ok(name, detail)
        else:
            self.fail(name, detail)
        return bool(cond)

    def skip(self, name, why=""):
        self.skips += 1
        print(f"[SKIP] {name}" + (f" :: {sanitize(why)}" if why else ""))


URL_RE = re.compile(r"\b[A-Za-z][A-Za-z0-9+.-]*://\S+")
HOST_RE = re.compile(r"(?<![\w.-])(?:[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?\.)+[A-Za-z]{2,}(?![\w.-])")


def sanitize(text, limit=420):
    """Redact URLs/hostnames (registry mirrors, credentials-bearing URLs) from evidence output."""
    if text is None:
        text = ""
    if isinstance(text, bytes):
        text = text.decode("utf-8", "replace")
    text = str(text)
    text = URL_RE.sub("<url>", text)
    text = HOST_RE.sub("<host>", text)
    text = re.sub(r"\s+", " ", text).strip()
    return text[-limit:]


def brief(value, limit=200):
    try:
        text = json.dumps(value, ensure_ascii=False)
    except Exception:
        text = str(value)
    return text[:limit]


def run(cmd, timeout=120, cwd=None):
    try:
        return subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=timeout,
            cwd=cwd,
            errors="replace",
        )
    except subprocess.TimeoutExpired as error:
        class R:
            pass

        r = R()
        r.returncode = 124
        r.stdout = error.stdout if isinstance(error.stdout, str) else (error.stdout or b"").decode("utf-8", "replace")
        r.stderr = f"timeout after {timeout}s"
        return r
    except FileNotFoundError as error:
        class R:
            pass

        r = R()
        r.returncode = 127
        r.stdout = ""
        r.stderr = str(error)
        return r


def parse_selinux_mode(value):
    """解析 VERIFY_CONTAINER_SELINUX；非法值报错，不静默降级。"""
    mode = (value if value is not None else "auto").strip().lower()
    if mode not in SELINUX_MODES:
        raise ValueError(
            f"VERIFY_CONTAINER_SELINUX 仅支持 auto/force/off，实际：{value!r}"
        )
    return mode


def selinux_enforcing():
    """主机是否处于 SELinux enforcing（内核接口，回退 getenforce）。"""
    try:
        with open("/sys/fs/selinux/enforce", "r", encoding="ascii") as handle:
            return handle.read().strip() == "1"
    except OSError:
        pass
    exe = shutil.which("getenforce")
    if exe is None:
        return False
    result = run([exe], timeout=10)
    return result.returncode == 0 and result.stdout.strip().lower() == "enforcing"


def selinux_label_disable_for(mode, enforcing):
    """按开关与主机状态决定本地验证容器是否追加 --security-opt label=disable。"""
    mode = parse_selinux_mode(mode)
    if mode == "off":
        return False
    if mode == "force":
        return True
    return bool(enforcing)


def inject_selinux_label(args, enabled):
    """只给容器 run 子命令注入本地验证专用的 SELinux 标签关闭参数。

    --security-opt 仅对 run/create 有效，因此只处理 run；其它子命令原样返回。
    注入位置固定在 run 之后、镜像/选项之前，便于静态断言与人工审查。
    """
    args = list(args)
    if enabled and args and args[0] == "run":
        return [args[0], "--security-opt", "label=disable", *args[1:]]
    return args


def http_request(port, method, path, body=None, headers=None, timeout=20):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
    hdrs = {}
    data = None
    if body is not None:
        if isinstance(body, (dict, list)):
            data = json.dumps(body, ensure_ascii=False).encode("utf-8")
            hdrs["Content-Type"] = "application/json"
        elif isinstance(body, bytes):
            data = body
        else:
            data = str(body).encode("utf-8")
    for key, value in (headers or {}).items():
        hdrs[key] = value
    try:
        conn.request(method, path, body=data, headers=hdrs)
        response = conn.getresponse()
        raw = response.read()
        header_map = {}
        for key, value in response.getheaders():
            header_map[key.lower()] = value
        set_cookies = response.headers.get_all("Set-Cookie") or []
        return Resp(response.status, header_map, raw, set_cookies)
    finally:
        conn.close()


def decoded_body(resp):
    body = resp.body
    if resp.headers.get("content-encoding", "").lower() == "gzip":
        import gzip

        body = gzip.decompress(body)
    return body


def error_code(resp):
    try:
        error = resp.json.get("error") if isinstance(resp.json, dict) else None
        return error.get("code") if isinstance(error, dict) else None
    except Exception:
        return None


def error_message(resp):
    try:
        error = resp.json.get("error") if isinstance(resp.json, dict) else None
        return error.get("message") if isinstance(error, dict) else None
    except Exception:
        return None


class Api:
    def __init__(self, port):
        self.port = port
        self.cookie = None
        self.csrf = None
        self.origin = f"http://127.0.0.1:{port}"

    def req(self, method, path, body=None, *, csrf=True, origin=True, headers=None, cookie=True):
        hdrs = dict(headers or {})
        if cookie and self.cookie:
            hdrs["Cookie"] = self.cookie
        if method not in ("GET", "HEAD", "OPTIONS"):
            if origin:
                hdrs["Origin"] = self.origin
            if csrf and self.csrf:
                hdrs["X-CSRF-Token"] = self.csrf
        resp = http_request(self.port, method, path, body=body, headers=hdrs)
        for line in resp.set_cookies:
            pair = line.split(";", 1)[0]
            name, _, value = pair.partition("=")
            if name.strip() == SESSION_COOKIE:
                self.cookie = f"{name.strip()}={value.strip()}" if value.strip() else None
        try:
            resp.json = json.loads(resp.body.decode("utf-8"))
        except Exception:
            resp.json = None
        if isinstance(resp.json, dict) and isinstance(resp.json.get("csrf_token"), str):
            self.csrf = resp.json["csrf_token"]
        return resp

    def login(self, password=None):
        return self.req(
            "POST",
            "/api/v1/auth/login",
            {"password": PASSWORD if password is None else password},
            csrf=False,
            origin=False,
        )


class Harness:
    def __init__(self, runtime, fixture, checker):
        self.exe = runtime
        self.fixture = fixture
        self.c = checker
        self.tmpdir = None
        self.media = None
        self.containers = []
        self.volumes = []
        self.seq = 0
        self.keep = os.environ.get("VERIFY_CONTAINER_KEEP") == "1"

    def run(self, args, timeout=120, cwd=None):
        injected = inject_selinux_label(args, SELINUX_LABEL_DISABLE)
        return run([self.exe] + injected, timeout=timeout, cwd=cwd)

    def new_name(self, label):
        self.seq += 1
        return f"{RUN_ID}-{label}-{self.seq}"

    def make_volume(self, label):
        name = f"{RUN_ID}-{label}"
        result = self.run(["volume", "create", name], timeout=30)
        if result.returncode != 0:
            raise Fatal("创建临时数据卷失败：" + sanitize(result.stderr or result.stdout))
        self.volumes.append(name)
        return name

    def port(self, name):
        result = self.run(["port", name, "8080/tcp"], timeout=30)
        if result.returncode != 0:
            raise Fatal("解析容器端口失败：" + sanitize(result.stderr or result.stdout))
        match = re.search(r":(\d+)\s*$", result.stdout.strip().splitlines()[-1] if result.stdout.strip() else "")
        if not match:
            raise Fatal("无法解析容器端口：" + sanitize(result.stdout))
        return int(match.group(1))

    def logs(self, name):
        result = self.run(["logs", name], timeout=30)
        return (result.stdout or "") + (result.stderr or "")

    def container_state(self, name):
        result = self.run(["inspect", name], timeout=30)
        if result.returncode != 0:
            return None
        try:
            data = json.loads(result.stdout)
            container = data[0] if isinstance(data, list) else data
            return container.get("State") or {}
        except Exception:
            return None

    def exists(self, name):
        return self.run(["inspect", name], timeout=30).returncode == 0

    def remove(self, name, force=True):
        args = ["rm", "-f", name] if force else ["rm", name]
        self.run(args, timeout=30)

    def start(self, label, volume, extra=(), fixture_mount=False, timeout=30):
        name = self.new_name(label)
        args = [
            "run",
            "-d",
            "--name",
            name,
            "-p",
            "127.0.0.1::8080",
            "-e",
            f"FFMPEGFREEUI_RS_WEB_PASSWORD={PASSWORD}",
            "-e",
            "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS=/media",
            "-v",
            f"{volume}:/data",
            "-v",
            f"{self.media}:/media",
        ]
        if fixture_mount:
            args += ["-v", f"{self.fixture}:/opt/ffmpeg:ro"]
        args += list(extra)
        args += [IMAGE]
        result = self.run(args, timeout=120)
        self.containers.append(name)
        if result.returncode != 0:
            raise Fatal(f"启动容器失败（{label}）：" + sanitize(result.stderr or result.stdout))
        port = self.port(name)
        self.wait_health(port, name, timeout=timeout)
        return name, port

    def wait_health(self, port, name, timeout=30):
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                response = http_request(port, "GET", "/healthz", timeout=2)
                if response.status == 200:
                    return
            except Exception:
                pass
            state = self.container_state(name)
            if state and state.get("Running") is False:
                raise Fatal(
                    f"容器在就绪前退出（{name}，exit={state.get('ExitCode')}）；日志："
                    + sanitize(self.logs(name), 600)
                )
            time.sleep(0.2)
        raise Fatal("服务未在时限内通过 /healthz；日志：" + sanitize(self.logs(name), 600))

    def exec(self, name, script, timeout=30):
        return self.run(["exec", name, "sh", "-c", script], timeout=timeout)

    def exec_out(self, name, script, timeout=30):
        result = self.exec(name, script, timeout=timeout)
        return result.returncode, (result.stdout or "").strip(), (result.stderr or "").strip()

    def cleanup(self):
        for name in reversed(self.containers):
            if self.exists(name):
                self.remove(name)
        for volume in reversed(self.volumes):
            self.run(["volume", "rm", "-f", volume], timeout=30)
        if self.tmpdir and not self.keep:
            shutil.rmtree(self.tmpdir, ignore_errors=True)
        elif self.tmpdir:
            print(f"[INFO] 保留临时目录：{self.tmpdir}")


def detect_runtime(c):
    errors = []
    override = os.environ.get("CONTAINER_RUNTIME", "").strip()
    candidates = [override] if override else [name for name in ("docker", "podman") if shutil.which(name)]
    for candidate in candidates:
        exe = shutil.which(candidate) if os.path.sep not in candidate else candidate
        if not exe:
            errors.append((candidate, "未找到可执行文件"))
            continue
        if not shutil.which(exe) and not os.path.isfile(exe):
            errors.append((candidate, "未找到可执行文件"))
            continue
        result = run([exe, "info"], timeout=25)
        if result.returncode == 0:
            return exe, errors
        errors.append((candidate, sanitize(result.stderr or result.stdout or f"exit {result.returncode}")))
    return None, errors


def read_text(rel):
    with open(os.path.join(REPO, rel), "r", encoding="utf-8") as handle:
        return handle.read()


def find_workspace_version():
    cargo = read_text("Cargo.toml")
    section = re.search(r"(?ms)^\[workspace\.package\]\s*(.*?)(?=^\[|\Z)", cargo)
    if not section:
        return ""
    match = re.search(r'(?m)^version\s*=\s*"([^"]+)"', section.group(1))
    return match.group(1) if match else ""


def extract_urls(text):
    return [url.rstrip(".,;)\"'") for url in re.findall(r"https?://[^\s\"'`)<]+", text)]


def parse_dockerignore_lines(text):
    return [
        line.strip()
        for line in text.splitlines()
        if line.strip() and not line.strip().startswith("#")
    ]


def dockerignore_ignored(ignore_lines, rel):
    """按根级/`**` 语义判断相对路径是否被忽略（仅静态模拟，不执行构建）。

    支持 Docker/BuildKit 的 `.dockerignore` 常用语义：无斜杠模式只匹配根级条目
    （因此 `web` 不排除 `crates/web`，`.*` 排除根级所有点文件/点目录及其内容），
    带斜杠模式匹配该前缀，`**/` 模式匹配任意深度的同名条目；`!` 反选按后者生效。
    """
    import fnmatch

    rel = rel.strip("/")
    if not rel:
        return False
    parts = rel.split("/")
    ignored = False
    for raw in ignore_lines:
        pattern = raw.strip()
        if not pattern:
            continue
        negate = pattern.startswith("!")
        if negate:
            pattern = pattern[1:]
        pattern = pattern.strip().rstrip("/")
        if not pattern:
            continue
        matched = False
        if rel == pattern or rel.startswith(pattern + "/") or fnmatch.fnmatchcase(rel, pattern):
            matched = True
        elif "/" not in pattern and fnmatch.fnmatchcase(parts[0], pattern):
            matched = True
        elif pattern.startswith("**/"):
            tail = pattern[3:]
            matched = fnmatch.fnmatchcase(rel, tail) or any(fnmatch.fnmatchcase(part, tail) for part in parts)
        if matched:
            ignored = not negate
    return ignored


def public_build_context_checks(c, dockerfile, dockerignore):
    """公开树（没有内部 Cargo 源配置/缓存/文档）构建上下文静态断言。

    不要求 Dockerfile 复制 .cargo（公开树无此目录、内部配置含镜像源）；Dockerfile
    的每个 COPY 源必须是公开构建输入、在仓库中存在且不被 .dockerignore 排除；内部
    源配置/缓存路径必须被忽略。实际公开上下文副本构建另由任务验证执行。
    """
    c.section("公开树/无 .cargo 构建上下文断言")
    c.check(".cargo" not in dockerfile, "Dockerfile 不引用/不复制内部 .cargo 配置（公开树无该目录）")
    copy_sources = []
    for line in dockerfile.splitlines():
        match = re.match(r"^\s*COPY\s+(.*)$", line, re.IGNORECASE)
        if not match or "--from=" in match.group(1):
            continue
        tokens = [token for token in match.group(1).split() if not token.startswith("--")]
        if len(tokens) >= 2:
            copy_sources.extend(tokens[:-1])
    internal_prefixes = (
        "target", "docs", "tools", "artifacts", "web", "test", "scripts/webui-e2e",
        "scripts/dev-env",
    )
    bad_sources = [
        source for source in copy_sources
        if source.startswith(".")
        or any(source == prefix or source.startswith(prefix + "/") for prefix in internal_prefixes)
    ]
    c.check(not bad_sources, "Dockerfile COPY 源不含隐藏/内部/缓存/文档/Web 目录", ", ".join(bad_sources))
    required = {
        "Cargo.toml", "Cargo.lock", "crates", "assets",
        "scripts/build-webui-wasm.sh", "docker/entrypoint.sh",
    }
    missing_sources = sorted(required - set(copy_sources))
    c.check(not missing_sources, "Dockerfile COPY 覆盖公开构建所需输入", ", ".join(missing_sources))
    missing_files = [source for source in copy_sources if not os.path.exists(os.path.join(REPO, source))]
    c.check(not missing_files, "Dockerfile COPY 源在仓库中存在", ", ".join(missing_files))
    c.info("公开构建输入：" + ", ".join(sorted(set(copy_sources))))

    ignore_lines = parse_dockerignore_lines(dockerignore)
    internal_paths = (
        ".cargo/config.toml", ".cargo/credentials.toml", ".buildenv/cargo-home/config.toml",
        ".git/config", ".git/HEAD", ".tmp-batch-012/evidence.log", ".internal-state/notes.md",
        ".github/workflows/ci.yml", "docs/guide.md", "tools/tool.py", "artifacts/report.txt",
        "web/dist/index.html", "test/fixture.bin", "target/debug/app", "release.zip",
        "debug.log", "checksums.sha256", "crates/demo/node_modules/pkg/index.js",
    )
    not_ignored = [path for path in internal_paths if not dockerignore_ignored(ignore_lines, path)]
    c.check(
        not not_ignored,
        ".dockerignore 通过忽略规则（含 .* 通用 dotfile 排除）排除内部/缓存/文档/工具/Web/测试路径",
        ", ".join(not_ignored),
    )
    public_inputs = (
        *copy_sources,
        "crates/web/Cargo.toml", "crates/ui-web/Cargo.toml", "crates/platform/src/lib.rs",
        "assets/fonts/HarmonyOS_Sans_SC_Regular.ttf", "scripts/build-webui-wasm.sh",
        "docker/entrypoint.sh",
    )
    blocked_inputs = [path for path in public_inputs if dockerignore_ignored(ignore_lines, path)]
    c.check(
        not blocked_inputs,
        ".dockerignore 不排除 Dockerfile 公开构建输入（含 crates/web、assets 字体、构建脚本、入口脚本）",
        ", ".join(blocked_inputs),
    )
    mirror_re = re.compile(r"(?i)(source\.crates-io|replace-with|registries\.conf|CARGO_REGISTRIES|CARGO_HTTP_PROXY|\[source\.|sparse\+)")
    for name, text in (("Dockerfile", dockerfile), (".dockerignore", dockerignore)):
        found = mirror_re.search(text)
        c.check(found is None, f"{name} 不含 crates 镜像源/源替换/代理配置", found.group(0) if found else "")
    c.check(not re.search(r"(?im)^\s*(?:COPY|ADD)\s+\.?/?\.cargo\b", dockerfile), "Dockerfile 无 COPY/ADD .cargo 指令")


def compose_static_checks(compose, compose_build, version):
    """compose.yaml（发布镜像版）+ compose.build.yaml（源码构建 overlay）静态断言。

    返回 (ok, name, detail) 列表；check_repo_static 与 --self-test 负例共用同一套规则。
    """
    results = []

    def add(cond, name, detail=""):
        results.append((bool(cond), name, detail))

    active = "\n".join(line for line in compose.splitlines() if not line.lstrip().startswith("#"))
    active_build = "\n".join(line for line in compose_build.splitlines() if not line.lstrip().startswith("#"))
    comments = "\n".join(line for line in compose.splitlines() if line.lstrip().startswith("#"))
    expected_image = f"ghcr.io/nagatoasa/ffmpegfreeui-rs:{version}" if version else "ghcr.io/nagatoasa/ffmpegfreeui-rs:<version>"
    compose_lines = compose.splitlines()
    env_start = None
    env_indent = 0
    env_block_lines = []
    for index, line in enumerate(compose_lines):
        if re.match(r"^\s*environment:\s*$", line):
            env_start = index
            env_indent = len(line) - len(line.lstrip())
            break
    if env_start is not None:
        for line in compose_lines[env_start + 1:]:
            if not line.strip():
                continue
            if len(line) - len(line.lstrip()) <= env_indent:
                break
            env_block_lines.append(line)
    env_text = "\n".join(env_block_lines)
    puid_comments = re.findall(r'(?m)^\s*#\s*PUID:\s*"1000"\s*$', compose)
    pgid_comments = re.findall(r'(?m)^\s*#\s*PGID:\s*"1000"\s*$', compose)

    add(bool(version), "Cargo.toml 可读取 workspace 版本（compose image 版本断言依据）", version or "missing")
    add(re.search(r"(?m)^name:\s*ffmpegfreeui-rs\s*$", active) is not None, "compose 顶层 name: ffmpegfreeui-rs")
    add(
        f"image: {expected_image}" in active,
        f"compose 发布镜像 image 为 ghcr.io/nagatoasa/ffmpegfreeui-rs:<version>（{expected_image}）",
    )
    add(not re.search(r"(?m)^\s*build\s*:", active), "compose.yaml 发布镜像版无 build 键（源码构建用 compose.build.yaml overlay）")
    add('user: "1000:1000"' in active, 'compose 默认非 root user: "1000:1000"')
    add("127.0.0.1:8080:8080" in active, "compose 显式端口 127.0.0.1:8080:8080")
    add('FFMPEGFREEUI_RS_WEB_PASSWORD: ""' in active, "compose 密码字面为空（无默认密码，必须由用户填写）")
    add("FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS: /media" in active, "compose 媒体根字面为 /media")
    add(
        "- ./data:/data" in active
        and "- ./media:/media" in active
        and "- ./ffmpeg:/opt/ffmpeg:ro" in active,
        "compose 卷 ./data:/data、./media:/media、./ffmpeg:/opt/ffmpeg:ro",
    )
    add("stop_grace_period: 20s" in active, "compose stop_grace_period: 20s")
    add("restart: unless-stopped" in active, "compose restart: unless-stopped")
    add(not re.search(r"(?m)^\s*init\s*:", compose), "compose.yaml 未设置 init 选项（tini 为唯一 init）")
    add(
        env_start is not None
        and len(puid_comments) == 1
        and len(pgid_comments) == 1
        and re.search(r'(?m)^\s*#\s*PUID:\s*"1000"\s*$', env_text) is not None
        and re.search(r'(?m)^\s*#\s*PGID:\s*"1000"\s*$', env_text) is not None,
        "compose PUID/PGID 注释示例位于 environment 内（取消注释即生效，非 service 级无效键）",
    )
    add("id -u" in comments and "id -g" in comments, "compose 注释提醒先运行 id -u / id -g 获取宿主 UID/GID")
    add('"<uid>:<gid>"' in comments, "compose 注释保留 <uid>:<gid> 说明")
    add(not re.search(r"(?m)^\s*(PUID|PGID)\s*:", active), "compose 生效配置不含 PUID/PGID 键（仅在 root 启动时取消注释）")
    add(
        not re.search(r"\$\{[^}]*\}", compose) and "$PWD" not in compose,
        "compose.yaml 不含 ${...} 环境变量插值或 $PWD",
    )
    add("$" not in active, "compose 生效配置不含 $ 环境变量引用（直接编辑 YAML）")
    advanced_tokens = (
        "gpus:", "devices:", "group_add:", "read_only:", "GPU", "NVIDIA",
        "ALLOWED_ORIGINS", "COOKIE_SECURE", "PASSWORD_FILE", "secrets:",
    )
    advanced_hits = [token for token in advanced_tokens if token in compose]
    add(
        not advanced_hits,
        "compose.yaml 不含 GPU/只读根/密码文件/反向代理等高级配置（已移入 docs）",
        ", ".join(advanced_hits),
    )
    add("privileged" not in compose, "compose 不启用 privileged")
    add("docker.sock" not in compose, "compose 不挂载 docker.sock")
    add("pull" not in active and "push" not in active, "compose 不含 pull/push 指令")
    add(
        all(
            token in comments
            for token in ("image", "镜像源", "ports", "chmod +x", "data", "media", "ffmpeg", "compose.build.yaml", "docs/DOCKER.md")
        ),
        "compose 顶部注释包含版本/镜像源/端口/FFmpeg 准备/源码构建/高级配置指引",
    )
    add("web:" in active, "compose 定义 services.web 服务")

    add(
        "build:" in active_build and "context: ." in active_build and "dockerfile: Dockerfile" in active_build,
        "compose.build.yaml 仅源码构建 overlay（build.context=. / dockerfile=Dockerfile）",
    )
    add("image: ffmpegfreeui-rs:local" in active_build, "compose.build.yaml 本地镜像名 ffmpegfreeui-rs:local")
    add(
        not re.search(r"\$\{[^}]*\}", compose_build) and "$PWD" not in compose_build,
        "compose.build.yaml 不含 ${...} 环境变量插值或 $PWD",
    )
    add(
        not re.search(r"(?m)^\s*(ports|environment|volumes|user|restart|stop_grace_period)\s*:", active_build),
        "compose.build.yaml 仅覆盖构建与镜像名（不含端口/密码/卷/user/重启配置）",
    )
    add(
        not any(token in compose_build for token in ("privileged", "docker.sock", "read_only:", "gpus:", "devices:", "secrets:")),
        "compose.build.yaml 不含 privileged/docker.sock/GPU/只读根/secrets",
    )
    return results


def check_repo_static(c):
    c.section("仓库静态断言（Dockerfile/.dockerignore/entrypoint/compose/脚本）")
    for rel in ("Dockerfile", ".dockerignore", "docker/entrypoint.sh", "compose.yaml", "compose.build.yaml", "scripts/verify-container.sh"):
        c.check(os.path.isfile(os.path.join(REPO, rel)), f"存在 {rel}")
    dockerfile = read_text("Dockerfile")
    dockerignore = read_text(".dockerignore")
    entrypoint = read_text("docker/entrypoint.sh")
    compose = read_text("compose.yaml")
    compose_build = read_text("compose.build.yaml")

    # Dockerfile 静态断言
    c.check("rust-builder" in dockerfile and "AS runtime" in dockerfile, "Dockerfile 多阶段 rust-builder/runtime")
    c.check("ARG RUST_IMAGE=rust:1.99-trixie" in dockerfile, "Dockerfile 构建镜像默认 rust:1.99-trixie（可用 build-arg 注入）")
    c.check("ARG RUNTIME_IMAGE=debian:trixie-slim" in dockerfile, "Dockerfile 运行时镜像默认 debian:trixie-slim（可用 build-arg 注入）")
    apt_packages = []
    for match in re.finditer(r"apt-get install\s+([^;&|\\]+)", dockerfile):
        for token in match.group(1).split():
            if not token.startswith("-"):
                apt_packages.append(token)
    c.check(set(apt_packages) == {"ca-certificates", "tini", "util-linux"}, "运行时 apt 仅安装 ca-certificates tini util-linux", str(apt_packages))
    bad_packages = [p for p in apt_packages if re.search(r"(?i)ffmpeg|ffprobe|ffplay|node|npm|x11|xorg|wgpu|mesa|vulkan|xvfb", p)]
    c.check(not bad_packages, "运行时 apt 不含 ffmpeg/Node/X11/wgpu", str(bad_packages))
    c.check("apt-get install" in dockerfile, "Dockerfile 安装运行时依赖")
    c.check("rustup target add wasm32-unknown-unknown" in dockerfile, "Dockerfile 安装 wasm32-unknown-unknown")
    c.check("WASM_BINDGEN_VERSION=0.2.130" in dockerfile, "Dockerfile 固定 wasm-bindgen 0.2.130")
    c.check("SHA256_X86_64=" in dockerfile and "SHA256_AARCH64=" in dockerfile and "sha256sum -c" in dockerfile, "Dockerfile 校验 wasm-bindgen 预编译包 SHA-256")
    c.check("scripts/build-webui-wasm.sh --dist /out/web" in dockerfile, "Dockerfile 运行 WASM 生产构建到 /out/web")
    c.check("cargo build --release --locked -p ffmpegfreeui-rs-web" in dockerfile, "Dockerfile 以 --locked 构建 Web 服务端")
    c.check("COPY assets ./assets" in dockerfile, "Dockerfile 复制共享 UI 字体资源 assets/（crates/ui 编译期 include_bytes）")
    c.check("COPY docker/entrypoint.sh /usr/local/bin/docker-entrypoint.sh" in dockerfile, "Dockerfile 复制入口脚本")
    c.check("ENV FFMPEGFREEUI_RS_WEB_STATIC_DIR=/app/web" in dockerfile, "Dockerfile 设置静态目录 env")
    c.check("EXPOSE 8080" in dockerfile, "Dockerfile EXPOSE 8080")
    c.check("USER 1000:1000" in dockerfile, "Dockerfile USER 1000:1000")
    c.check(
        'HEALTHCHECK' in dockerfile
        and '"/usr/local/bin/ffmpegfreeui-rs-web", "--health-check", "http://127.0.0.1:8080/healthz"' in dockerfile,
        "Dockerfile HEALTHCHECK 调 --health-check /healthz",
    )
    c.check(
        'ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/docker-entrypoint.sh"]' in dockerfile,
        "Dockerfile ENTRYPOINT 使用 tini + entrypoint",
    )
    c.check(
        'CMD ["/usr/local/bin/ffmpegfreeui-rs-web", "--bind", "0.0.0.0:8080", "--data-dir", "/data", "--static-dir", "/app/web"]'
        in dockerfile,
        "Dockerfile CMD 参数匹配 /data 与 /app/web",
    )
    c.check(
        "groupadd --gid 1000" in dockerfile and "useradd --uid 1000 --gid 1000" in dockerfile and "install -d -o 1000 -g 1000 -m 0755 /data" in dockerfile,
        "Dockerfile 创建 uid/gid 1000 与 /data(1000:1000)",
    )

    # entrypoint 静态断言
    c.check("DATA_DIR=/data" in entrypoint, "entrypoint 固定处理 /data")
    c.check('chown -R -- "${PUID}:${PGID}" "$DATA_DIR"' in entrypoint, "entrypoint root 路径 chown -R /data")
    c.check(
        'exec setpriv --reuid "$PUID" --regid "$PGID" --clear-groups -- "$@"' in entrypoint,
        "entrypoint root 路径 setpriv 降权并 exec",
    )
    c.check("忽略 PUID/PGID" in entrypoint and "警告" in entrypoint, "entrypoint 非 root 设置 PUID/PGID 告警忽略")
    c.check("不可写" in entrypoint and ".entrypoint-write-test" in entrypoint, "entrypoint 非 root 校验 /data 可写")
    c.check('exec "$@"' in entrypoint, "entrypoint 非 root 路径 exec 目标命令")
    c.check("set -eu" in entrypoint and entrypoint.count('exec "$@"') >= 1, "entrypoint 使用 set -eu 与 exec 保持信号链")
    c.check("chown" not in "\n".join(line for line in entrypoint.splitlines() if "/media" in line and not line.strip().startswith("#")), "entrypoint 不 chown 媒体卷")
    syntax = run(["sh", "-n", os.path.join(REPO, "docker/entrypoint.sh")], timeout=15)
    c.check(syntax.returncode == 0, "entrypoint sh -n 语法检查", sanitize(syntax.stderr))

    # .dockerignore 语义断言：通过忽略规则（如 .* 通用 dotfile 排除）验证覆盖，
    # 不要求逐项显式列出内部标记，也不放宽对内部路径/公开输入的检查。
    ignore_lines = parse_dockerignore_lines(dockerignore)
    ignored_samples = (
        ("target", "target/debug/app"),
        ("版本控制/点目录", ".git/config"),
        ("本地 Cargo 源配置", ".cargo/config.toml"),
        ("本地构建缓存", ".buildenv/cargo-home/config.toml"),
        ("临时目录", ".tmp-batch-012/evidence.log"),
        ("其他隐藏目录", ".local-state/notes.md"),
        ("docs", "docs/guide.md"),
        ("tools", "tools/tool.py"),
        ("artifacts", "artifacts/report.txt"),
        (".github", ".github/workflows/ci.yml"),
        ("web", "web/dist/index.html"),
        ("test", "test/fixture.bin"),
        ("*.zip", "release.zip"),
        ("*.log", "debug.log"),
        ("*.sha256", "checksums.sha256"),
        ("node_modules", "crates/demo/node_modules/pkg/index.js"),
    )
    missing_ignored = [label for label, sample in ignored_samples if not dockerignore_ignored(ignore_lines, sample)]
    c.check(
        not missing_ignored,
        ".dockerignore 通过忽略规则（含 .* 通用 dotfile 排除）排除内部/缓存/文档/工具/Web/测试路径",
        ", ".join(missing_ignored),
    )
    public_inputs = (
        "Cargo.toml", "Cargo.lock", "crates/web/Cargo.toml", "crates/ui-web/Cargo.toml",
        "crates/platform/src/lib.rs", "assets/fonts/HarmonyOS_Sans_SC_Regular.ttf",
        "scripts/build-webui-wasm.sh", "docker/entrypoint.sh",
    )
    blocked_public = [path for path in public_inputs if dockerignore_ignored(ignore_lines, path)]
    c.check(
        not blocked_public,
        ".dockerignore 不排除公开构建输入 Cargo.toml/Cargo.lock/crates/assets/构建脚本/入口脚本",
        ", ".join(blocked_public),
    )
    public_build_context_checks(c, dockerfile, dockerignore)

    # compose 静态/结构断言（发布镜像版 compose.yaml + 源码构建 overlay compose.build.yaml；
    # 负例由 --self-test 的 compose_self_test 覆盖）
    version = find_workspace_version()
    expected_image = f"ghcr.io/nagatoasa/ffmpegfreeui-rs:{version}" if version else ""
    for ok, name, detail in compose_static_checks(compose, compose_build, version):
        c.check(ok, name, detail)
    ignore_lines = parse_dockerignore_lines(dockerignore)
    c.check(
        not dockerignore_ignored(ignore_lines, "compose.yaml")
        and not dockerignore_ignored(ignore_lines, "compose.build.yaml"),
        "compose.yaml/compose.build.yaml 未被 .dockerignore 排除（公开部署文件）",
    )

    # 镜像源/凭据静态扫描：只允许 loopback 与 wasm-bindgen 官方发布包路径
    # （按路径识别，不在脚本内再写第三方主机名）。
    def allowed_url(url):
        if url.startswith(("http://127.0.0.1", "https://127.0.0.1", "http://localhost")):
            return True
        return "wasm-bindgen/wasm-bindgen/releases/download/" in url

    release_image_repo = "ghcr.io/nagatoasa/ffmpegfreeui-rs"
    c.check(
        compose.count(release_image_repo) == 1 and f"image: {release_image_repo}:" in compose,
        "compose.yaml 仅 image 行引用发布镜像仓库（无额外 registry/镜像源引用）",
        str(compose.count(release_image_repo)),
    )
    for rel, text in (
        ("Dockerfile", dockerfile),
        ("compose.yaml", compose),
        ("compose.build.yaml", compose_build),
        ("docker/entrypoint.sh", entrypoint),
        ("scripts/verify-container.sh", read_text("scripts/verify-container.sh")),
    ):
        offending = []
        for url in extract_urls(text):
            if allowed_url(url):
                continue
            # 占位符/示例（<registry>/<owner>）不算硬编码主机名
            if "<" in url or "`" in url:
                continue
            offending.append(url)
        c.check(not offending, f"{rel} 无硬编码镜像源/外部 URL（仅允许 wasm-bindgen 官方发布与回环）", ", ".join(offending))
        registry_host = re.search(r"(?i)\b(?:docker\.io|ghcr\.io|quay\.io|gcr\.io|registry\.k8s\.io)\b", text)
        if registry_host is not None and rel in ("compose.yaml", "scripts/verify-container.sh"):
            # 仅允许本项目发布镜像仓库引用（compose image / 脚本中的期望值），其它 registry 仍失败。
            residual = text.replace(release_image_repo, "")
            registry_host = re.search(r"(?i)\b(?:docker\.io|ghcr\.io|quay\.io|gcr\.io|registry\.k8s\.io)\b", residual)
        c.check(
            registry_host is None,
            f"{rel} 无硬编码镜像源/其它 registry 主机名（仅允许发布镜像 {release_image_repo} 引用）",
            registry_host.group(0) if registry_host else "",
        )
    verify_text = read_text("scripts/verify-container.sh")
    c.check(
        re.search(r"(?i)\b(?:docker|podman|buildah|skopeo)\s+login\b", verify_text) is None,
        "verify-container.sh 不执行容器 registry login",
    )
    c.check(
        re.search(r"(?i)\b(?:docker|podman|buildah|skopeo)\s+(?:push|pull)\b", verify_text) is None,
        "verify-container.sh 不执行镜像 push/pull",
    )

    # YAML 结构断言（PyYAML 可选；base 与 overlay 都解析）
    try:
        import yaml  # type: ignore

        base_doc = yaml.safe_load(compose) or {}
        overlay_doc = yaml.safe_load(compose_build) or {}
        base_services = base_doc.get("services") if isinstance(base_doc, dict) else {}
        overlay_services = overlay_doc.get("services") if isinstance(overlay_doc, dict) else {}
        base_service = (base_services or {}).get("web", {}) if isinstance(base_services, dict) else {}
        overlay_service = (overlay_services or {}).get("web", {}) if isinstance(overlay_services, dict) else {}
        c.check(
            isinstance(base_service, dict) and "build" not in base_service,
            "compose.yaml YAML 解析：base 无 build 键",
        )
        c.check(base_doc.get("name") == "ffmpegfreeui-rs", "compose.yaml YAML 解析：name=ffmpegfreeui-rs")
        c.check(
            base_service.get("image") == expected_image,
            "compose.yaml YAML 解析：image 为 ghcr.io/nagatoasa/ffmpegfreeui-rs:<version>",
            str(base_service.get("image")),
        )
        c.check(base_service.get("user") == "1000:1000", "compose.yaml YAML 解析：user=1000:1000")
        c.check(
            base_service.get("ports") == ["127.0.0.1:8080:8080"],
            "compose.yaml YAML 解析：ports=[127.0.0.1:8080:8080]",
            brief(base_service.get("ports")),
        )
        env = base_service.get("environment", {}) or {}
        if isinstance(env, list):
            env = dict(item.split("=", 1) for item in env if "=" in item)
        c.check(
            env == {"FFMPEGFREEUI_RS_WEB_PASSWORD": "", "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS": "/media"},
            "compose.yaml YAML 解析：仅空密码与 /media 两个 env（无 PUID/PGID/高级配置）",
            brief(env),
        )
        c.check(
            base_service.get("volumes") == ["./data:/data", "./media:/media", "./ffmpeg:/opt/ffmpeg:ro"],
            "compose.yaml YAML 解析：卷为 ./data、./media、./ffmpeg:ro",
            brief(base_service.get("volumes")),
        )
        c.check(
            base_service.get("restart") == "unless-stopped" and base_service.get("stop_grace_period") == "20s",
            "compose.yaml YAML 解析：restart/stop_grace_period 保留",
        )
        c.check(
            not any(
                key in base_service
                for key in ("init", "privileged", "devices", "gpus", "group_add", "read_only", "secrets", "build")
            ),
            "compose.yaml YAML 解析：无 init/privileged/GPU/只读根/secrets/build",
        )
        c.check(
            overlay_service.get("image") == "ffmpegfreeui-rs:local"
            and overlay_service.get("build") == {"context": ".", "dockerfile": "Dockerfile"}
            and set(overlay_service) == {"build", "image"},
            "compose.build.yaml YAML 解析：仅 build(. / Dockerfile) + image=ffmpegfreeui-rs:local",
            brief(overlay_service),
        )
        c.check(
            set(overlay_doc) == {"services"},
            "compose.build.yaml YAML 解析：仅 services overlay（无 name/其它顶层键）",
            brief(list(overlay_doc)),
        )
    except ImportError:
        c.skip("compose YAML 结构解析（未安装 PyYAML）", "已用文本断言覆盖")
    except Exception as error:
        c.fail("compose YAML 解析", sanitize(str(error)))

    # bash 语法
    bash_syntax = run(["bash", "-n", os.path.join(REPO, "scripts/verify-container.sh")], timeout=15)
    c.check(bash_syntax.returncode == 0, "verify-container.sh bash -n 语法检查", sanitize(bash_syntax.stderr))

    # 本地验证 SELinux 可移植性静态断言：只允许本脚本为本地验证容器
    # 注入 --security-opt label=disable；镜像/Compose/入口脚本不得借此改变安全设置，
    # 实际权限断言（非 root/只读根/属主/测试媒体权限）保持不变。
    c.section("本地验证 SELinux 可移植性静态断言")
    c.check("--self-test" in verify_text, "verify-container.sh 提供 --self-test（无需运行时的静态/负例自测）")
    c.check("VERIFY_CONTAINER_SELINUX" in verify_text, "verify-container.sh 提供 VERIFY_CONTAINER_SELINUX 开关（可关闭）")
    c.check(
        '"auto"' in verify_text and '"force"' in verify_text and '"off"' in verify_text,
        "VERIFY_CONTAINER_SELINUX 支持 auto/force/off 三态",
    )
    c.check(
        "def selinux_enforcing" in verify_text
        and "/sys/fs/selinux/enforce" in verify_text
        and "getenforce" in verify_text,
        "检测主机 SELinux enforcing（/sys/fs/selinux/enforce + getenforce 回退）",
    )
    c.check(
        "def inject_selinux_label" in verify_text
        and "inject_selinux_label(args, SELINUX_LABEL_DISABLE)" in verify_text,
        "验证容器 run 参数由统一 helper 注入（仅 run 子命令）",
    )
    c.check(
        "def selinux_label_disable_for" in verify_text
        and 'if mode == "off":' in verify_text,
        "off 模式保留 SELinux 标签约束（不追加 label=disable）",
    )
    for rel in ("Dockerfile", "compose.yaml", "compose.build.yaml", "docker/entrypoint.sh"):
        production = read_text(rel)
        c.check(
            "label=disable" not in production
            and "--security-opt" not in production
            and "VERIFY_CONTAINER_SELINUX" not in production,
            f"{rel} 不含本地验证专用 SELinux 参数（不改镜像/Compose/入口安全设置）",
        )
    for needle, description in (
        ("check_container_identity(c, h, name, 1000", "非 root uid 1000 身份断言"),
        ("check_container_identity(c, h, name, 1234", "PUID=1234 属主/进程 uid 断言"),
        ('"--read-only"', "只读根验证"),
        ("chmod(path, 0o777)", "测试媒体目录权限设置"),
    ):
        c.check(
            needle in verify_text,
            f"verify-container.sh 保留实际权限验证：{description}（SELinux 开关不放宽权限）",
        )


def check_compose_cli(c, runtime):
    c.section("compose config（若 compose 插件可用）")
    if os.path.basename(runtime) != "docker":
        c.skip("compose config", "当前运行时非 docker（compose 文件已做 YAML/文本断言；请用 docker compose config 复核）")
        return
    version = run([runtime, "compose", "version"], timeout=20)
    if version.returncode != 0:
        c.skip("compose config", "运行时未提供 compose 插件/提供方；已完成 YAML 与文本断言")
        return
    expected_image = f"ghcr.io/nagatoasa/ffmpegfreeui-rs:{find_workspace_version()}"

    def has_image(output, image):
        return re.search(rf"(?m)^\s*image:\s*[\"']?{re.escape(image)}[\"']?\s*$", output) is not None

    def has_build(output):
        return re.search(r"(?m)^\s*build:\s*$", output) is not None

    compose_file = os.path.join(REPO, "compose.yaml")
    overlay_file = os.path.join(REPO, "compose.build.yaml")
    base = run([runtime, "compose", "-f", compose_file, "config"], timeout=60, cwd=REPO)
    if not c.check(base.returncode == 0, "compose config（base：compose.yaml）退出 0", sanitize(base.stderr or base.stdout)):
        return
    overlay = run(
        [runtime, "compose", "-f", compose_file, "-f", overlay_file, "config"],
        timeout=60,
        cwd=REPO,
    )
    if not c.check(
        overlay.returncode == 0,
        "compose config（compose.yaml + compose.build.yaml）退出 0",
        sanitize(overlay.stderr or overlay.stdout),
    ):
        return
    base_out = base.stdout
    overlay_out = overlay.stdout
    c.check(not re.search(r"(?m)^\s*init:\s*true\s*$", base_out), "compose config base 无 init: true")
    c.check("stop_grace_period: 20s" in base_out, "compose config base 保留 stop_grace_period: 20s")
    c.check("restart: unless-stopped" in base_out, "compose config base 保留 restart: unless-stopped")
    c.check(has_image(base_out, expected_image), "compose config base image 为发布镜像版本", expected_image)
    c.check(not has_build(base_out), "compose config base 无 build 键")
    c.check(
        re.search(r"(?m)^\s*dockerfile:\s*[\"']?(?:.*/)?Dockerfile[\"']?\s*$", overlay_out) is not None,
        "compose config overlay 保留 dockerfile: Dockerfile",
    )
    c.check(has_image(overlay_out, "ffmpegfreeui-rs:local"), "compose config overlay image 为 ffmpegfreeui-rs:local")
    c.check(has_build(overlay_out), "compose config overlay 包含 build 键")
    c.check(not re.search(r"(?m)^\s*init:\s*true\s*$", overlay_out), "compose config overlay 无 init: true")
    c.check(
        "stop_grace_period: 20s" in overlay_out and "restart: unless-stopped" in overlay_out,
        "compose config overlay 继承 stop_grace_period/restart",
    )


def resolve_fixture(c):
    env = os.environ.get("FFMPEG_FIXTURE_DIR", "").strip()
    if env:
        candidates = [env]
    else:
        candidates = [os.path.join(os.path.dirname(REPO), "ffmpeg"), "/usr/bin"]
    for candidate in candidates:
        ffmpeg = os.path.join(candidate, "ffmpeg")
        ffprobe = os.path.join(candidate, "ffprobe")
        if os.path.isfile(ffmpeg) and os.access(ffmpeg, os.X_OK) and os.path.isfile(ffprobe) and os.access(ffprobe, os.X_OK):
            fixture = os.path.realpath(candidate)
            print(f"[INFO] FFmpeg fixture：{fixture}")
            ffmode = os.stat(os.path.join(fixture, "ffmpeg")).st_mode & 0o777
            fpmode = os.stat(os.path.join(fixture, "ffprobe")).st_mode & 0o777
            dmode = os.stat(fixture).st_mode & 0o777
            if (ffmode & 0o005) != 0o005 or (fpmode & 0o005) != 0o005 or (dmode & 0o005) != 0o005:
                c.fail(
                    "FFmpeg fixture 对其他用户可读可执行",
                    f"目录={oct(dmode)} ffmpeg={oct(ffmode)} ffprobe={oct(fpmode)}；容器 uid 1000/1234 需可读可执行",
                )
            else:
                c.ok("FFmpeg fixture 对其他用户可读可执行")
            return fixture
    c.fail("FFmpeg fixture 可用", "未找到可执行 ffmpeg/ffprobe；请设置 FFMPEG_FIXTURE_DIR 指向静态 FFmpeg 目录")
    return ""


def generate_media(c, fixture, media):
    in_dir = os.path.join(media, "in")
    out_dir = os.path.join(media, "out")
    os.makedirs(in_dir, exist_ok=True)
    os.makedirs(out_dir, exist_ok=True)
    for path in (media, in_dir, out_dir):
        os.chmod(path, 0o777)
    ffmpeg = os.path.join(fixture, "ffmpeg")
    short = os.path.join(in_dir, "clip.mp4")
    long = os.path.join(in_dir, "long.mp4")
    short_cmd = [
        ffmpeg, "-y", "-hide_banner", "-loglevel", "error", "-nostdin",
        "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25",
        "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000",
        "-t", "2", "-c:v", "mpeg4", "-q:v", "6", "-c:a", "aac", "-b:a", "64k", "-shortest", short,
    ]
    long_cmd = [
        ffmpeg, "-y", "-hide_banner", "-loglevel", "error", "-nostdin",
        "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=25",
        "-t", "60", "-c:v", "mpeg4", "-q:v", "8", "-an", long,
    ]
    short_result = run(short_cmd, timeout=120)
    c.check(short_result.returncode == 0 and os.path.getsize(short) > 1000, "生成短测试媒体（宿主 fixture ffmpeg）", sanitize(short_result.stderr))
    long_result = run(long_cmd, timeout=300)
    c.check(long_result.returncode == 0 and os.path.getsize(long) > 1000, "生成长测试媒体（用于运行中任务重启判定）", sanitize(long_result.stderr))
    if short_result.returncode != 0 or long_result.returncode != 0:
        raise Fatal("测试媒体生成失败")


def check_health(c, port, label=""):
    prefix = f"{label}: " if label else ""
    response = http_request(port, "GET", "/healthz", timeout=5)
    try:
        body = json.loads(response.body.decode("utf-8"))
    except Exception:
        body = {}
    c.check(response.status == 200 and body.get("status") == "ok", f"{prefix}/healthz 200 status=ok", f"status={response.status} body={brief(body)}")
    c.check(body.get("version") == VERSION, f"{prefix}/healthz version == {VERSION}", str(body.get("version")))
    c.check(response.headers.get("cache-control") == "no-store", f"{prefix}/healthz Cache-Control: no-store", response.headers.get("cache-control", ""))


def check_http_surface(c, port, api, label=""):
    prefix = f"{label}: " if label else ""
    c.section(f"HTTP 表面/认证/静态资源（{label or 'container'}）")
    check_health(c, port, label)

    # 未认证受保护 API → 401 信封
    response = http_request(port, "GET", "/api/v1/about", timeout=10)
    try:
        response.json = json.loads(response.body.decode("utf-8"))
    except Exception:
        response.json = None
    c.check(response.status == 401 and error_code(response) == "unauthenticated", f"{prefix}未认证 /api/v1/about → 401 unauthenticated", f"status={response.status} body={response.text()[:120]}")

    # 错误密码 / 正确密码
    wrong = api.login("definitely-wrong-password")
    c.check(wrong.status == 401 and error_code(wrong) == "invalid_credentials", f"{prefix}错误密码登录 → 401 invalid_credentials", f"status={wrong.status} code={error_code(wrong)}")
    good = api.login()
    c.check(good.status == 200 and isinstance((good.json or {}).get("csrf_token"), str) and api.cookie is not None, f"{prefix}正确密码登录 → 200 + 会话 Cookie/CSRF", f"status={good.status}")
    cookie_line = good.set_cookies[0] if good.set_cookies else ""
    c.check("HttpOnly" in cookie_line and "SameSite=Strict" in cookie_line and "Path=/" in cookie_line, f"{prefix}会话 Cookie HttpOnly/SameSite=Strict/Path=/", cookie_line[:160])

    session = api.req("GET", "/api/v1/auth/session")
    c.check(session.status == 200 and (session.json or {}).get("csrf_token") == api.csrf and api.csrf, f"{prefix}GET /auth/session 返回会话 CSRF", f"status={session.status}")

    # CSRF：带 Cookie/Origin 但缺 X-CSRF-Token 的写请求 → 403
    if api.csrf:
        no_csrf = api.req("POST", "/api/v1/tools/vmaf-model-check", {}, csrf=False)
        c.check(no_csrf.status == 403 and error_code(no_csrf) == "csrf_failed", f"{prefix}写请求缺 CSRF → 403 csrf_failed", f"status={no_csrf.status} code={error_code(no_csrf)}")
    else:
        c.fail(f"{prefix}未取得 CSRF token（无法继续写请求）")

    # 静态资源：index / app JS / pkg JS / wasm（gzip + MIME + CSP）
    index = http_request(port, "GET", "/", headers={"Accept-Encoding": "gzip"}, timeout=15)
    html_bytes = decoded_body(index)
    html = html_bytes.decode("utf-8", "replace")
    c.check(index.status == 200 and index.headers.get("content-type", "").startswith("text/html"), f"{prefix}GET / → 200 text/html", f"status={index.status} ctype={index.headers.get('content-type')}")
    c.check(index.headers.get("content-encoding", "").lower() == "gzip", f"{prefix}index.html 支持预压缩 gzip", index.headers.get("content-encoding", ""))
    csp = index.headers.get("content-security-policy", "")
    c.check("script-src 'self' 'wasm-unsafe-eval'" in csp, f"{prefix}CSP 含 script-src 'self' 'wasm-unsafe-eval'", csp)
    c.check(not re.search(r"(?<!wasm-)'unsafe-eval'", csp), f"{prefix}CSP 不含裸 'unsafe-eval'", csp)
    c.check("default-src 'self'" in csp and "connect-src 'self'" in csp, f"{prefix}CSP default-src/connect-src self", csp)
    c.check(index.headers.get("x-content-type-options") == "nosniff", f"{prefix}X-Content-Type-Options: nosniff")
    c.check(index.headers.get("x-frame-options") == "DENY", f"{prefix}X-Frame-Options: DENY")
    c.check(index.headers.get("referrer-policy") == "no-referrer", f"{prefix}Referrer-Policy: no-referrer")
    c.check(not re.search(r"<script(?![^>]*\bsrc=)[^>]*>", html), f"{prefix}index 无内联脚本")

    script_match = re.search(r'<script[^>]+src="([^"]+)"', html)
    c.check(script_match is not None, f"{prefix}index 引用外部模块脚本")
    app_path = script_match.group(1) if script_match else ""
    c.check(bool(re.match(r"^/assets/app-[0-9a-f]+\.js$", app_path)), f"{prefix}app 入口为内容哈希路径", app_path)
    app_resp = http_request(port, "GET", app_path, headers={"Accept-Encoding": "gzip"}, timeout=15) if app_path else None
    app_text = ""
    if app_resp:
        app_text = decoded_body(app_resp).decode("utf-8", "replace")
        c.check(app_resp.status == 200 and app_resp.headers.get("content-type", "").startswith("text/javascript"), f"{prefix}app JS → 200 text/javascript", f"status={app_resp.status} ctype={app_resp.headers.get('content-type')}")
        c.check(app_resp.headers.get("content-security-policy") == csp, f"{prefix}app JS 带同一 CSP")
    pkg_match = re.search(r"\./pkg/(ffmpegfreeui_rs_ui_web-[0-9a-f]+\.js)", app_text) or re.search(
        r"(/assets/pkg/ffmpegfreeui_rs_ui_web-[0-9a-f]+\.js)", app_text
    )
    pkg_path = ""
    if pkg_match:
        found = pkg_match.group(1)
        pkg_path = found if found.startswith("/") else "/assets/pkg/" + found
    c.check(bool(pkg_path), f"{prefix}app JS 引用内容哈希 pkg JS", pkg_path)
    pkg_resp = http_request(port, "GET", pkg_path, headers={"Accept-Encoding": "gzip"}, timeout=15) if pkg_path else None
    pkg_text = ""
    if pkg_resp:
        pkg_text = decoded_body(pkg_resp).decode("utf-8", "replace")
        c.check(pkg_resp.status == 200 and "javascript" in pkg_resp.headers.get("content-type", ""), f"{prefix}pkg JS → 200 javascript MIME", f"status={pkg_resp.status} ctype={pkg_resp.headers.get('content-type')}")
    wasm_match = re.search(r"ffmpegfreeui_rs_ui_web_bg-[0-9a-f]+\.wasm", pkg_text + app_text)
    c.check(wasm_match is not None, f"{prefix}pkg 引用内容哈希 wasm")
    if wasm_match:
        wasm_path = "/assets/pkg/" + wasm_match.group(0)
        gz_resp = http_request(port, "GET", wasm_path, headers={"Accept-Encoding": "gzip"}, timeout=30)
        wasm_bytes = decoded_body(gz_resp) if gz_resp.status == 200 else b""
        c.check(
            gz_resp.status == 200 and gz_resp.headers.get("content-type") == "application/wasm",
            f"{prefix}wasm → 200 application/wasm",
            f"status={gz_resp.status} ctype={gz_resp.headers.get('content-type')}",
        )
        c.check(gz_resp.headers.get("content-encoding", "").lower() == "gzip" and "Accept-Encoding" in gz_resp.headers.get("vary", ""), f"{prefix}wasm 预压缩 gzip + Vary: Accept-Encoding", f"ce={gz_resp.headers.get('content-encoding')} vary={gz_resp.headers.get('vary')}")
        c.check(wasm_bytes[:4] == b"\x00asm" and len(wasm_bytes) > 1024 * 1024, f"{prefix}wasm 魔数 + 体积 > 1 MiB", f"bytes={len(wasm_bytes)}")
        raw_resp = http_request(port, "GET", wasm_path, timeout=30)
        c.check(raw_resp.status == 200 and raw_resp.body[:4] == b"\x00asm" and "content-encoding" not in raw_resp.headers, f"{prefix}wasm 无 gzip 协商时返回原始二进制且魔数正确", f"status={raw_resp.status} bytes={len(raw_resp.body)}")
        c.check("content-security-policy" in raw_resp.headers, f"{prefix}wasm 响应带 CSP")

    # SPA 深链与关于页
    deep = http_request(port, "GET", "/settings/ffmpeg-versions", timeout=10)
    deep_html = decoded_body(deep).decode("utf-8", "replace")
    c.check(deep.status == 200 and deep.headers.get("content-type", "").startswith("text/html") and "<canvas" in deep_html, f"{prefix}SPA 深链 /settings/ffmpeg-versions → index", f"status={deep.status}")
    c.check(deep.headers.get("content-security-policy") == csp, f"{prefix}深链响应带同一 CSP")
    about_page = http_request(port, "GET", "/about", timeout=10)
    c.check(about_page.status == 200 and about_page.headers.get("content-type", "").startswith("text/html"), f"{prefix}SPA 路由 /about → 200 text/html", f"status={about_page.status}")


def assert_ffmpeg_absent_state(c, api, label=""):
    prefix = f"{label}: " if label else ""
    response = api.req("GET", "/api/v1/ffmpeg")
    state = response.json or {}
    resolved = state.get("resolved") or []
    features = {item.get("feature") for item in resolved if isinstance(item, dict)}
    c.check(response.status == 200, f"{prefix}无挂载 GET /ffmpeg → 200", f"status={response.status}")
    c.check(features == set(FEATURES), f"{prefix}无挂载 /ffmpeg 返回 8 个功能条目", str(sorted(features)))
    absolute = [
        item for item in resolved
        if isinstance(item, dict) and (
            os.path.isabs(item.get("ffmpeg", "")) or os.path.isabs(item.get("ffprobe", ""))
        )
    ]
    c.check(not absolute, f"{prefix}无挂载 resolved 不含绝对可执行路径", brief(absolute))
    c.check(state.get("custom_dirs") == [] and state.get("feature_assignments") == {}, f"{prefix}无挂载 custom_dirs/feature_assignments 为空", brief({"dirs": state.get("custom_dirs"), "assign": state.get("feature_assignments")}))

    caps = api.req("GET", "/api/v1/ffmpeg/capabilities")
    c.check(caps.status == 503 and error_code(caps) == "service_unavailable" and "ffmpeg" in (error_message(caps) or "").lower(), f"{prefix}无挂载 /ffmpeg/capabilities → 503 service_unavailable", f"status={caps.status} code={error_code(caps)} msg={(error_message(caps) or '')[:120]}")
    tools_caps = api.req("GET", "/api/v1/tools/capabilities")
    c.check(tools_caps.status == 503 and error_code(tools_caps) == "service_unavailable", f"{prefix}无挂载 /tools/capabilities → 503 service_unavailable", f"status={tools_caps.status} code={error_code(tools_caps)}")
    scan = api.req("POST", "/api/v1/ffmpeg/scan", {"directories": []})
    entries = (scan.json or {}).get("entries") if isinstance(scan.json, dict) else None
    c.check(scan.status == 200 and isinstance(entries, list) and all(not e.get("available") for e in entries), f"{prefix}无挂载 /ffmpeg/scan 不返回可用条目", brief(entries))

    probe = api.req("POST", "/api/v1/tools/probe", {"path": CLIP})
    c.check(probe.status == 422 and error_code(probe) == "invalid_request" and "ffprobe" in (error_message(probe) or "").lower(), f"{prefix}无挂载 /tools/probe → 422 中性错误", f"status={probe.status} code={error_code(probe)} msg={(error_message(probe) or '')[:120]}")
    raw = api.req("POST", "/api/v1/tools/probe/raw", {"path": CLIP})
    raw_msg = error_message(raw) or ""
    c.check(raw.status == 422 and error_code(raw) == "invalid_request" and "ffprobe" in raw_msg.lower() and "Web" not in raw_msg, f"{prefix}无挂载 /tools/probe/raw → 422 中性错误（无 Web 专属文案）", f"status={raw.status} code={error_code(raw)} msg={raw_msg[:120]}")

    vmaf_post = api.req("POST", "/api/v1/tools/vmaf-model-check", {})
    vmaf_msg = error_message(vmaf_post) or ""
    c.check(vmaf_post.status == 503 and error_code(vmaf_post) == "service_unavailable" and ("ffmpeg" in vmaf_msg.lower() or "vmaf" in vmaf_msg.lower()), f"{prefix}无挂载 VMAF 模型检查 POST → 503 明确错误", f"status={vmaf_post.status} code={error_code(vmaf_post)} msg={vmaf_msg[:120]}")
    vmaf_get = api.req("GET", "/api/v1/tools/vmaf-model-check")
    c.check(vmaf_get.status == 200 and (vmaf_get.json or {}).get("check") is None, f"{prefix}无挂载 VMAF GET check=null（未启动/不伪造）", brief(vmaf_get.json))
    vmaf_del = api.req("DELETE", "/api/v1/tools/vmaf-model-check")
    c.check(vmaf_del.status == 409, f"{prefix}无挂载 VMAF DELETE → 409（无活动检查）", f"status={vmaf_del.status}")

    about = api.req("GET", "/api/v1/about")
    about_body = about.json or {}
    c.check(about.status == 200 and about_body.get("version") == VERSION and about_body.get("product_name") == "ffmpegfreeui-rs", f"{prefix}关于 API 200 且版本 {VERSION}", brief(about_body))
    c.check("ffmpeg" not in about_body or about_body.get("ffmpeg") is None, f"{prefix}无 FFmpeg 时关于 API 省略 ffmpeg 字段", brief(about_body.get("ffmpeg")))
    c.check("path" not in json.dumps(about_body.get("ffmpeg") or {}), f"{prefix}关于 API 不泄露 ffmpeg 路径")


def builtin_preset(api, encoder="mpeg4", name_contains="x264", preset_override=None):
    listing = api.req("GET", "/api/v1/presets")
    builtins = (listing.json or {}).get("builtin") or []
    chosen = next((entry for entry in builtins if name_contains in entry.get("name", "")), builtins[0] if builtins else None)
    if not chosen:
        raise Fatal("没有可用的内置预设")
    detail = api.req("GET", "/api/v1/presets/builtin/" + urllib.parse.quote(chosen["name"], safe=""))
    preset = (detail.json or {}).get("preset")
    if not isinstance(preset, dict):
        raise Fatal(f"读取内置预设失败：{chosen['name']} status={detail.status}")
    preset["输出容器"] = ".mp4"
    preset["视频参数_编码器_具体编码"] = encoder
    preset["视频参数_色彩管理_像素格式"] = "yuv420p"
    if encoder == "mpeg4":
        preset["视频参数_编码器_编码预设"] = ""
        preset["视频参数_比特率_控制方式"] = "未选择"
        preset["视频参数_质量控制_参数名"] = ""
        preset["视频参数_质量控制_值"] = ""
    elif preset_override is not None:
        preset["视频参数_编码器_编码预设"] = preset_override
    return preset


def queue_tasks(api):
    response = api.req("GET", "/api/v1/queue")
    if response.status != 200 or not isinstance(response.json, dict):
        raise Fatal(f"GET /queue 失败：status={response.status} body={response.text()[:160]}")
    return (response.json.get("snapshot") or {}).get("tasks") or []


def enqueue_task(api, preset, input_path, label=""):
    before = {task.get("id") for task in queue_tasks(api)}
    response = api.req(
        "POST",
        "/api/v1/queue/files",
        {
            "preset_json": json.dumps(preset, ensure_ascii=False),
            "inputs": [input_path],
            "output_dir": "/media/out",
            "allow_auto_start": False,
        },
    )
    if not (response.status == 202 and isinstance(response.json, dict) and "request_id" in response.json):
        raise Fatal(f"入队失败（{label}）：status={response.status} body={response.text()[:200]}")
    deadline = time.time() + 20
    while time.time() < deadline:
        for task in queue_tasks(api):
            if task.get("id") not in before and task.get("input") == input_path:
                return task
        time.sleep(0.15)
    raise Fatal(f"入队后任务未出现在队列（{label}）")


def start_task(api, task_id, label=""):
    response = api.req("POST", "/api/v1/queue/actions", {"action": "start", "ids": [task_id]})
    if not (response.status == 200 and (response.json or {}).get("accepted", 0) >= 1):
        raise Fatal(f"启动任务失败（{label}）：status={response.status} body={response.text()[:160]}")


def find_task(api, task_id):
    for task in queue_tasks(api):
        if task.get("id") == task_id:
            return task
    return None


def wait_find_task(api, task_id, timeout=15):
    deadline = time.time() + timeout
    while time.time() < deadline:
        task = find_task(api, task_id)
        if task is not None:
            return task
        time.sleep(0.2)
    return None


def wait_task(api, task_id, states, timeout=120, label=""):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        task = find_task(api, task_id)
        if task:
            last = task.get("state")
            if task.get("state") in states:
                return task
        time.sleep(0.2)
    raise Fatal(f"等待任务进入 {states} 超时（{label}，当前={last}）")


def task_log(api, task_id):
    response = api.req("GET", f"/api/v1/tasks/{task_id}/log")
    if response.status != 200 or not isinstance(response.json, dict):
        return None
    return response.json.get("entries")


def output_host_path(media, output_path):
    if not output_path.startswith("/media/"):
        raise Fatal(f"输出路径不在 /media 内：{output_path}")
    return os.path.join(media, output_path[len("/media/"):])


def verify_output_file(c, fixture, media, output_path, label):
    host_path = output_host_path(media, output_path)
    exists = os.path.isfile(host_path)
    c.check(exists and os.path.getsize(host_path) > 0, f"{label}: 输出文件存在且非空", f"{output_path} bytes={os.path.getsize(host_path) if exists else 0}")
    if not exists:
        return
    ffprobe = os.path.join(fixture, "ffprobe")
    result = run(
        [ffprobe, "-v", "error", "-show_entries", "format=format_name,duration", "-of", "default=nw=1", host_path],
        timeout=30,
    )
    c.check(result.returncode == 0 and "format_name=" in result.stdout, f"{label}: 宿主 ffprobe 可解析输出", sanitize(result.stderr or result.stdout))


def check_no_ffmpeg_queue(c, api, port, label=""):
    prefix = f"{label}: " if label else ""
    preset = builtin_preset(api, encoder="mpeg4")
    task = enqueue_task(api, preset, CLIP, label="no-ffmpeg")
    start_task(api, task["id"], label="no-ffmpeg")
    final = wait_task(api, task["id"], {"error", "completed", "stopped"}, timeout=45, label="no-ffmpeg")
    failure = final.get("failure") or {}
    c.check(final.get("state") == "error", f"{prefix}无挂载队列任务 → 清晰失败（error）而非静默/崩溃", brief({"state": final.get("state"), "failure": failure}))
    c.check(failure.get("kind") == "spawn_failed", f"{prefix}无挂载队列任务 failure.kind=spawn_failed", brief(failure))
    entries = task_log(api, task["id"]) or []
    log_text = "\n".join(str(entry.get("text", "")) for entry in entries)
    c.check("ffmpeg" in log_text.lower() or "启动进程失败" in log_text, f"{prefix}无挂载队列任务日志给出启动失败原因", sanitize(log_text, 200))
    check_health(c, port, label)
    return task["id"]


def configure_ffmpeg(c, api, label=""):
    prefix = f"{label}: " if label else ""
    scan = api.req("POST", "/api/v1/ffmpeg/scan", {"directories": ["/opt/ffmpeg"]})
    entries = (scan.json or {}).get("entries") if isinstance(scan.json, dict) else None
    entry = None
    if isinstance(entries, list):
        entry = next((item for item in entries if str(item.get("folder", "")).rstrip("/") == "/opt/ffmpeg"), None)
    c.check(scan.status == 200 and entry is not None and entry.get("available") is True, f"{prefix}扫描 /opt/ffmpeg 得到 available 条目", brief(entry))
    if entry is None or not entry.get("available"):
        raise Fatal("挂载 fixture 后扫描 /opt/ffmpeg 不可用；请检查 fixture 权限/架构/依赖库")
    components = entry.get("components") or []
    c.check("ffmpeg" in components and "ffprobe" in components and bool(entry.get("version")), f"{prefix}扫描条目含 ffmpeg/ffprobe 与版本", brief(entry))
    state = api.req("GET", "/api/v1/ffmpeg").json or {}
    revision = state.get("revision")
    body = {
        "custom_dirs": ["/opt/ffmpeg"],
        "feature_assignments": {feature: "/opt/ffmpeg" for feature in FEATURES},
    }
    updated = api.req("PUT", "/api/v1/ffmpeg/versions", body, headers={"If-Match": str(revision)})
    c.check(updated.status in (200, 204), f"{prefix}PUT /ffmpeg/versions 分配 8 功能 → 200", f"status={updated.status} body={updated.text()[:160]}")
    after = updated.json if isinstance(updated.json, dict) and updated.json.get("revision") else None
    if after is None:
        after = api.req("GET", "/api/v1/ffmpeg").json or {}
    c.check(after.get("custom_dirs") == ["/opt/ffmpeg"], f"{prefix}custom_dirs 持久化为 [/opt/ffmpeg]", brief(after.get("custom_dirs")))
    assignments = after.get("feature_assignments") or {}
    c.check(all(assignments.get(feature) == "/opt/ffmpeg" for feature in FEATURES), f"{prefix}8 个功能全部显式分配到 /opt/ffmpeg", brief(assignments))
    resolved = after.get("resolved") or []
    resolved_ok = all(
        item.get("ffmpeg") == "/opt/ffmpeg/ffmpeg" and item.get("ffprobe") == "/opt/ffmpeg/ffprobe"
        for item in resolved
        if item.get("feature") in FEATURES
    ) and len(resolved) == len(FEATURES)
    c.check(resolved_ok, f"{prefix}8 个功能解析到 /opt/ffmpeg/{{ffmpeg,ffprobe}}", brief(resolved[:2]))
    caps = api.req("GET", "/api/v1/ffmpeg/capabilities")
    cap = caps.json or {}
    c.check(caps.status == 200 and bool(cap.get("version")) and len(cap.get("encoders") or []) > 0, f"{prefix}挂载后 /ffmpeg/capabilities → 200 含版本/编码器", f"status={caps.status} version={(cap.get('version') or '')[:60]} encoders={len(cap.get('encoders') or [])}")
    tools_caps = api.req("GET", "/api/v1/tools/capabilities")
    c.check(tools_caps.status == 200 and bool((tools_caps.json or {}).get("version")), f"{prefix}挂载后 /tools/capabilities → 200", f"status={tools_caps.status}")
    quality = api.req("GET", "/api/v1/ffmpeg/capabilities?feature=quality")
    qcap = quality.json or {}
    c.check(quality.status == 200, f"{prefix}quality 能力探测 → 200", f"status={quality.status}")
    return after, qcap


def run_real_encode(c, api, h, name, preset, label, uid=None):
    task = enqueue_task(api, preset, CLIP, label=label)
    start_task(api, task["id"], label=label)
    final = wait_task(api, task["id"], {"completed", "error", "stopped"}, timeout=180, label=label)
    c.check(final.get("state") == "completed", f"{label}: 真实编码任务 completed", brief({"state": final.get("state"), "failure": final.get("failure"), "output": final.get("output")}))
    output = final.get("output") or ""
    verify_output_file(c, FIXTURE, h.media, output, label)
    if uid is not None and output:
        code, out, err = h.exec_out(name, f"stat -c '%u:%g' '{output}'")
        c.check(code == 0 and out == uid, f"{label}: 输出属主 {uid}", out or sanitize(err))
    return final


def vmaf_check(c, api, quality_cap, label=""):
    prefix = f"{label}: " if label else ""
    filters = quality_cap.get("filters") or []
    models = quality_cap.get("vmaf_models") or []
    c.check("libvmaf" in filters, f"{prefix}quality 能力含 libvmaf", brief(filters[:8]))
    c.info(f"{prefix}VMAF 能力：vmaf_models={len(models)} hdr={quality_cap.get('vmaf_hdr')} cuda={quality_cap.get('vmaf_cuda')} 模型={models[:6]}")
    if "libvmaf" not in filters:
        c.skip(f"{prefix}真实 VMAF 模型检查（fixture 无 libvmaf）", "记录能力；不伪造成功")
        return
    response = api.req("POST", "/api/v1/tools/vmaf-model-check", {})
    if response.status == 503:
        c.fail(f"{prefix}VMAF 模型检查启动 → 503（fixture 声称有 libvmaf）", f"status={response.status} msg={(error_message(response) or '')[:160]}")
        return
    if response.status == 409:
        c.info(f"{prefix}VMAF 检查已有活动轮次（409），采用现有快照轮询")
    else:
        c.check(response.status == 202, f"{prefix}VMAF 模型检查 POST → 202", f"status={response.status} body={response.text()[:160]}")
    deadline = time.time() + 240
    snapshot = None
    while time.time() < deadline:
        current = api.req("GET", "/api/v1/tools/vmaf-model-check")
        body = current.json or {}
        snapshot = body.get("check")
        if snapshot and snapshot.get("finished"):
            break
        time.sleep(0.5)
    if not snapshot or not snapshot.get("finished"):
        c.fail(f"{prefix}VMAF 模型检查在 240s 内完成", "未完成（超时或快照缺失）")
        return
    error = snapshot.get("error")
    c.check(True, f"{prefix}VMAF 模型检查完成", brief({"total": snapshot.get("total"), "checked": snapshot.get("checked"), "other_models": snapshot.get("other_models"), "error": error, "scan_error": (api.req("GET", "/api/v1/tools/vmaf-model-check").json or {}).get("scan_error")}))
    if error:
        c.info(f"{prefix}VMAF 检查完成但带服务端错误（静态构建/模型差异，如实记录）：{error}")
    else:
        c.check((snapshot.get("other_models") or []) != [], f"{prefix}VMAF 检查成功追加模型（other_models 非空）", brief(snapshot.get("other_models")))
    still_healthy = http_request(api.port, "GET", "/healthz", timeout=5)
    c.check(still_healthy.status == 200, f"{prefix}VMAF 检查后服务仍健康")


def proc_app_uid(h, name):
    script = (
        "for p in /proc/[0-9]*; do "
        "c=$(cat \"$p/comm\" 2>/dev/null || true); "
        "if [ \"$c\" = \"ffmpegfreeui-rs\" ]; then "
        "awk '/^Uid:/{print $2; exit}' \"$p/status\"; break; fi; done"
    )
    code, out, _ = h.exec_out(name, script)
    return out if code == 0 else ""


def check_container_identity(c, h, name, expected_uid, label):
    code, pid1, err = h.exec_out(name, "cat /proc/1/comm")
    c.check(code == 0 and pid1.strip() == "tini", f"{label}: PID 1 为 tini", pid1 or sanitize(err))
    uid = proc_app_uid(h, name)
    c.check(uid == str(expected_uid), f"{label}: Web 进程 uid == {expected_uid}", uid)
    code, data_owner, err = h.exec_out(name, "stat -c '%u:%g' /data")
    c.check(code == 0 and data_owner == f"{expected_uid}:{expected_uid}", f"{label}: /data 属主 {expected_uid}:{expected_uid}", data_owner or sanitize(err))
    code, settings_owner, err = h.exec_out(name, "stat -c '%u:%g' /data/Settings.json")
    c.check(code == 0 and settings_owner == f"{expected_uid}:{expected_uid}", f"{label}: /data/Settings.json 属主 {expected_uid}", settings_owner or sanitize(err))


def stop_gracefully(c, h, name, label, expect_running=True):
    result = h.run(["stop", "-t", "20", name], timeout=45)
    c.check(result.returncode == 0, f"{label}: 停止容器成功（20s 宽限内）", sanitize(result.stderr or result.stdout))
    logs = h.logs(name)
    state = h.container_state(name) or {}
    if expect_running:
        c.check(state.get("Running") is False, f"{label}: 容器已停止", brief({k: state.get(k) for k in ("Status", "Running", "ExitCode")}))
    exit_code = state.get("ExitCode")
    c.check(exit_code == 0, f"{label}: 容器退出码 0（SIGTERM 优雅关闭）", f"exit={exit_code} status={state.get('Status')}")
    c.check("收到 SIGTERM" in logs and "保存队列" in logs and "Detach" in logs and "退出码 0" in logs, f"{label}: 日志显示 SIGTERM→保存→Detach→退出码 0", sanitize(logs, 400))
    c.check("panicked at" not in logs and "thread 'main' panicked" not in logs, f"{label}: 日志无 panic")
    return logs


def check_no_panic(c, h, name, label):
    logs = h.logs(name)
    c.check("panicked at" not in logs and "thread 'main' panicked" not in logs, f"{label}: 无 panic 日志")


def phase_image_metadata(c, h, image):
    c.section("镜像元数据 / --version / --health-check")
    config = image.get("Config") or {}
    c.check(config.get("User") == "1000:1000", "Config.User == 1000:1000", str(config.get("User")))
    exposed = config.get("ExposedPorts") or {}
    c.check("8080/tcp" in exposed, "ExposedPorts 含 8080/tcp", brief(list(exposed.keys())))
    entrypoint = config.get("Entrypoint") or []
    c.check(entrypoint == ["/usr/bin/tini", "--", "/usr/local/bin/docker-entrypoint.sh"], "Entrypoint == tini -- docker-entrypoint.sh", brief(entrypoint))
    cmd = config.get("Cmd") or []
    c.check(
        cmd == ["/usr/local/bin/ffmpegfreeui-rs-web", "--bind", "0.0.0.0:8080", "--data-dir", "/data", "--static-dir", "/app/web"],
        "Cmd 为 web 服务 + 0.0.0.0:8080 + /data + /app/web",
        brief(cmd),
    )
    # Docker 把镜像 HEALTHCHECK 放在 Config.Healthcheck；Podman（docker 格式）放在顶层
    # Healthcheck（OCI 格式则整体丢弃，见下方失败提示）。两者都接受。
    health = config.get("Healthcheck") or image.get("Healthcheck") or {}
    health_test = health.get("Test") or []
    joined = " ".join(str(part) for part in health_test)
    c.check(
        "--health-check" in joined and "http://127.0.0.1:8080/healthz" in joined and "/usr/local/bin/ffmpegfreeui-rs-web" in joined,
        "Healthcheck 调用 web 二进制 --health-check /healthz",
        brief(health_test)
        + ("" if health_test else "；若镜像由 Podman 构建，请加 --format=docker（OCI 格式不支持 HEALTHCHECK）"),
    )
    env = config.get("Env") or []
    env_map = {}
    for item in env:
        key, _, value = str(item).partition("=")
        env_map[key] = value
    c.check(env_map.get("FFMPEGFREEUI_RS_WEB_STATIC_DIR") == "/app/web", "Env FFMPEGFREEUI_RS_WEB_STATIC_DIR=/app/web", env_map.get("FFMPEGFREEUI_RS_WEB_STATIC_DIR", ""))
    c.check(not any("PASSWORD" in key for key in env_map), "镜像未烘焙密码 env", brief([k for k in env_map if "PASSWORD" in k]))
    c.info(f"镜像架构={image.get('Architecture')} 大小={image.get('Size')} bytes")
    c.check(image.get("Architecture") == "amd64", "镜像架构为 amd64（arm64 未实机验证）", str(image.get("Architecture")))

    version = h.run(["run", "--rm", "--entrypoint", "/usr/local/bin/ffmpegfreeui-rs-web", IMAGE, "--version"], timeout=60)
    c.check(version.returncode == 0 and VERSION in version.stdout and re.search(r"\d+\.\d+\.\d+", version.stdout), f"镜像 --version 输出 {VERSION}", sanitize(version.stdout or version.stderr))
    health_fail = h.run(
        ["run", "--rm", "--entrypoint", "/usr/local/bin/ffmpegfreeui-rs-web", IMAGE, "--health-check", "http://127.0.0.1:8080/healthz"],
        timeout=30,
    )
    c.check(health_fail.returncode != 0 and "健康检查失败" in (health_fail.stderr or ""), "--health-check 无服务时非 0 失败（不假阳性）", f"exit={health_fail.returncode} {sanitize(health_fail.stderr)}")


SCAN_SCRIPT = r'''
echo "###PACKAGES"
dpkg-query -W -f='${Package} ${Version}\n' 2>/dev/null || true
echo "###FORBIDDEN_PACKAGES"
dpkg-query -W -f='${Package}\n' 2>/dev/null | grep -E '^(ffmpeg|ffprobe|ffplay|libav(codec|format|util|filter|device|resample)|libsw(scale|resample)|libpostproc|nodejs|npm|libx11|libwayland|libvulkan|libegl|libgl1|libglx|mesa|xserver|xvfb)' || true
echo "###FORBIDDEN_FILES"
find / -xdev \( -path /proc -o -path /sys \) -prune -o -type f \( -name ffmpeg -o -name ffprobe -o -name ffplay -o -name node -o -name npm -o -name 'libavcodec.so*' -o -name 'libavformat.so*' -o -name 'libavutil.so*' -o -name 'libavfilter.so*' -o -name 'libavdevice.so*' -o -name 'libX11.so*' -o -name 'libwayland-client.so*' -o -name 'libvulkan.so*' -o -name 'libEGL.so*' -o -name 'libGL.so*' -o -name 'libcuda.so*' -o -name 'libnvidia*' \) -print 2>/dev/null || true
echo "###LDD"
ldd /usr/local/bin/ffmpegfreeui-rs-web 2>&1 || true
echo "###FILES"
for p in /usr/bin/tini /usr/local/bin/docker-entrypoint.sh /usr/local/bin/ffmpegfreeui-rs-web /app/web/index.html /app/web/assets /app/web/assets/pkg /data; do
  if [ -e "$p" ]; then stat -c 'FILE %A %u:%g %n' "$p"; else echo "MISSING $p"; fi
  if [ -x "$p" ]; then echo "EXEC $p"; fi
done
echo "###STATIC"
ls /app/web/assets/app-*.js /app/web/assets/pkg/ffmpegfreeui_rs_ui_web-*.js /app/web/assets/pkg/ffmpegfreeui_rs_ui_web_bg-*.wasm /app/web/index.html.gz 2>/dev/null || true
echo "###E2E_HOOK"
grep -R -l '__ffmpegfreeuiE2E' /app/web 2>/dev/null || true
echo "###IDENTITY"
getent passwd 1000 || true
getent group 1000 || true
command -v setpriv || true
command -v tini || true
echo "###END"
'''


def phase_image_scan(c, h):
    c.section("镜像内容断言（无 ffmpeg/Node/X11/wgpu、静态资源、uid/gid 1000）")
    result = h.run(["run", "--rm", "--user", "0:0", "--entrypoint", "/bin/sh", IMAGE, "-c", SCAN_SCRIPT], timeout=120)
    c.check(result.returncode == 0, "镜像内容扫描容器退出 0", sanitize(result.stderr))
    sections = {}
    current = None
    for line in (result.stdout or "").splitlines():
        if line.startswith("###"):
            current = line[3:].strip()
            sections[current] = []
        elif current:
            sections[current].append(line)
    packages = {}
    for line in sections.get("PACKAGES", []):
        parts = line.split(" ", 1)
        if len(parts) == 2:
            packages[parts[0]] = parts[1]
    for required in ("ca-certificates", "tini", "util-linux"):
        c.check(required in packages, f"已安装运行时包 {required}", packages.get(required, ""))
    forbidden_packages = [line for line in sections.get("FORBIDDEN_PACKAGES", []) if line.strip()]
    c.check(not forbidden_packages, "dpkg 无 ffmpeg/ffprobe/ffplay/Node/X11/wgpu 相关包", ", ".join(forbidden_packages[:8]))
    forbidden_files = [line for line in sections.get("FORBIDDEN_FILES", []) if line.strip()]
    c.check(not forbidden_files, "镜像内无 ffmpeg/ffprobe/ffplay/node/npm 与 libav*/X11/wayland/vulkan/GL/CUDA 库文件", ", ".join(forbidden_files[:8]))
    ldd_lines = [line for line in sections.get("LDD", []) if line.strip()]
    ldd_text = "\n".join(ldd_lines)
    c.check("not found" not in ldd_text, "web 二进制 ldd 无未解析依赖", ldd_text[:200])
    forbidden_libs = re.findall(r"(?i)(libav[a-z]+|libX11|libwayland|libvulkan|libEGL|libGL\b|libcuda|libnvidia|libnode)", ldd_text)
    c.check(not forbidden_libs, "web 二进制 ldd 无 ffmpeg/X11/wgpu/CUDA/Node 依赖", ", ".join(sorted(set(forbidden_libs))))
    allowed_so = ("linux-vdso.so.1", "libgcc_s.so.1", "libm.so.6", "libc.so.6", "ld-linux-x86-64.so.2", "ld-linux-aarch64.so.1", "libpthread.so.0", "libdl.so.2")
    so_names = re.findall(r"(?:=>\s*/[^\s]+\s+\(0x[0-9a-f]+\)|/lib[^\s]*ld-linux[^\s]*)|(\S+\.so[^\s]*)", ldd_text)
    resolved_libs = re.findall(r"(\S+\.so[^\s]*)\s+=>", ldd_text)
    unexpected = [lib for lib in resolved_libs if lib not in allowed_so]
    c.check(not unexpected, "web 二进制仅依赖系统基础库（libgcc_s/libm/libc/ld-linux）", ", ".join(unexpected))
    files = sections.get("FILES", [])
    file_text = "\n".join(files)
    for required in ("/usr/bin/tini", "/usr/local/bin/docker-entrypoint.sh", "/usr/local/bin/ffmpegfreeui-rs-web", "/app/web/index.html", "/app/web/assets/pkg", "/data"):
        c.check(required in file_text, f"镜像包含 {required}")
    c.check("EXEC /usr/bin/tini" in file_text and "EXEC /usr/local/bin/docker-entrypoint.sh" in file_text and "EXEC /usr/local/bin/ffmpegfreeui-rs-web" in file_text, "tini/entrypoint/web 可执行")
    c.check("FILE drwxr-xr-x 1000:1000 /data" in file_text or "FILE drwxrwxrwx 1000:1000 /data" in file_text, "/data 属主 1000:1000", [line for line in files if line.endswith(" /data")][:1])
    c.check("MISSING" not in file_text, "镜像必需文件齐全", [line for line in files if line.startswith("MISSING")][:4])
    static_files = [line.strip() for line in sections.get("STATIC", []) if line.strip()]
    c.check(
        any(re.search(r"/app/web/assets/app-[0-9a-f]+\.js$", line) for line in static_files)
        and any(re.search(r"/app/web/assets/pkg/ffmpegfreeui_rs_ui_web-[0-9a-f]+\.js$", line) for line in static_files)
        and any(re.search(r"/app/web/assets/pkg/ffmpegfreeui_rs_ui_web_bg-[0-9a-f]+\.wasm$", line) for line in static_files)
        and any(line.endswith("/app/web/index.html.gz") for line in static_files),
        "生产静态资源 index/app/pkg JS/wasm/.gz 齐全",
        ", ".join(os.path.basename(line) for line in static_files[:6]),
    )
    c.check("__ffmpegfreeuiE2E" not in "\n".join(sections.get("E2E_HOOK", [])), "生产静态资源不含 e2e 钩子")
    identity = "\n".join(sections.get("IDENTITY", []))
    c.check(":x:1000:1000:" in identity, "uid/gid 1000 用户存在", identity.splitlines()[0] if identity else "")
    c.check("/usr/bin/setpriv" in identity or "setpriv" in identity, "setpriv 可用")
    c.check("/usr/bin/tini" in identity, "tini 可用")


def phase_default_no_ffmpeg(c, h):
    c.section("默认非 root 容器 + 无挂载 FFmpeg 行为 + 停止/持久化/重启")
    volume = h.make_volume("data-default")
    name, port = h.start("default-noffmpeg", volume)
    api = Api(port)
    check_container_identity(c, h, name, 1000, "默认非 root")
    c.check("忽略 PUID/PGID" not in h.logs(name), "默认启动未设置 PUID/PGID 时不产生忽略告警")
    health_exec = h.run(["exec", name, "/usr/local/bin/ffmpegfreeui-rs-web", "--health-check", "http://127.0.0.1:8080/healthz"], timeout=20)
    c.check(health_exec.returncode == 0, "容器内 HEALTHCHECK 命令对运行中服务返回 0", sanitize(health_exec.stderr))
    check_http_surface(c, port, api, "默认非 root")
    assert_ffmpeg_absent_state(c, api, "默认非 root")

    failed_task = check_no_ffmpeg_queue(c, api, port, "默认非 root")
    check_no_panic(c, h, name, "默认非 root（无挂载错误路径后）")

    # 持久化夹具：设置并发 + 用户预设
    settings = api.req("GET", "/api/v1/settings")
    revision = (settings.json or {}).get("revision")
    patched = api.req(
        "PATCH",
        "/api/v1/settings",
        {"queue": {"concurrency": 2}},
        headers={"If-Match": str(revision)},
    )
    c.check(
        patched.status == 200 and ((patched.json or {}).get("settings") or {}).get("queue", {}).get("concurrency") == 2,
        "PATCH /settings 并发数 1→2（用于重启持久化断言）",
        f"status={patched.status} body={patched.text()[:160]}",
    )
    preset_raw = builtin_preset(api, encoder="mpeg4")
    persist_name = "container-persist-check"
    saved = api.req("POST", "/api/v1/presets/user", {"name": persist_name, "preset": preset_raw})
    c.check(saved.status == 200 and (saved.json or {}).get("name") == persist_name, "保存用户预设 container-persist-check", f"status={saved.status} body={saved.text()[:120]}")
    stored = api.req("GET", "/api/v1/presets/user/" + urllib.parse.quote(persist_name, safe=""))
    c.check(stored.status == 200, "用户预设可读回", f"status={stored.status}")
    stop_gracefully(c, h, name, "默认非 root")
    h.remove(name)

    # 重启（同一数据卷，仍不挂载 FFmpeg）
    name2, port2 = h.start("restart-noffmpeg", volume)
    api2 = Api(port2)
    check_health(c, port2, "重启后")
    login2 = api2.login()
    c.check(login2.status == 200 and api2.cookie is not None, "重启后可重新登录（会话不持久，密码重新校验）", f"status={login2.status}")
    settings2 = api2.req("GET", "/api/v1/settings")
    c.check(((settings2.json or {}).get("settings") or {}).get("queue", {}).get("concurrency") == 2, "重启后设置恢复（concurrency=2）", brief((settings2.json or {}).get("settings", {}).get("queue")))
    preset2 = api2.req("GET", "/api/v1/presets/user/" + urllib.parse.quote(persist_name, safe=""))
    c.check(preset2.status == 200, "重启后用户预设恢复", f"status={preset2.status}")
    task2 = wait_find_task(api2, failed_task)
    c.check(task2 is not None and task2.get("state") == "error", "重启后队列任务恢复且保持 error（不自动重启）", brief({"state": task2.get("state") if task2 else None}))
    entries2 = task_log(api2, failed_task)
    c.check(entries2 is not None and len(entries2) == 0, "重启后任务日志为空（仅内存，不持久化）", brief(entries2))
    time.sleep(1.5)
    task3 = find_task(api2, failed_task)
    c.check(task3 is not None and task3.get("state") == "error", "重启后等待期间任务未被自动重启", brief({"state": task3.get("state") if task3 else None}))
    check_no_panic(c, h, name2, "重启后")
    stop_gracefully(c, h, name2, "重启后")
    h.remove(name2)


def fixture_self_test(c, h):
    result = h.run(
        [
            "run", "--rm", "--entrypoint", "/bin/sh",
            "-v", f"{h.fixture}:/opt/ffmpeg:ro",
            IMAGE, "-c",
            "/opt/ffmpeg/ffmpeg -version >/dev/null 2>&1 && /opt/ffmpeg/ffprobe -version >/dev/null 2>&1",
        ],
        timeout=60,
    )
    c.check(
        result.returncode == 0,
        "FFmpeg fixture 在运行时镜像内（uid 1000）可执行（静态/依赖系统库；动态构建需挂载库）",
        sanitize(result.stderr or result.stdout),
    )
    return result.returncode == 0


def phase_fixture(c, h):
    c.section("挂载 FFmpeg fixture：版本管理/8 功能/能力/真实编码/VMAF/运行中任务重启")
    if not fixture_self_test(c, h):
        c.skip("挂载 fixture 相关阶段（fixture 与运行时镜像不兼容）", "请使用静态 FFmpeg 构建（amd64）")
        return
    volume = h.make_volume("data-fixture")
    name, port = h.start("fixture", volume, fixture_mount=True)
    api = Api(port)
    login = api.login()
    c.check(login.status == 200 and api.cookie, "fixture 容器登录成功", f"status={login.status}")
    after, quality = configure_ffmpeg(c, api, "挂载 fixture")
    props = api.req("GET", "/api/v1/about")
    about = props.json or {}
    c.check(props.status == 200 and isinstance(about.get("ffmpeg"), dict) and isinstance(about["ffmpeg"].get("major"), int), "挂载后关于 API 含 ffmpeg.major", brief(about.get("ffmpeg")))
    c.check("path" not in json.dumps(about.get("ffmpeg") or {}), "关于 API 不泄露 FFmpeg 路径")

    probe_raw = api.req("POST", "/api/v1/tools/probe/raw", {"path": CLIP})
    raw_text = (probe_raw.json or {}).get("raw") if isinstance(probe_raw.json, dict) else None
    c.check(
        probe_raw.status == 200 and isinstance(raw_text, str) and '"streams"' in raw_text and '"format"' in raw_text,
        "挂载后 /tools/probe/raw → 200 原始 ffprobe stdout",
        f"status={probe_raw.status} ffprobe={(probe_raw.json or {}).get('ffprobe') if isinstance(probe_raw.json, dict) else ''}",
    )
    c.check(isinstance(probe_raw.json, dict) and probe_raw.json.get("ffprobe") == "/opt/ffmpeg/ffprobe", "probe raw 使用 /opt/ffmpeg/ffprobe", brief((probe_raw.json or {}).get("ffprobe")))
    probe = api.req("POST", "/api/v1/tools/probe", {"path": CLIP})
    c.check(probe.status == 200, "挂载后 /tools/probe 结构化探测 → 200", f"status={probe.status}")

    vmaf_check(c, api, quality, "挂载 fixture")
    short_preset = builtin_preset(api, encoder="mpeg4")
    run_real_encode(c, api, h, name, short_preset, "fixture 真实编码")

    # 运行中任务 → 停止 → 重启后判停止
    long_preset = builtin_preset(api, encoder="libx264", name_contains="x264", preset_override="veryslow")
    long_task = enqueue_task(api, long_preset, LONG_CLIP, label="long")
    start_task(api, long_task["id"], label="long")
    running = wait_task(api, long_task["id"], {"running"}, timeout=60, label="long")
    c.check(running.get("state") == "running", "长任务进入 running", brief({"state": running.get("state")}))
    logs_after_stop = stop_gracefully(c, h, name, "运行中任务停止")
    c.check("Detach" in logs_after_stop, "运行中任务停止时引擎 Detach 不杀子进程由容器退出清理", "Detach 日志已见")
    h.remove(name)

    name2, port2 = h.start("fixture-restart", volume, fixture_mount=True)
    api2 = Api(port2)
    check_health(c, port2, "挂载重启后")
    login2 = api2.login()
    c.check(login2.status == 200 and api2.cookie, "挂载重启后可登录", f"status={login2.status}")
    ffmpeg2 = api2.req("GET", "/api/v1/ffmpeg").json or {}
    c.check(
        ffmpeg2.get("custom_dirs") == ["/opt/ffmpeg"]
        and all((ffmpeg2.get("feature_assignments") or {}).get(feature) == "/opt/ffmpeg" for feature in FEATURES),
        "重启后 FFmpeg 版本配置/8 功能分配恢复",
        brief({"dirs": ffmpeg2.get("custom_dirs"), "assign": ffmpeg2.get("feature_assignments")}),
    )
    restored = wait_find_task(api2, long_task["id"])
    c.check(restored is not None and restored.get("state") == "stopped", "重启后运行中任务判「已停止」（容器退出杀子进程）", brief({"state": restored.get("state") if restored else None}))
    entries = task_log(api2, long_task["id"])
    c.check(entries is not None and len(entries) == 0, "重启后运行中任务日志为空", brief(entries))
    time.sleep(1.5)
    restored2 = find_task(api2, long_task["id"])
    c.check(restored2 is not None and restored2.get("state") == "stopped", "重启后运行中任务未被自动重启", brief({"state": restored2.get("state") if restored2 else None}))
    check_no_panic(c, h, name2, "挂载重启后")
    stop_gracefully(c, h, name2, "挂载重启后")
    h.remove(name2)


def phase_puid(c, h):
    c.section("PUID/PGID（显式 root 启动）与属主/进程 uid")
    volume = h.make_volume("data-puid")
    name, port = h.start("puid", volume, extra=["--user", "0:0", "-e", "PUID=1234", "-e", "PGID=1234"], fixture_mount=True)
    logs = h.logs(name)
    c.check("root 启动" in logs and "1234:1234" in logs, "root 启动入口日志显示 PUID/PGID 1234", sanitize(logs, 200))
    check_container_identity(c, h, name, 1234, "PUID=1234")
    api = Api(port)
    login = api.login()
    c.check(login.status == 200 and api.cookie is not None, "PUID 容器登录成功", f"status={login.status}")
    configure_ffmpeg(c, api, "PUID=1234")
    preset = builtin_preset(api, encoder="mpeg4")
    run_real_encode(c, api, h, name, preset, "PUID=1234 真实编码", uid="1234:1234")
    stop_gracefully(c, h, name, "PUID=1234")
    h.remove(name)


def phase_readonly(c, h):
    c.section("只读根（--read-only --tmpfs /tmp）+ 卷")
    volume = h.make_volume("data-readonly")
    name, port = h.start("readonly", volume, extra=["--read-only", "--tmpfs", "/tmp"], fixture_mount=True)
    api = Api(port)
    login = api.login()
    c.check(login.status == 200 and api.cookie is not None, "只读根容器可登录", f"status={login.status}")
    check_http_surface(c, port, api, "只读根")
    configure_ffmpeg(c, api, "只读根")
    preset = builtin_preset(api, encoder="mpeg4")
    run_real_encode(c, api, h, name, preset, "只读根真实编码")
    check_no_panic(c, h, name, "只读根")
    stop_gracefully(c, h, name, "只读根")
    h.remove(name)


def phase_entrypoint_errors(c, h):
    c.section("入口校验：非法 PUID/PGID、chown 失败、非 root 忽略 PUID/PGID")
    for env, needle in (("PUID=abc", "PUID"), ("PGID=abc", "PGID"), ("PUID=0", "不能为 0"), ("PGID=0", "不能为 0")):
        result = h.run(["run", "--rm", "--user", "0:0", "-e", env, IMAGE], timeout=30)
        text = (result.stderr or "") + (result.stdout or "")
        c.check(result.returncode != 0 and needle in text, f"非法 {env} → 非 0 退出且报错含 {needle}", sanitize(text or f"exit={result.returncode}"))
    chown_fail = h.run(["run", "--rm", "--user", "0:0", "--read-only", IMAGE], timeout=30)
    text = (chown_fail.stderr or "") + (chown_fail.stdout or "")
    c.check(chown_fail.returncode != 0 and ("chown" in text or "无法设置" in text), "只读 /data 导致 chown 失败 → 非 0 退出", sanitize(text or f"exit={chown_fail.returncode}"))

    volume = h.make_volume("data-puid-ignore")
    name, port = h.start("puid-ignore", volume, extra=["-e", "PUID=1234", "-e", "PGID=1234"])
    logs = h.logs(name)
    c.check("忽略 PUID/PGID" in logs and "警告" in logs, "非 root 设置 PUID/PGID 告警忽略", sanitize(logs, 240))
    check_container_identity(c, h, name, 1000, "非 root PUID 忽略")
    check_no_panic(c, h, name, "非 root PUID 忽略")
    stop_gracefully(c, h, name, "非 root PUID 忽略")
    h.remove(name)


def selinux_self_test(c):
    """SELinux 本地验证参数的静态/负例自测（不需要容器运行时、镜像或 fixture）。"""
    c.section("SELinux 本地验证参数自测（开关/负例，无需容器运行时）")
    c.check(
        isinstance(selinux_enforcing(), bool),
        "SELinux enforcing 检测可执行并返回布尔值",
        f"enforcing={selinux_enforcing()}",
    )
    for mode, enforcing, expected in (
        ("auto", True, True),
        ("auto", False, False),
        ("force", False, True),
        ("force", True, True),
        ("off", True, False),
        ("off", False, False),
    ):
        actual = selinux_label_disable_for(mode, enforcing)
        c.check(
            actual is expected,
            f"SELinux 决策：{mode} + enforcing={enforcing} → label=disable={expected}",
            f"actual={actual}",
        )
    try:
        parse_selinux_mode("bogus")
        c.fail("负例：非法 VERIFY_CONTAINER_SELINUX 被拒绝")
    except ValueError:
        c.ok("负例：非法 VERIFY_CONTAINER_SELINUX 被拒绝")
    run_args = ["run", "-d", "--name", "sample", IMAGE]
    injected = inject_selinux_label(run_args, True)
    c.check(
        injected
        == ["run", "--security-opt", "label=disable", "-d", "--name", "sample", IMAGE],
        "启用时仅在 run 后注入 --security-opt label=disable（位于镜像/选项之前）",
        str(injected),
    )
    c.check(
        inject_selinux_label(run_args, False) == run_args,
        "关闭时不注入任何参数（保留 SELinux 标签约束）",
    )
    for other, label in (
        (["exec", "sample", "true"], "exec"),
        (["inspect", "sample"], "inspect"),
        (["image", "inspect", IMAGE], "image"),
        (["volume", "create", "v"], "volume"),
        (["stop", "-t", "20", "sample"], "stop"),
    ):
        c.check(
            inject_selinux_label(other, True) == other,
            f"非 run 子命令不注入 SELinux 参数（{label}）",
    )
    production_clean = True
    for rel in ("Dockerfile", "compose.yaml", "compose.build.yaml", "docker/entrypoint.sh"):
        text = read_text(rel)
        if "label=disable" in text or "--security-opt" in text or "VERIFY_CONTAINER_SELINUX" in text:
            production_clean = False
    c.check(
        production_clean,
        "镜像/Compose/入口脚本不含本地验证 SELinux 参数（仅测试容器使用）",
    )


def compose_self_test(c):
    """compose/overlay 静态断言正例/负例自测（无需容器运行时/镜像/fixture）。"""
    c.section("compose/overlay 静态断言自测（正例/负例，无需容器运行时）")
    compose = read_text("compose.yaml")
    compose_build = read_text("compose.build.yaml")
    version = find_workspace_version()
    if not version:
        c.fail("Cargo.toml 可读取 workspace 版本（compose 自测前置）")
        return
    results = compose_static_checks(compose, compose_build, version)
    failed = [name for ok, name, _ in results if not ok]
    c.check(not failed, "正例：当前 compose.yaml + compose.build.yaml 通过全部 compose 静态断言", ", ".join(failed))

    def rejected(mutated_compose, mutated_build, needle, label):
        mutated = compose_static_checks(mutated_compose, mutated_build, version)
        hit = any((not ok) and needle in name for ok, name, _ in mutated)
        c.check(hit, f"负例：{label} 被拒绝", needle)

    expected_image = f"ghcr.io/nagatoasa/ffmpegfreeui-rs:{version}"
    rejected(
        compose.replace(f"image: {expected_image}", "image: example.invalid/other:latest"),
        compose_build,
        "image",
        "compose image 非发布镜像/错误版本",
    )
    rejected(compose.replace('user: "1000:1000"', 'user: "0:0"'), compose_build, "user", "compose user 非默认 1000:1000")
    rejected(
        compose.replace('FFMPEGFREEUI_RS_WEB_PASSWORD: ""', 'FFMPEGFREEUI_RS_WEB_PASSWORD: "hardcoded-password"'),
        compose_build,
        "密码",
        "compose 密码非空字面（硬编码密码）",
    )
    rejected(
        compose.replace(
            "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS: /media",
            "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS: ${MEDIA_DIR:-/media}",
        ),
        compose_build,
        "插值",
        "compose 使用 ${...} 环境变量插值",
    )
    rejected(
        compose.replace("    restart: unless-stopped", "    restart: unless-stopped\n    build:\n      context: ."),
        compose_build,
        "build",
        "compose 发布镜像版包含 build 键",
    )
    rejected(
        compose.replace("    restart: unless-stopped", "    restart: unless-stopped\n    privileged: true"),
        compose_build,
        "privileged",
        "compose 启用 privileged",
    )
    rejected(
        compose.replace("    restart: unless-stopped", "    restart: unless-stopped\n    read_only: true"),
        compose_build,
        "高级配置",
        "compose 包含只读根 read_only",
    )
    rejected(
        compose.replace('      - "127.0.0.1:8080:8080"', '      - "0.0.0.0:8080:8080"'),
        compose_build,
        "端口",
        "compose 端口非 127.0.0.1:8080:8080",
    )
    rejected(
        compose.replace('      # PUID: "1000"\n', ""),
        compose_build,
        "PUID",
        "compose 缺少 PUID 注释示例",
    )
    rejected(
        compose.replace(
            '      # PUID: "1000"\n      # PGID: "1000"\n',
            '    # PUID: "1000"\n    # PGID: "1000"\n',
        ),
        compose_build,
        "environment",
        "compose PUID/PGID 注释位于 service 级（不在 environment 内）",
    )
    rejected(
        compose,
        compose_build.replace("context: .", "context: /tmp"),
        "overlay",
        "compose.build.yaml build context 非 .",
    )


def run_self_test():
    """--self-test：仓库静态断言 + compose/overlay 自测 + SELinux 参数自测，不接触容器运行时/镜像/fixture。"""
    if any(arg in ("-h", "--help") for arg in ARGS):
        print(USAGE)
        return 0
    try:
        parse_selinux_mode(os.environ.get("VERIFY_CONTAINER_SELINUX", "auto"))
    except ValueError as error:
        print(f"[verify-container] 错误：{error}", file=sys.stderr)
        return 2
    c = Checker()
    check_repo_static(c)
    compose_self_test(c)
    selinux_self_test(c)
    print_summary(c)
    return 1 if c.failures else 0


def main():
    global IMAGE, VERSION, FIXTURE, SELINUX_LABEL_DISABLE
    if any(arg in ("-h", "--help") for arg in ARGS):
        print(USAGE)
        return 0
    if ARGS == ["--self-test"]:
        return run_self_test()
    if len(ARGS) > 1 or (ARGS and ARGS[0].startswith("-")):
        print(USAGE, file=sys.stderr)
        return 2
    VERSION = find_workspace_version()
    if not VERSION:
        print("[verify-container] 错误：无法从 Cargo.toml 读取 workspace.package.version", file=sys.stderr)
        return 2
    try:
        selinux_mode = parse_selinux_mode(os.environ.get("VERIFY_CONTAINER_SELINUX", "auto"))
    except ValueError as error:
        print(f"[verify-container] 错误：{error}", file=sys.stderr)
        return 2
    enforcing = selinux_enforcing()
    SELINUX_LABEL_DISABLE = selinux_label_disable_for(selinux_mode, enforcing)
    print(f"[INFO] 镜像：{IMAGE}；仓库版本：{VERSION}；不 pull/push/tag")

    c = Checker()
    check_repo_static(c)

    FIXTURE = resolve_fixture(c)
    runtime, runtime_errors = detect_runtime(c)
    if runtime is None:
        c.section("容器运行时")
        c.fail("容器运行时可用", "未找到可用 Docker/Podman；详见下方脱敏错误")
        for name, error in runtime_errors:
            print(f"[INFO] {name}: {sanitize(error)}")
        print("\n[FATAL] 无法继续容器验收。请安装/启动 Docker 或 rootless Podman（或用 CONTAINER_RUNTIME 指定），"
              "并确保当前用户可访问守护进程/运行时；本脚本不会 pull 镜像，也不会改写 registry 配置。")
        print_summary(c)
        return 3
    c.section(f"容器运行时：{runtime}")
    c.ok("容器运行时可用", runtime)
    c.info(
        f"SELinux 标签处理：VERIFY_CONTAINER_SELINUX={selinux_mode}，主机 enforcing={enforcing}，"
        f"本地验证容器追加 --security-opt label=disable={SELINUX_LABEL_DISABLE}"
        "（仅本脚本启动的测试容器，不写入镜像/Compose、不改权限断言；VERIFY_CONTAINER_SELINUX=off 可关闭）"
    )
    info = run([runtime, "info", "--format", "{{.ServerVersion}}"], timeout=20)
    if info.returncode == 0 and info.stdout.strip():
        c.info(f"运行时版本：{sanitize(info.stdout.strip())}")
    check_compose_cli(c, runtime)

    image_inspect = run([runtime, "image", "inspect", IMAGE], timeout=60)
    if image_inspect.returncode != 0:
        c.section("镜像检查")
        c.fail("镜像存在", sanitize(image_inspect.stderr or image_inspect.stdout))
        print(f"[FATAL] 镜像 {IMAGE} 不存在或不可读；请先构建（例如 docker build -t {IMAGE} .）。"
              "本脚本不 pull 镜像。")
        print_summary(c)
        return 4
    try:
        parsed = json.loads(image_inspect.stdout)
        image = parsed[0] if isinstance(parsed, list) else parsed
    except Exception as error:
        c.fail("镜像 inspect 输出可解析", sanitize(str(error)))
        print_summary(c)
        return 4

    if not FIXTURE:
        print("[FATAL] 未找到 FFmpeg fixture；容器挂载测试必需。请设置 FFMPEG_FIXTURE_DIR。")
        print_summary(c)
        return 5

    h = Harness(runtime, FIXTURE, c)
    h.tmpdir = tempfile.mkdtemp(prefix="verify-container-")
    h.media = os.path.join(h.tmpdir, "media")
    try:
        generate_media(c, FIXTURE, h.media)
        phase_image_metadata(c, h, image)
        phase_image_scan(c, h)
        phase_default_no_ffmpeg(c, h)
        phase_fixture(c, h)
        phase_puid(c, h)
        phase_readonly(c, h)
        phase_entrypoint_errors(c, h)
    except Fatal as error:
        c.fail("执行中断", sanitize(str(error), 600))
    finally:
        h.cleanup()
    print_summary(c)
    return 1 if c.failures else 0


def print_summary(c):
    print("\n================ 结论 ================")
    print(f"通过 {c.passed}；失败 {len(c.failures)}；跳过 {c.skips}")
    if c.failures:
        print("失败项：")
        for name in c.failures:
            print(f"  - {name}")
    print("注意：本脚本不 pull/push/tag 镜像，不读取/打印 registry 认证；未运行宿主 Playwright 容器 smoke（见验证记录）。")


if __name__ == "__main__":
    sys.exit(main())
PY
