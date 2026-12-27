#!/usr/bin/env python3
"""`scripts/check-webui-constraints.py` 的单元测试。

运行：python3 scripts/test_check_webui_constraints.py -v
"""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("check-webui-constraints.py")
REPO_ROOT = SCRIPT.resolve().parent.parent


def load_constraints_module():
    spec = importlib.util.spec_from_file_location("check_webui_constraints", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


cc = load_constraints_module()


class FixtureRoot:
    """创建最小 `crates/ui/src` 夹具树。"""

    def __init__(self, files: dict[str, str]):
        self._tmp = tempfile.TemporaryDirectory(prefix="webui-constraints-")
        self.root = Path(self._tmp.name)
        for rel, content in files.items():
            path = self.root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")

    def cleanup(self) -> None:
        self._tmp.cleanup()


def make_root(test: unittest.TestCase, files: dict[str, str]) -> Path:
    fixture = FixtureRoot(files)
    test.addCleanup(fixture.cleanup)
    return fixture.root


DIRTY_MODULE = """//! std::fs 注释不应被报告；字符串 "std::time::Instant" 同理。
use std::collections::BTreeMap;

#[cfg(not(target_arch = "wasm32"))]
pub fn native_only() {
    // 本机实现只在桌面编译。
    let _ = std::fs::read_to_string("/tmp/x");
    let _ = std::thread::Builder::new().spawn(|| {});
    let _ = std::process::Command::new("ffmpeg");
}

#[cfg(target_arch = "wasm32")]
pub fn web_only() {
    let _ = crate::time::Instant::now();
    let _ = crate::time::Duration::from_millis(1);
}

#[cfg(test)]
mod tests {
    #[test]
    fn tests_are_not_wasm_runtime() {
        let _ = std::time::Instant::now();
        let _ = std::fs::read("/tmp/x");
    }
}

pub fn bad_process() {
    let _ = std::process::Command::new("ffmpeg");
}

pub fn bad_fs_probe(path: &std::path::Path) -> bool {
    path.is_file()
}

pub fn bad_time() {
    let _ = std::time::Duration::from_millis(1);
}
"""


class WasmSourceAuditTest(unittest.TestCase):
    def test_cfg_expression_evaluator_handles_all_any_not(self) -> None:
        self.assertIs(cc.cfg_expr_eval('target_arch = "wasm32"'), True)
        self.assertIs(cc.cfg_expr_eval('not(target_arch = "wasm32")'), False)
        self.assertIs(cc.cfg_expr_eval("test"), False)
        self.assertIs(cc.cfg_expr_eval("not(test)"), True)
        self.assertIs(cc.cfg_expr_eval('target_os = "linux"'), False)
        self.assertIs(cc.cfg_expr_eval("unix"), False)
        self.assertIs(cc.cfg_expr_eval("windows"), False)
        self.assertIs(cc.cfg_expr_eval('feature = "e2e"'), True)
        self.assertIs(
            cc.cfg_expr_eval('any(target_arch = "wasm32", target_os = "linux")'), True
        )
        self.assertIs(
            cc.cfg_expr_eval('all(target_arch = "wasm32", target_os = "linux")'), False
        )
        self.assertIs(
            cc.cfg_expr_eval('all(not(target_arch = "wasm32"), target_os = "linux")'),
            False,
        )
        # 未知谓词保守按“参与编译”处理。
        self.assertIsNone(cc.cfg_expr_eval("some_unknown_cfg"))

    def test_reports_only_wasm_compiled_unprotected_calls(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": (
                    "pub mod dirty;\n"
                    '#[cfg(not(target_arch = "wasm32"))]\n'
                    "pub mod native_only;\n"
                    '#[cfg(test)]\n'
                    "mod test_only;\n"
                ),
                "crates/ui/src/dirty.rs": DIRTY_MODULE,
                "crates/ui/src/native_only.rs": (
                    "pub fn native() { let _ = std::time::Instant::now(); }\n"
                ),
                "crates/ui/src/test_only.rs": (
                    "pub fn test() { let _ = std::fs::read(\"/tmp/x\"); }\n"
                ),
            },
        )
        result = cc.audit_wasm_source(root, allowlist=())
        self.assertFalse(result.ok)
        self.assertEqual(
            result.files_scanned,
            ["crates/ui/src/dirty.rs", "crates/ui/src/lib.rs"],
            "只应扫描 wasm 编译模块（native/test 模块不参与；文件路径带 crate 前缀）",
        )
        found = [(v.line, v.category) for v in result.findings]
        # bad_process 行同时命中 local-process；bad_fs_probe 命中 local-fs-probe；
        # bad_time 命中 local-time。注释、字符串、native 块、test 模块均不报告。
        source_lines = DIRTY_MODULE.splitlines()
        expected_lines = {
            next(i for i, line in enumerate(source_lines, 1) if "bad_process" in line) + 1,
            next(i for i, line in enumerate(source_lines, 1) if "bad_fs_probe" in line) + 1,
            next(i for i, line in enumerate(source_lines, 1) if "bad_time" in line) + 1,
        }
        self.assertEqual({line for line, _ in found}, expected_lines)
        self.assertIn(
            (
                next(
                    i for i, line in enumerate(source_lines, 1) if "bad_fs_probe" in line
                )
                + 1,
                "local-fs-probe",
            ),
            found,
        )
        self.assertTrue(
            any(v.file == "crates/ui/src/dirty.rs" for v in result.findings),
            "违规应带 crates/ui/src 相对路径",
        )

    def test_cfg_test_blocks_and_test_attributes_are_not_scanned(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": (
                    "pub mod a;\n"
                    '#[cfg(test)]\n'
                    "mod tests {\n"
                    "    fn helper() { let _ = std::fs::read(\"/x\"); }\n"
                    "}\n"
                ),
                "crates/ui/src/a.rs": (
                    '#[cfg(not(target_arch = "wasm32"))]\n'
                    "fn desktop() { let _ = std::time::Instant::now(); }\n"
                    "#[test]\n"
                    "fn plain_test() { let _ = std::time::Instant::now(); }\n"
                    "pub fn ok() { let _ = crate::time::Duration::from_secs(1); }\n"
                ),
            },
        )
        result = cc.audit_wasm_source(root, allowlist=())
        self.assertTrue(result.ok, result)
        self.assertEqual(result.findings, [])

    def test_allowlist_requires_reason_and_task_and_must_match(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod a;\n",
                "crates/ui/src/a.rs": (
                    "pub fn bad() { let _ = std::time::Duration::from_millis(1); }\n"
                ),
            },
        )
        good = cc.AllowEntry(
            file="crates/ui/src/a.rs",
            category="local-time",
            contains="std::time::Duration",
            reason="测试夹具：说明原因",
            task="实现",
        )
        matched = cc.audit_wasm_source(root, allowlist=(good,))
        self.assertTrue(matched.ok, matched)
        self.assertEqual(len(matched.allowed), 1)
        self.assertEqual(matched.findings, [])

        missing_reason = cc.AllowEntry(
            file="crates/ui/src/a.rs",
            category="local-time",
            contains="std::time::Duration",
            reason="",
            task="实现",
        )
        missing_task = cc.AllowEntry(
            file="crates/ui/src/a.rs",
            category="local-time",
            contains="std::time::Duration",
            reason="有原因",
            task=" ",
        )
        for broken in (missing_reason, missing_task):
            result = cc.audit_wasm_source(root, allowlist=(broken,))
            self.assertFalse(result.ok)
            self.assertTrue(result.allowlist_errors)

        stale = cc.AllowEntry(
            file="crates/ui/src/a.rs",
            category="local-time",
            contains="not-present",
            reason="过期例外",
            task="实现",
        )
        stale_result = cc.audit_wasm_source(root, allowlist=(stale,))
        self.assertFalse(stale_result.ok)
        self.assertEqual(stale_result.stale_allowlist, [stale])
        self.assertEqual(len(stale_result.findings), 1)

    def test_cli_exit_code_and_repeatable_output(self) -> None:
        clean_root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod a;\n",
                "crates/ui/src/a.rs": "pub fn ok() { let _ = crate::time::Instant::now(); }\n",
            },
        )
        dirty_root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod a;\n",
                "crates/ui/src/a.rs": (
                    "pub fn bad() { let _ = std::path::Path::new(\"/x\").is_file(); }\n"
                ),
            },
        )
        clean = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--wasm-source",
                "--no-allowlist",
                "--root",
                str(clean_root),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)
        self.assertIn("RESULT: PASS", clean.stdout)
        first = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--wasm-source",
                "--no-allowlist",
                "--root",
                str(dirty_root),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        second = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--wasm-source",
                "--no-allowlist",
                "--root",
                str(dirty_root),
            ],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(first.returncode, 1)
        self.assertIn("RESULT: FAIL", first.stdout)
        self.assertIn("local-fs-probe", first.stdout)
        self.assertEqual(first.stdout, second.stdout, "审计输出应可重复（稳定顺序）")

    def test_real_ui_wasm_source_audit_passes(self) -> None:
        result = cc.audit_wasm_source(REPO_ROOT)
        self.assertTrue(
            result.ok,
            "crates/ui wasm 编译路径仍有未加 cfg 的本机调用：\n"
            + "\n".join(
                f"{v.file}:{v.line}: [{v.category}] {v.text}" for v in result.findings
            ),
        )
        # 真实仓库允许列表：UI 零例外；core 只允许时间入口 time.rs 的 std 类型转换
        # （single time entry）与非时间本机调用的转交项（带任务归属）。任何 UI / 其他 core
        # 文件的 local-time 命中都不允许。
        self.assertTrue(result.allowed, "core 转交项应出现在允许列表")
        local_time_allowed = [v for v, _ in result.allowed if v.category == "local-time"]
        self.assertTrue(local_time_allowed)
        self.assertTrue(
            all(v.file == "crates/core/src/time.rs" for v in local_time_allowed),
            "local-time 例外只允许出现在 core 时间入口",
        )
        self.assertFalse(
            [v for v, _ in result.allowed if v.file.startswith("crates/ui/")],
            "crates/ui wasm 编译路径不应有允许例外",
        )
        for _, entry in result.allowed:
            self.assertTrue(entry.task.strip(), entry)
            self.assertTrue(entry.reason.strip(), entry)
            self.assertTrue(entry.file.startswith("crates/core/src/"), entry)
        self.assertFalse(
            [v for v in result.findings if v.category == "local-time"],
            "crates/ui 与 crates/core 的 wasm 投影不应再有 std::time",
        )
        scanned = set(result.files_scanned)
        for expected in (
            "crates/ui/src/benchmark.rs",
            "crates/ui/src/file_picker.rs",
            "crates/ui/src/native_picker.rs",
            "crates/ui/src/pages/monitor.rs",
            "crates/ui/src/pages/prepare.rs",
            "crates/ui/src/pages/probe_page.rs",
            "crates/ui/src/pages/queue.rs",
            "crates/ui/src/pages/settings.rs",
            "crates/ui/src/pages/tools/quality.rs",
            "crates/ui/src/state.rs",
            "crates/ui/src/time.rs",
            "crates/ui/src/ui_layout.rs",
            "crates/ui/src/widgets.rs",
            "crates/core/src/preset/mod.rs",
            "crates/core/src/preset/io.rs",
            "crates/core/src/tools/mod.rs",
            "crates/core/src/tools/concat.rs",
            "crates/core/src/command/output.rs",
            "crates/core/src/queue/log.rs",
            "crates/core/src/time.rs",
            "crates/core/src/runtime.rs",
        ):
            self.assertIn(expected, scanned)
        for excluded in (
            "crates/ui/src/app.rs",
            "crates/ui/src/screenshot.rs",
            "crates/ui/src/layout_probe.rs",
            "crates/ui/src/pages/player.rs",
        ):
            self.assertNotIn(excluded, scanned)

    def test_native_picker_unavailable_on_wasm(self) -> None:
        source = (REPO_ROOT / "crates/ui/src/native_picker.rs").read_text(
            encoding="utf-8"
        )
        projection = cc.wasm_projection(source)
        scan = cc._strip_comments_strings(projection)
        # wasm 投影不得含任何本机调用（rfd/环境/FS/线程/进程）；选择器不可用由 browser 策略
        # 与 web 专属错误分支保证，真实行为由 ui 单测/集成测试覆盖。
        for forbidden in (
            "rfd::",
            "std::env",
            "std::fs",
            "std::thread",
            "std::process",
            "Command::new",
            "FilePicker::default_start_dir",
            "pick_paths_inner",
            "open_with_backend",
            "std::time",
        ):
            self.assertNotIn(forbidden, scan, f"native_picker wasm 投影不应含 {forbidden}")
        # 浏览器策略字段与判定（同一份纯函数在原生测试中用 browser=true 实际执行）。
        self.assertIn("pub fn browser() -> Self", projection)
        self.assertIn("if env.browser {", scan)
        self.assertIn("pub fn resolve_picker_backend", scan)
        self.assertIn("pub fn system_picker_available_for", scan)
        self.assertIn("pub fn picker_unavailable_error", scan)
        self.assertIn("fn pick_paths_with_env", scan)
        self.assertIn("fn open_with_env", projection)
        self.assertIn("无法打开系统文件选择器", projection)
        self.assertNotIn("Web 端不支持系统文件选择器", projection)
        # wasm 投影的 from_process 必须返回 browser 策略（不读环境/FS）。
        from_process = projection[projection.index("pub fn from_process") :][:700]
        self.assertIn("Self::browser()", from_process)
        self.assertNotIn("std::env", from_process)
        # pick_paths_with_env 在 browser 策略下最前面直接 None（不打开任何 picker）。
        pick = scan[scan.index("fn pick_paths_with_env") :][:900]
        self.assertIn("if env.browser", pick)
        self.assertIn("return None", pick)
        self.assertNotIn("FilePicker", pick)

    def test_grouped_use_imports_are_expanded(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod a;\n",
                "crates/ui/src/a.rs": (
                    "use std::{fs, time::{Duration, Instant}, process::Command, thread, env};\n"
                    "use std::io::{stdout, BufReader};\n"
                    "use rfd::{FileDialog};\n"
                    "use ffmpegfreeui_rs_platform::monitor::{Monitor, detect_cpu_groups};\n"
                    "pub fn f() { let _ = Duration::from_millis(1); }\n"
                ),
            },
        )
        result = cc.audit_wasm_source(root, allowlist=())
        by_line: dict[int, set[str]] = {}
        for v in result.findings:
            by_line.setdefault(v.line, set()).add(v.category)
        self.assertEqual(
            by_line.get(1),
            {
                "local-fs",
                "local-time",
                "local-process",
                "local-thread",
                "local-env",
            },
            result.findings,
        )
        self.assertEqual(by_line.get(2), {"local-fs-api"})
        self.assertEqual(by_line.get(3), {"rfd"})
        self.assertEqual(by_line.get(4), {"platform-sampling"})
        self.assertNotIn(5, by_line, "分组导入的安全常量/类型不应被误报")

    def test_grouped_use_multiline_nested_and_aliases(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod a;\n",
                "crates/ui/src/a.rs": (
                    "use std::{\n"
                    "    collections::BTreeMap,\n"
                    "    sync::Arc,\n"
                    "    time::{\n"
                    "        self as clock,\n"
                    "        SystemTime,\n"
                    "    },\n"
                    "};\n"
                    "use std as root;\n"
                    "use rfd as dialog;\n"
                    "pub fn safe() { let _ = BTreeMap::<u8, u8>::new(); let _ = Arc::new(1); }\n"
                    "pub fn bad() {\n"
                    "    let _ = clock::Instant::now();\n"
                    "    let _ = root::env::var(\"X\");\n"
                    "    let _ = dialog::FileDialog::new();\n"
                    "}\n"
                ),
            },
        )
        result = cc.audit_wasm_source(root, allowlist=())
        found = {(v.line, v.category) for v in result.findings}
        self.assertIn((1, "local-time"), found, "嵌套分组 use 的 time 必须展开命中")
        # 单纯 `use std as root;` 不是本机调用；其别名使用 root::env 在第 14 行命中。
        self.assertIn((10, "rfd"), found)
        self.assertIn((13, "local-time"), found, "别名 clock:: 使用必须命中")
        self.assertIn((14, "local-env"), found, "别名 root::env 使用必须命中")
        self.assertIn((15, "rfd"), found, "别名 dialog:: 使用必须命中")
        self.assertNotIn((11, "local-fs"), found)

    def test_core_wasm_source_is_audited_for_time(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod a;\n",
                "crates/ui/src/a.rs": "pub fn ok() { let _ = crate::time::Instant::now(); }\n",
                "crates/core/src/lib.rs": "pub mod preset;\n",
                "crates/core/src/preset.rs": (
                    "use std::{time::SystemTime, fs};\n"
                    "pub fn now() { let _ = SystemTime::now(); }\n"
                    "pub fn read() { let _ = std::fs::read(\"/x\"); }\n"
                ),
            },
        )
        result = cc.audit_wasm_source(root, allowlist=())
        found = {(v.file, v.line, v.category) for v in result.findings}
        self.assertIn(("crates/core/src/preset.rs", 1, "local-time"), found)
        self.assertIn(("crates/core/src/preset.rs", 1, "local-fs"), found)
        self.assertIn(("crates/core/src/preset.rs", 3, "local-fs"), found)
        self.assertIn("crates/core/src/lib.rs", result.files_scanned)
        self.assertIn("crates/core/src/preset.rs", result.files_scanned)

    def test_allowlist_cannot_hide_local_time_in_core(self) -> None:
        # 允许列表按 file/category 匹配；local-time 在真实仓库允许列表中必须不存在
        # （真实仓库审计测试另行断言）。夹具默认无允许列表时 local-time 必须失败。
        root = make_root(
            self,
            {
                "crates/core/src/lib.rs": "pub mod a;\n",
                "crates/core/src/a.rs": (
                    "pub fn now() { let _ = std::time::SystemTime::now(); }\n"
                ),
            },
        )
        result = cc.audit_wasm_source(root, allowlist=())
        self.assertFalse(result.ok)
        self.assertEqual(
            [(v.line, v.category) for v in result.findings], [(1, "local-time")]
        )


