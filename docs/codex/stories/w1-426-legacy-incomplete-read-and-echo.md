## The story: legacy hotfix, retry an incompletely read SVN revision and recognise only the tool's own copies (#426)

### This story uses a different base

Base is **`legacy/team-install-hotfix`**, not the Reliability epic. It is the older single-engine line the company site still runs. Branch from `origin/legacy/team-install-hotfix` and open the draft PR into `legacy/team-install-hotfix`. Where the house rules name files or scripts that do not exist on this branch (`scripts/reliability-acceptance-matrix.py`, `scripts/test_git_operation_request.py`, `scripts/test_paired_branch_hooks.py`, `scripts/regression_guards.py`, `docs/reliability/regression-guards/`, `web-ui/src/layouts/textCatalogue.ts`), skip them and say so in the PR. Run what this branch's `.github/workflows/ci.yml` runs: `cargo fmt --check`, `cargo clippy --workspace -- -D warnings`, `cargo build --workspace`, `cargo test --workspace`, and the web UI checks in `web-ui/package.json`. No database schema change of any kind: the site must be able to go back to the binary it runs today. Do not merge anything from the Reliability epic into this branch.

### What happened (the incident this fixes)

On 2026-12-13 the company's legacy daemon replayed an old SVN revision into Git:

- SVN r4249 was the SVN copy of Git commit 30561924, written by this tool. Its message ends with the trailer `[reposync] synced from Git 30561924`, so earlier polls skipped it as the tool's own copy (an "echo").
- The SVN server restarted at 10:01Z. On the next poll the daemon read r4249 again (its cursor had been reset to below it) and `svn log --xml --verbose` returned the entry with the author present, **no `<msg>` element** and 35 of the revision's 36 changed paths. That is the reply SVN gives when the reading account cannot see part of a revision (path-based authorization) or when the read is cut short.
- `parse_svn_log` (`crates/core/src/svn/parser.rs`) is lenient: a missing `<msg>` became an empty message. With no trailer, `is_echo_commit` (`crates/core/src/sync_engine.rs`, which is `message.contains(SYNC_MARKER)`) did not recognise it, `git apply` failed, 35 files were copied from SVN and committed to Git as `[reposync] synced from SVN r4249`.
- A coworker ran `git revert` on that commit. Git titled it `Revert "[reposync] synced from SVN r4249"`. Because the subject **contains** `[reposync]`, the same `is_echo_commit` treated the revert as the tool's own commit and never sent it to SVN.

### Goal

1. Never import an SVN revision that was read incompletely. Retry it on the next poll instead.
2. Treat a commit or revision as the tool's own only when it really is: its message **ends with** the tool's own trailer line, not merely contains `[reposync]` somewhere.
3. When a revision looks incomplete, log a warning that lets an operator see why.

### Files

- **You own:** `crates/core/src/svn/parser.rs`, `crates/core/src/svn/client.rs`, `crates/core/src/sync_engine.rs` (only `fetch_svn_changes`, `is_echo_commit` and their callers), `crates/core/src/errors.rs` (one new variant if needed), new tests under `crates/core/tests/` (for example `crates/core/tests/incomplete_read_426.rs`) or `#[cfg(test)]` modules, `KNOWN_ISSUES.md`, `docs/` pages on this branch that describe echo handling or troubleshooting.
- **Do not edit:** `crates/core/src/db/schema.rs` and any migration, `crates/web/`, `web-ui/`, `.github/`, `scripts/`, `Dockerfile`.

### What to build

**Incomplete revision.** In the SVN-to-Git direction (`fetch_svn_changes` and anything it calls), a log entry is incomplete when any of these hold: it has no `<msg>` element (an empty `<msg></msg>` is a real, empty message and is complete); it has no `<paths>` element in a `--verbose` log; the XML document is truncated or fails to parse. (A non-zero `svn` exit keeps its existing error and classification: `SvnError::is_permanent()` treats access-denied and authentication failures as permanent, and that must not change.) For an incomplete entry, import nothing from that revision **or any later one** in this poll, leave the pair's SVN cursor where it was, and return an error that the scheduler treats as **transient** (retried on the next poll, not counted towards the three-strikes `error_paused` circuit breaker, which on this branch pauses a pair after three permanent errors). Revisions before the incomplete one in the same reply may be imported as today.

Before the guard decides, it may read the single revision once more (`svn log --xml --verbose -r N`). If the second read is complete, use it. Never take a union of two incomplete reads.

**Echo detection.** Replace `message.contains(SYNC_MARKER)` with a check of the message's last non-empty line:
- for an SVN log entry: the last line matches exactly `[reposync] synced from Git <7-40 hex>`;
- for a Git commit: the last line matches exactly `[reposync] synced from SVN r<digits>`.
Only those count as echoes. Read how the Git-to-SVN and SVN-to-Git commits are written today (`format!("{}\n\n{} synced from SVN r{}", …)` and `format!("{}\n\n{} synced from Git {}", …)`) and keep writing them the same way. If the legacy database already records which Git commit was written for which SVN revision (look at `sync_records` and its queries in `crates/core/src/db/`), also require that the record exists for a Git-side echo; if it does not record that, say so in the PR and rely on the trailer.

**Warning log.** When a revision is incomplete, log at `warn` level: the pair name, the revision, what was missing (`msg`, `paths` or a parse error), how many paths each read returned, and the first 4 KiB of the raw XML reply with any `user:password@` in a URL removed. Log once per pair and revision per daemon run, not on every poll. The scheduler builds a new `SyncEngine` every cycle, so state on the engine does not survive; keep the "already warned" set process-wide, for example a `static` `OnceLock<Mutex<HashSet<(String, i64)>>>` in `sync_engine.rs`.

### Acceptance criteria (tests with real `svn`, `svnadmin` and Git)

- An `svn log --xml --verbose` reply with the `<msg>` element removed (feed it to the parser and to the engine through the narrowest existing seam, for example a parser unit test plus an engine test with a fault hook or a substituted log reply; the substitution must apply to every `svn log` call until the test clears it, including the optional second read) is not imported; the cursor and Git are unchanged; the next poll with the full reply imports the revision exactly once.
- A real SVN repository whose `authz` file hides one path of a revision from the sync account produces the incomplete signature (author, no `<msg>`); the revision is not imported. Show this with a real `svnserve` and an `authz` file if the existing tests start `svnserve`; otherwise state that you used the XML fixture only.
- A Git commit whose message is `Revert "[reposync] synced from SVN r12"` plus Git's usual body is synced to SVN.
- A real echo (an SVN revision whose message ends `[reposync] synced from Git <sha>`, and a Git commit ending `[reposync] synced from SVN rN`) is still skipped.
- A message that contains the trailer text in its middle, not as the last line, is not treated as an echo.
- The warning appears once for repeated polls of the same incomplete revision.
- All existing tests on this branch pass.

### Not in this story

Deploying anything to the company server, building a release, or changing the database. Chris decides whether and when the site takes this hotfix.

### Done checks

The checks this branch's CI runs, all passing; draft PR into `legacy/team-install-hotfix` with `Closes #426` and `Refs #61`, the Local test receipt, and a short "Operator note" saying what an operator sees in the log when a revision is retried.
