## The story: Personal mode carries links and stored-form keyword files (#408)

### Goal

Personal mode should carry the same kinds of files Team sync carries: links as links, `svn:keywords` and `svn:eol-style` files in SVN's stored form, and the executable bit, in initial import and in both directions, with the same refusals.

### Background

- Personal mode is `crates/personal` (initial import `initial_import.rs`, SVN to Git `svn_to_git.rs`, Git to SVN `git_to_svn.rs`, engine `engine.rs`) with the CLI in `crates/cli/src/personal/`. It uses a full export, so it is not affected by Team's patch bugs, but it still refuses SVN trees with links and expands keywords.
- Personal reconcile (#387, PR #388) changed `engine.rs`, `git_to_svn.rs`, `svn_to_git.rs` and added `crates/personal/src/reconcile/`. It is merged before this story starts; build on it and keep its tests passing.
- Team's rules and helpers to reuse: `crates/core/src/import_links.rs` (link handling, `is_git_control_name`), `SvnClient::for_team_import()` in `crates/core/src/svn/client.rs`, executable-bit and link handling in Team sync described in `docs/coworker/ordinary-sync.md` ("Which kinds of files sync"), and the Git-to-SVN verification against SVN's stored form (hold `svn_would_store_other_bytes`, #393).

### Files

- **You own:** `crates/personal/` (all of it), `crates/cli/src/personal/`, `docs/personal-branch/`.
- **Call-site change allowed:** a one-word visibility change in `crates/core/src/import_links.rs` or `crates/core/src/svn/client.rs` (owned by #407) to reuse a helper. Name it in the PR. Do not copy Team helpers into Personal.
- **Do not edit:** `crates/core/src/sync_engine.rs`, `crates/core/src/snapshot.rs`, `crates/core/src/late_pair*.rs`, `crates/core/src/pair_refresh/`, `tests/acceptance-lab/`.

### Contracts and references

- `docs/personal-branch/architecture.md` and `workflows.md`: Personal's data flow.
- `crates/personal/tests/svnserve_roundtrip.rs`: real svnserve round-trip tests to extend; keep `emit_evidence` IDs stable.
- `docs/coworker/ordinary-sync.md`: the Team behaviour to match.

### Acceptance criteria

- svnserve round-trip tests, each asserting real SVN content and properties and the real Git tree:
  - initial import of an SVN tree with a file link, a folder link, a keyword file, an `eol-style native` file and an executable file gives links as links and stored-form files;
  - SVN to Git and Git to SVN each carry a new link, a changed link target, an edit to a keyword file (SVN stores it without expansion and Git keeps stored form), and the executable bit both ways;
  - a link that leaves the tree and a `.gitattributes` link are refused by name in both directions, with nothing written;
  - a repeat cycle after each case writes nothing.
- Personal reconcile tests from #388 still pass.
- `docs/personal-branch/` lists which kinds of files sync and what is refused.

### Done checks

All house-rule checks pass locally (or are reported as not run); draft PR with `Closes #408`. If you could not run the svnserve tests, say so plainly.