class ShellAuditTest(unittest.TestCase):
    """ui-web 与 wasm-enabled ui 的壳/控件/产物审计。"""

    def test_wasm_projection_can_exclude_e2e_feature(self) -> None:
        self.assertIs(cc.cfg_expr_eval('feature = "e2e"'), True)
        self.assertIs(cc.cfg_expr_eval('feature = "e2e"', e2e=False), False)
        self.assertIs(cc.cfg_expr_eval('not(feature = "e2e")', e2e=False), True)
        source = (
            '#[cfg(all(feature = "e2e", target_arch = "wasm32"))]\n'
            'mod hook;\n'
            'pub const DEFAULT: &str = "default";\n'
        )
        self.assertNotIn("mod hook", cc.wasm_projection(source, e2e=False))
        self.assertIn("mod hook", cc.wasm_projection(source))

    def test_shell_audit_flags_quit_action_window_controls_and_exit_words(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod shell;\n",
                "crates/ui/src/shell/mod.rs": "pub fn ok() {}\n",
                "crates/ui-web/src/lib.rs": (
                    "fn quit() { let _ = ConfirmAction::Quit; }\n"
                    "fn stop() { let _ = \"停止服务\"; }\n"
                    "fn min() { let _ = \"最小化\"; }\n"
                    "// 退出程序\n"
                    "fn ok() { let _ = \"退出码\"; }\n"
                ),
            },
        )
        result = cc.audit_shell(root, allowlist=())
        self.assertFalse(result.ok)
        categories = {violation.category for violation in result.findings}
        self.assertIn("quit-action", categories)
        self.assertIn("exit-control", categories)
        self.assertIn("window-control", categories)
        # 文件与行号必须可定位，输出稳定。
        hits = [(v.file, v.category) for v in result.findings]
        self.assertIn(("crates/ui-web/src/lib.rs", "quit-action"), hits)
        self.assertIn(("crates/ui-web/src/lib.rs", "window-control"), hits)

    def test_shell_audit_flags_window_controls_in_wasm_enabled_ui(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod shell;\npub mod native;\n",
                "crates/ui/src/shell/mod.rs": (
                    "pub fn bad(ui: &mut Ui) { ui.ctx().send_viewport_cmd("
                    "ViewportCommand::Minimize); let _ = \"最小化\"; }\n"
                    "// 注释里的「停止服务」不属于可见控件，不报告。\n"
                ),
                "crates/ui/src/native.rs": (
                    "#[cfg(not(target_arch = \"wasm32\"))]\n"
                    "pub fn desktop() { let _ = ConfirmAction::Quit; let _ = \"退出程序\"; }\n"
                ),
                "crates/ui-web/src/lib.rs": "pub fn ok() {}\n",
            },
        )
        result = cc.audit_shell(root, allowlist=())
        self.assertFalse(result.ok)
        violations = [(v.file, v.category) for v in result.findings]
        self.assertIn(("crates/ui/src/shell/mod.rs", "window-control"), violations)
        self.assertTrue(
            all(v.file != "crates/ui/src/native.rs" for v in result.findings),
            "非 wasm 编译的桌面代码不参与 wasm-enabled ui 审计："
            f"{[(v.file, v.category) for v in result.findings]}",
        )

    def test_shell_audit_flags_e2e_hook_in_default_build(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod shell;\n",
                "crates/ui/src/shell/mod.rs": "pub fn ok() {}\n",
                "crates/ui-web/src/lib.rs": (
                    "mod e2e;\n"
                    '#[cfg(all(feature = "e2e", target_arch = "wasm32"))]\n'
                    "mod gated;\n"
                ),
                "crates/ui-web/src/e2e.rs": (
                    'pub fn hook() { let _ = "__ffmpegfreeuiE2E"; }\n'
                ),
                "crates/ui-web/src/gated.rs": (
                    'pub fn hook() { let _ = "__ffmpegfreeuiE2E"; }\n'
                ),
            },
        )
        result = cc.audit_shell(root, allowlist=())
        self.assertFalse(result.ok)
        hook_hits = [v for v in result.findings if v.category == "e2e-hook"]
        self.assertEqual(
            [v.file for v in hook_hits],
            ["crates/ui-web/src/e2e.rs"],
            "只有未受 feature 门控的 e2e 钩子字符串应被报告",
        )

    def test_shell_audit_allowlist_requires_reason_and_must_match(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod shell;\n",
                "crates/ui/src/shell/mod.rs": "pub fn ok() {}\n",
                "crates/ui-web/src/lib.rs": 'pub fn msg() -> &\'static str { "退出码" }\n',
            },
        )
        entry = cc.ShellAllowEntry(
            file="crates/ui-web/src/lib.rs",
            category="exit-control",
            contains="退出码",
            reason="ffmpeg 退出码（历史文案，非控件）",
            task="实现",
        )
        allowed = cc.audit_shell(root, allowlist=(entry,))
        self.assertTrue(allowed.ok, [(v.file, v.category) for v in allowed.findings])
        self.assertEqual(len(allowed.allowed), 1)
        stale = cc.audit_shell(
            root,
            allowlist=(
                cc.ShellAllowEntry(
                    file="crates/ui-web/src/lib.rs",
                    category="exit-control",
                    contains="不存在",
                    reason="过期条目",
                    task="实现",
                ),
            ),
        )
        self.assertFalse(stale.ok)
        self.assertEqual(len(stale.stale_allowlist), 1)
        missing_reason = cc.audit_shell(
            root,
            allowlist=(
                cc.ShellAllowEntry(
                    file="crates/ui-web/src/lib.rs",
                    category="exit-control",
                    contains="退出码",
                    reason="",
                    task="实现",
                ),
            ),
        )
        self.assertFalse(missing_reason.ok)
        self.assertTrue(missing_reason.allowlist_errors)

    def test_real_shell_audit_passes(self) -> None:
        result = cc.audit_shell(REPO_ROOT)
        self.assertTrue(
            result.ok,
            "ui-web / wasm-enabled ui 仍含窗口/退出/停服控件或未门控 e2e 钩子：\n"
            + "\n".join(
                f"{v.file}:{v.line}: [{v.category}] {v.text}"
                for v in result.findings
            )
            + "\nSTALE: "
            + ", ".join(repr(entry) for entry in result.stale_allowlist),
        )
        for _, entry in result.allowed:
            self.assertTrue(entry.reason.strip(), entry)
            self.assertTrue(entry.task.strip(), entry)
        scanned = set(result.files_scanned)
        self.assertIn("crates/ui-web/src/lib.rs", scanned)
        self.assertIn("crates/ui-web/src/shell.rs", scanned)
        self.assertIn("crates/ui-web/web/app.js", scanned)
        self.assertIn("crates/ui/src/shell/nav.rs", scanned)
        self.assertIn("crates/ui/src/shell/overlays.rs", scanned)
        self.assertNotIn("crates/ui/src/app.rs", scanned)


