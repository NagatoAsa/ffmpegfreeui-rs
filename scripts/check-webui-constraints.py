#!/usr/bin/env python3
"""WebUI 约束扫描（建立 wasm 源审计；复用）。

用法：
    python3 scripts/check-webui-constraints.py --wasm-source [--root PATH]
    python3 scripts/check-webui-constraints.py --shell [--root PATH]
    python3 scripts/check-webui-constraints.py --web-labels [--root PATH]
    python3 scripts/check-webui-constraints.py --ui-reuse [--root PATH]
    python3 scripts/check-webui-constraints.py --artifact DIST
    python3 scripts/check-webui-constraints.py --artifact-e2e DIST-E2E
    python3 scripts/check-webui-constraints.py --all [--root PATH]

`--shell` 审计 `crates/ui-web` 全部源码与 `crates/ui-web/web` 资源、以及
wasm-enabled `crates/ui` 模块：禁止窗口控件（最小化/最大化/关闭窗口、`ViewportCommand`
窗口命令、标题栏按钮）、应用退出/停止服务动作与 `ConfirmAction::Quit*` 入口；e2e 钩子
（`__ffmpegfreeuiE2E`）只能出现在 `feature = "e2e"` 门控下（默认构建模块树不得含钩子）。
历史文案/既有接口名以 file/category/contains 逐条登记原因与任务归属，过期条目会让审计失败。

`--artifact` / `--artifact-e2e` 审计构建产物：必需入口（index.html、assets JS、
wasm 魔数）、无内联脚本、无窗口/退出/停服控件文案（历史帮助文案上下文逐条登记）、生产
产物不得含 e2e 钩子而 e2e 产物必须包含。

`--web-labels` 提取 wasm 编译的 `crates/ui`/`crates/ui-web` 用户可见
字符串与静态壳（`crates/ui-web/web`、`web/` 非 dist），禁止 `Web 端`/`Web端`/`Web 版`/
`Web 不支持`/`仅桌面生效`/`仅限桌面`/`浏览器端`/`服务端不支持`/`服务端不提供`/
`Web 适配器未安装`/`非 ffprobe 原始输出` 等 Web 专属徽章/说明；注释/doc/测试/e2e 与内部
日志不参与扫描。`--ui-reuse`（收紧）扫描 React/平行 UI/页面私造 Button 残留、
`ui-web` 中的 egui UI 构造、页面手写按钮样式（widget visuals/底层表面 helper）与重复可见
文案；迁移后目标为 0 残留、allowlist 为空（确需例外逐项登记）。

`--wasm-source` 扫描 `crates/ui/src` 与 `crates/core/src` 中在 `wasm32-unknown-unknown`
目标下实际参与编译的模块（从各自 `lib.rs` 按 `#[cfg]` 解析模块树，跳过 `#[cfg(test)]` 与
`not(target_arch = "wasm32")` 项），禁止出现未加 cfg 的本机运行调用（含分组 `use` 展开、
别名与 glob，见 `_use_import_violations`）：

- 本机时间：`std::time`（wasm 上 `Instant::now()` / `SystemTime::now()` 会 panic；
  统一走 `crate::time`）；
- 本机文件系统：`std::fs`、`File`/`OpenOptions`/`BufReader`/`BufWriter` 构造、`Path`
  的 `exists/is_dir/is_file/is_symlink/canonicalize/read_dir/metadata` 探测；
- 本机环境：`std::env`（`current_dir`/`current_exe`/`temp_dir`/`home_dir`/演示变量等）；
- 本机进程/线程：`std::process`、`Command::new`、`Stdio::`、`SystemProcessRunner`、
  `std::thread`；
- 本机对话框：`rfd::`；
- 本机监控采样：`detect_cpu_groups`/`detect_gpus`/`enumerate_adapters`/`Monitor::new`/
  `Monitor::sample`/`GpuSampler`/`ProcessGpuSampler`/`disk_usage`（浏览器必须经远端端口）。

命中项默认失败。允许列表条目必须写明原因与任务归属，且必须实际命中（禁止过期条目）；
`crates/ui/src/native_picker.rs` 作为 wasm 不可用的系统选择器 shim 由行为测试
（`native_picker_unavailable_on_wasm`）与 wasm 投影的无本机调用断言约束。
`crates/core/src` 的时间调用已统一走 `core::time`（wasm=web-time）；其余非时间本机调用
（本机 FS/进程/线程/环境）属于后续端口迁移范围，在允许列表中
逐文件/类别记录任务归属，避免默默扩大范围。
"""

from __future__ import annotations

import argparse
import bisect
import re
import sys
from dataclasses import dataclass
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
UI_SRC_REL = "crates/ui/src"
CORE_SRC_REL = "crates/core/src"
CRATE_SRC_RELS = (UI_SRC_REL, CORE_SRC_REL)
_CHAR_LITERAL = re.compile(r"'(\\.[^']*|[^'\\])'")


@dataclass(frozen=True)
class AllowEntry:
    """允许列表条目：仅用于无法在本任务消除且有明确归属的例外。"""

    file: str
    category: str
    contains: str
    reason: str
    task: str


# 允许列表：
# - `crates/ui` 无例外（时间入口 `time.rs` 直接复用 `core::time`，wasm 投影无 std::time）；
# - `crates/core` 的时间调用已全部迁到 `core::time`；剩余的非时间本机调用（本机 FS/进程/
#   线程/环境，非 std::time 的 wasm panic 路径）属于后续端口迁移任务，按文件/类别记录任务
#   归属。`contains=""` 表示该文件/类别的全部命中（仅用于这些已转交的 core 调用）；任务完成
#   后必须删除对应条目，否则报“未命中”失败。`local-time` 只允许 core 唯一时间入口
#   `crates/core/src/time.rs` 中 `from_std_system_time` 的 std 类型边界（不取时钟），
#   其它任何 `local-time` 命中都不在允许范围。
CORE_DEFERRED_LOCAL_CALLS: tuple[tuple[str, tuple[str, ...], str, str], ...] = (
    (
        "crates/core/src/time.rs",
        ("local-time",),
        "实现",
        "core 唯一时间入口：仅在 from_std_system_time 中把 std::time::SystemTime（文件元数据"
        "类型）转换为 core::time 类型（wasm 用 Duration 算术，不读取时钟）；Instant/SystemTime/"
        "Duration 导出本身走 web-time",
    ),
    (
        "crates/core/src/command/encoders.rs",
        ("local-env",),
        "实现",
        "命令生成的本机 cwd 读取（参数面板/预览在迁移端口）",
    ),
    (
        "crates/core/src/command/extras.rs",
        ("local-fs-probe",),
        "实现",
        "命令生成的本机路径存在性探测（迁移端口）",
    ),
    (
        "crates/core/src/command/filters.rs",
        ("local-fs-probe",),
        "实现",
        "滤镜命令的本机路径存在性探测（迁移端口）",
    ),
    (
        "crates/core/src/command/frameserver.rs",
        ("local-fs", "local-fs-api", "local-fs-probe"),
        "实现",
        "帧服务器脚本本机读写（迁移端口）",
    ),
    (
        "crates/core/src/command/output.rs",
        ("local-env", "local-fs", "local-fs-api", "local-fs-probe"),
        "实现",
        "输出命名/覆盖检查的本机路径/环境/文件时间（迁移端口）",
    ),
    (
        "crates/core/src/portable_temp.rs",
        ("local-env", "local-fs", "local-fs-probe"),
        "实现",
        "运行时临时目录清理（桌面专属；迁移/禁用）",
    ),
    (
        "crates/core/src/preset/io.rs",
        ("local-fs", "local-fs-api", "local-fs-probe"),
        "实现",
        "PresetStore 本机预设读写（迁移到 PresetBackend）",
    ),
    (
        "crates/core/src/queue/engine.rs",
        ("local-env", "local-fs", "local-fs-probe", "local-process", "local-thread"),
        "实现",
        "队列引擎本机进程/线程/文件（Web 端经 QueueBridge HTTP）",
    ),
    (
        "crates/core/src/queue/output_roots.rs",
        ("local-fs", "local-fs-probe"),
        "实现",
        "队列输出根校验的本机 FS（端口）",
    ),
    (
        "crates/core/src/queue/output_safety.rs",
        ("local-env", "local-fs", "local-fs-probe"),
        "实现",
        "队列输出安全校验的本机 cwd/FS（端口）",
    ),
    (
        "crates/core/src/queue/persistence.rs",
        ("local-fs", "local-fs-api"),
        "实现",
        "队列持久化本机文件写入（Web 服务端持有数据）",
    ),
    (
        "crates/core/src/queue/persistence/journal_v3.rs",
        ("local-fs", "local-fs-probe", "local-thread"),
        "实现",
        "队列 journal 本机文件/线程",
    ),
    (
        "crates/core/src/queue/segment.rs",
        ("local-fs", "local-fs-api", "local-fs-probe", "local-thread"),
        "实现",
        "队列分段本机文件/线程",
    ),
    (
        "crates/core/src/segment/mod.rs",
        ("local-env",),
        "实现",
        "分段规划的本机 cwd 读取（端口）",
    ),
    (
        "crates/core/src/settings/mod.rs",
        ("local-env", "local-fs", "local-fs-api"),
        "实现",
        "Settings 本机读写/路径（迁移到 SettingsBackend）",
    ),
    (
        "crates/core/src/tools/concat.rs",
        ("local-fs-probe",),
        "实现",
        "concat 工具的本机路径探测（端口）",
    ),
    (
        "crates/core/src/tools/mux.rs",
        ("local-fs-probe",),
        "实现",
        "mux 工具的本机路径探测（端口）",
    ),
    (
        "crates/core/src/tools/quality.rs",
        ("local-thread",),
        "实现",
        "quality 并行度查询（wasm 返回 Err 安全；改为服务端并行度）",
    ),
    (
        "crates/core/src/tools/whisper.rs",
        ("local-fs-probe",),
        "实现",
        "whisper 工具的本机路径探测（端口）",
    ),
)

