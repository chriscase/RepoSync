#!/usr/bin/env python3
"""Check the regression-guard catalog: docs/reliability/regression-guards/*.json.

Each story that fixes a defect or closes a gap on the Reliability epic adds one
file, named after its issue (for example `427.json`), listing the tests that
prove the fix. This checker fails when a listed test no longer exists, is
marked `#[ignore]`, or is not a test, so a later change cannot quietly delete
or disable the proof. `cargo test --workspace` runs the tests themselves.

    python3 scripts/regression_guards.py --check      # validate the catalog
    python3 scripts/regression_guards.py --list       # print every guard
    python3 scripts/regression_guards.py --self-test  # prove the checker fails when it should

File format:

    {
      "issue": 427,
      "title": "Never import an SVN revision read incompletely",
      "guards": [
        {"id": "SVN_LOG_MISSING_MSG_NOT_IMPORTED",
         "crate": "core",
         "binary": "svn_incomplete_read_427",
         "test": "missing_msg_revision_is_retried_not_imported",
         "proves": "an entry with no <msg> is never imported"}
      ]
    }

`crate` is the folder under crates/. `binary` is the integration-test target
(the file or folder name under crates/<crate>/tests/), or "lib" for a unit test
inside crates/<crate>/src/. `test` is the function name, optionally with its module path
relative to the target (`svn::parser::tests::name` for crates/core/src/svn/parser.rs,
inline `mod tests` included). With a path, the module chain must match exactly; a
bare name must be unique in the target.
Standard library only.
"""
from __future__ import annotations