class ArtifactAuditTest(unittest.TestCase):
    """生产/ e2e 产物审计。"""

    def _make_dist(self, test: unittest.TestCase, files: dict[str, bytes]) -> Path:
        root = make_root(test, {})
        dist = root / "dist"
        for rel, content in files.items():
            path = dist / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
        return dist

    def _good_files(self) -> dict[str, bytes]:
        return {
            "index.html": b'<!doctype html><script src="/assets/app.js"></script>',
            "assets/app.js": b"console.log('ok');",
            "assets/pkg/app.wasm": b"\x00asm\x01\x00\x00\x00",
        }

    def test_artifact_audit_accepts_clean_production_dist(self) -> None:
        dist = self._make_dist(self, self._good_files())
        result = cc.audit_artifact(dist)
        self.assertTrue(result.ok, [(v.file, v.category) for v in result.findings])

    def test_artifact_audit_rejects_e2e_hook_and_control_labels(self) -> None:
        files = self._good_files()
        files["assets/app.js"] = b'window.__ffmpegfreeuiE2E = {};'
        files["assets/pkg/app.wasm"] = b"\x00asm\x01\x00\x00\x00" + "最小化".encode()
        dist = self._make_dist(self, files)
        result = cc.audit_artifact(dist)
        self.assertFalse(result.ok)
        categories = {v.category for v in result.findings}
        self.assertIn("e2e-hook", categories)
        self.assertIn("window-control", categories)

    def test_artifact_audit_requires_e2e_hook_in_e2e_dist(self) -> None:
        dist = self._make_dist(self, self._good_files())
        missing = cc.audit_artifact(dist, expect_e2e=True)
        self.assertFalse(missing.ok)
        self.assertIn("missing-e2e-hook", {v.category for v in missing.findings})
        files = self._good_files()
        files["assets/pkg/app.wasm"] = (
            b"\x00asm\x01\x00\x00\x00" + b"__ffmpegfreeuiE2E"
        )
        e2e_dist = self._make_dist(self, files)
        present = cc.audit_artifact(e2e_dist, expect_e2e=True)
        self.assertTrue(present.ok, [(v.file, v.category) for v in present.findings])

    def test_artifact_audit_flags_inline_script_and_missing_files(self) -> None:
        files = self._good_files()
        files["index.html"] = b'<!doctype html><script>alert("x")</script>'
        dist = self._make_dist(self, files)
        result = cc.audit_artifact(dist)
        self.assertFalse(result.ok)
        self.assertIn("inline-script", {v.category for v in result.findings})

        empty = self._make_dist(self, {"index.html": b"<html></html>"})
        result = cc.audit_artifact(empty)
        self.assertFalse(result.ok)
        self.assertIn("missing-asset", {v.category for v in result.findings})

    def test_artifact_audit_allows_historical_help_text_context(self) -> None:
        files = self._good_files()
        files["assets/pkg/app.wasm"] = (
            b"\x00asm\x01\x00\x00\x00" + "手动编辑前请退出程序".encode()
        )
        dist = self._make_dist(self, files)
        # 默认允许列表只放行该历史帮助文案上下文（逐条登记）。
        result = cc.audit_artifact(dist)
        self.assertTrue(result.ok, [(v.file, v.category) for v in result.findings])
        # 同一禁词出现在其它上下文时仍必须失败。
        files["assets/pkg/app.wasm"] = (
            b"\x00asm\x01\x00\x00\x00" + "退出程序".encode()
        )
        bad = self._make_dist(self, files)
        result = cc.audit_artifact(bad)
        self.assertFalse(result.ok)
        self.assertIn("exit-control", {v.category for v in result.findings})