WASM_SOURCE_ALLOWLIST: tuple[AllowEntry, ...] = tuple(
    AllowEntry(
        file=file,
        category=category,
        contains="",
        reason=reason,
        task=task,
    )
    for file, categories, task, reason in CORE_DEFERRED_LOCAL_CALLS
    for category in categories
)


@dataclass(frozen=True)
class Violation:
    """一条 wasm 编译路径中的本机运行调用。"""

    file: str
    line: int
    category: str
    text: str


@dataclass
class AuditResult:
    """wasm 源审计结果。"""

    findings: list[Violation]
    allowed: list[tuple[Violation, AllowEntry]]
    stale_allowlist: list[AllowEntry]
    allowlist_errors: list[str]
    files_scanned: list[str]

    @property
    def ok(self) -> bool:
        return not self.findings and not self.stale_allowlist and not self.allowlist_errors


# 每行至多报告一次同类命中；顺序固定便于比较与复用。
FORBIDDEN_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    ("local-time", re.compile(r"\bstd::time\b")),
    ("local-fs", re.compile(r"\bstd::fs\b")),
    (
        "local-fs-api",
        re.compile(
            r"\b(?:File::(?:open|create)|OpenOptions::new|BufReader::new|BufWriter::new|"
            r"std::io::(?:stdout|stderr|stdin|copy))\b"
        ),
    ),
    (
        "local-fs-probe",
        re.compile(
            r"\.(?:exists|is_dir|is_file|is_symlink|canonicalize|read_dir|metadata)\s*\("
        ),
    ),
    ("local-env", re.compile(r"\bstd::env\b")),
    (
        "local-process",
        re.compile(
            r"\b(?:std::process|Command::new|Stdio::|SystemProcessRunner\b|"
            r"ffmpegfreeui_rs_platform::command::new|command::new)\b"
        ),
    ),
    ("local-thread", re.compile(r"\bstd::thread\b")),
    ("rfd", re.compile(r"\brfd::")),
    (
        "platform-sampling",
        re.compile(
            r"\b(?:detect_cpu_groups|detect_gpus|enumerate_adapters|disk_usage|"
            r"GpuSampler|ProcessGpuSampler)\b|\bMonitor::(?:new|sample)\b"
        ),
    ),
)


def _strip_comments_strings(text: str) -> str:
    """把注释与字符串/字符字面量替换为空格（保留换行与长度），避免误报。"""
    out = list(text)
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        if c == "/" and i + 1 < n and text[i + 1] == "/":
            j = text.find("\n", i)
            if j == -1:
                j = n
            for k in range(i, j):
                out[k] = " "
            i = j
        elif c == "/" and i + 1 < n and text[i + 1] == "*":
            depth = 1
            j = i + 2
            while j < n and depth:
                if text.startswith("/*", j):
                    depth += 1
                    j += 2
                elif text.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            for k in range(i, min(j, n)):
                if out[k] != "\n":
                    out[k] = " "
            i = j
        elif c == "r" and i + 1 < n and text[i + 1] in ('"', "#"):
            j = i + 1
            hashes = 0
            while j < n and text[j] == "#":
                hashes += 1
                j += 1
            if j < n and text[j] == '"':
                end = text.find('"' + "#" * hashes, j + 1)
                end = n if end == -1 else end + 1 + hashes
                for k in range(i, end):
                    if out[k] != "\n":
                        out[k] = " "
                i = end
            else:
                i += 1
        elif c == '"':
            j = i + 1
            while j < n:
                if text[j] == "\\":
                    j += 2
                    continue
                if text[j] == '"':
                    j += 1
                    break
                j += 1
            for k in range(i, min(j, n)):
                if out[k] != "\n":
                    out[k] = " "
            i = j
        elif c == "'":
            m = _CHAR_LITERAL.match(text, i)
            if m:
                j = m.end()
                for k in range(i, j):
                    out[k] = " "
                i = j
            else:
                i += 1
        else:
            i += 1
    return "".join(out)


def _split_top(expr: str) -> list[str]:
    parts: list[str] = []
    depth = 0
    cur: list[str] = []
    for ch in expr:
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
        if ch == "," and depth == 0:
            parts.append("".join(cur).strip())
            cur = []
        else:
            cur.append(ch)
    tail = "".join(cur).strip()
    if tail:
        parts.append(tail)
    return parts


def cfg_expr_eval(expr: str, e2e: bool = True) -> bool | None:
    """在 `wasm32-unknown-unknown`、非 test 构建下求值 cfg 表达式。

    `e2e=False` 表示默认（不启用 `e2e` feature）构建，用于验证 e2e 钩子只在
    feature 下导出。返回 True=编译、False=不编译、None=未知（保守按编译处理）。
    """
    expr = expr.strip()
    if expr == "test":
        return False
    if expr == "not(test)":
        return True
    m = re.fullmatch(r"not\s*\((.*)\)", expr, re.S)
    if m:
        inner = cfg_expr_eval(m.group(1), e2e)
        return None if inner is None else not inner
    m = re.fullmatch(r"all\s*\((.*)\)", expr, re.S)
    if m:
        values = [cfg_expr_eval(part, e2e) for part in _split_top(m.group(1))]
        if any(value is False for value in values):
            return False
        if any(value is None for value in values):
            return None
        return True
    m = re.fullmatch(r"any\s*\((.*)\)", expr, re.S)
    if m:
        values = [cfg_expr_eval(part, e2e) for part in _split_top(m.group(1))]
        if any(value is True for value in values):
            return True
        if any(value is None for value in values):
            return None
        return False
    if re.fullmatch(r'target_arch\s*=\s*"wasm32"', expr):
        return True
    if re.fullmatch(r'target_arch\s*=\s*"(?:x86_64|aarch64|arm|x86|riscv64)"', expr):
        return False
    if re.fullmatch(
        r'target_os\s*=\s*"(?:linux|windows|macos|ios|android|freebsd|netbsd|openbsd)"',
        expr,
    ):
        return False
    if re.fullmatch(r'target_family\s*=\s*"(?:unix|windows)"', expr):
        return False
    if re.fullmatch(r'target_env\s*=\s*"(?:gnu|msvc|musl)"', expr):
        return False
    if expr in ("windows", "unix"):
        return False
    if re.fullmatch(r'feature\s*=\s*"e2e"', expr):
        return e2e
    if re.fullmatch(r'not\(feature\s*=\s*"e2e"\)', expr):
        return not e2e
    if re.fullmatch(r'feature\s*=\s*"[^"]+"', expr):
        return True
    if re.fullmatch(r'not\(feature\s*=\s*"[^"]+"\)', expr):
        return True
    if expr in ("debug_assertions", 'target_pointer_width = "64"'):
        return True
    return None


def _skip_item(masked: str, start: int) -> int:
    """跳过 `start` 之后的 item/statement/block，返回其后的下标。"""
    n = len(masked)
    i = start
    while i < n and masked[i].isspace():
        i += 1
    while masked.startswith("#[", i):
        depth = 0
        j = i + 1
        while j < n:
            if masked[j] == "[":
                depth += 1
            elif masked[j] == "]":
                depth -= 1
                if depth == 0:
                    j += 1
                    break
            j += 1
        i = j
        while i < n and masked[i].isspace():
            i += 1
    depth_paren = depth_brace = depth_bracket = 0
    # 逗号只有在 `=>` 之后的 match 分支里才是项终止符；函数返回类型 `Result<A, B>` 的逗号
    # 不是（否则会只跳过 `fn` 签名/`if` 块，把函数体当 wasm 活跃代码）。
    saw_fat_arrow = False
    while i < n:
        c = masked[i]
        if c == "(":
            depth_paren += 1
        elif c == ")":
            depth_paren -= 1
        elif c == "[":
            depth_bracket += 1
        elif c == "]":
            depth_bracket -= 1
        elif c == "{":
            depth_brace += 1
        elif c == "}":
            if depth_brace == 0:
                return i
            depth_brace -= 1
            if depth_brace == 0 and depth_paren == 0 and depth_bracket == 0:
                j = i + 1
                while j < n and masked[j].isspace():
                    j += 1
                if j < n and masked[j] == ";":
                    j += 1
                return j
        elif c == "=" and i + 1 < n and masked[i + 1] == ">":
            if depth_paren == 0 and depth_bracket == 0 and depth_brace == 0:
                saw_fat_arrow = True
            i += 1
        elif c == ";" and depth_paren == 0 and depth_bracket == 0 and depth_brace == 0:
            return i + 1
        elif (
            c == ","
            and saw_fat_arrow
            and depth_paren == 0
            and depth_bracket == 0
            and depth_brace == 0
        ):
            return i + 1
        i += 1
    return n


