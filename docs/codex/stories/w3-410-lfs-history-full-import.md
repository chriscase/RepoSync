## The story: full import with engine LFS when history changes which files are LFS (#410)

### Background

With engine LFS on (files over the pair's size threshold are stored in Git as LFS pointers), a Team full import fails when a later SVN revision changes which files are LFS: a new large file appears, a large file shrinks below the threshold or grows above it, or one is deleted. It also fails when a file that the file policy ignores is added after the first revision. #394's PR text recorded this as pre-existing. #403 (merged) made LFS work after pairing for ongoing sync, with path-exact staging (`stage_exact_paths`, which is `pub(super)` inside `crates/core/src/sync_engine/svn_content.rs`, a file you may not edit: read it for the approach, do not call it) and exact `.gitattributes` patterns (`crate::lfs::exact_lfs_pattern`, `replace_engine_lfs_patterns`); full import in `crates/core/src/import.rs` builds each revision's commit with `refresh_export_present_engine_lfs` and records exclusions such as `policy:ignored:<path>`.

Shipped images run Git 2.39 and git-lfs 3.x: use no newer Git option (`git check-attr --source` broke LFS in the lab).

### Goal

A Team full import of any history completes when engine LFS is on, and every Git commit it writes holds LFS pointers for exactly the files over the threshold **at that revision**, with `.gitattributes` patterns to match and the LFS objects present; policy-ignored files are skipped as the policy says at every revision.

### Do this first

Write the failing real-engine tests (below) against `origin/epic/reposync-reliability-61` and read the failure before changing code. Put the failure text in the PR.

### Files

- **You own:** `crates/core/src/import.rs`, `crates/core/src/lfs.rs`, new test file `crates/core/tests/lfs_history_import_410.rs`, `docs/` pages about LFS (find them with `grep -ril lfs docs/`).
- **Do not edit:** `crates/core/src/sync_engine.rs`, `crates/core/src/sync_engine/`, `crates/core/src/pending_frontier.rs`, `crates/core/src/skip_commit.rs`, `crates/core/src/managed_remove.rs`, `crates/core/src/db/`, `crates/core/src/writer_fence.rs`, `crates/daemon/`, `tests/acceptance-lab/`. If the ongoing-sync LFS path (owned by other code) also needs a change, stop and say so.

### Acceptance criteria (real `svnadmin`, `svn`, Git and git-lfs)

Build one SVN history with engine LFS on and a 1 KiB threshold: r1 adds a small and a large file; r2 adds a second large file; r3 shrinks the first large file below the threshold; r4 grows the small file above it; r5 deletes the second large file; r6 adds a file the policy ignores; r7 renames a large file. Then:

- Full import completes. For each revision's Git commit, `git lfs ls-files` (or reading the blobs) shows pointers for exactly the files over the threshold at that revision, `.gitattributes` names exactly those paths, and every pointer's object is in the LFS store with the SVN bytes.
- Checking out each commit with LFS smudge gives the SVN bytes of that revision for every file (verify with `svn cat -r N`).
- The ignored file is never in Git and appears once in the import's exclusions; the import does not fail on it.
- After the import, ongoing sync in both directions still works for a large file (one change each way), proving the import's LFS state is what #403's ongoing sync expects.
- Without engine LFS, the same history imports exactly as before (no pointers).
- Every existing import and LFS test still passes.

### Regression guards

`docs/reliability/regression-guards/410.json` lists the per-revision pointer test, the smudge-equals-SVN test, the ignored-file test and the continue-after-import test.

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #410`.
