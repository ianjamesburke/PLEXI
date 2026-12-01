"""A plugin exception reaches the host as one structured error report:
`fatal_error` when it ends the plugin, `plugin_error` when the plugin outlives
it (test_plugin_survives_error.py owns which is which).

Stint 1328: the runtime used to die with a raw CPython traceback on stderr, so
every surface that reported it led with "plugin exited before responding" and
left the plugin's own exception at the bottom, with guest mount paths. These
tests pin the structured message for the five misuse probes the plugin gauntlet
ran, plus import failures.
"""

import json
import os
import subprocess
import sys
import textwrap
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[3]
SDK_PATH = str(REPO_ROOT / "sdk" / "python")

_GOOD_INIT = "def init(size, args):\n    return []\n"
_GOOD_UPDATE = "def update(event):\n    return []\n"
_GOOD_VIEW = "def view():\n    return Text('ok')\n"
_IMPORTS = (
    "from plexi_sdk import state\n"
    "from plexi_sdk.effects import SetTitle\n"
    "from plexi_sdk.ui import Badge, Column, Text\n"
)


def _run_plugin(tmp_path: Path, source: str, extra_files: dict[str, str] | None = None):
    """Boot the plugin, render once, and return (messages, stderr, returncode)."""
    (tmp_path / "main.py").write_text(source)
    for relative, body in (extra_files or {}).items():
        target = tmp_path / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(body)
    env = dict(os.environ)
    env["PYTHONPATH"] = SDK_PATH
    init = {
        "type": "init",
        "plugin_id": "fatal-error-test",
        "workspace_root": str(tmp_path),
        "capabilities": [],
        "feature_flags": [],
        "protocol": "pgap/5",
        "width": 320.0,
        "height": 240.0,
    }
    render = {
        "type": "render",
        "frame_id": 1,
        "rect": {"x": 0.0, "y": 0.0, "w": 320.0, "h": 240.0},
    }
    proc = subprocess.run(
        [sys.executable, "-m", "plexi_sdk._v3_process", str(tmp_path / "main.py")],
        input=json.dumps(init) + "\n" + json.dumps(render) + "\n",
        capture_output=True,
        text=True,
        env=env,
        timeout=30,
    )
    messages = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
    return messages, proc.stderr, proc.returncode


def _only(messages: list[dict], kind: str) -> dict:
    reports = [m for m in messages if m.get("type") in ("fatal_error", "plugin_error")]
    assert [m["type"] for m in reports] == [kind], f"expected one {kind}, got {messages!r}"
    return reports[0]


def _fatal(messages: list[dict]) -> dict:
    return _only(messages, "fatal_error")


def _survived(messages: list[dict]) -> dict:
    return _only(messages, "plugin_error")


def _line_of(source: str, needle: str) -> int:
    for number, line in enumerate(source.splitlines(), start=1):
        if needle in line:
            return number
    raise AssertionError(f"{needle!r} not in fixture source")


def test_state_set_inside_view_names_the_plugin_line(tmp_path):
    source = _IMPORTS + _GOOD_INIT + _GOOD_UPDATE + textwrap.dedent(
        """\
        def view():
            state.set("last", "x")
            return Text("ok")
        """
    )
    messages, stderr, returncode = _run_plugin(tmp_path, source)
    error = _survived(messages)
    assert error["phase"] == "view"
    assert error["file"] == "main.py"
    assert error["line"] == _line_of(source, 'state.set("last", "x")')
    assert error["exception"] == "RuntimeError"
    assert error["message"] == (
        "state.set() called inside view() - return SetState from update() instead"
    )
    assert returncode == 0
    assert "Traceback" not in stderr, "the traceback rides the structured message, not stderr"


def test_bad_badge_color_names_the_innermost_plugin_frame(tmp_path):
    source = _IMPORTS + _GOOD_INIT + _GOOD_UPDATE + textwrap.dedent(
        """\
        from plugin import ui as plugin_ui

        def view():
            return plugin_ui.build_view()
        """
    )
    helper = textwrap.dedent(
        """\
        from plexi_sdk.ui import Badge, Column

        def build_view():
            return Column(children=[
                Badge("hi", color="blue"),
            ])
        """
    )
    messages, _stderr, _rc = _run_plugin(
        tmp_path, source, {"plugin/__init__.py": "", "plugin/ui.py": helper}
    )
    error = _survived(messages)
    assert error["phase"] == "view"
    assert error["file"] == "plugin/ui.py"
    assert error["line"] == _line_of(helper, 'Badge("hi", color="blue")')
    assert error["exception"] == "ValueError"
    assert error["message"].startswith("Badge color must be one of")
    assert "got 'blue'" in error["message"]


def test_view_returning_a_str_names_the_type_and_the_fix(tmp_path):
    source = _IMPORTS + _GOOD_INIT + _GOOD_UPDATE + textwrap.dedent(
        """\
        def view():
            return "hello"
        """
    )
    messages, _stderr, _rc = _run_plugin(tmp_path, source)
    error = _survived(messages)
    assert error["phase"] == "view"
    assert error["file"] == "main.py"
    assert error["line"] == _line_of(source, "def view():")
    assert error["exception"] == "TypeError"
    assert "view() returned str" in error["message"]
    assert "plexi_sdk.ui component" in error["message"]
    assert "Unknown UINode type" not in error["message"]