def _mask_inactive_items(text: str, e2e: bool = True) -> str:
    """把在 wasm 目标下不编译的 `#[cfg(...)]` 项/块替换为空格（保留换行）。"""

    masked = _strip_comments_strings(text)
    out = list(text)
    n = len(masked)
    i = 0
    while i < n:
        if masked.startswith("#[", i):
            attrs: list[str] = []
            j = i
            while masked.startswith("#[", j):
                depth = 0
                k = j + 1
                while k < n:
                    if masked[k] == "[":
                        depth += 1
                    elif masked[k] == "]":
                        depth -= 1
                        if depth == 0:
                            k += 1
                            break
                    k += 1
                # cfg 字符串在原始文本中，不能从去字符串的副本取。
                attrs.append(text[j + 2 : k - 1].strip())
                j = k
                while j < n and masked[j].isspace():
                    j += 1
            inactive = False
            for attr in attrs:
                if attr.startswith("cfg(") and attr.endswith(")"):
                    if cfg_expr_eval(attr[4:-1], e2e) is False:
                        inactive = True
            if inactive:
                end = _skip_item(masked, j)
                for k in range(i, end):
                    if out[k] != "\n":
                        out[k] = " "
                i = end
                continue
            i = j
            continue
        i += 1
    return "".join(out)


def _mask_test_attributes(text: str) -> str:
    """把 `#[test]` 标注的测试函数替换为空格（`cargo build` 不包含测试项）。"""
    masked = _strip_comments_strings(text)
    out = list(text)
    n = len(masked)
    i = 0
    while i < n:
        if masked.startswith("#[test]", i):
            end = _skip_item(masked, i + len("#[test]"))
            for k in range(i, end):
                if out[k] != "\n":
                    out[k] = " "
            i = end
            continue
        i += 1
    return "".join(out)


def wasm_projection(text: str, e2e: bool = True) -> str:
    """返回 Rust 源文件在 wasm 非 test 构建下的“投影”：屏蔽不编译项，保留注释/字符串。

    `e2e=False` 得到默认生产构建的投影（`#[cfg(feature = "e2e")]` 项不编译）。
    """
    return _mask_test_attributes(_mask_inactive_items(text, e2e))


def _wasm_scan_text(text: str, e2e: bool = True) -> str:
    """扫描用文本：wasm 投影后再去注释/字符串。"""
    return _strip_comments_strings(wasm_projection(text, e2e))


# 注意：只能匹配行内空白（[ \t]），不要用 \s（会跨行回溯导致大文件扫描极慢）。
_USE_DECL = re.compile(r"\buse\b")
_USE_TOKEN = re.compile(r"::|[{}(),;*]|[A-Za-z_][A-Za-z0-9_]*|r#[A-Za-z_][A-Za-z0-9_]*")
_STD_MODULE_CATEGORIES = {
    "time": "local-time",
    "fs": "local-fs",
    "process": "local-process",
    "thread": "local-thread",
    "env": "local-env",
}
_STD_IO_FORBIDDEN_LEAVES = {
    "stdout",
    "stderr",
    "stdin",
    "copy",
    "BufReader",
    "BufWriter",
}
_PLATFORM_SAMPLING_LEAVES = {
    "Monitor",
    "detect_cpu_groups",
    "detect_gpus",
    "enumerate_adapters",
    "GpuSampler",
    "ProcessGpuSampler",
    "disk_usage",
}


def _parse_use_tree(
    tokens: list[str], pos: int, prefix: list[str]
) -> tuple[list[tuple[list[str], str | None]], int]:
    """解析 Rust `use` 树（支持分组/嵌套/self/as/glob），返回 `(路径, 显式别名)`。"""
    results: list[tuple[list[str], str | None]] = []
    if pos >= len(tokens):
        return results, pos
    tok = tokens[pos]
    if tok == "{":
        pos += 1
        while pos < len(tokens) and tokens[pos] != "}":
            parsed, pos = _parse_use_tree(tokens, pos, prefix)
            results.extend(parsed)
            if pos < len(tokens) and tokens[pos] == ",":
                pos += 1
        if pos < len(tokens) and tokens[pos] == "}":
            pos += 1
        return results, pos
    if tok == "*":
        return [(prefix + ["*"], None)], pos + 1
    path = list(prefix) if tok == "self" else prefix + [tok]
    pos += 1
    alias = None
    if pos + 1 < len(tokens) and tokens[pos] == "as":
        alias = tokens[pos + 1]
        pos += 2
    if pos < len(tokens) and tokens[pos] == "::":
        return _parse_use_tree(tokens, pos + 1, path)
    return [(path, alias)], pos


def _import_categories(path: list[str]) -> set[str]:
    """把一条完整导入路径映射为被禁止类别（覆盖分组 `use` 展开后的路径）。"""
    categories: set[str] = set()
    if not path:
        return categories
    root = path[0]
    if root == "std":
        if len(path) >= 2:
            module = path[1]
            category = _STD_MODULE_CATEGORIES.get(module)
            if category:
                categories.add(category)
            if module == "io" and len(path) >= 3:
                leaf = path[2]
                if leaf in _STD_IO_FORBIDDEN_LEAVES or leaf == "*":
                    categories.add("local-fs-api")
    elif root == "rfd":
        categories.add("rfd")
    elif root == "ffmpegfreeui_rs_platform":
        if len(path) >= 2:
            module = path[1]
            if module in ("process", "command"):
                categories.add("local-process")
            elif module in ("monitor", "gpu") and len(path) >= 3:
                if any(leaf in _PLATFORM_SAMPLING_LEAVES for leaf in path[2:]):
                    categories.add("platform-sampling")
    return categories


def _import_alias_kind(path: list[str], alias: str | None) -> str | None:
    """记录可用于后续路径扫描的别名类型（如 `use std as s`、`use std::time as t`）。"""
    if not alias:
        return None
    if path == ["std"]:
        return "std"
    if path == ["rfd"]:
        return "rfd"
    if path and path[0] == "std" and len(path) >= 2:
        category = _STD_MODULE_CATEGORIES.get(path[1])
        if category:
            return category
        if path[1] == "io" and len(path) >= 3 and path[2] in _STD_IO_FORBIDDEN_LEAVES:
            return "local-fs-api"
    if path and path[0] == "rfd":
        return "rfd"
    if path and path[0] == "ffmpegfreeui_rs_platform" and len(path) >= 2:
        if path[1] in ("process", "command"):
            return "local-process"
        if path[1] in ("monitor", "gpu") and len(path) == 2:
            return "platform-sampling-alias"
    return None


def _use_import_violations(scan: str) -> list[tuple[int, str]]:
    """展开 `use`（含 `use std::{...}`/别名/glob）并扫描别名限定路径，返回 (行号, 类别)。"""
    violations: list[tuple[int, str]] = []
    aliases: dict[str, str] = {}
    for match in _USE_DECL.finditer(scan):
        end = scan.find(";", match.end())
        if end == -1:
            continue
        snippet = scan[match.end() : end]
        tokens = _USE_TOKEN.findall(snippet)
        if not tokens:
            continue
        parsed, _ = _parse_use_tree(tokens, 0, [])
        line_no = scan.count("\n", 0, match.start()) + 1
        for path, alias in parsed:
            for category in _import_categories(path):
                violations.append((line_no, category))
            kind = _import_alias_kind(path, alias)
            if kind and alias:
                aliases[alias] = kind
    alias_patterns: list[tuple[re.Pattern[str], str]] = []
    for alias, kind in aliases.items():
        escaped = re.escape(alias)
        if kind == "std":
            for module, category in _STD_MODULE_CATEGORIES.items():
                alias_patterns.append(
                    (re.compile(rf"\b{escaped}\s*::\s*{module}\b"), category)
                )
        elif kind == "rfd":
            alias_patterns.append((re.compile(rf"\b{escaped}\s*::"), "rfd"))
        elif kind == "platform-sampling-alias":
            for leaf in _PLATFORM_SAMPLING_LEAVES:
                alias_patterns.append(
                    (
                        re.compile(rf"\b{escaped}\s*::\s*{leaf}\b"),
                        "platform-sampling",
                    )
                )
        else:
            alias_patterns.append((re.compile(rf"\b{escaped}\s*::"), kind))
    if alias_patterns:
        for line_no, line in enumerate(scan.split("\n"), start=1):
            for pattern, category in alias_patterns:
                if pattern.search(line):
                    violations.append((line_no, category))
    return violations


_MOD_DECL = re.compile(
    r"^[ \t]*(?:pub(?:[ \t]*\([^)]*\))?[ \t]+)?mod[ \t]+([A-Za-z_][A-Za-z0-9_]*)[ \t]*;",
    re.M,
)


