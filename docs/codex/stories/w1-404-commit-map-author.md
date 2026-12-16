## The story: the commit map records the author name Git actually stored (#404)

### Goal

The author recorded for a synced commit (in `commit_map` and in any receipt or audit row that names the Git author) must be byte for byte the author Git wrote into the commit.

### Background

Git trims some characters from the edges of an author name (leading and trailing spaces, and some quote and punctuation characters; see Git's `strbuf` "crud" handling in `ident.c`). When an SVN author maps (`crates/core/src/identity/mapper.rs`, mapping file described in `docs/identity-mapping.md`) to a name with such edges, Git commits the trimmed name, but RepoSync stores the untrimmed one. This was found during the review of #394 and is stated in its PR text as pre-existing. It affects full import (`crates/core/src/import.rs`, where the commit map row is written near the `svn_author` parameter and the "mapped SVN author" debug line) and Team sync's SVN-to-Git commit (`crates/core/src/sync_engine.rs`, where `source_svn_author` is passed).

Choose the simplest exact fix: read back the author Git stored (for example from the commit object) and record that, or normalise the mapped name exactly as Git does before both the commit and the record. Reading back is preferred because it cannot drift from Git's rules.

### Files

- **You own:** `crates/core/src/identity/` (all files), `crates/core/src/import.rs`, `docs/identity-mapping.md`, a new test file `crates/core/tests/author_edges_404.rs`.
- **Call-site change allowed:** in `crates/core/src/sync_engine.rs` (owned by #405 in this wave) you may change only the line(s) that pass the author into the commit-map or receipt write. Name them in the PR.
- **Do not edit:** `crates/core/src/sync_engine/conflict_apply.rs`, `crates/web/src/api/`, `crates/daemon/`, `tests/acceptance-lab/`, `docs/troubleshooting.md`.

### Contracts and references

- `docs/identity-mapping.md`: the mapping rules, including the LDAP mail rule added in #401.
- `crates/core/tests/managed_import_commit_map.rs`: how commit map rows are asserted today.
- Rows already written are history: do not rewrite or migrate them.

### Acceptance criteria

- Real-engine tests (real SVN repository, real bare Git) with mappings whose names have a leading space, a trailing space, surrounding quotes, and a name that is only such characters (decide and document what is stored then):
  - full import: for each commit, the author name and email in `git cat-file -p <sha>` equal the stored `commit_map` row;
  - one Team SVN-to-Git cycle: the same equality for the new commit and its receipt.
- A plain name is stored exactly as before (no change for ordinary authors).
- `docs/identity-mapping.md` states how edge characters are treated.
- Every existing test still passes.

### Done checks

All house-rule checks pass locally (or are reported as not run); the draft PR is open with `Closes #404` and names any line changed in `sync_engine.rs`.
