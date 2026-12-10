#!/usr/bin/env python3
"""Verify host layout coverage from annotations; a gap is visible debt, never proof.

A fixture names what it covers in comment lines directly above its test fn
(`.rs`, `//`) or at the top of its scene (`tests/scenes/*.toml`, `#`):
    layout-surface: <surface id>
    layout-states: <text>
    layout-minimum: <text>
A surface no fixture names says so with `// layout-gap: <short reason>`:
directly above its `draw_` fn, or, for a whole-file surface in `src/ui` or
`src/render`, in the file's leading comment block. A surface with neither is
unregistered; one with both is stale.
A new raw layout or painter call carries `// layout-raw: <surface id>: <rationale>`
on the line above it. Surface ids are the census built by `inventory()`.
"""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LEGACY = "src/ui/layout_raw_sites.json"
SCOPES = ("src/ui", "src/render", "src/overlays", "src/app")
FILE_SURFACES = ("src/ui", "src/render")

ANNOTATION = re.compile(r"^\s*(?:///?|#)\s*layout-(surface|states|minimum):\s*(.*?)\s*$")
ITEM_PREFIX = re.compile(r"^\s*(?://|#\[)")
FN = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+\w+")
GAP = re.compile(r"^\s*//+\s*layout-gap:\s*(.*?)\s*$")
DRAW_FN = re.compile(r"\bfn (draw_\w+)\s*\(")
RAW_NOTE = re.compile(r"^\s*//+\s*layout-raw:")
RAW_APPROVAL = re.compile(r"^\s*// layout-raw: (\S+): (\S.*)$")
RAW_CALL = re.compile(r"\.(?:horizontal(?:_wrapped)?|with_layout|allocate_exact_size|allocate_ui_at_rect|layout_no_wrap|text|galley(?:_with_override_text_color)?|interact|put)\s*\(")


def read_tree(root: Path) -> dict[str, str]:
    paths = [*(root / "src").rglob("*.rs"), *(root / "tests/scenes").rglob("*.toml")]
    return {path.relative_to(root).as_posix(): path.read_text() for path in sorted(paths)}


def production(source: str) -> str:
    return re.split(r"(?m)^#\[cfg\(test\)\]\s*\n(?:pub\([^)]*\) )?mod \w+\s*\{", source)[0]


def surface_sources(texts: dict[str, str]):
    """The one directory walk shared by the census and the raw-call guard."""
    for name, source in texts.items():
        path = Path(name)
        directory = next((d for d in SCOPES if name.startswith(f"{d}/")), None)
        if not directory or path.suffix != ".rs" or path.stem.endswith("_tests") or "tests" in path.parts:
            continue
        yield directory, name, production(source)


def inventory(texts: dict[str, str]) -> set[str]:
    result = set()
    for directory, name, source in surface_sources(texts):
        if directory not in FILE_SURFACES:
            result.update(f"{name}::{symbol}" for symbol in DRAW_FN.findall(source))
        elif Path(name).stem != "mod":
            result.add(name)
    return result


def coverage(texts: dict[str, str]) -> tuple[dict[str, dict[str, str]], list[str]]:
    """Surface id -> its states and minimum, gathered from every fixture."""
    covered, errors = {}, []
    for name, text in texts.items():
        lines = text.splitlines()
        scene = name.endswith(".toml")
        surface = None
        for number, line in enumerate(lines):
            match = ANNOTATION.match(line)
            if not match:
                if not ITEM_PREFIX.match(line):
                    surface = None
                continue
            key, value = match.groups()
            where = f"{name}:{number + 1}"
            if scene:
                placed = all(not above.strip() or above.startswith("#") for above in lines[: number + 1])
            else:
                below = next((after for after in lines[number + 1 :] if not ITEM_PREFIX.match(after)), "")
                placed = bool(FN.match(below))
            if not placed:
                errors.append(f"{where}: layout-{key} must sit {'at the top of the scene' if scene else 'directly above a fixture fn'}")
            elif not value:
                errors.append(f"{where}: layout-{key} is empty")
            elif key == "surface":
                surface = value
                covered.setdefault(surface, {})
            elif surface is None:
                errors.append(f"{where}: layout-{key} needs a layout-surface line above it")
            elif covered[surface].setdefault(key, value) != value:
                errors.append(f"{where}: {surface} has conflicting layout-{key} text")
    return covered, errors


def gaps(texts: dict[str, str], census: set[str]) -> tuple[set[str], list[str]]:
    """Surfaces that say they have no fixture, from `layout-gap:` comments."""
    found, errors = set(), []
    for name, text in texts.items():
        lines = text.splitlines()
        for number, line in enumerate(lines):
            if not (match := GAP.match(line)):
                continue
            if name in census:
                surface = name
                placed = all(not above.strip() or above.startswith(("//", "#!")) for above in lines[:number])
            else:
                below = next((after for after in lines[number + 1 :] if not ITEM_PREFIX.match(after)), "")
                symbol = DRAW_FN.search(below) if FN.match(below) else None
                surface = f"{name}::{symbol[1]}" if symbol else None
                placed = surface in census
            if not placed:
                errors.append(f"{name}:{number + 1}: layout-gap must sit directly above a draw_ fn surface, or at the top of a file surface")
            elif not match[1]:
                errors.append(f"{name}:{number + 1}: layout-gap is empty")
            else:
                found.add(surface)
    return found, errors