def _module_files(
    root: Path, src_rel: str = UI_SRC_REL, e2e: bool = True
) -> dict[str, Path]:
    """从 `crates/<crate>/src/lib.rs` 解析 wasm 编译模块文件（跳过 native/test 模块）。"""
    src = root / src_rel
    files: dict[str, Path] = {}
    seen: set[str] = set()

    def visit(path: Path, rel: str) -> None:
        if rel in seen:
            return
        seen.add(rel)
        files[rel] = path
        text = path.read_text(encoding="utf-8")
        masked = _wasm_scan_text(text, e2e)
        base_dir = str(Path(rel).parent).replace("\\", "/")
        stem = rel[:-3] if rel.endswith(".rs") else rel
        for match in _MOD_DECL.finditer(masked):
            name = match.group(1)
            if rel == "lib.rs" or rel.endswith("/mod.rs"):
                candidates = [
                    (Path(base_dir) / f"{name}.rs").as_posix(),
                    (Path(base_dir) / name / "mod.rs").as_posix(),
                ]
            else:
                candidates = [
                    (Path(stem) / f"{name}.rs").as_posix(),
                    (Path(stem) / name / "mod.rs").as_posix(),
                ]
            for candidate in candidates:
                target = src / candidate
                if target.is_file():
                    visit(target, candidate)
                    break

    lib_rs = src / "lib.rs"
    if lib_rs.is_file():
        visit(lib_rs, "lib.rs")
    return files


def _module_files_text(files: dict[str, Path], rel: str) -> str | None:
    path = files.get(rel)
    return path.read_text(encoding="utf-8") if path else None


