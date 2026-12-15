## The story: warn with the raw SVN reply when a revision reads incompletely, and hold a pair that keeps failing (#428)

### Background

#427 (merged in wave 1) made `SvnClient::log` refuse an incomplete SVN log reply with a typed error that carries the revision, what was missing, the path count and a bounded, redacted excerpt of the raw reply, and made sync retry it on the next poll. Read that PR and its tests before you start. On 2026-12-13 a site running the older legacy build replayed a revision that SVN had returned incompletely after a restart, and nothing in the logs said so; the cause (path-based authorization or a cut-short read) could only be guessed.

### Goal

1. Every time a pair meets an incomplete revision, an operator can see it: a `warn` log line and an audit row naming the pair, the revision, what was missing and the raw excerpt, without flooding the log on every poll.
2. A revision that keeps reading incompletely (for example a permanent `authz` rule, or a revision whose `svn:log` property was deleted) does not retry silently for ever: after a bounded number of consecutive polls the pair is **held by name** `svn_revision_incomplete`, shown on the pair's status like the other named holds, and releases on its own when a complete read succeeds.

### What to build

- Count consecutive incomplete reads per pair and revision in a `kv_state` record (serde defaults; no schema migration). Reset it when the revision reads completely or the cursor moves past it.
- First occurrence (and each time the missing parts change): `warn!` with pair, revision, missing parts, paths seen, and the excerpt; one audit row (`svn_revision_incomplete_seen`). Later identical occurrences only update the counter.
- At the threshold (5 consecutive polls; make it a named constant, documented): hold the pair with the named reason `svn_revision_incomplete`, one audit row, and show it in the pair status the web UI already renders for named holds. The status text says what was missing and the two usual causes: the sync account cannot read every path of that revision (fix the `authz` rule) or the revision's log message property was removed (restore it). Show it the way the named holds from #392, #393 and #405 are shown, but note that those are `is_permanent() == true` errors, and the scheduler sets `error_paused` after three permanent errors (`crates/daemon/src/scheduler.rs`) and then skips the pair, so it could never see the complete read that clears the hold. This hold must not be permanent and must not count towards `error_paused`: the pair keeps polling while held.
- The hold clears by itself on the next complete read; the pair then syncs the revision once.
- `docs/troubleshooting.md`: a section "SVN revision read incompletely" explaining the log line, the audit row, the hold, and how to tell an authorization gap from an interrupted read (the first repeats with the same path count every poll; the second clears on the next poll).

### Files

- **You own:** `crates/core/src/sync_engine.rs` (the incomplete-read handling around `fetch_svn_changes`), a new `crates/core/src/sync_engine/incomplete_read.rs`, `crates/daemon/src/scheduler.rs` (only if the status or retry path needs it), new test file `crates/core/tests/svn_incomplete_read_diagnostics_428.rs`, `docs/troubleshooting.md`.
- **Call-site change allowed:** one new variant or field in `crates/core/src/errors.rs` if the hold needs it; a status label in `web-ui/src/layouts/textCatalogue.ts` (both wordings) if the hold needs a new label, and the field that carries it in `crates/web/src/api/repos.rs`. Name them in the PR.
- **Do not edit:** `crates/core/src/svn/client.rs` (owned by #407 in this wave) or the rest of `crates/core/src/svn/` (if #427's error lacks a field you need, stop and say so), `crates/core/src/import.rs`, `crates/core/src/snapshot.rs`, `crates/core/src/late_pair*.rs`, `crates/personal/`, `crates/core/src/pair_refresh*`.

### Acceptance criteria (real `svnserve` with an `authz` file)

- One incomplete poll: one `warn` line and one audit row with the revision, the missing parts and an excerpt no longer than the bound; no password or URL userinfo appears anywhere (assert on a URL that contains `user:secret@`).
- Ten polls of the same incomplete revision: still one `seen` audit row; the hold appears exactly at the threshold with one hold audit row; the pair's status shows `svn_revision_incomplete` with the explanatory text; the pair is never set to `error_paused`.
- After `authz` is fixed, the next poll imports the revision once, clears the hold and the counter, and writes the usual audit rows.
- A daemon restart keeps the counter and the hold (they are in `kv_state`).
- Every existing test still passes.

### Regression guards

`docs/reliability/regression-guards/428.json` lists the four acceptance tests above.

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #428`.
