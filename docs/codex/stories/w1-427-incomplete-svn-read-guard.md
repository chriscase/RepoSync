## The story: never import an SVN revision that was read incompletely (#427)

### Background

A company site running the older legacy build replayed an old SVN revision into Git on 2026-12-13 after its SVN server restarted (issue #426 fixes that line). The Reliability epic already recognises its own copies by per-pair receipt, not by the `[reposync]` text, so the same replay cannot happen here the same way. But the root cause applies here too: **`parse_svn_log` in `crates/core/src/svn/parser.rs` is lenient.** A log entry with no `<msg>` element becomes an empty message, and one with no `<paths>` becomes a revision with no changed paths. SVN returns exactly that shape when the reading account cannot see part of a revision (path-based `authz`), and an interrupted read can return a truncated reply. On Dec 13 the reply had the author, no `<msg>`, and 35 of 36 paths.

The strict parser for copy history (`parse_svn_copy_history`, same file, behind `SvnClient::strict_log_range` and `copy_history_at_rev`) refuses malformed paths, but its `field()` also returns an empty string for a missing `<msg>`. Leave it as it is in this story: it reads whole copy histories for lineage checkpoints, pair refresh, late publish, legacy recovery and managed removal, and a revision whose `svn:log` property was deleted has no `<msg>` at all, so refusing there would block those features for ever over one old revision. Mention it under "Found, not fixed". The ordinary `SvnClient::log` is used by sync (`fetch_svn_changes` in `crates/core/src/sync_engine.rs`), full import (`crates/core/src/import.rs`), snapshot (`crates/core/src/snapshot.rs`), late pairing, the SVN commit check and Personal mode (`crates/personal/src/svn_to_git.rs`, `crates/personal/src/initial_import.rs`).

### Goal

An incomplete SVN log reply is never imported, exported, acknowledged or used to move a cursor. The revision is retried on the next poll. This story builds the guard and the retry. Issue #428 (next wave) adds the warning with the raw reply, the audit row and the named hold after repeated failures; do not build those here.

### What to build

- In `crates/core/src/svn/`, add a completeness check. An entry is **incomplete** when it has no `<msg>` element (an empty `<msg></msg>` is a real empty message and is complete) or no `<paths>` element in a `--verbose` reply; a reply is incomplete when the XML is truncated or fails to parse. A non-zero `svn` exit is **not** part of this: it keeps its existing `CommandFailed` error and its existing `is_permanent()` classification (access denied and authentication failures stay permanent).
- `SvnClient::log` keeps its signature. On the first incomplete entry it returns a new error, `SvnError::IncompleteLogEntry { revision, missing, paths_seen, raw_excerpt, complete_prefix: Vec<SvnLogEntry> }`: `complete_prefix` holds the complete entries before it, and `raw_excerpt` is at most 4 KiB of the raw reply with URL userinfo removed (#428 logs it). Before returning it, read that one revision once more (`svn log --xml --verbose -r N`); if the second read is complete, use it and carry on. Never merge two incomplete reads.
- Do not change `parse_svn_copy_history`, `strict_log_range` or `copy_history_at_rev` (see Background).
- `is_permanent()` returns **false** for the new error, so the scheduler retries on the next poll and the error does not count towards `error_paused`.
- Callers: sync (`fetch_svn_changes`) imports `complete_prefix` and stops before the incomplete revision; full import, snapshot and late pairing refuse the whole call; no caller may turn the error into an empty result. `snapshot.rs` `copy_ancestry_if_available` maps any error to "no ancestry" today: it must propagate this one. Personal mode inherits the refusal unchanged (it retries on its next run); say so in the PR.

### Files

- **You own:** `crates/core/src/svn/` (`parser.rs`, `client.rs`, a new `log_completeness.rs` if you like), new test file `crates/core/tests/svn_incomplete_read_427.rs`. The troubleshooting text comes with #428; `docs/troubleshooting.md` is #405's in this wave.
- **Call-site change allowed:** one new variant (and its `is_permanent` arm) in `crates/core/src/errors.rs`; a few lines in `crates/core/src/sync_engine.rs` `fetch_svn_changes` to import `complete_prefix` (owned by #405 in this wave); a few lines in `crates/core/src/import.rs` (owned by #404) and `crates/core/src/snapshot.rs` where an error is turned into an empty result. Name each in the PR.
- **Do not edit:** `crates/core/src/sync_engine/conflict_apply.rs`, `crates/core/src/identity/`, `crates/web/`, `crates/daemon/src/scheduler.rs`, `tests/acceptance-lab/`, the schema.

### Acceptance criteria (real `svn`, `svnadmin`, `svnserve` and Git)

- **SVN restart in the middle of a read.** Two parts. (a) A Team pair syncs from a real `svnserve`; stop `svnserve` after a new revision is committed and let a poll run: the poll's first SVN call (`svn info`) fails, nothing is imported, the cursor does not move, and the pair is not paused; restart `svnserve` and the next poll imports the revision exactly once with the right message and every path. (b) A cut-short reply cannot be produced reliably with a real server, so add a debug-only, per-client fault hook (in the style of the existing per-engine hooks, never a process-wide environment toggle) that replaces the stdout of every `svn log` call on that client until the test clears it (so the second read in "What to build" sees it too); feed it the real reply cut off mid-entry, and the real reply with `<msg>` removed: nothing from that revision is imported, the next poll (hook cleared) imports it once.
- **Partial read by authorization.** A real `svnserve` with an `authz` file that hides one path of a revision from the sync account: the entry comes back with no `<msg>`; nothing from that revision is imported, Git, cursor and mappings are unchanged; once `authz` lets the account read the whole revision, the next poll imports it once.
- **Missing paths and truncated XML.** Parser tests for an entry with no `<paths>`, an entry with no `<msg>` (in `parse_svn_log`), and a reply cut off mid-entry: each is reported as incomplete with the right `missing` value. An entry with `<msg></msg>` is complete.
- Full import of a repository where one revision reads incompletely refuses with the typed error and writes nothing to Git.
- The scheduler retries the pair on the next poll and does not pause it (`is_permanent()` is false; a unit test asserts it).
- Every existing test still passes.

### Regression guards

`docs/reliability/regression-guards/427.json` lists at least: the restart-mid-read test, the authz partial-read test, the missing-`<msg>` parser test and the full-import refusal test.

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #427`.