def _line_of(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def audit_wasm_source(
    root: Path, allowlist: tuple[AllowEntry, ...] | None = None
) -> AuditResult:
    """扫描 `crates/ui/src` 与 `crates/core/src` 的 wasm 编译路径，返回审计结果。"""
    entries = WASM_SOURCE_ALLOWLIST if allowlist is None else allowlist
    allowlist_errors: list[str] = []
    for entry in entries:
        if not entry.reason.strip():
            allowlist_errors.append(f"允许列表缺少 reason：{entry}")
        if not entry.task.strip():
            allowlist_errors.append(f"允许列表缺少 task：{entry}")

    findings: list[Violation] = []
    allowed: list[tuple[Violation, AllowEntry]] = []
    used: set[int] = set()
    files_scanned: list[str] = []
    for src_rel in CRATE_SRC_RELS:
        files = _module_files(root, src_rel)
        for rel in sorted(files):
            file_path = f"{src_rel}/{rel}"
            files_scanned.append(file_path)
            text = files[rel].read_text(encoding="utf-8")
            projected = wasm_projection(text)
            scan = _strip_comments_strings(projected)
            proj_lines = projected.split("\n")
            # (line_no, category) -> 行文本；按固定顺序（行号、类别顺序）输出。
            hits: dict[tuple[int, str], str] = {}
            for line_no, (scan_line, proj_line) in enumerate(
                zip(scan.split("\n"), proj_lines), start=1
            ):
                for category, pattern in FORBIDDEN_PATTERNS:
                    if pattern.search(scan_line):
                        hits.setdefault((line_no, category), proj_line.strip())
            for line_no, category in _use_import_violations(scan):
                hits.setdefault(
                    (line_no, category),
                    proj_lines[line_no - 1].strip()
                    if 0 < line_no <= len(proj_lines)
                    else "",
                )
            for (line_no, category), line_text in sorted(hits.items()):
                violation = Violation(
                    file=file_path,
                    line=line_no,
                    category=category,
                    text=line_text,
                )
                matched = False
                for index, entry in enumerate(entries):
                    if (
                        entry.file == violation.file
                        and entry.category == category
                        and entry.contains in violation.text
                    ):
                        used.add(index)
                        allowed.append((violation, entry))
                        matched = True
                        break
                if not matched:
                    findings.append(violation)
    stale = [entry for index, entry in enumerate(entries) if index not in used]
    return AuditResult(
        findings=findings,
        allowed=allowed,
        stale_allowlist=stale,
        allowlist_errors=allowlist_errors,
        files_scanned=sorted(files_scanned),
    )


def _print_wasm_source(result: AuditResult) -> None:
    print(
        f"[wasm-source] 扫描 crates/ui/src + crates/core/src wasm 编译模块 "
        f"{len(result.files_scanned)} 个"
    )
    for violation in result.findings:
        print(
            f"  {violation.file}:{violation.line}: [{violation.category}] {violation.text}"
        )
    allowed_counts: dict[tuple[str, str, str, str], int] = {}
    for _, entry in result.allowed:
        key = (entry.file, entry.category, entry.task, entry.reason)
        allowed_counts[key] = allowed_counts.get(key, 0) + 1
    for (file, category, task, reason), count in sorted(allowed_counts.items()):
        print(
            f"  ALLOWED {file} [{category}] x{count} task={task} reason={reason}"
        )
    for entry in result.stale_allowlist:
        print(f"  STALE-ALLOWLIST {entry}")
    for error in result.allowlist_errors:
        print(f"  ALLOWLIST-ERROR {error}")
    ui_findings = sum(1 for v in result.findings if v.file.startswith("crates/ui/"))
    core_findings = sum(1 for v in result.findings if v.file.startswith("crates/core/"))
    allowed_time = sum(1 for v, _ in result.allowed if v.category == "local-time")
    status = "PASS" if result.ok else "FAIL"
    print(
        f"RESULT: {status} (wasm-source: 模块 {len(result.files_scanned)}，"
        f"未处理残留 {len(result.findings)} [ui {ui_findings} / core {core_findings}]，"
        f"已记录转交/允许 {len(result.allowed)}（其中 local-time {allowed_time}，"
        f"core 非时间本机调用见上方 ALLOWED 任务归属），"
        f"允许列表未命中 {len(result.stale_allowlist)}，"
        f"允许列表错误 {len(result.allowlist_errors)})"
    )



# ===========================================================================
# 壳/控件/产物审计（ui-web 与 wasm-enabled ui）
# ===========================================================================

UI_WEB_SRC_REL = "crates/ui-web/src"
UI_WEB_WEB_REL = "crates/ui-web/web"
E2E_HOOK_NAME = "__ffmpegfreeuiE2E"

# 壳允许列表与 wasm 源审计同结构（file/category/contains/reason/task）。
ShellAllowEntry = AllowEntry

# ui-web 源码与 web 资源：原文（含注释/字符串）扫描。浏览器壳中不得出现窗口/退出/
# 停服语义；历史文案（如 ffmpeg「退出码」）必须逐条登记原因与任务归属。
UI_WEB_FORBIDDEN_WORDS: tuple[tuple[str, str], ...] = (
    ("quit-action", "ConfirmAction::QuitIgnoreSaveError"),
    ("quit-action", "ConfirmAction::Quit"),
    ("window-control", "ViewportCommand::Minimize"),
    ("window-control", "ViewportCommand::Maximized"),
    ("window-control", "ViewportCommand::Close"),
    ("window-control", "ViewportCommand::StartDrag"),
    ("window-control", "install_resize_handles"),
    ("window-control", "TitlebarAction"),
    ("window-control", "WindowButton"),
    ("window-control", "show_titlebar"),
    ("window-control", "最小化"),
    ("window-control", "最大化"),
    ("window-control", "关闭窗口"),
    ("window-control", "关闭应用"),
    ("window-control", "关闭程序"),
    ("exit-control", "CloseRequestGate"),
    ("exit-control", "quit_confirm_dialog"),
    ("exit-control", "save_queue_before_quit"),
    ("exit-control", "finish_quit"),
    ("exit-control", "request_quit"),
    ("exit-control", "QuitFlow"),
    ("exit-control", "退出"),
    ("exit-control", "停止服务"),
    ("exit-control", "停服"),
    ("exit-control", "结束服务"),
)

# wasm-enabled ui（`crates/ui/src` 的 wasm 编译模块）：代码（去注释/字符串）API 级检查 +
# 字符串字面量（可见文案）检查；桌面注释不随 wasm 产物发布，不参与扫描（原生 app.rs 等
# 不编译，也不在模块集合内）。
WASM_CODE_FORBIDDEN: tuple[tuple[str, re.Pattern[str]], ...] = (
    (
        "quit-action",
        re.compile(r"\bConfirmAction::(?:Quit|QuitIgnoreSaveError)\b"),
    ),
    (
        "window-control",
        re.compile(
            r"\bViewportCommand::(?:Minimize|Maximized|Close|StartDrag)\b|"
            r"\b(?:TitlebarAction|WindowButton|show_titlebar|install_resize_handles)\b"
        ),
    ),
    (
        "exit-control",
        re.compile(
            r"\b(?:QuitFlow|CloseRequestGate)\b|"
            r"\b(?:request_quit|quit_confirm_dialog|finish_quit|save_queue_before_quit)\b"
        ),
    ),
)
WASM_LABEL_FORBIDDEN: tuple[tuple[str, str], ...] = (
    ("quit-action", "确认退出"),
    ("window-control", "最小化"),
    ("window-control", "最大化"),
    ("window-control", "关闭窗口"),
    ("window-control", "关闭应用"),
    ("window-control", "关闭程序"),
    ("exit-control", "退出程序"),
    ("exit-control", "退出应用"),
    ("exit-control", "退出登录"),
    ("exit-control", "停止服务"),
    ("exit-control", "停服"),
    ("exit-control", "结束服务"),
)

# 真实仓库壳允许列表：仅历史文案/既有接口名，逐条列出原因与任务归属；任务完成后过期
# 条目会让审计失败。
SHELL_ALLOWLIST: tuple[AllowEntry, ...] = (
    AllowEntry(
        file="crates/ui/src/pages/queue.rs",
        category="exit-control",
        contains="save_queue_before_quit",
        reason="QueueBridge trait 的退出前保存方法（wasm 桥实现为服务端持续持久化，不停止服务）；历史接口名",
        task="实现",
    ),
    AllowEntry(
        file="crates/ui-web/src/queue_bridge.rs",
        category="exit-control",
        contains="save_queue_before_quit",
        reason="QueueBridge trait 必需实现：浏览器壳无退出流程，返回 Ok 且不停止服务（历史接口名）",
        task="实现",
    ),
    AllowEntry(
        # 把 DTO/SSE 错误弹窗映射下沉到纯模型 core/queue.rs；历史文案随实现移动。
        file="crates/ui-web/src/core/queue.rs",
        category="exit-control",
        contains="退出码",
        reason="任务失败错误弹窗「退出码：{code}」（ffmpeg 退出码，历史文案，非控件；由 queue_bridge.rs 移入纯模型）",
        task="实现",
    ),
)


def _strip_comments_only(text: str) -> str:
    """只把注释替换为空格，保留字符串字面量（用于提取可见文案）。"""
    out = list(text)
    i = 0
    n = len(text)
    while i < n:
        c = text[i]
        if c == "/" and i + 1 < n and text[i + 1] == "/":
            j = text.find("\n", i)
            if j == -1:
                j = n
            for k in range(i, j):
                out[k] = " "
            i = j
        elif c == "/" and i + 1 < n and text[i + 1] == "*":
            depth = 1
            j = i + 2
            while j < n and depth:
                if text.startswith("/*", j):
                    depth += 1
                    j += 2
                elif text.startswith("*/", j):
                    depth -= 1
                    j += 2
                else:
                    j += 1
            for k in range(i, min(j, n)):
                if out[k] != "\n":
                    out[k] = " "
            i = j
        elif c == '"':
            j = i + 1
            while j < n:
                if text[j] == "\\":
                    j += 2
                    continue
                if text[j] == '"':
                    j += 1
                    break
                j += 1
            i = j
        elif c == "'":
            m = _CHAR_LITERAL.match(text, i)
            i = m.end() if m else i + 1
        else:
            i += 1
    return "".join(out)


_STRING_LITERAL = re.compile(r'"((?:[^"\\]|\\.)*)"')


def _string_literals(text: str) -> list[tuple[int, str]]:
    """提取字符串字面量（保留行号）；`text` 应为去注释后的源码。"""
    starts = [0]
    for index, ch in enumerate(text):
        if ch == "\n":
            starts.append(index + 1)
    return [
        (bisect.bisect_right(starts, match.start()), match.group(1))
        for match in _STRING_LITERAL.finditer(text)
    ]


def _ui_web_files(root: Path) -> tuple[list[Path], list[Path]]:
    src_dir = root / UI_WEB_SRC_REL
    web_dir = root / UI_WEB_WEB_REL
    sources = sorted(src_dir.rglob("*.rs")) if src_dir.is_dir() else []
    assets = (
        sorted(path for path in web_dir.rglob("*") if path.is_file())
        if web_dir.is_dir()
        else []
    )
    return sources, assets


def audit_shell(
    root: Path, allowlist: tuple[AllowEntry, ...] | None = None
) -> AuditResult:
    """审计 ui-web 与 wasm-enabled ui 的壳/控件/e2e 门控。"""
    entries = SHELL_ALLOWLIST if allowlist is None else allowlist
    allowlist_errors: list[str] = []
    for entry in entries:
        if not entry.reason.strip():
            allowlist_errors.append(f"允许列表缺少 reason：{entry}")
        if not entry.task.strip():
            allowlist_errors.append(f"允许列表缺少 task：{entry}")

    raw_findings: list[Violation] = []
    files_scanned: list[str] = []

    # 1. wasm-enabled ui（模块集合；原生 app.rs 等不编译，不在集合内）。
    ui_files = _module_files(root, UI_SRC_REL, e2e=True)
    for rel in sorted(ui_files):
        file_path = f"{UI_SRC_REL}/{rel}"
        files_scanned.append(file_path)
        text = ui_files[rel].read_text(encoding="utf-8")
        projection = wasm_projection(text, e2e=True)
        projection_lines = projection.split("\n")
        scan = _strip_comments_strings(projection)
        hits: dict[tuple[int, str], str] = {}
        for line_no, line in enumerate(scan.split("\n"), start=1):
            for category, pattern in WASM_CODE_FORBIDDEN:
                if pattern.search(line):
                    hits.setdefault(
                        (line_no, category),
                        projection_lines[line_no - 1].strip()
                        if 0 < line_no <= len(projection_lines)
                        else line.strip(),
                    )
        cleaned = _strip_comments_only(projection)
        for line_no, literal in _string_literals(cleaned):
            for category, word in WASM_LABEL_FORBIDDEN:
                if word in literal:
                    hits.setdefault((line_no, category), f'"{literal[:120]}"')
        for (line_no, category), line_text in sorted(hits.items()):
            raw_findings.append(
                Violation(
                    file=file_path,
                    line=line_no,
                    category=category,
                    text=line_text,
                )
            )

    # 2. ui-web 源码 + web 资源（原文扫描）。
    sources, assets = _ui_web_files(root)
    for path in sources + assets:
        file_path = path.relative_to(root).as_posix()
        files_scanned.append(file_path)
        try:
            text = path.read_text(encoding="utf-8")
        except UnicodeDecodeError:
            continue
        hits = {}
        for line_no, line in enumerate(text.split("\n"), start=1):
            for category, word in UI_WEB_FORBIDDEN_WORDS:
                if word in line:
                    hits.setdefault((line_no, category), line.strip())
        for (line_no, category), line_text in sorted(hits.items()):
            raw_findings.append(
                Violation(
                    file=file_path,
                    line=line_no,
                    category=category,
                    text=line_text,
                )
            )

    # 3. e2e 钩子只能在 feature = "e2e" 下导出：默认（e2e=False）wasm 模块树不得含钩子。
    default_modules = _module_files(root, UI_WEB_SRC_REL, e2e=False)
    for rel in sorted(default_modules):
        text = default_modules[rel].read_text(encoding="utf-8")
        # 注释不随构建产物发布；钩子只能在代码/字符串字面量里，故去掉注释后检查。
        stripped = _strip_comments_only(text)
        for line_no, line in enumerate(stripped.split("\n"), start=1):
            if E2E_HOOK_NAME in line:
                raw_findings.append(
                    Violation(
                        file=f"{UI_WEB_SRC_REL}/{rel}",
                        line=line_no,
                        category="e2e-hook",
                        text=line.strip(),
                    )
                )

    raw_findings.sort(key=lambda v: (v.file, v.line, v.category))
    findings: list[Violation] = []
    allowed: list[tuple[Violation, AllowEntry]] = []
    used: set[int] = set()
    for violation in raw_findings:
        matched = False
        for index, entry in enumerate(entries):
            if (
                entry.file == violation.file
                and entry.category == violation.category
                and entry.contains in violation.text
            ):
                used.add(index)
                allowed.append((violation, entry))
                matched = True
                break
        if not matched:
            findings.append(violation)
    stale = [entry for index, entry in enumerate(entries) if index not in used]
    return AuditResult(
        findings=findings,
        allowed=allowed,
        stale_allowlist=stale,
        allowlist_errors=allowlist_errors,
        files_scanned=sorted(files_scanned),
    )


def _print_shell(result: AuditResult) -> None:
    print(f"[shell] 扫描 ui-web + wasm-enabled ui {len(result.files_scanned)} 个文件")
    for violation in result.findings:
        print(
            f"  {violation.file}:{violation.line}: [{violation.category}] {violation.text}"
        )
    for violation, entry in result.allowed:
        print(
            f"  ALLOWED {violation.file}:{violation.line} [{violation.category}] "
            f"task={entry.task} reason={entry.reason}"
        )
    for entry in result.stale_allowlist:
        print(f"  STALE-ALLOWLIST {entry}")
    for error in result.allowlist_errors:
        print(f"  ALLOWLIST-ERROR {error}")
    status = "PASS" if result.ok else "FAIL"
    print(
        f"RESULT: {status} (shell: 文件 {len(result.files_scanned)}，"
        f"未处理残留 {len(result.findings)}，已记录允许 {len(result.allowed)}，"
        f"允许列表未命中 {len(result.stale_allowlist)}，"
        f"允许列表错误 {len(result.allowlist_errors)})"
    )


# ===========================================================================
# 用户可见 Web 专属禁用词 + 单一 UI/复用基线审计
# ===========================================================================

# 用户可见文案禁词（注释/doc/测试/e2e/内部日志不参与扫描）。字符串按投影后的
# wasm 构建（e2e=False）提取；静态壳（ui-web/web、web/ 非 dist）去注释后扫描。
WEB_VISIBLE_LABEL_FORBIDDEN: tuple[str, ...] = (
    "Web 端",
    "Web端",
    "Web 版",
    "Web 不支持",
    "仅桌面生效",
    "仅限桌面",
    "浏览器端",
    "服务端不支持",
    "服务端不提供",
    "Web 适配器未安装",
    "非 ffprobe 原始输出",
)

WebLabelAllowEntry = AllowEntry


def _scan_label_literals(
    root: Path, crate_rel: str
) -> tuple[list[str], list[Violation]]:
    """提取 wasm 投影后的字符串字面量，检查用户可见禁词。"""
    files = _module_files(root, crate_rel, e2e=False)
    scanned: list[str] = []
    findings: list[Violation] = []
    for rel in sorted(files):
        path = files[rel]
        file_label = f"{crate_rel}/{rel}"
        scanned.append(file_label)
        text = path.read_text(encoding="utf-8")
        projected = wasm_projection(text, e2e=False)
        stripped = _strip_comments_only(projected)
        for line, literal in _string_literals(stripped):
            for phrase in WEB_VISIBLE_LABEL_FORBIDDEN:
                if phrase in literal:
                    findings.append(
                        Violation(
                            file=file_label,
                            line=line,
                            category="web-visible-label",
                            text=f"禁词「{phrase}」出现在可见字符串：{literal[:160]}",
                        )
                    )
                    break
    return scanned, findings


def _scan_static_web_labels(root: Path) -> tuple[list[str], list[Violation]]:
    """扫描 ui-web 静态壳与 web/ 源（排除构建产物 dist/dist-e2e）。"""
    scanned: list[str] = []
    findings: list[Violation] = []
    for base_rel in (UI_WEB_WEB_REL, "web"):
        base = root / base_rel
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*")):
            if not path.is_file():
                continue
            parts = set(path.relative_to(root).parts)
            if parts & {"dist", "dist-e2e", "node_modules", "target"}:
                continue
            rel = path.relative_to(root).as_posix()
            scanned.append(rel)
            raw = path.read_text(encoding="utf-8", errors="replace")
            if path.suffix in (".js", ".ts", ".css"):
                stripped = _strip_comments_only(raw)
            else:
                stripped = re.sub(r"<!--.*?-->", "", raw, flags=re.S)
            for phrase in WEB_VISIBLE_LABEL_FORBIDDEN:
                if phrase in stripped:
                    line = stripped.count("\n", 0, stripped.find(phrase)) + 1
                    findings.append(
                        Violation(
                            file=rel,
                            line=line,
                            category="web-visible-label",
                            text=f"禁词「{phrase}」出现在静态壳",
                        )
                    )
    return scanned, findings


def _filter_findings(
    findings: list[Violation], entries: tuple[AllowEntry, ...]
) -> tuple[list[Violation], list[tuple[Violation, AllowEntry]], list[AllowEntry]]:
    """按 file/category/contains 过滤发现项，返回 (未处理, 已允许, 未命中允许列表)。"""
    used: set[int] = set()
    remaining: list[Violation] = []
    allowed: list[tuple[Violation, AllowEntry]] = []
    for violation in findings:
        matched = False
        for index, entry in enumerate(entries):
            if (
                entry.file == violation.file
                and entry.category == violation.category
                and entry.contains in violation.text
            ):
                used.add(index)
                allowed.append((violation, entry))
                matched = True
                break
        if not matched:
            remaining.append(violation)
    stale = [entry for index, entry in enumerate(entries) if index not in used]
    return remaining, allowed, stale


def _allowlist_errors(entries: tuple[AllowEntry, ...]) -> list[str]:
    errors: list[str] = []
    for entry in entries:
        if not entry.reason.strip():
            errors.append(f"允许列表缺少 reason：{entry}")
        if not entry.task.strip():
            errors.append(f"允许列表缺少 task：{entry}")
    return errors


def audit_web_labels(
    root: Path, allowlist: tuple[AllowEntry, ...] | None = None
) -> AuditResult:
    """审计 wasm 编译的 UI/ui-web 用户可见字符串与静态壳的 Web 专属禁词。"""
    entries = WEB_VISIBLE_LABEL_ALLOWLIST if allowlist is None else allowlist
    errors = _allowlist_errors(entries)
    scanned: list[str] = []
    findings: list[Violation] = []
    for crate_rel in (UI_SRC_REL, UI_WEB_SRC_REL):
        files_scanned, hits = _scan_label_literals(root, crate_rel)
        scanned.extend(files_scanned)
        findings.extend(hits)
    static_scanned, static_hits = _scan_static_web_labels(root)
    scanned.extend(static_scanned)
    findings.extend(static_hits)
    remaining, allowed, stale = _filter_findings(findings, entries)
    return AuditResult(
        findings=remaining,
        allowed=allowed,
        stale_allowlist=stale,
        allowlist_errors=errors,
        files_scanned=sorted(set(scanned)),
    )


REACT_REMNANT_PATTERN = re.compile(
    r"react-dom|createRoot|ReactDOM|from\s+['\"]react['\"]|\bReact\s*[,=.(]"
)
PARALLEL_UI_PATTERN = re.compile(
    r"\begui::(?:Button|Frame|TextEdit|CentralPanel|SidePanel|TopBottomPanel|"
    r"RichText|Label|ComboBox|Window|ScrollArea|Margin|CornerRadius)\b|"
    r"\bui\.(?:add|add_enabled|add_enabled_ui|horizontal|vertical|horizontal_wrapped|"
    r"label|button|heading|separator|spinner|with_layout|allocate_\w+|menu_button|"
    r"selectable_label|scope)\s*\("
)
PRIVATE_BUTTON_PATTERN = re.compile(r"\b(?:egui::)?Button::new\s*\(")
# B 审查 finding：页面不得自行改写控件 widget visuals / 调用底层表面 helper；
# 统一走 widgets::surface_button / surface_menu_button / ButtonStyle / 共享组合控件。
# 必须跨行/多形式匹配：`let visuals = ui.visuals_mut(); visuals.widgets...`、
# `let style = ui.style_mut(); style.visuals.widgets...`、`ui.style_mut().visuals...`、
# `let mut visuals = ui.visuals().clone(); visuals.widgets...`、`style.visuals.widgets...`
# 以及裸变量 `s.widgets` 等写法；`style_mut().wrap_mode` 等非视觉赋值不误报。
PAGE_BUTTON_STYLE_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"\bvisuals_mut\s*\("),
    re.compile(
        r"\bstyle_mut\s*\(\s*\)(?:(?!;)[\s\S]){0,600}?\.(?:visuals|widgets)\b"
    ),
    re.compile(
        r"\bvisuals\s*\(\s*\)(?:(?!;)[\s\S]){0,600}?\.(?:visuals|widgets)\b"
    ),
    re.compile(r"\.visuals\s*\.\s*widgets\b"),
    re.compile(r"\bvisuals\s*\(\s*\)\s*\.\s*clone\s*\("),
    re.compile(r"\b[a-zA-Z_][a-zA-Z0-9_]*\s*\.\s*widgets\b"),
    re.compile(r"\bapply_button_surface_visuals\s*\(|\bapply_button_style\s*\("),
)