def test_init_with_no_parameters_names_the_expected_signature(tmp_path):
    source = _IMPORTS + "def init():\n    return []\n" + _GOOD_UPDATE + _GOOD_VIEW
    messages, _stderr, _rc = _run_plugin(tmp_path, source)
    fatal = _fatal(messages)
    assert fatal["phase"] == "init"
    assert fatal["file"] == "main.py"
    assert fatal["line"] == _line_of(source, "def init():")
    assert fatal["exception"] == "TypeError"
    assert "def init(size, args)" in fatal["message"]
    assert "def init()" in fatal["message"]


@pytest.mark.parametrize(
    ("name", "bad_def", "expected"),
    [
        ("update", "def update():\n    return []\n", "def update(event)"),
        ("view", "def view(size):\n    return Text('ok')\n", "def view()"),
    ],
)
def test_wrong_update_or_view_arity_names_the_expected_signature(
    tmp_path, name, bad_def, expected
):
    parts = {"update": _GOOD_UPDATE, "view": _GOOD_VIEW}
    parts[name] = bad_def
    source = _IMPORTS + _GOOD_INIT + parts["update"] + parts["view"]
    messages, _stderr, _rc = _run_plugin(tmp_path, source)
    error = _survived(messages)
    assert error["phase"] == name
    assert error["file"] == "main.py"
    assert error["exception"] == "TypeError"
    assert expected in error["message"]


def test_a_type_error_raised_inside_the_plugin_is_not_rewritten_as_arity(tmp_path):
    source = _IMPORTS + _GOOD_INIT + _GOOD_UPDATE + textwrap.dedent(
        """\
        def view():
            return len(5)
        """
    )
    messages, _stderr, _rc = _run_plugin(tmp_path, source)
    error = _survived(messages)
    assert error["line"] == _line_of(source, "return len(5)")
    assert "has no len()" in error["message"]


def test_effect_returned_from_view_names_the_view(tmp_path):
    source = _IMPORTS + _GOOD_INIT + _GOOD_UPDATE + textwrap.dedent(
        """\
        def view():
            return SetTitle("nope")
        """
    )
    messages, _stderr, _rc = _run_plugin(tmp_path, source)
    error = _survived(messages)
    assert error["phase"] == "view"
    assert error["file"] == "main.py"
    assert error["line"] == _line_of(source, "def view():")
    assert error["exception"] == "TypeError"
    assert error["message"].startswith("view() returned the effect SetTitle")


def test_import_failure_is_structured(tmp_path):
    source = "import nonexistent_module_for_test\n" + _GOOD_INIT + _GOOD_UPDATE + _GOOD_VIEW
    messages, _stderr, _rc = _run_plugin(tmp_path, source)
    fatal = _fatal(messages)
    assert fatal["phase"] == "import"
    assert fatal["file"] == "main.py"
    assert fatal["line"] == 1
    assert fatal["exception"] == "ModuleNotFoundError"


def test_syntax_error_names_the_offending_line(tmp_path):
    source = _GOOD_INIT + "def update(event)\n    return []\n" + _GOOD_VIEW
    messages, _stderr, _rc = _run_plugin(tmp_path, source)
    fatal = _fatal(messages)
    assert fatal["phase"] == "import"
    assert fatal["file"] == "main.py"
    assert fatal["line"] == _line_of(source, "def update(event)")
    assert fatal["exception"] == "SyntaxError"


def test_traceback_uses_plugin_relative_paths(tmp_path):
    source = _IMPORTS + _GOOD_INIT + _GOOD_UPDATE + textwrap.dedent(
        """\
        def view():
            raise KeyError("missing")
        """
    )
    messages, _stderr, _rc = _run_plugin(tmp_path, source)
    error = _survived(messages)
    traceback_text = error["traceback"]
    assert 'File "main.py", line' in traceback_text
    assert str(tmp_path) not in traceback_text
    assert SDK_PATH not in traceback_text
    assert 'File "plexi_sdk/_v3_runtime.py"' in traceback_text
    assert traceback_text.rstrip().endswith("KeyError: 'missing'")


def test_an_exception_whose_str_raises_still_produces_a_report(tmp_path):
    source = _IMPORTS + _GOOD_INIT + _GOOD_UPDATE + textwrap.dedent(
        """\
        class Unprintable(Exception):
            def __str__(self):
                raise RuntimeError("no text for you")

        def view():
            raise Unprintable()
        """
    )
    messages, _stderr, _rc = _run_plugin(tmp_path, source)
    error = _survived(messages)
    assert error["exception"] == "Unprintable"
    assert error["message"] == "<unprintable Unprintable object>"
    assert error["line"] == _line_of(source, "raise Unprintable()")