def check(texts: dict[str, str]) -> list[str]:
    covered, errors = coverage(texts)
    expected = inventory(texts)
    gapped, gap_errors = gaps(texts, expected)
    errors += gap_errors
    errors += [f"unregistered surface: {item} (add a fixture annotation or `// layout-gap: <reason>`)"
               for item in sorted(expected - set(covered) - gapped)]
    errors += [f"stale layout-gap: {item} has a fixture" for item in sorted(gapped & set(covered))]
    errors += [f"unknown surface id in layout-surface: {item}" for item in sorted(set(covered) - expected)]
    errors += [f"{item}: fixture needs layout-states and layout-minimum"
               for item, fields in sorted(covered.items()) if {"states", "minimum"} - set(fields)]
    return errors


def raw_sites(texts: dict[str, str]) -> tuple[dict, dict, list]:
    """Conservative syntax guard, not a Rust semantic proof. Scope is the
    enclosing named function; identical calls retain multiplicity.
    Returns all call counts, annotated counts and each used annotation."""
    sites, approved, notes = {}, {}, []
    for directory, name, source in surface_sources(texts):
        symbol, note = "module", None
        for number, line in enumerate(source.splitlines()):
            if RAW_NOTE.match(line):
                note = (number, RAW_APPROVAL.match(line))
                continue
            above, note = note, None
            if match := re.search(r"\bfn (\w+)", line):
                symbol = match[1]
            if directory == "src/app" and not symbol.startswith("draw_"):
                continue
            if line.lstrip().startswith("//") or not RAW_CALL.search(line):
                continue
            site = f"{symbol} | {' '.join(line.split())}"
            count = len(RAW_CALL.findall(line))
            counts = sites.setdefault(name, {})
            counts[site] = counts.get(site, 0) + count
            if above and above[1]:
                approved[(name, site)] = approved.get((name, site), 0) + count
                notes.append((name, above[0], site, above[1][1], above[1][2]))
    return sites, approved, notes


def check_raw(texts: dict[str, str], legacy: dict) -> list[str]:
    sites, approved, notes = raw_sites(texts)
    covered = coverage(texts)[0]
    used = {(name, number) for name, number, *_ in notes}
    errors = [f"{name}:{number + 1}: stale or malformed layout-raw (want `// layout-raw: <surface id>: <rationale>` on the line above a raw call)"
              for name, text in texts.items() if name.endswith(".rs")
              for number, line in enumerate(text.splitlines())
              if RAW_NOTE.match(line) and (name, number) not in used]
    errors += [f"{name}:{number + 1}: layout-raw names a surface with no fixture annotation: {surface}"
               for name, number, _, surface, _ in notes if surface not in covered]
    for source, counts in sites.items():
        for site, count in counts.items():
            allowed = legacy.get(source, {}).get(site, 0) + approved.get((source, site), 0)
            if count > allowed:
                errors.append(f"unregistered raw composition: {source}::{site} ({count} > {allowed})")
    return errors


def canonical(baseline: dict) -> str:
    return json.dumps(baseline, indent=2, sort_keys=True, ensure_ascii=False) + "\n"


def pruned(texts: dict[str, str], legacy: dict) -> dict:
    """Lower legacy counts to what the code still needs. Never adds or raises."""
    sites, approved, _ = raw_sites(texts)
    result = {}
    for source, counts in legacy.items():
        kept = {site: min(count, sites.get(source, {}).get(site, 0) - approved.get((source, site), 0))
                for site, count in counts.items()}
        if kept := {site: count for site, count in kept.items() if count > 0}:
            result[source] = kept
    return result


def check_canonical(text: str) -> list[str]:
    if text == canonical(json.loads(text)):
        return []
    return [f"{LEGACY} is not in canonical form; run `just prune-ui-layout-legacy`"]


