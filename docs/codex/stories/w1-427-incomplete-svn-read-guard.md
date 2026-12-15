## The story: never import an SVN revision that was read incompletely (#427)

### Background

A company site running the older legacy build replayed an old SVN revision into Git on 2026-12-13 after its SVN server restarted (issue #426 fixes that line). The Reliability epic already recognises its own copies by per-pair receipt, not by the `[reposync]` text, so the same replay cannot happen here the same way. But the root cause applies here too: **`parse_svn_log` in `crates/core/src/svn/parser.rs` is lenient.** A log entry with no `<msg>` element becomes an empty message, and one with no `<paths>` becomes a revision with no changed paths. SVN returns exactly that shape when the reading account cannot see part of a revision (path-based `authz`), and an interrupted read can return a truncated reply. On Dec 13 the reply had the author, no `<msg>`, and 35 of 36 paths.

The strict parser for copy history (`parse_svn_copy_history`, same file) and `SvnClient::strict_log_range` (`crates/core/src/svn/client.rs`) already refuse malformed entries; the ordinary `SvnClient::log` used by sync (`fetch_svn_changes` in `crates/core/src/sync_engine.rs`), full import (`crates/core/src/import.rs`), snapshot, late pairing and the SVN commit check does not.

### Goal

An incomplete SVN log reply is never imported, exported, acknowledged or used to move a cursor. The revision is retried on the next poll. This story builds the guard and the retry. Issue #428 (next wave) adds the warning with the raw reply, the audit row and the named hold after repeated failures; do not build those here.

### What to build

- In `crates/core/src/svn/`, add a completeness check used by `SvnClient::log` (so every caller gets it without edits): an entry is **incomplete** when it has no `<msg>` element (an empty `<msg></msg>` is a real empty message and is complete), no `<paths>` element in a `--verbose` reply, or a path element with no text; a reply is incomplete when the XML is truncated or fails to parse, or `svn` exited non-zero. Keep the entries before the first incomplete one; return a new typed error, for example `SvnError::IncompleteLogEntry { revision, missing, paths_seen, raw_excerpt }`, for the first incomplete revision, carrying a bounded (4 KiB) excerpt of the raw reply with URL userinfo removed for #428 to use.
- Decide in the PR, per caller, whether it should take "entries before the incomplete one" or refuse the whole call. Sync (`fetch_svn_changes`) may import the complete prefix and must stop at the incomplete revision; full import, snapshot and late pairing refuse the whole call.
- `is_permanent()` must return **false** for the new error so the scheduler retries it on the next poll; it must not count towards a pause. Make sure no caller turns it into an empty change set.
- Before returning the error, read the one revision once more (`svn log --xml --verbose -r N`); if that read is complete, use it. Never merge two incomplete reads.

### Files

- **You own:** `crates/core/src/svn/` (`parser.rs`, `client.rs`, a new `log_completeness.rs` if you like), new test file `crates/core/tests/svn_incomplete_read_427.rs`. The troubleshooting text comes with #428; `docs/troubleshooting.md` is #405's in this wave.
- **Call-site change allowed:** one new variant (and its `is_permanent` arm) in `crates/core/src/errors.rs`; at most a few lines in `crates/core/src/sync_engine.rs` `fetch_svn_changes` (owned by #405 in this wave) and in `crates/core/src/import.rs` (owned by #404) if they turn an error into an empty result. Name each in the PR.
- **Do not edit:** `crates/core/src/sync_engine/conflict_apply.rs`, `crates/core/src/identity/`, `crates/web/`, `crates/daemon/src/scheduler.rs`, `tests/acceptance-lab/`, the schema.

### Acceptance criteria (real `svn`, `svnadmin`, `svnserve` and Git)

- **SVN restart in the middle of a read.** A Team pair syncs from a real `svnserve`. Stop `svnserve` while `svn log` for a new revision is being read (use a debug-only, per-engine fault hook that pauses between starting the read and parsing it, in the style of the existing hooks; no sleeps as synchronisation), restart it, and let the next poll run. The revision is imported into Git exactly once, with the right message and every path; the SVN cursor moves only after that.
- **Partial read by authorization.** A real `svnserve` with an `authz` file that hides one path of a revision from the sync account: the entry comes back with no `<msg>`; nothing from that revision is imported, Git, cursor and mappings are unchanged; once `authz` lets the account read the whole revision, the next poll imports it once.
- **Missing paths and truncated XML.** Parser tests for an entry with no `<paths>`, a path with no text, and a reply cut off mid-entry: each is reported as incomplete with the right `missing` value. An entry with `<msg></msg>` is complete.
- Full import of a repository where one revision reads incompletely refuses with the typed error and writes nothing to Git.
- The scheduler retries the pair on the next poll and does not pause it (`is_permanent()` is false; a unit test asserts it).
- Every existing test still passes.

### Regression guards

`docs/reliability/regression-guards/427.json` lists at least: the restart-mid-read test, the authz partial-read test, the missing-`<msg>` parser test and the full-import refusal test.

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #427`.