def _react_findings(root: Path) -> tuple[list[str], list[Violation]]:
    scanned: list[str] = []
    findings: list[Violation] = []
    bases = (root / "crates/ui-web/web", root / "web", root / "crates/ui-web/src")
    for base in bases:
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*")):
            if not path.is_file():
                continue
            parts = set(path.relative_to(root).parts)
            if parts & {"dist", "dist-e2e", "node_modules", "target"}:
                continue
            rel = path.relative_to(root).as_posix()
            scanned.append(rel)
            suffix = path.suffix.lower()
            text = path.read_text(encoding="utf-8", errors="replace")
            if suffix in (".jsx", ".tsx"):
                findings.append(
                    Violation(rel, 1, "react-remnant", f"React/JSX 源文件：{rel}")
                )
                continue
            if path.name == "package.json" and re.search(
                r'"(?:react|react-dom)"\s*:', text
            ):
                findings.append(
                    Violation(rel, 1, "react-remnant", "package.json 声明 React 依赖")
                )
            if suffix in (".js", ".html", ".ts"):
                stripped = _strip_comments_only(text)
                match = REACT_REMNANT_PATTERN.search(stripped)
                if match:
                    findings.append(
                        Violation(
                            rel,
                            stripped.count("\n", 0, match.start()) + 1,
                            "react-remnant",
                            f"React/平行 UI 残留：{match.group(0)}",
                        )
                    )
    return sorted(set(scanned)), findings


