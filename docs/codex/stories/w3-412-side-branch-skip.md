## The story: skip a held commit that came in through a side branch merged after main moved (#412)

### Background

When a Git commit cannot be written to SVN, the pair is held on it and an operator can **skip** it (`crates/core/src/skip_commit.rs`; the selection rules and refusals such as `skip_commit_non_contiguous_selection` and `skip_commit_unproven_ancestry` are there). Git-to-SVN replays the pending commits from the last synced commit to the branch tip using `crates/core/src/pending_frontier.rs` (`select_pending_batch`, `select_continuation_batch`, `verify_pending_range`, `pending_frontier_is_merge_dag`) inside `crates/core/src/sync_engine.rs`. #392 documented a limit in `docs/troubleshooting.md`: when the held commit arrived on a side branch that was merged **after** the main branch moved on, the skip is refused as `non_contiguous` (working around it by selecting earlier commits leaves those commits out of SVN and holds the merge commit next) or `unproven_ancestry` (the pair stays held).

### Write the contract first

As the **first commit** of your PR, write `docs/reliability/contracts/412-side-branch-skip.md` (house style: `docs/reliability/contracts/89-projected-changeset.md`, `63-lineage-checkpoints.md`): the commit graph cases, which commits reach SVN, in what order and as how many SVN revisions, what the skip receipt records, how checkpoints stay proven, and what is still refused. Then build exactly that. If a case cannot be made safe, keep refusing it by name and say so in the contract.

### Goal

Skipping a held commit `H` that is on a side branch merged by `M` after main moved releases the pair. Every other pending commit, including the rest of the side branch and `M`, reaches SVN **exactly once**, `H`'s change is absent from SVN, and the commit map and checkpoints stay proven, across a daemon restart in the middle.

### Files

- **You own:** `crates/core/src/skip_commit.rs`, `crates/core/src/pending_frontier.rs`, `crates/core/src/sync_engine.rs` (the merge replay and skip paths only), new test file `crates/core/tests/side_branch_skip_412.rs`, `docs/reliability/contracts/412-side-branch-skip.md`, `docs/troubleshooting.md` (replace the limit's text), `docs/coworker/held-and-unavailable.md`.
- **Do not edit:** `crates/core/src/import.rs`, `crates/core/src/lfs.rs`, `crates/core/src/keyword_repair.rs`, `crates/core/src/managed_remove.rs`, `crates/core/src/writer_fence.rs`, `crates/core/src/db/schema.rs`, `crates/daemon/src/main.rs`, `crates/web/` (unless the skip route must return a new field; name it).

### Acceptance criteria (real `svn`, `svnadmin`, bare Git)

Graph: main `A–B–C`; side branch from `A`: `S1–H–S2`; main moves to `C`; merge `M = merge(C, S2)`; `H` is made unwritable to SVN (for example a path SVN refuses, or the held kinds from #393/#405) so the pair holds on it.

- Skip `H`: the pair releases; SVN gets `S1`, `S2` (without `H`'s change) and `M` exactly once each in a documented order; SVN content at the end equals Git's `M` tree minus `H`'s change; `git log` and the commit map agree; a second poll writes nothing.
- Same, with the daemon killed (debug fault hook, not a sleep) after `S2` is written and before `M`: after restart, `M` is written once and nothing is repeated.
- Skip `H` where `H` is the merge's only side commit, and where the side branch has two held commits skipped together: both work.
- Cases the contract still refuses (for example an octopus merge, or `H` reachable by two different merges) are refused by name and leave the pair unchanged.
- Every existing skip, merge and pending-frontier test still passes.

### Regression guards

`docs/reliability/regression-guards/412.json` lists the main skip test, the restart test, the two variants and one refusal test.

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #412`, the contract as its first commit.
