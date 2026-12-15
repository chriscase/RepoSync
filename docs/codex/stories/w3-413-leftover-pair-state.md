## The story: remove leftover pair state (#413)

### Background

Three leftovers from earlier stories:

1. **Removal leaves `kv_state` keys.** Managed removal of a pair (`crates/core/src/managed_remove.rs`, `crates/core/src/db/` managed-removal queries, the #65 contract in `docs/reliability/contracts/65-managed-remove.md`) deletes the pair's rows but leaves its per-pair `kv_state` keys (keys that embed the pair's `repo_id`, for example `skip_commit::exclusion_receipt_key(repo_id, sha)` and `pending_frontier::…::state_key(repo_id)`; search for `repo_id` in key builders across `crates/core/src/`).
2. **Dead first-pair path in the daemon.** `crates/daemon/src/main.rs` (around "Set repo_id from the first enabled repository for per-repo keys") sets the engine's `repo_id` from the first enabled repository by name. Since engines are per pair this path is dead or wrong.
3. **Unused per-pair Teams column.** `repositories.teams_webhook_url` is no longer read since one global Teams channel was chosen (#344); the global setting is the `kv_state` key `teams_webhook_url`.

### Goal

1. Managed removal deletes **that pair's** `kv_state` keys, in the **same transaction** as its rows, and nothing else. List the key families in the PR. Keys of an archived pair that the #65 contract says are kept stay kept.
2. The dead path is removed with no behaviour change.
3. The column is no longer read or written by any code path (models, queries, API, daemon, scheduler). **Do not drop the column**: a schema change blocks rolling back to an older binary; leave a comment and a line in `KNOWN_ISSUES.md` that the drop waits for a migration needed anyway.

### Files

- **You own:** `crates/core/src/managed_remove.rs`, `crates/core/src/db/` managed-removal query code (not `schema.rs`), `crates/daemon/src/main.rs`, `crates/core/src/models.rs` (only the `teams_webhook_url` field), `crates/core/src/db/queries.rs` (only that column), new test file `crates/core/tests/leftover_pair_state_413.rs`, `KNOWN_ISSUES.md`, `docs/reliability/contracts/65-managed-remove.md` (state the key cleanup).
- **Call-site change allowed:** removing `teams_webhook_url: None` lines in `crates/daemon/src/scheduler.rs` and its tests, and in `crates/web/src/api/config.rs` if it reads the column (not the global key). Name them.
- **Do not edit:** `crates/core/src/db/schema.rs`, `crates/core/src/skip_commit.rs`, `crates/core/src/pending_frontier.rs`, `crates/core/src/sync_engine.rs`, `crates/core/src/import.rs`, `crates/core/src/lfs.rs`, `crates/core/src/writer_fence.rs`.

### Acceptance criteria

- With two pairs that each have keys in every per-pair family, removing one deletes exactly its keys and rows; the other pair's keys, and global keys such as `teams_webhook_url`, are untouched. A failure injected after the row delete rolls the keys back too (same transaction).
- Removing an archived pair keeps what the #65 contract keeps.
- `grep -rn teams_webhook_url crates/` shows only the schema, the global `kv_state` key users and a comment; the web config API still returns the global Teams URL; every Teams notifier test passes.
- The daemon starts and syncs two pairs exactly as before (existing daemon tests pass).
- Every existing removal test passes.

### Regression guards

`docs/reliability/regression-guards/413.json` lists the key-cleanup, rollback and archived-pair tests.

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #413`.