class WebLabelsAuditTest(unittest.TestCase):
    """用户可见 Web 专属禁用词扫描与 allowlist。"""

    def test_web_visible_labels_rejects_banned_phrases(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod dirty;\n",
                "crates/ui/src/dirty.rs": (
                    'pub const BAD: &str = "Web 端不支持保存到本机";\n'
                    'pub const BAD2: &str = "仅桌面生效";\n'
                ),
                "crates/ui-web/src/lib.rs": (
                    '#[cfg(target_arch = "wasm32")]\n'
                    'pub const BAD: &str = "Web 适配器未安装：队列桥";\n'
                ),
                "crates/ui-web/web/index.html": (
                    '<div>浏览器端提示</div><script src="/app.js"></script>'
                ),
            },
        )
        result = cc.audit_web_labels(root, allowlist=())
        self.assertFalse(result.ok)
        self.assertTrue(result.findings)
        self.assertTrue(all(v.category == "web-visible-label" for v in result.findings))
        text = "\n".join(v.text for v in result.findings)
        for phrase in ("Web 端", "仅桌面生效", "Web 适配器未安装", "浏览器端"):
            self.assertIn(phrase, text)
        self.assertIn("crates/ui/src/dirty.rs", {v.file for v in result.findings})
        self.assertIn("crates/ui-web/web/index.html", {v.file for v in result.findings})

    def test_allow_comments_debug_and_e2e_fields(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod a;\n",
                "crates/ui/src/a.rs": (
                    '// 注释里的 Web 端/仅桌面生效 不算用户可见文案\n'
                    '/// doc 注释里的 Web 适配器未安装\n'
                    'pub const OK: &str = "正在读取媒体信息…";\n'
                    '#[cfg(feature = "e2e")]\n'
                    'pub const E2E: &str = "Web 端 e2e 调试字段";\n'
                    '#[cfg(test)]\n'
                    'mod tests { const T: &str = "Web 端测试断言"; }\n'
                    '#[cfg(not(target_arch = "wasm32"))]\n'
                    'pub const NATIVE: &str = "Web 端原生分支不参与 wasm 文案审计";\n'
                ),
                "crates/ui-web/src/lib.rs": (
                    '#[cfg(target_arch = "wasm32")]\n'
                    'pub const OK: &str = "正在加载目录…";\n'
                ),
                "crates/ui-web/web/app.js": (
                    '// Web 端注释不应命中\n'
                    'console.log("ok");\n'
                ),
            },
        )
        result = cc.audit_web_labels(root, allowlist=())
        self.assertTrue(result.ok, result)
        self.assertEqual(result.findings, [])

    def test_web_labels_allowlist_requires_reason_and_must_match(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod a;\n",
                "crates/ui/src/a.rs": 'pub const BAD: &str = "仅桌面生效";\n',
            },
        )
        good = cc.AllowEntry(
            file="crates/ui/src/a.rs",
            category="web-visible-label",
            contains="仅桌面生效",
            reason="测试夹具：内部调试字段",
            task="实现",
        )
        allowed = cc.audit_web_labels(root, allowlist=(good,))
        self.assertTrue(allowed.ok, allowed)
        self.assertEqual(len(allowed.allowed), 1)
        missing_reason = cc.AllowEntry(
            file="crates/ui/src/a.rs",
            category="web-visible-label",
            contains="仅桌面生效",
            reason="",
            task="实现",
        )
        bad = cc.audit_web_labels(root, allowlist=(missing_reason,))
        self.assertFalse(bad.ok)
        self.assertTrue(bad.allowlist_errors)

    def test_real_web_label_audit_passes(self) -> None:
        result = cc.audit_web_labels(REPO_ROOT)
        self.assertTrue(
            result.ok,
            "wasm 编译 UI/ui-web 或静态壳仍含用户可见 Web 专属禁词：\n"
            + "\n".join(
                f"{v.file}:{v.line}: [{v.category}] {v.text}" for v in result.findings
            ),
        )
        self.assertIn("crates/ui/src/pages/settings.rs", result.files_scanned)
        self.assertIn("crates/ui-web/src/shell.rs", result.files_scanned)
        self.assertIn("crates/ui-web/web/index.html", result.files_scanned)


