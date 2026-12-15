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
inside crates/<crate>/src/. `test` is the function name; a unit test may give
its module path (`svn::parser::tests::name`): only the last segment is matched.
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
TEST_ATTR = re.compile(r"#\[(?:[a-z_]+::)?test\b|#\[tokio::test\b|#\[rstest\b")
IGNORE_ATTR = re.compile(r"#\[ignore\b")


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


def find_test(files: list[Path], name: str) -> tuple[str, Path | None]:
    """Return ("ok"|"missing"|"ignored"|"not_test", file)."""
    pattern = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+%s\s*[(<]" % re.escape(name))
    seen_not_test = None
    for path in files:
        lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        for i, line in enumerate(lines):
            if not pattern.match(line):
                continue
            attrs = []
            j = i - 1
            while j >= 0:
                stripped = lines[j].strip()
                if not stripped or stripped.endswith(("}", ";", "{")):
                    break
                attrs.append(stripped)
                j -= 1
            block = "\n".join(attrs)
            if not TEST_ATTR.search(block):
                seen_not_test = path
                continue
            if IGNORE_ATTR.search(block):
                return "ignored", path
            return "ok", path
    if seen_not_test:
        return "not_test", seen_not_test
    return "missing", None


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
            if not (root / "crates" / g["crate"]).is_dir():
                errors.append(f"{where}: crates/{g['crate']} does not exist")
                continue
            files = sources(root, g["crate"], g["binary"])
            if not files:
                errors.append(f"{where}: no test target crates/{g['crate']}/tests/{g['binary']}")
                continue
            state, found = find_test(files, g["test"].split("::")[-1])
            if state == "missing":
                errors.append(f"{where}: test {g['test']} not found in {g['crate']}/{g['binary']}")
            elif state == "ignored":
                errors.append(f"{where}: test {g['test']} is #[ignore]d in {found.relative_to(root)}")
            elif state == "not_test":
                errors.append(f"{where}: {g['test']} in {found.relative_to(root)} has no #[test] attribute")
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
            "#[test]\n#[ignore = \"slow\"]\nfn disabled() {}\n\nfn helper() {}\n")
        cat = root / CATALOG
        cat.mkdir(parents=True)

        def write(guards, name="1"):
            (cat / f"{name}.json").write_text(json.dumps({"issue": int(name), "title": "t", "guards": guards}))

        def g(test, binary="guard", gid="CASE_ONE"):
            return {"id": gid, "crate": "core", "binary": binary, "test": test, "proves": "p"}

        cases = [
            ([g("present"), g("present_async", gid="CASE_TWO"), g("tests::unit_ok", "lib", "CASE_THREE")], None),
            ([g("absent")], "not found"),
            ([g("disabled")], "#[ignore]d"),
            ([g("helper")], "no #[test]"),
            ([g("present", binary="nope")], "no test target"),
            ([g("present", gid="lower")], "UPPER_SNAKE_CASE"),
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
