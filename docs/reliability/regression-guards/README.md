# Regression guards

One JSON file per issue, named `<issue>.json`, listing the tests that prove a
fix stays fixed. `python3 scripts/regression_guards.py --check` fails when a
listed test is removed, renamed without updating its file, loses its `#[test]`
attribute or is marked `#[ignore]`. `cargo test --workspace` runs the tests.

Every story PR on the Reliability epic that fixes a defect or closes a gap adds
its file here (see `docs/codex/house-rules.md`). Never delete a guard to make a
change pass; if a guarded behaviour is changed on purpose, the PR says so and
the reviewer approves the edit to the guard file.

The format is documented at the top of `scripts/regression_guards.py`.

The guard ids here are separate from the acceptance matrix's required-case ids
in `docs/reliability/required-cases.json`, which stay as they are.
