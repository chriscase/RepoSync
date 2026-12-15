## The story: repair keyword files that imports before #394 left expanded in Git (#411)

### Background

`svn:keywords` files (for example a file with `$Id$` and `svn:keywords=Id`) are stored by SVN in unexpanded form (`$Id$`) and shown expanded in a checkout. Since #394 (merged 2026-12-09), Team import and sync keep SVN's stored form in Git. Pairs imported **before** #394 hold the expanded text in Git. On those pairs a Git edit to such a file is held with `svn_would_store_other_bytes` (see `crates/core/src/sync_engine.rs`), and the legacy site upgrade (#399, `crates/core/src/legacy_site_tree.rs`) refuses a keyword file expanded in Git at the tip. `legacy_site_tree.rs` already has the rule for putting expanded keywords back in stored form: `contract_keywords(bytes, property)` and `keyword_names`. Operators need a supported, one-time way to bring those files back.

### Write the contract first

There is no committed contract for this yet. As the **first commit** of your PR, write `docs/reliability/contracts/411-keyword-repair.md` (look at `docs/reliability/contracts/65-managed-remove.md` and `68-snapshot-init.md` for the house style): what preview reports, what apply writes, what is refused and why, how it is journaled, and how it is undone. Then build exactly that. If the code shows a part of the contract cannot work, change the contract in the same PR and say why.

### Goal

An operator command and web action, **preview** and **apply**, for one Team pair:

- **Preview** lists every file at the Git tip that carries `svn:keywords` in SVN (at the pair's SVN checkpoint) and whose Git bytes differ from SVN's stored bytes (`git_bytes != stored`) only by expanded keywords (`contract_keywords(git_bytes) == stored`). Files already equal to the stored form are not listed. It lists separately any keyword file whose Git bytes differ in some other way (those are not touched). No writes.
- **Apply** writes **one Git commit** on the pair's branch replacing those files' bytes with SVN's stored bytes, with a clear message and the tool's own receipt so it is never sent back to SVN, and pushes it. **No SVN write.** It is journaled (a `kv_state` record, no schema migration) so a crash between commit and push is finished or rolled back on restart, and running apply again is a no-op.
- Refused while the pair is syncing, held for any other reason, has pending Git-to-SVN work, or is not a Team pair; each refusal is named.
- After apply, a Git edit to one of those files syncs to SVN (it is no longer held), and the legacy site upgrade's check passes for that tip.

### Files

- **You own:** new `crates/core/src/keyword_repair.rs`, `crates/core/src/legacy_site_tree.rs` (only to make `keyword_names` `pub(crate)`; `contract_keywords` already is), new CLI file `crates/cli/src/keyword_repair.rs`, new web route file `crates/web/src/api/keyword_repair.rs`, new test `crates/core/tests/keyword_repair_411.rs`, `docs/reliability/contracts/411-keyword-repair.md`, new `docs/coworker/keyword-repair.md`.
- **Call-site change allowed:** the subcommand registration in `crates/cli/src/main.rs` (owned by #418 in this wave: a `mod` line, an enum variant and a match arm), one line each in `crates/core/src/lib.rs` and `crates/web/src/api/mod.rs` (route registration), and one link line to `docs/coworker/keyword-repair.md` from the `svn_would_store_other_bytes` entry in `docs/troubleshooting.md` (owned by #412 in this wave). Name them.
- **Do not edit:** `crates/core/src/sync_engine.rs`, `crates/core/src/import.rs`, `crates/core/src/lfs.rs`, `crates/core/src/pending_frontier.rs`, `crates/core/src/skip_commit.rs`, `crates/core/src/managed_remove.rs`, `crates/core/src/writer_fence.rs`, `crates/daemon/`, `web-ui/` (a UI button is a later story; the API and CLI are enough).

### Acceptance criteria (real `svn`, `svnadmin`, Git)

- A pair set up the pre-#394 way (write the expanded text into Git with a plain commit, as a pre-#394 import would have) with three keyword files (`Id`, `Revision`, `Author Date`), one non-keyword file and one keyword file edited in Git: preview lists the three as repairable and the edited one separately.
- Apply writes one commit touching exactly the three files; their Git bytes equal `svn cat` of the stored form (use `svnadmin dump` or `svn cat` with `--ignore-keywords` to read the stored bytes); SVN's head revision is unchanged; a second apply writes nothing.
- After apply, a Git edit to one repaired file reaches SVN with the right stored bytes and is not held.
- A crash injected between commit and push (debug-only per-engine fault hook) is completed on restart with one commit pushed, never two.
- Each refusal (syncing, held, pending Git work, Personal pair) is returned by name and writes nothing.

### Regression guards

`docs/reliability/regression-guards/411.json` lists the preview, apply, edit-after-repair, crash-recovery and refusal tests.

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #411`, the contract as its first commit.
