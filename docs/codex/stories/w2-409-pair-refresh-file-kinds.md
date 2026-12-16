## The story: pair refresh compares links and stored-form keyword files like Team sync (#409)

### Goal

Pair refresh (preview and execute) should see a Team pair's tree the way Team sync writes it. Today it refuses SVN trees with links and compares a plain, expanded export with Git's stored-form keyword files, so an equal pair shows a false difference.

### Background

- Pair refresh lives in `crates/core/src/pair_refresh/` and `crates/core/src/pair_refresh.rs`; the web routes are in `crates/web/src/api/repos.rs` (preview, prepare, execute) and the user guide is `docs/coworker/refresh.md`. Execute works only for a local `file://` SVN URL (#69's accepted scope); keep that.
- `crates/core/src/pair_refresh/preparation.rs` says "Attribute rules, LFS pointers, symlinks and submodules need a later policy". This story is the policy for links and stored-form files only. LFS pointers and submodules keep today's behaviour.
- The rules to match come from Team sync and full import since #391 and #394: links as links, escaping links and control-name links (`is_git_control_name` in `crates/core/src/import_links.rs`) refused by name, keyword and `eol-style` files compared in SVN's stored form (`SvnClient::for_team_import()` in `crates/core/src/svn/client.rs`), executable bit compared.

### Files

- **You own:** `crates/core/src/pair_refresh/`, `crates/core/src/pair_refresh.rs`, new tests `crates/core/tests/pair_refresh_file_kinds_409.rs`, `docs/coworker/refresh.md`.
- **Call-site change allowed:** a one-word visibility change in `crates/core/src/import_links.rs` or `crates/core/src/svn/client.rs` (owned by #407). Name it in the PR.
- **Do not edit:** `crates/core/src/import.rs`, `crates/core/src/snapshot.rs`, `crates/core/src/late_pair*.rs`, `crates/personal/`, `crates/web/` (unless a response field must be added; then name it), `tests/acceptance-lab/`.

### Contracts and references

- `docs/coworker/refresh.md` and the pair refresh contracts under `docs/reliability/contracts/`: what preview proves and what execute writes.
- Existing tests `crates/core/tests/pair_refresh_*.rs`, for example `pair_refresh_source_paths.rs` and `pair_refresh_workspace_entries.rs`.

### Acceptance criteria

- With a local `file://` SVN and a bare Git pair made by Team full import, preview reports no difference for a tree holding a file link, a folder link, a keyword file, an `eol-style native` file and an executable file.
- Preview reports the real difference, by path and kind, when one side changes a link target, a keyword file's stored text, or the executable bit.
- Execute of an update over such a tree writes the expected result on both sides and a repeat preview shows no difference.
- An escaping link and a control-name link are refused by name; nothing is claimed or journaled.
- Every existing pair refresh test still passes (four real-engine driver tests may fail only on a sandbox `ls-remote` preflight, as the house rules say).
- `docs/coworker/refresh.md` says which kinds of files refresh compares and how.

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #409`.