import argparse
import json
import re
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CATALOG = Path("docs/reliability/regression-guards")
ID_RE = re.compile(r"^[A-Z][A-Z0-9_]{2,79}$")
TEST_ATTR = re.compile(r"#\[\s*(?:[a-z_]+::)?test\b|#\[\s*rstest\b")
# A bare #[ignore] or an ignore inside #[cfg_attr(..., ignore)] both disable a test.
IGNORE_ATTR = re.compile(r"#\[\s*ignore\b|#\[\s*cfg_attr\s*\([^\]]*?\bignore\b")
LINE_COMMENT = re.compile(r"/\*.*?\*/|//.*$")
STRING = re.compile(r'"(?:[^"\\]|\\.)*"')
MOD_OPEN = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{")
SAFE_NAME = re.compile(r"^[A-Za-z0-9_-]+$")


def sources(root: Path, crate: str, binary: str) -> list[Path]:
    base = root / "crates" / crate
    if binary == "lib":
        return sorted((base / "src").rglob("*.rs"))
    files = []
    single = base / "tests" / f"{binary}.rs"
    if single.is_file():
        files.append(single)
    folder = base / "tests" / binary
    if folder.is_dir():
        files += sorted(folder.rglob("*.rs"))
    return files


def code(line: str) -> str:
    """The line without a trailing // comment (attributes never contain //)."""
    return LINE_COMMENT.sub("", line).strip()


def attributes_above(lines: list[str], i: int) -> str | None:
    """The attribute block directly above line i, comments skipped.

    Returns None when the lines above are not a well-formed attribute block
    (the walk reached code before finding a line that starts with #[).
    """
    block: list[str] = []
    j = i - 1
    while j >= 0:
        raw = lines[j].strip()
        if raw.startswith("//"):
            j -= 1
            continue
        line = code(lines[j])
        if not line or line.endswith(("}", ";", "{")) and not line.startswith("#["):
            break
        block.append(line)
        j -= 1
    block.reverse()
    if block and not block[0].startswith("#["):
        return None
    return "\n".join(block)


def module_chain(lines: list[str], i: int) -> list[str]:
    """Inline `mod x {` blocks that enclose line i (brace counting, strings and comments ignored)."""
    stack: list[tuple[str, int]] = []
    depth = 0
    for line in lines[:i]:
        text = code(STRING.sub('""', line))
        m = MOD_OPEN.match(text)
        if m:
            stack.append((m.group(1), depth + 1))
        depth += text.count("{") - text.count("}")
        while stack and depth < stack[-1][1]:
            stack.pop()
    return [name for name, _ in stack]


def file_chain(path: Path, base: Path) -> list[str]:
    """Module path of a file relative to its target root (src/ or tests/<binary>/)."""
    if path.is_relative_to(base):
        parts = list(path.relative_to(base).with_suffix("").parts)
    else:  # tests/<binary>.rs itself
        parts = []
    if parts and parts[-1] in ("mod", "lib", "main"):
        parts = parts[:-1]
    return parts


def find_tests(files: list[Path], name: str, base: Path) -> list[tuple[str, Path, list[str]]]:
    """Every definition of fn `name`: (state, file, module chain); state is ok, ignored or not_test."""
    pattern = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+%s\s*[(<]" % re.escape(name))
    found = []
    for path in files:
        lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        for i, line in enumerate(lines):
            if not pattern.match(line):
                continue
            chain = file_chain(path, base) + module_chain(lines, i)
            block = attributes_above(lines, i)
            if block is None or not TEST_ATTR.search(block):
                found.append(("not_test", path, chain))
            elif IGNORE_ATTR.search(block):
                found.append(("ignored", path, chain))
            else:
                found.append(("ok", path, chain))
    return found


def narrow(found, test: str):
    """With a module path, keep the definition whose module chain matches it exactly."""
    segs = test.split("::")[:-1]
    if not segs:
        return found
    return [f for f in found if f[2] == segs]


def check(root: Path) -> list[str]:
    errors: list[str] = []
    folder = root / CATALOG
    if not folder.is_dir():
        return [f"{CATALOG} is missing"]
    ids: dict[str, str] = {}
    for path in sorted(folder.glob("*.json")):
        rel = path.relative_to(root)
        try:
            doc = json.loads(path.read_text(encoding="utf-8"))
        except json.JSONDecodeError as e:
            errors.append(f"{rel}: not valid JSON ({e})")
            continue
        if not isinstance(doc, dict):
            errors.append(f"{rel}: must be a JSON object")
            continue
        issue = doc.get("issue")
        if not isinstance(issue, int) or path.stem != str(issue):
            errors.append(f"{rel}: 'issue' must be an integer equal to the file name")
        if not isinstance(doc.get("title"), str) or not doc["title"].strip():
            errors.append(f"{rel}: 'title' is required")
        guards = doc.get("guards")
        if not isinstance(guards, list) or not guards:
            errors.append(f"{rel}: 'guards' must be a non-empty list")
            continue
        for g in guards:
            if not isinstance(g, dict):
                errors.append(f"{rel}: every guard must be an object")
                continue
            gid = g.get("id", "")
            where = f"{rel}: {gid or '(no id)'}"
            if not ID_RE.match(gid):
                errors.append(f"{where}: id must be UPPER_SNAKE_CASE")
            elif gid in ids:
                errors.append(f"{where}: id also used in {ids[gid]}")
            else:
                ids[gid] = str(rel)
            for key in ("crate", "binary", "test", "proves"):
                if not isinstance(g.get(key), str) or not g[key].strip():
                    errors.append(f"{where}: '{key}' is required")
            if any(not isinstance(g.get(k), str) for k in ("crate", "binary", "test")):
                continue
            if not SAFE_NAME.match(g["crate"]) or not SAFE_NAME.match(g["binary"]):
                errors.append(f"{where}: 'crate' and 'binary' must be plain names")
                continue
            if not (root / "crates" / g["crate"]).is_dir():
                errors.append(f"{where}: crates/{g['crate']} does not exist")
                continue
            files = sources(root, g["crate"], g["binary"])
            if not files:
                errors.append(f"{where}: no test target crates/{g['crate']}/tests/{g['binary']}")
                continue
            base = root / "crates" / g["crate"] / ("src" if g["binary"] == "lib" else f"tests/{g['binary']}")
            found = narrow(find_tests(files, g["test"].split("::")[-1], base), g["test"])
            if not found:
                errors.append(f"{where}: test {g['test']} not found in {g['crate']}/{g['binary']}")
            elif len(found) > 1:
                where_all = ", ".join("::".join(c + [g["test"].split("::")[-1]]) + f" ({p.relative_to(root)})" for _, p, c in found)
                errors.append(f"{where}: {g['test']} is ambiguous: {where_all}; give its module path")
            else:
                state, path, _ = found[0]
                if state == "ignored":
                    errors.append(f"{where}: test {g['test']} is ignored in {path.relative_to(root)}")
                elif state == "not_test":
                    errors.append(f"{where}: {g['test']} in {path.relative_to(root)} has no #[test] attribute")
    return errors


def listing(root: Path) -> None:
    for path in sorted((root / CATALOG).glob("*.json")):
        doc = json.loads(path.read_text(encoding="utf-8"))
        for g in doc.get("guards", []):
            print(f"#{doc.get('issue')}\t{g.get('id')}\t{g.get('crate')}/{g.get('binary')}::{g.get('test')}")


def self_test() -> int:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        tests = root / "crates/core/tests"
        tests.mkdir(parents=True)
        (root / "crates/core/src").mkdir()
        (root / "crates/core/src/lib.rs").write_text(
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn unit_ok() {}\n}\n")
        (tests / "guard.rs").write_text(
            "#[test]\nfn present() {}\n\n#[tokio::test(\n    flavor = \"multi_thread\"\n)]\nasync fn present_async() {}\n\n"
            "#[test]\n#[ignore = \"slow\"]\nfn disabled() {}\n\nfn helper() {}\n\n"
            "#[test]\n#[cfg_attr(not(feature = \"x\"), ignore)]\nfn cfg_disabled() {}\n\n"
            "#[test]\n#[cfg_attr(\n    windows,\n    ignore = \"flaky\"\n)]\nfn cfg_disabled_multiline() {}\n\n"
            "// #[test]\nfn commented_out() {}\n\n"
            "/// Was #[ignore] before the fix.\n#[test]\nfn doc_mentions_ignore() {}\n\n"
            "#[test]\n#[ignore]\nfn before() {} // trailing note\n#[test]\nfn after_trailing() {}\n")
        (root / "crates/core/src/a.rs").write_text(
            "#[cfg(test)]\nmod tests {\n    #[test]\n    fn dup() {}\n    mod inner {\n        #[test]\n        fn deep() { let s = \"}\"; }\n    }\n}\n"
            "mod other {\n    #[test]\n    #[ignore]\n    fn deep() {}\n}\n")
        with (tests / "guard.rs").open("a") as f:
            f.write("\n#[test]\nfn before_block() {} /* note */\nfn blockleak() {}\n\n"
                    "#[test]\n#[should_panic(expected = \"we ignore it\")]\nfn panics() { panic!(\"we ignore it\") }\n")
        (root / "crates/core/src/b.rs").write_text("#[cfg(test)]\nmod tests {\n    #[test]\n    #[ignore]\n    fn dup() {}\n}\n")
        cat = root / CATALOG
        cat.mkdir(parents=True)

        def write(guards, name="1"):
            (cat / f"{name}.json").write_text(json.dumps({"issue": int(name), "title": "t", "guards": guards}))

        def g(test, binary="guard", gid="CASE_ONE"):
            return {"id": gid, "crate": "core", "binary": binary, "test": test, "proves": "p"}

        cases = [
            ([g("present"), g("present_async", gid="CASE_TWO"), g("tests::unit_ok", "lib", "CASE_THREE")], None),
            ([g("absent")], "not found"),
            ([g("disabled")], "is ignored"),
            ([g("helper")], "no #[test]"),
            ([g("present", binary="nope")], "no test target"),
            ([g("present", gid="lower")], "UPPER_SNAKE_CASE"),
            ([g("cfg_disabled")], "is ignored"),
            ([g("cfg_disabled_multiline")], "is ignored"),
            ([g("commented_out")], "no #[test]"),
            ([g("doc_mentions_ignore"), g("after_trailing", gid="CASE_TWO")], None),
            ([g("dup", "lib")], "ambiguous"),
            ([g("a::tests::dup", "lib")], None),
            ([g("a::tests::inner::deep", "lib")], None),
            ([g("a::other::deep", "lib")], "is ignored"),
            ([g("a::deep", "lib")], "not found"),
            ([g("tests::unit_ok", "lib")], None),
            ([g("blockleak")], "no #[test]"),
            ([g("panics")], None),
            ([g("b::tests::dup", "lib")], "is ignored"),
            ([g("present", binary="../x")], "plain names"),
            ([g("present"), g("present_async")], "also used"),
        ]
        for guards, expect in cases:
            for f in cat.glob("*.json"):
                f.unlink()
            write(guards)
            errs = check(root)
            if expect is None and errs:
                print("self-test FAIL: valid catalog rejected:", errs)
                return 1
            if expect is not None and not any(expect in e for e in errs):
                print(f"self-test FAIL: expected an error containing {expect!r}, got {errs}")
                return 1
        for f in cat.glob("*.json"):
            f.unlink()
        (cat / "2.json").write_text(json.dumps({"issue": 3, "title": "t", "guards": [g("present")]}))
        if not any("equal to the file name" in e for e in check(root)):
            print("self-test FAIL: issue/file-name mismatch accepted")
            return 1
    print("self-test ok")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--check", action="store_true")
    ap.add_argument("--list", action="store_true")
    ap.add_argument("--self-test", action="store_true")
    ap.add_argument("--root", default=str(ROOT), help=argparse.SUPPRESS)
    args = ap.parse_args()
    root = Path(args.root)
    if args.self_test:
        return self_test()
    if args.list:
        listing(root)
        return 0
    errors = check(root)
    if errors:
        print("\n".join("FAIL: " + e for e in errors), file=sys.stderr)
        return 1
    n = sum(len(json.loads(p.read_text())["guards"]) for p in (root / CATALOG).glob("*.json"))
    print(f"regression guards ok: {n} tests in {len(list((root / CATALOG).glob('*.json')))} files")
    return 0


if __name__ == "__main__":
    sys.exit(main())
