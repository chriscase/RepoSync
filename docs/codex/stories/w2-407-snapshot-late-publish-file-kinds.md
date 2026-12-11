## The story: snapshot import and late pair publish carry links and stored-form keyword files (#407)

### Goal

Every way a Team pair's first Git history is made should give the same Git tree for the same SVN tree. Since #394, Team full import and Team sync carry SVN links as links and keep `svn:keywords` files in SVN's stored (unexpanded) form. Snapshot import and late pair publish still refuse links and expand keywords. Bring them to the same rules.

### Background

- What #394 built: `SvnClient::for_team_import()` in `crates/core/src/svn/client.rs` (an export that keeps stored form), `crates/core/src/import_links.rs` (link handling, control-name refusal `is_git_control_name`, the commit made by CLI Git from a verified index), and `copy_tree_with_policy` / `verify_export_projection` in `crates/core/src/import.rs`. Read #394's PR description and `docs/coworker/ordinary-sync.md` ("Which kinds of files sync").
- Snapshot import: `crates/core/src/snapshot.rs` (its verifier today rejects symlink blobs as "unsupported symlink"; tests `rs88_*` in that file pin it) and the web routes in `crates/web/src/api/repos.rs` that start it.
- Late pair publish: `crates/core/src/late_pair_publish.rs`, `crates/core/src/late_pair.rs`, records in `crates/core/src/db/late_pair_publish_operations.rs`.
- The rules to match: links as links (file and folder targets), links that leave the tree refused, control-name links refused by name, keyword and `eol-style` files in stored form, executable bit carried, file policy and LFS threshold applied as full import applies them.

### Files

- **You own:** `crates/core/src/snapshot.rs`, `crates/core/src/late_pair_publish.rs`, `crates/core/src/late_pair.rs`, `crates/core/src/import.rs`, `crates/core/src/import_links.rs`, `crates/core/src/svn/client.rs`, a new test file `crates/core/tests/file_kinds_snapshot_late_407.rs`, the "Which kinds of files sync" section of `docs/coworker/ordinary-sync.md`.
- **Do not edit:** `crates/personal/` (#408), `crates/core/src/pair_refresh/` and `crates/core/src/pair_refresh.rs` (#409), `tests/acceptance-lab/`. #408 and #409 may call helpers in `import_links.rs`; if one of them needs a helper made public they will make a one-word visibility change and name it.

### Contracts and references

- `docs/reliability/88-import-snapshot-verification.md`: the snapshot verification contract. Extend it for links and stored-form files; do not loosen what it proves.
- `docs/reliability/contracts/`: lineage and checkpoint contracts that late pair publish must keep.
- `crates/core/tests/team_mode_e2e/svn_content_parity.rs`: both-sides equality checks to reuse.

### Acceptance criteria

- Real-engine tests, for snapshot import and for late pair publish, of one SVN tree holding: a file link, a folder link, a link that leaves the tree, a `.gitignore` link, a keyword file, an `eol-style native` file, an executable file. The tree equals what Team full import makes from the same SVN tree (compare Git tree IDs), the two refused links are refused by name, and one Team cycle in each direction afterwards writes nothing and holds nothing.
- The snapshot verifier still rejects what it rejected for safety (links escaping the tree, unknown kinds) with its existing messages.
- `docs/coworker/ordinary-sync.md` no longer lists snapshot import and late pair publish as exceptions; `docs/reliability/88-import-snapshot-verification.md` describes the new rules.
- Every existing test still passes.

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #407`; PR lists the acceptance-lab rows that may change (`PAIR-IMPORT-SNAPSHOT`, `PAIR-LATE-PUBLISH`, `PAIR-LATE-EXISTING-SVN`).
