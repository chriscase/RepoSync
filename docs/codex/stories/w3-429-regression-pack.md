## The story: incident regression tests and a full regression-guard catalog (#429)

### Background

On 2026-12-13 a company site running the older legacy build replayed an old SVN revision into Git after its SVN server restarted (an echo of the tool's own Git-to-SVN commit, read with no log message and 35 of 36 paths), then skipped the coworker's `git revert` of that replay because its subject contained `[reposync]`. Fixes: #426 (legacy line), #427 and #428 (this epic). The same incident review listed other hazards of the legacy build to check on this engine: a Git commit with a very large message (`svn commit -m` hit `Argument list too long`, fixed by #228); a cursor whose commit is no longer an ancestor after a force-push; old `sync_records` pruned by retention making a self-heal step lower the cursor; and a paused pair being skipped silently.

`docs/reliability/regression-guards/` and `scripts/regression_guards.py` keep the tests that prove each fix; every story since wave 1 added its own file. Stories merged before that did not.

### Goal

1. An end-to-end incident test on this engine, with real `svnserve` and Git, that would have caught Dec 13.
2. Tests for the other legacy hazards above, on this engine (most should already pass; where one fails, stop and report it: fixing it is a new story, not this one).
3. Fill the catalog for the epic's stories merged before wave 1, so the whole epic is guarded.

### What to build

- New test file `crates/core/tests/incident_2026_12_13.rs`:
  - **Echo after restart:** a Team pair syncs a Git commit to SVN (SVN rN is the tool's copy). The pair's SVN cursor is then set back below rN (as a restored database or a stale cursor would), `svnserve` is restarted and an `authz` rule hides one of rN's paths from the sync account. Several polls: nothing is written to Git, Git's tip is unchanged, the pair reports the incomplete read (#428's hold at the threshold). Fix `authz`: rN is recognised as the tool's own copy and is not replayed; Git's tip is still unchanged.
  - **Revert of a tool commit:** a Git `git revert` of a tool-written SVN-to-Git commit (its subject contains the tool's text) reaches SVN as an ordinary change.
  - **Large message:** a Git commit with a 300 KiB UTF-8 message reaches SVN with the exact message.
  - **Force-push:** the Git branch is force-pushed so the last synced commit is no longer an ancestor: the pair holds by name and writes nothing (it does not re-send history).
  - **Pruned records:** with old sync records removed the way retention would, a poll never lowers the SVN cursor or re-imports a revision.
  - **Paused pair is visible:** a pair the circuit breaker pauses shows that state in its status and audit log.
- Backfill `docs/reliability/regression-guards/<issue>.json` for the stories merged into the epic from #389 to the start of wave 1: at least #390, #391, #392, #393, #394, #396, #400, #401, #402, #403, #420 and #422 (read each PR's tests on GitHub and pick the tests that prove its acceptance criteria; one to five per issue).
- `scripts/regression_guards.py`: add a `--run` option that runs the listed tests, so the guard set can run on its own. Map the catalog's `crate` folder to its package name by reading `crates/<crate>/Cargo.toml` (`core` is `reposync-core`); run `cargo test -p <package> --test <binary> -- --exact <name>`, or for unit tests `--lib` (or `--bin <name>` for the binary-only crates `cli` and `daemon`, whose binary names are in their `Cargo.toml`) with `-- --exact <full::module::path>` (require the full module path for `lib` guards and make `--check` enforce it; `--check` already matches inline modules exactly); and fail unless the output shows each guard ran and passed (`cargo test` exits 0 when no test matched). Keep the stdlib-only rule and extend `--self-test`.

### Files

- **You own:** `crates/core/tests/incident_2026_12_13.rs`, `docs/reliability/regression-guards/` (new files only; never edit another story's file), `scripts/regression_guards.py`, `docs/reliability/regression-guards/README.md`.
- **Do not edit:** any file under `crates/*/src/`. This story adds tests and catalog entries only. If a test cannot be written without a new debug fault hook in `src/`, stop and say which hook you need.
- **Not yours:** wiring `regression_guards.py` into `.github/workflows/` (the reviewer does that with the CI change).

### Acceptance criteria

- Every test in `incident_2026_12_13.rs` passes on the base with #427 and #428 merged; the echo-after-restart test **fails** if you locally revert #427's guard (show it in the PR, then restore).
- `python3 scripts/regression_guards.py --check` passes and lists at least 40 guards across at least 14 issue files.
- `python3 scripts/regression_guards.py --run` runs every guard and they pass (report the count and time).
- `--self-test` covers `--run` argument building.

### Regression guards

`docs/reliability/regression-guards/429.json` lists the six incident tests. The house rule that each guard must fail before the change does not apply to this story's backfill files or to incident tests that already pass on the base; say in the PR which incident tests failed before #427/#428 (by reverting them locally).

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #429`.
