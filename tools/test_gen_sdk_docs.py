"""Offline proof for signature wrapping in gen_sdk_docs.py (stint 1921).

Run: uv run --no-project python tools/test_gen_sdk_docs.py
Wired into `just test-infra-scripts`.
"""

import importlib.util
import re
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("gen_sdk_docs.py")
spec = importlib.util.spec_from_file_location("gen_sdk_docs", SCRIPT)
gen = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gen)


def one_line(head, items, close):
    return f"{head}{', '.join(items)}{close}"


class WrapSignature(unittest.TestCase):
    def test_short_signature_is_unchanged(self):
        self.assertEqual(gen.wrap_signature("F(", ["a: int", "b: str = 'x'"], ")"),
                         "F(a: int, b: str = 'x')")

    def test_exactly_at_width_is_unchanged(self):
        items = ["a" * 10]
        text = one_line("F(", items, ")")
        self.assertEqual(gen.wrap_signature("F(", items, ")", width=len(text)), text)

    def test_one_over_width_wraps(self):
        items = ["a" * 10]
        width = len(one_line("F(", items, ")")) - 1
        self.assertEqual(gen.wrap_signature("F(", items, ")", width=width),
                         "F(\n    aaaaaaaaaa,\n)")

    def test_nested_generics_and_commas_stay_in_one_parameter(self):
        items = ["m: dict[str, dict[str, int]] = {}", "cb: Callable[[int, str], bool] = lambda a, b: True"]
        out = gen.wrap_signature("F(", items, ")", width=20)
        self.assertEqual(out.splitlines(), [
            "F(",
            "    m: dict[str, dict[str, int]] = {},",
            "    cb: Callable[[int, str], bool] = lambda a, b: True,",
            ")",
        ])

    def test_string_default_with_comma_and_paren(self):
        items = ["sep: str = ', ('", "x: int = 0"]
        out = gen.wrap_signature("F(", items, ")", width=10)
        self.assertEqual(out.splitlines()[1], "    sep: str = ', (',")

    def test_wrapped_params_come_from_real_ast_split(self):
        tree = gen.ast.parse("def f(a: dict[str, str] = {'k': ','}, *, b: int = (1, 2)): ...")
        params = gen._params(tree.body[0].args)
        out = gen.wrap_signature("f(", params, ")", width=10)
        self.assertEqual(len(out.splitlines()), 5)  # f(, a, *, b, )

    def test_no_items_never_wraps(self):
        self.assertEqual(gen.wrap_signature("F(", [], ")", width=0), "F()")


class GeneratedFences(unittest.TestCase):
    def test_wrapping_only_changes_line_breaks(self):
        wrapped = gen.generate()
        original_width = gen.FENCE_WIDTH
        gen.FENCE_WIDTH = 10**9
        try:
            flat = gen.generate()
        finally:
            gen.FENCE_WIDTH = original_width
        collapsed = re.sub(
            r"^(\S.*[(\[])\n((?:    .*,\n)+)([)\]])$",
            lambda m: m.group(1)
            + ", ".join(line.strip().removesuffix(",") for line in m.group(2).splitlines())
            + m.group(3),
            wrapped,
            flags=re.MULTILINE,
        )
        self.assertEqual(collapsed, flat)

    def test_no_fenced_line_exceeds_width(self):
        in_fence = False
        for line in gen.generate().splitlines():
            if line.startswith("```"):
                in_fence = not in_fence
            elif in_fence:
                self.assertLessEqual(len(line), gen.FENCE_WIDTH, line)


if __name__ == "__main__":
    unittest.main()