def _parallel_ui_findings(root: Path) -> tuple[list[str], list[Violation]]:
    files = _module_files(root, UI_WEB_SRC_REL, e2e=False)
    scanned: list[str] = []
    findings: list[Violation] = []
    for rel in sorted(files):
        path = files[rel]
        file_label = f"{UI_WEB_SRC_REL}/{rel}"
        scanned.append(file_label)
        text = path.read_text(encoding="utf-8")
        projected = wasm_projection(text, e2e=False)
        stripped = _strip_comments_strings(projected)
        for line_no, (scan_line, proj_line) in enumerate(
            zip(stripped.split("\n"), projected.split("\n")), start=1
        ):
            if PARALLEL_UI_PATTERN.search(scan_line):
                findings.append(
                    Violation(
                        file_label,
                        line_no,
                        "parallel-ui",
                        f"ui-web 中直接构造 egui UI：{proj_line.strip()[:200]}",
                    )
                )
                break
    return scanned, findings


def _private_button_findings(root: Path) -> tuple[list[str], list[Violation]]:
    files = _module_files(root, UI_SRC_REL, e2e=False)
    scanned: list[str] = []
    findings: list[Violation] = []
    for rel in sorted(files):
        if not rel.startswith("pages/"):
            continue
        path = files[rel]
        file_label = f"{UI_SRC_REL}/{rel}"
        scanned.append(file_label)
        text = path.read_text(encoding="utf-8")
        projected = wasm_projection(text, e2e=False)
        stripped = _strip_comments_strings(projected)
        for line_no, (scan_line, proj_line) in enumerate(
            zip(stripped.split("\n"), projected.split("\n")), start=1
        ):
            if PRIVATE_BUTTON_PATTERN.search(scan_line):
                findings.append(
                    Violation(
                        file_label,
                        line_no,
                        "private-button",
                        f"页面内直接构造 Button（应复用 widgets/components）：{proj_line.strip()[:200]}",
                    )
                )
                break
    return scanned, findings


def _page_button_style_findings(root: Path) -> tuple[list[str], list[Violation]]:
    """页面内手写控件样式（widget visuals / 底层表面 helper）扫描。

    跨行/多形式匹配：`visuals_mut()`（含变量中转）、`style_mut()` 后接
    `.visuals`/`.widgets`、`visuals()` 后接 `.visuals`/`.widgets`/`.clone()`、
    `x.visuals.widgets`、`x.widgets` 及底层按钮表面 helper。
    """
    files = _module_files(root, UI_SRC_REL, e2e=False)
    scanned: list[str] = []
    findings: list[Violation] = []
    for rel in sorted(files):
        if not rel.startswith("pages/"):
            continue
        path = files[rel]
        file_label = f"{UI_SRC_REL}/{rel}"
        scanned.append(file_label)
        text = path.read_text(encoding="utf-8")
        projected = wasm_projection(text, e2e=False)
        stripped = _strip_comments_strings(projected)
        for pattern in PAGE_BUTTON_STYLE_PATTERNS:
            match = pattern.search(stripped)
            if not match:
                continue
            line_no = stripped.count("\n", 0, match.start()) + 1
            proj_lines = projected.split("\n")
            proj_line = (
                proj_lines[line_no - 1].strip() if 0 < line_no <= len(proj_lines) else ""
            )
            findings.append(
                Violation(
                    file_label,
                    line_no,
                    "page-button-style",
                    f"页面内手写控件样式（应复用共享控件/ButtonStyle）：{proj_line[:200]}",
                )
            )
            break
    return scanned, findings


def _duplicate_notice_findings(root: Path) -> tuple[list[str], list[Violation]]:
    occurrences: dict[str, list[tuple[str, int]]] = {}
    scanned: list[str] = []
    for crate_rel in (UI_SRC_REL, UI_WEB_SRC_REL):
        files = _module_files(root, crate_rel, e2e=False)
        for rel in sorted(files):
            path = files[rel]
            file_label = f"{crate_rel}/{rel}"
            scanned.append(file_label)
            text = path.read_text(encoding="utf-8")
            projected = wasm_projection(text, e2e=False)
            stripped = _strip_comments_only(projected)
            for line, literal in _string_literals(stripped):
                if len(literal) >= 12 and re.search(r"[\u4e00-\u9fff]", literal):
                    occurrences.setdefault(literal, []).append((file_label, line))
    findings: list[Violation] = []
    for literal, locations in sorted(occurrences.items()):
        files = sorted({file for file, _ in locations})
        if len(files) > 1:
            first_file, first_line = sorted(locations)[0]
            findings.append(
                Violation(
                    first_file,
                    first_line,
                    "duplicate-notice",
                    f"重复可见字符串（{len(files)} 个文件）：{literal[:120]}",
                )
            )
    return scanned, findings


def audit_ui_reuse(
    root: Path, allowlist: tuple[AllowEntry, ...] | None = None
) -> AuditResult:
    """单一 UI/复用基线审计：React 残留、ui-web UI 构造、页面私造按钮、重复可见文案。"""
    entries = UI_REUSE_ALLOWLIST if allowlist is None else allowlist
    errors = _allowlist_errors(entries)
    scanned: list[str] = []
    findings: list[Violation] = []
    for scan in (
        _react_findings,
        _parallel_ui_findings,
        _private_button_findings,
        _page_button_style_findings,
        _duplicate_notice_findings,
    ):
        files_scanned, hits = scan(root)
        scanned.extend(files_scanned)
        findings.extend(hits)
    remaining, allowed, stale = _filter_findings(findings, entries)
    return AuditResult(
        findings=remaining,
        allowed=allowed,
        stale_allowlist=stale,
        allowlist_errors=errors,
        files_scanned=sorted(set(scanned)),
    )


def _print_web_labels(result: AuditResult) -> None:
    print(
        f"[web-labels] 扫描 wasm 编译 UI/ui-web 可见字符串与静态壳 "
        f"{len(result.files_scanned)} 个文件"
    )
    for violation in result.findings:
        print(
            f"  {violation.file}:{violation.line}: [{violation.category}] {violation.text}"
        )
    for violation, entry in result.allowed:
        print(
            f"  ALLOWED {violation.file}:{violation.line} [{violation.category}] "
            f"task={entry.task} reason={entry.reason}"
        )
    for entry in result.stale_allowlist:
        print(f"  STALE-ALLOWLIST {entry}")
    for error in result.allowlist_errors:
        print(f"  ALLOWLIST-ERROR {error}")
    status = "PASS" if result.ok else "FAIL"
    print(
        f"RESULT: {status} (web-labels: 文件 {len(result.files_scanned)}，"
        f"未处理残留 {len(result.findings)}，已记录允许 {len(result.allowed)}，"
        f"允许列表未命中 {len(result.stale_allowlist)}，"
        f"允许列表错误 {len(result.allowlist_errors)})"
    )


def _print_ui_reuse(result: AuditResult) -> None:
    print(f"[ui-reuse] 扫描 React/平行 UI/页面私造/重复文案 {len(result.files_scanned)} 个文件")
    for violation in result.findings:
        print(
            f"  {violation.file}:{violation.line}: [{violation.category}] {violation.text}"
        )
    for violation, entry in result.allowed:
        print(
            f"  ALLOWED {violation.file}:{violation.line} [{violation.category}] "
            f"task={entry.task} reason={entry.reason}"
        )
    for entry in result.stale_allowlist:
        print(f"  STALE-ALLOWLIST {entry}")
    for error in result.allowlist_errors:
        print(f"  ALLOWLIST-ERROR {error}")
    status = "PASS" if result.ok else "FAIL"
    print(
        f"RESULT: {status} (ui-reuse: 文件 {len(result.files_scanned)}，"
        f"未处理残留 {len(result.findings)}，已记录允许 {len(result.allowed)}，"
        f"允许列表未命中 {len(result.stale_allowlist)}，"
        f"允许列表错误 {len(result.allowlist_errors)})"
    )


# 真实仓库用户可见禁词允许列表：当前为空（已全部清理）。后续如确属内部日志/调试
# 字段等非用户可见用途，必须逐条登记原因与任务归属。
WEB_VISIBLE_LABEL_ALLOWLIST: tuple[AllowEntry, ...] = ()

# 单一 UI/复用允许列表（收紧后为空）：
# - ui-web 登录/检会话/顶栏已迁入共享 `ui::shell::web`，无平行 UI；
# - 页面按钮统一走 `widgets::surface_button` / `surface_menu_button` / `plain_button*`；
# - 重复可见文案统一走 `components::notice` 与 `state::batch_add_*` 共享 helper。
# 后续确需例外时必须逐条登记 reason/task。
UI_REUSE_ALLOWLIST: tuple[AllowEntry, ...] = ()


# ---- artifact audit -------------------------------------------------------

# 产物（HTML/JS/WASM）禁词：窗口/退出/停服控件文案。通用「退出程序」仅允许已登记的
# 历史帮助文案上下文（逐条登记）；「退出码」等其它历史文案不在此列表。
ARTIFACT_FORBIDDEN: tuple[tuple[str, str], ...] = (
    ("window-control", "最小化"),
    ("window-control", "最大化"),
    ("window-control", "关闭窗口"),
    ("window-control", "关闭应用"),
    ("window-control", "关闭程序"),
    ("quit-action", "确认退出"),
    ("exit-control", "退出程序"),
    ("exit-control", "退出应用"),
    ("exit-control", "退出登录"),
    ("exit-control", "停止服务"),
    ("exit-control", "停服"),
    ("exit-control", "结束服务"),
)


