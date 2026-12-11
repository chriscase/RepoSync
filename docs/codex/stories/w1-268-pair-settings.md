## The story: refuse unusable pair settings when they are saved, and record the scheduler's refusal (#268)

### Goal

A pair's stored settings should never be ones that scheduled sync silently skips. Every way of saving a pair refuses a value the scheduler cannot use, and when the scheduler does meet one (a pair saved before a check existed), it says so in the audit log and on the pair, not only in the daemon log.

### Background

Issue #268 began as "setup and config routes check only for a session, not the administrator role". The role checks are done (`require_admin` in `crates/web/src/api/setup.rs` and `crates/web/src/api/config.rs`), and #377 made setup apply refuse an unusable SVN address. What is left:

1. **Setup apply still accepts an empty SVN address.** In `apply_config` (`crates/web/src/api/setup.rs`), "an address left empty is stored as before (the pair page reports it)". Refuse it instead, with the same wording style as the other refusals, before anything is written.
2. **Path rules are not validated on save.** `PUT /api/repos/:id` (`update_repo` in `crates/web/src/api/repos.rs`, body `RepositorySettingsUpdate` in `crates/core/src/db/queries.rs`) stores `allowed_paths` and `blocked_patterns` as sent. A value that is not a JSON array of strings is accepted, and the daemon then skips the whole repository (the acceptance lab's `LAB_SCOPES` row hit exactly this; see `docs/acceptance-lab/README.md`). Refuse such a value on create, update and setup apply. Keep the existing rule that a stored value which is unchanged by the request is not re-checked, so an old pair can still be edited.
3. **The scheduler refuses quietly.** `crates/daemon/src/scheduler.rs` checks only the Git branch name before a cycle (`git_branch_name_problem`, around the comment "A row saved before branch names were checked") and logs a `warn!`. `Repository::sync_configuration_problem()` in `crates/core/src/models.rs` is the full check (branch, SVN address, path-rule JSON) and is already used by the web API and shown on the pair page (`SyncSettingsProblemNotice` in `web-ui/src/pages/RepoDetail.tsx`). Make the scheduler use `sync_configuration_problem()` as its single gate, and write one audit row (action `sync_refused`, author `scheduler`, details naming the setting and problem, no secret or full URL in it) when a pair is first refused for a given problem. Do not write a row every cycle for the same unchanged problem; write a new one when the problem changes or after the pair is corrected and breaks again.

### Files

- **You own:** `crates/web/src/api/setup.rs`, `crates/web/src/api/repos.rs` (create/update validation only), `crates/core/src/models.rs`, `crates/core/src/db/queries.rs` (only `RepositorySettingsUpdate` and its validation), `crates/daemon/src/scheduler.rs`, tests under `crates/web/tests/` and `crates/daemon/src/scheduler/` (add a new `*_tests.rs` there), `docs/configuration.md`.
- **Do not edit** (other stories in this wave own them): `crates/core/src/sync_engine.rs`, `crates/core/src/import.rs`, `crates/core/src/identity/`, `crates/core/src/sync_engine/conflict_apply.rs`, `tests/acceptance-lab/`, `docs/troubleshooting.md`, `docs/acceptance-lab/README.md`.

### Contracts and references

- `crates/core/src/models.rs` `sync_configuration_problem` and `svn_branch_address_problem`: the definition of "usable".
- `crates/web/tests/setup_apply_mapping_268.rs` and `crates/web/tests/admin_boundaries.rs`: existing #268 tests to extend.
- `crates/daemon/src/scheduler/git_branch_guard_tests.rs`, `allowed_paths_tests.rs`, `blocked_patterns_tests.rs`: existing scheduler tests to follow.
- `docs/coworker/held-and-unavailable.md`: how refusals are described to users.

### Acceptance criteria

- Setup apply with an empty SVN URL answers 400 and writes nothing (pair row, config file and `kv_state` unchanged).
- Create, update and setup apply answer 400 for `allowed_paths` or `blocked_patterns` that are not a JSON array of strings (a bare string, an object, an array holding a number, invalid JSON), and store nothing. A valid array, `null` and an unchanged stored value are accepted.
- A pair stored with any value `sync_configuration_problem()` reports (insert it directly in the test database) is not synced by the scheduler, gets exactly one `sync_refused` audit row naming the setting across several cycles, gets a second row only after the problem changes, and syncs normally once corrected. Assert no Git or SVN command ran for it.
- Every existing test still passes.
- Close #268 only when all of its remaining items are covered; the PR text maps each item on #268 to the test that covers it.

### Done checks

All house-rule checks pass locally (or are reported as not run), the draft PR is open with `Closes #268`, and the PR text lists the audit-row wording.