class UiReuseAuditTest(unittest.TestCase):
    """React/平行 UI/页面私造按钮/重复可见文案基线。"""

    def test_check_webui_constraints_scans_react_remnants(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui-web/web/App.tsx": 'import React from "react";\n',
                "crates/ui-web/web/app.js": "console.log('ok');\n",
            },
        )
        result = cc.audit_ui_reuse(root, allowlist=())
        self.assertFalse(result.ok)
        cats = {(v.file, v.category) for v in result.findings}
        self.assertIn(("crates/ui-web/web/App.tsx", "react-remnant"), cats)

        clean = make_root(
            self,
            {
                "crates/ui-web/web/index.html": "<!doctype html><div>ok</div>",
                "crates/ui-web/web/app.js": "// react-dom 注释不应命中\nconsole.log('ok');\n",
            },
        )
        ok = cc.audit_ui_reuse(clean, allowlist=())
        self.assertTrue(ok.ok, ok)

    def test_scans_ui_web_for_parallel_ui_controls(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui-web/src/lib.rs": (
                    '#[cfg(target_arch = "wasm32")]\n'
                    "pub mod shell;\n"
                ),
                "crates/ui-web/src/shell.rs": (
                    "pub fn draw(ui: &mut egui::Ui) { ui.label(\"x\"); }\n"
                ),
            },
        )
        result = cc.audit_ui_reuse(root, allowlist=())
        self.assertFalse(result.ok)
        self.assertIn("parallel-ui", {v.category for v in result.findings})

        allow = cc.AllowEntry(
            file="crates/ui-web/src/shell.rs",
            category="parallel-ui",
            contains="",
            reason="14b-C 迁移前暂留",
            task="实现",
        )
        allowed = cc.audit_ui_reuse(root, allowlist=(allow,))
        self.assertTrue(allowed.ok, allowed)
        self.assertEqual(len(allowed.allowed), 1)

    def test_scans_duplicate_button_styles_and_private_widgets(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod pages;\n",
                "crates/ui/src/pages/mod.rs": "pub mod demo;\n",
                "crates/ui/src/pages/demo.rs": (
                    "pub fn b(ui: &mut egui::Ui) {\n"
                    "    let _ = ui.add(egui::Button::new(\"x\"));\n"
                    "}\n"
                ),
            },
        )
        result = cc.audit_ui_reuse(root, allowlist=())
        self.assertFalse(result.ok)
        self.assertIn("private-button", {v.category for v in result.findings})

        allow = cc.AllowEntry(
            file="crates/ui/src/pages/demo.rs",
            category="private-button",
            contains="",
            reason="14b-C 抽取共享控件前暂留",
            task="实现",
        )
        allowed = cc.audit_ui_reuse(root, allowlist=(allow,))
        self.assertTrue(allowed.ok, allowed)

    def test_scans_page_local_button_style_overrides(self) -> None:
        # B 审查 finding：页面不得手写按钮 widget visuals；必须复用共享按钮样式。
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod pages;\n",
                "crates/ui/src/pages/mod.rs": "pub mod styled;\n",
                "crates/ui/src/pages/styled.rs": (
                    "pub fn style(ui: &mut egui::Ui) {\n"
                    "    ui.visuals_mut().widgets.inactive.weak_bg_fill = egui::Color32::RED;\n"
                    "}\n"
                ),
            },
        )
        result = cc.audit_ui_reuse(root, allowlist=())
        self.assertFalse(result.ok)
        self.assertIn("page-button-style", {v.category for v in result.findings})

        allow = cc.AllowEntry(
            file="crates/ui/src/pages/styled.rs",
            category="page-button-style",
            contains="",
            reason="14b-C：旧页面样式迁移前暂留",
            task="实现",
        )
        allowed = cc.audit_ui_reuse(root, allowlist=(allow,))
        self.assertTrue(allowed.ok, allowed)

    def test_page_style_scan_matches_multiline_and_alternative_forms(self) -> None:
        # 审查回归：单行 `visuals_mut().widgets` 之外，变量中转/跨行/style_mut/
        # visuals().clone()/closure 内 style.visuals.widgets 也必须命中。
        cases = {
            "multiline_visuals_var.py": (
                "pub fn style(ui: &mut egui::Ui) {\n"
                "    let visuals = ui.visuals_mut();\n"
                "\n"
                "    let widgets = &mut visuals.widgets;\n"
                "    widgets.inactive.weak_bg_fill = egui::Color32::RED;\n"
                "}\n"
            ),
            "style_mut_multiline.py": (
                "pub fn style(ui: &mut egui::Ui) {\n"
                "    let style = ui.style_mut();\n"
                "\n"
                "    style.visuals.widgets.inactive.weak_bg_fill = egui::Color32::RED;\n"
                "}\n"
            ),
            "visuals_clone.py": (
                "pub fn style(ui: &mut egui::Ui) {\n"
                "    let mut visuals = ui.visuals().clone();\n"
                "    visuals.widgets.inactive.weak_bg_fill = egui::Color32::RED;\n"
                "}\n"
            ),
            "style_closure.py": (
                "pub fn style() {\n"
                "    let config = MenuConfig::new().style(move |style: &mut egui::Style| {\n"
                "        let widgets = &mut style.visuals.widgets;\n"
                "        widgets.hovered.weak_bg_fill = egui::Color32::RED;\n"
                "    });\n"
                "}\n"
            ),
            "style_widgets_var.py": (
                "pub fn style(ui: &mut egui::Ui) {\n"
                "    let s = ui.style_mut();\n"
                "    let widgets = &mut s.widgets;\n"
                "    widgets.inactive.weak_bg_fill = egui::Color32::RED;\n"
                "}\n"
            ),
        }
        for name, source in cases.items():
            with self.subTest(case=name):
                root = make_root(
                    self,
                    {
                        "crates/ui/src/lib.rs": "pub mod pages;\n",
                        "crates/ui/src/pages/mod.rs": "pub mod styled;\n",
                        "crates/ui/src/pages/styled.rs": source,
                    },
                )
                result = cc.audit_ui_reuse(root, allowlist=())
                self.assertFalse(result.ok, f"{name} 应被 page-button-style 命中")
                self.assertIn(
                    "page-button-style", {v.category for v in result.findings}, name
                )

        # 非视觉赋值（wrap_mode）/只读 visuals 不应误报；字符串/注释不参与。
        clean = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod pages;\n",
                "crates/ui/src/pages/mod.rs": "pub mod styled;\n",
                "crates/ui/src/pages/styled.rs": (
                    "pub fn style(ui: &mut egui::Ui) {\n"
                    "    // ui.visuals_mut().widgets.inactive.weak_bg_fill = ...;\n"
                    "    let _ = \"ui.style_mut().visuals.widgets\";\n"
                    "    ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);\n"
                    "    let _ = ui.visuals().window_stroke.width;\n"
                    "}\n"
                ),
            },
        )
        ok = cc.audit_ui_reuse(clean, allowlist=())
        self.assertTrue(ok.ok, ok)

    def test_scans_duplicate_notice_and_error_strings(self) -> None:
        root = make_root(
            self,
            {
                "crates/ui/src/lib.rs": "pub mod a;\npub mod b;\n",
                "crates/ui/src/a.rs": 'pub const A: &str = "这是一条重复的提示文案内容";\n',
                "crates/ui/src/b.rs": 'pub const B: &str = "这是一条重复的提示文案内容";\n',
            },
        )
        result = cc.audit_ui_reuse(root, allowlist=())
        self.assertFalse(result.ok)
        dup = [v for v in result.findings if v.category == "duplicate-notice"]
        self.assertEqual(len(dup), 1)
        self.assertIn("2 个文件", dup[0].text)

    def test_real_ui_reuse_audit_passes(self) -> None:
        result = cc.audit_ui_reuse(REPO_ROOT)
        self.assertTrue(
            result.ok,
            "单一 UI/复用基线出现未登记项：\n"
            + "\n".join(
                f"{v.file}:{v.line}: [{v.category}] {v.text}" for v in result.findings
            ),
        )
        for _, entry in result.allowed:
            self.assertTrue(entry.reason.strip(), entry)
            self.assertTrue(entry.task.strip(), entry)
        self.assertEqual(
            result.allowed,
            [],
            "14b-C 完成后 --ui-reuse 不应再有允许项（如保留需逐项理由）",
        )
        self.assertIn(
            "crates/ui-web/src/shell.rs",
            result.files_scanned,
            "ui-web shell 仍应被扫描（迁移后应无 egui UI 构造）",
        )
        self.assertIn(
            "crates/ui/src/shell/web.rs",
            result.files_scanned,
            "共享 Web 壳应被扫描",
        )


if __name__ == "__main__":
    unittest.main(verbosity=2)
