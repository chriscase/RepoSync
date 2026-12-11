## The story: Git to SVN refuses by name what SVN cannot hold (#405)

### Goal

Three Git-to-SVN cases in Team sync end today in a raw error or carry content the other direction refuses. Each must become a named hold, raised before any SVN write, with Git and SVN unchanged, and released the same way the existing holds are.

### Background

Team sync's Git-to-SVN path is `sync_git_to_svn` and its helpers in `crates/core/src/sync_engine.rs`; commits are written and verified through `crates/core/src/svn_commit.rs`. Existing named holds to copy the style of: `git_submodule`, `svn_folder_holds_other_content`, `svn_would_store_other_bytes` (search for those strings). How a hold is released: the operator skip (`crates/core/src/skip_commit.rs`, `docs/troubleshooting.md`) or a later commit that removes the cause.

1. **Control-name links.** SVN-to-Git refuses a link named `.gitignore`, `.gitattributes` or `.gitmodules` at any depth (`is_git_control_name` in `crates/core/src/import_links.rs`), because Git reads rules through such a file. Git-to-SVN still carries one into SVN. Refuse it by name in Git-to-SVN too, so the two directions agree.
2. **Mixed line endings in an `svn:eol-style native` file.** A Git commit that gives such a file mixed CRLF/LF endings fails in `svn commit` with `E135000` (stated in #393's PR text). Detect it before the commit and hold by name.
3. **File replaced by a folder after a submodule skip.** After an operator skip releases a commit that replaced a file with a submodule, SVN still holds the file; a later commit that puts a folder at that path fails as an I/O error (stated in #392's PR text). Hold by name instead, naming the path.

Pick hold names in the existing style (lowercase, underscore, says what is wrong), for example `git_control_name_link`, `svn_eol_style_mixed_endings`, `svn_file_where_git_has_folder`. Each hold writes the same audit row and pair state as the existing holds.

Since #403, Team's SVN-derived commits are staged path-exact (`svn_content::stage_exact_paths` in `crates/core/src/sync_engine/svn_content.rs`) and never touch submodule entries; keep that true.

### Files

- **You own:** `crates/core/src/sync_engine.rs`, `crates/core/src/svn_commit.rs`, `crates/core/src/skip_commit.rs`, a new test module `crates/core/tests/team_mode_e2e/git_to_svn_named_holds.rs` (register it in `crates/core/tests/team_mode_e2e.rs`), `docs/troubleshooting.md`, `docs/coworker/held-and-unavailable.md`, `docs/coworker/ordinary-sync.md`.
- **Others may make one-line call-site changes** in `sync_engine.rs` this wave (#404 for the author passed to the commit map). Expect that hunk when you merge the base.
- **Do not edit:** `crates/core/src/import_links.rs` (call `is_git_control_name`; if it must become `pub`, that one-word change is allowed and must be named in the PR), `crates/core/src/import.rs`, `crates/core/src/sync_engine/conflict_apply.rs`, `crates/web/`, `crates/daemon/`, `tests/acceptance-lab/`.

### Contracts and references

- `docs/coworker/ordinary-sync.md`, section "Which kinds of files sync": the claims your change must keep true.
- `crates/core/tests/team_mode_e2e/svn_content_parity.rs`: real-engine Team tests with both-sides checks to follow.
- #392, #393, #394 PR descriptions: where each limit was found.

### Acceptance criteria

- For each of the three cases, a real-engine Team test shows: the named hold and its audit row; SVN youngest revision unchanged; Git checkpoint and SVN cursor unchanged; no partial SVN transaction left; then release by operator skip (and, where it applies, by a later fixing commit), after which both sides hold the same tree and a repeat cycle writes nothing.
- A link with an ordinary name, a file with consistent line endings in an `eol-style native` file, and a folder replacing a file in the ordinary case still sync as before (keep or add one positive test each).
- `docs/troubleshooting.md` and `docs/coworker/held-and-unavailable.md` describe each new hold, what it means and what to do.
- Every existing test still passes.

### Done checks

All house-rule checks pass locally (or are reported as not run); the draft PR is open with `Closes #405` and lists the new hold names.