@dataclass(frozen=True)
class ArtifactAllowEntry:
    """产物历史文案放行：`word` 只允许出现在 `context` 短语内。"""

    word: str
    context: str
    reason: str
    task: str


ARTIFACT_ALLOWLIST: tuple[ArtifactAllowEntry, ...] = (
    ArtifactAllowEntry(
        word="退出程序",
        context="手动编辑前请退出程序",
        reason="预设自定义参数帮助文案（历史文案，非控件；随 core/ui 字符串编译进 wasm）",
        task="实现",
    ),
)

_SCRIPT_TAG = re.compile(r"<script\b([^>]*)>", re.IGNORECASE)


def audit_artifact(
    dist: Path,
    allowlist: tuple[ArtifactAllowEntry, ...] | None = None,
    expect_e2e: bool = False,
) -> AuditResult:
    """审计构建产物（dist）：必需资源、内联脚本、e2e 钩子门控与控件文案。"""
    entries = ARTIFACT_ALLOWLIST if allowlist is None else allowlist
    allowlist_errors: list[str] = []
    for entry in entries:
        if not entry.reason.strip():
            allowlist_errors.append(f"允许列表缺少 reason：{entry}")
        if not entry.task.strip():
            allowlist_errors.append(f"允许列表缺少 task：{entry}")

    findings: list[Violation] = []
    files_scanned: list[str] = []
    if not dist.is_dir():
        findings.append(
            Violation(file=str(dist), line=0, category="missing-dist", text="dist 目录不存在")
        )
        return AuditResult(
            findings=findings,
            allowed=[],
            stale_allowlist=[],
            allowlist_errors=allowlist_errors,
            files_scanned=[],
        )

    files = sorted(path for path in dist.rglob("*") if path.is_file())
    relative = [path.relative_to(dist).as_posix() for path in files]
    files_scanned = sorted(relative)

    index = dist / "index.html"
    if not index.is_file():
        findings.append(
            Violation(
                file="index.html",
                line=0,
                category="missing-asset",
                text="缺少 index.html",
            )
        )
    else:
        html = index.read_text(encoding="utf-8", errors="replace")
        for match in _SCRIPT_TAG.finditer(html):
            if "src=" not in match.group(1).lower():
                line = html.count("\n", 0, match.start()) + 1
                findings.append(
                    Violation(
                        file="index.html",
                        line=line,
                        category="inline-script",
                        text=match.group(0)[:120],
                    )
                )
    has_js = any(rel.startswith("assets/") and rel.endswith(".js") for rel in relative)
    has_wasm = any(
        rel.startswith("assets/") and rel.endswith(".wasm") for rel in relative
    )
    if not has_js:
        findings.append(
            Violation(
                file="assets",
                line=0,
                category="missing-asset",
                text="缺少 assets/*.js 入口",
            )
        )
    if not has_wasm:
        findings.append(
            Violation(
                file="assets",
                line=0,
                category="missing-asset",
                text="缺少 assets/**/*.wasm 产物",
            )
        )

    hook_count = 0
    for path, rel in zip(files, relative):
        if rel.endswith(".gz"):
            continue
        data = path.read_bytes()
        if rel.endswith(".wasm") and not data.startswith(b"\x00asm"):
            findings.append(
                Violation(
                    file=rel,
                    line=0,
                    category="bad-wasm",
                    text=".wasm 文件魔数不是 \\0asm",
                )
            )
        text = data.decode("utf-8", errors="ignore")
        hook_count += text.count(E2E_HOOK_NAME)
        for category, word in ARTIFACT_FORBIDDEN:
            count = text.count(word)
            if count == 0:
                continue
            # 已登记的历史文案上下文内允许出现；其余上下文一律失败。
            allowed_context = 0
            for entry in entries:
                if entry.word == word:
                    allowed_context += text.count(entry.context)
            if count > allowed_context:
                findings.append(
                    Violation(
                        file=rel,
                        line=1,
                        category=category,
                        text=f"禁词「{word}」出现 {count} 次（已登记上下文 {allowed_context} 次）",
                    )
                )

    if expect_e2e and hook_count == 0:
        findings.append(
            Violation(
                file="(dist)",
                line=0,
                category="missing-e2e-hook",
                text=f"e2e 产物缺少 {E2E_HOOK_NAME}",
            )
        )
    if not expect_e2e and hook_count > 0:
        findings.append(
            Violation(
                file="(dist)",
                line=0,
                category="e2e-hook",
                text=f"生产产物包含 e2e 钩子 {E2E_HOOK_NAME}（出现 {hook_count} 次）",
            )
        )

    return AuditResult(
        findings=findings,
        allowed=[],
        stale_allowlist=[],
        allowlist_errors=allowlist_errors,
        files_scanned=files_scanned,
    )


def _print_artifact(result: AuditResult, label: str, expect_e2e: bool) -> None:
    mode = "e2e" if expect_e2e else "production"
    print(
        f"[artifact] {mode} 产物审计 {len(result.files_scanned)} 个文件"
    )
    for violation in result.findings:
        print(
            f"  {violation.file}:{violation.line}: [{violation.category}] {violation.text}"
        )
    for error in result.allowlist_errors:
        print(f"  ALLOWLIST-ERROR {error}")
    status = "PASS" if result.ok else "FAIL"
    print(
        f"RESULT: {status} ({label}: 文件 {len(result.files_scanned)}，"
        f"未处理残留 {len(result.findings)}，"
        f"允许列表错误 {len(result.allowlist_errors)})"
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="WebUI 约束扫描（wasm 源/壳/产物审计）")
    parser.add_argument(
        "--wasm-source",
        action="store_true",
        help="运行 crates/ui + crates/core wasm 编译路径的本机调用残留审计",
    )
    parser.add_argument(
        "--shell",
        action="store_true",
        help="运行壳/控件审计（ui-web + wasm-enabled ui：窗口/退出/停服控件、ConfirmAction::Quit 入口、e2e 钩子门控）",
    )
    parser.add_argument(
        "--web-labels",
        action="store_true",
        help="运行用户可见禁用词审计（wasm 编译 UI/ui-web 字符串与静态壳）",
    )
    parser.add_argument(
        "--ui-reuse",
        action="store_true",
        help="运行单一 UI/复用基线审计（React/平行 UI/页面私造按钮/重复可见文案）",
    )
    parser.add_argument(
        "--artifact",
        metavar="DIR",
        help="运行生产产物审计（无 e2e 钩子、无窗口/退出/停服控件文案、无内联脚本）",
    )
    parser.add_argument(
        "--artifact-e2e",
        metavar="DIR",
        help="运行 e2e 产物审计（必须包含 e2e 钩子，其余同生产产物）",
    )
    parser.add_argument(
        "--all",
        action="store_true",
        help="运行 --wasm-source、--shell、--web-labels 与 --ui-reuse（不含产物审计）",
    )
    parser.add_argument(
        "--root",
        default=str(REPO_ROOT),
        help="仓库根目录（默认：脚本所在目录的上级）",
    )
    parser.add_argument(
        "--no-allowlist",
        action="store_true",
        help="忽略内置允许列表（夹具/外部树审计用；真实仓库审计不要使用）",
    )
    args = parser.parse_args(argv)
    root = Path(args.root).resolve()

    ran_any = False
    ok = True
    if args.wasm_source or args.all:
        ran_any = True
        allowlist = () if args.no_allowlist else WASM_SOURCE_ALLOWLIST
        result = audit_wasm_source(root, allowlist)
        _print_wasm_source(result)
        ok = ok and result.ok
    if args.shell or args.all:
        ran_any = True
        allowlist = () if args.no_allowlist else SHELL_ALLOWLIST
        result = audit_shell(root, allowlist)
        _print_shell(result)
        ok = ok and result.ok
    if args.web_labels or args.all:
        ran_any = True
        allowlist = () if args.no_allowlist else WEB_VISIBLE_LABEL_ALLOWLIST
        result = audit_web_labels(root, allowlist)
        _print_web_labels(result)
        ok = ok and result.ok
    if args.ui_reuse or args.all:
        ran_any = True
        allowlist = () if args.no_allowlist else UI_REUSE_ALLOWLIST
        result = audit_ui_reuse(root, allowlist)
        _print_ui_reuse(result)
        ok = ok and result.ok
    if args.artifact is not None:
        ran_any = True
        allowlist = () if args.no_allowlist else ARTIFACT_ALLOWLIST
        result = audit_artifact(Path(args.artifact).resolve(), allowlist, expect_e2e=False)
        _print_artifact(result, "artifact", expect_e2e=False)
        ok = ok and result.ok
    if args.artifact_e2e is not None:
        ran_any = True
        allowlist = () if args.no_allowlist else ARTIFACT_ALLOWLIST
        result = audit_artifact(
            Path(args.artifact_e2e).resolve(), allowlist, expect_e2e=True
        )
        _print_artifact(result, "artifact-e2e", expect_e2e=True)
        ok = ok and result.ok
    if not ran_any:
        parser.print_help()
        return 2
    return 0 if ok else 1

if __name__ == "__main__":
    sys.exit(main())