def self_test(texts: dict[str, str]) -> None:
    synthetic = "src/overlays/zz_synthetic.rs"
    gap = f"{synthetic}::draw_synthetic"
    scene = "tests/scenes/zz-synthetic.toml"
    call = "    painter.text(position, align, label, font, color);\n"
    note = f"    // layout-raw: {gap}: Custom canvas owns its coordinates.\n"
    raw = "fn draw_synthetic() {\n" + call + "}\n"
    noted = "fn draw_synthetic() {\n" + note + call + "}\n"
    fields = "# layout-states: s\n# layout-minimum: m\n"
    fixture = f"# layout-surface: {gap}\n{fields}size = [1.0, 1.0]\n"

    # Missing annotation: the surface is a gap, so no raw approval may lean on it.
    tree = {**texts, synthetic: noted}
    assert gap in inventory(tree) and gap not in coverage(tree)[0]
    assert any("no fixture annotation" in e for e in check_raw({synthetic: noted}, {}))
    assert any("unregistered raw composition" in e for e in check_raw({synthetic: raw}, {}))

    # A new surface must be a conscious choice: a fixture or an explicit gap.
    file_surface = "src/ui/zz_synthetic.rs"
    for surface, body, marked in (
        (gap, raw, "// layout-gap: later\n#[allow(clippy::x)]\n" + raw),
        (file_surface, "//! Doc.\nuse x;\n", "//! Doc.\n// layout-gap: later\nuse x;\n"),
    ):
        path = surface.split("::")[0]
        errors = check({**texts, path: body})
        assert any(f"unregistered surface: {surface}" in e for e in errors), errors
        assert not check({**texts, path: marked}), check({**texts, path: marked})
        errors = check({**texts, path: marked, scene: f"# layout-surface: {surface}\n{fields}"})
        assert any(f"stale layout-gap: {surface}" in e for e in errors), errors
    for path, body, message in (
        (synthetic, "// layout-gap: later\nfn helper() {}\n" + raw, "must sit"),
        (file_surface, "use x;\n// layout-gap: later\n", "must sit"),
        (file_surface, "// layout-gap:\n", "is empty"),
    ):
        errors = check({**texts, path: body})
        assert any(message in e for e in errors), (message, errors)

    # mod.rs is no census surface, but its raw calls are still guarded.
    for module in ("src/ui/mod.rs", "src/render/mod.rs"):
        assert module not in inventory({module: raw})
        assert any("unregistered raw composition" in e for e in check_raw({module: raw}, {}))

    # One new fixture annotation turns that gap into coverage, touching no other file.
    added = {**tree, scene: fixture}
    assert not check(added), check(added)
    assert set(coverage(added)[0]) == set(coverage(tree)[0]) | {gap}
    assert not check_raw({synthetic: noted, scene: fixture}, {})
    rust = {**tree, "src/ui_tests/zz.rs": f"// layout-surface: {gap}\n// layout-states: s\n// layout-minimum: m\n#[test]\nfn zz() {{}}\n"}
    assert not check(rust) and gap in coverage(rust)[0], check(rust)

    for text, message in (
        (f"# layout-surface: {synthetic}::no_such_surface\n{fields}", "unknown surface id"),
        (f"# layout-surface: {gap}\n", "needs layout-states"),
        (f"size = 1\n# layout-surface: {gap}\n{fields}", "top of the scene"),
        (fields, "needs a layout-surface"),
    ):
        errors = check({**tree, scene: text})
        assert any(message in e for e in errors), (message, errors)
    orphan = check({**tree, "src/ui_tests/zz.rs": f"// layout-surface: {gap}\nconst X: u8 = 0;\n"})
    assert any("directly above" in e for e in orphan), orphan

    # Stale and malformed approvals fail; a copied call needs its own review.
    for text in (note, note + "let x = 1;\n" + call, f"    // layout-raw: {gap}\n" + call):
        errors = check_raw({synthetic: text, scene: fixture}, {})
        assert any("stale or malformed layout-raw" in e for e in errors), (text, errors)
    errors = check_raw({synthetic: noted + raw, scene: fixture}, {})
    assert any("unregistered raw composition" in e for e in errors), errors

    # Legacy file: canonical form is enforced and pruning only shrinks.
    good = canonical({"legacy": {"b": {"y": 1, "x": 1}, "a": {"z": 1}}})
    assert not check_canonical(good)
    assert check_canonical(json.dumps(json.loads(good)))
    assert check_canonical(good.replace('"x": 1,\n      "y": 1', '"y": 1,\n      "x": 1'))
    site = "draw_synthetic | painter.text(position, align, label, font, color);"
    assert pruned({synthetic: raw}, {synthetic: {site: 3, "gone": 1}, "gone.rs": {site: 1}}) == {synthetic: {site: 1}}
    assert pruned({synthetic: raw}, {}) == {}
    assert pruned({synthetic: noted}, {synthetic: {site: 1}}) == {}


def main() -> int:
    try:
        texts = read_tree(ROOT)
        baseline = json.loads((ROOT / LEGACY).read_text())
        if "--prune-legacy" in sys.argv:
            baseline["legacy"] = pruned(texts, baseline["legacy"])
            (ROOT / LEGACY).write_text(canonical(baseline))
        errors = check(texts) + check_raw(texts, baseline["legacy"]) + check_canonical((ROOT / LEGACY).read_text())
        if "--test" in sys.argv:
            self_test(texts)
        if errors:
            print("\n".join(errors), file=sys.stderr)
            return 1
        census, covered = inventory(texts), coverage(texts)[0]
        print(f"UI surface coverage and raw composition guard: PASS ({len(covered)} of {len(census)} surfaces have a fixture; {len(census) - len(covered)} gaps)")
        return 0
    except (OSError, ValueError, KeyError, AssertionError) as error:
        print(f"UI layout guard failed: {error!r}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
