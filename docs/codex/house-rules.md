## House rules (apply to every RepoSync story)

You are working in the GitHub repository `chriscase/RepoSync`: a Rust workspace (`crates/core`, `crates/personal`, `crates/cli`, `crates/web`, `crates/daemon`) and a React/TypeScript UI in `web-ui/`. Deliver ONE complete story as ONE pull request. The story follows these rules.

### Scope: do exactly this story

- Build only what the story below asks for. If you find another defect, write it in the PR description under "Found, not fixed" and leave it alone.
- Stop and publish the draft PR, saying why, instead of working around any of these: a check you cannot make pass without weakening a test; a needed edit to a file the story says not to edit; a needed schema migration the story does not mention; an instruction here that conflicts with the code you find. A stopped, honest draft is a good result; a finished PR that broke a rule is not.
- Never run anything against a real SVN server, Git host, LDAP directory or Teams channel. Tests use local `file://` repositories, local `svnserve`, local bare Git repositories and the test capture servers that already exist.

### Branch and pull request

- Run `git fetch origin {{BASE}}` and branch from `origin/{{BASE}}`. Name the branch `{{BRANCH}}`.
- Open a **draft** pull request from `{{BRANCH}}` into `{{BASE}}`. Never target `main`, `candidate/reliability-61-20261124` or `epic/reposync-partial-52`, and never merge the Partial and Reliability branches into each other.
- One complete story per PR. Do not split it into small PRs and do not add unrelated refactors.
- If `{{BASE}}` moves while you work, merge it into your branch (`git merge origin/{{BASE}}`). Do not rebase or force-push once the PR is open: the reviewer pushes fixes to the same branch. Do not rebase onto `main`: it is far behind `{{BASE}}`, and the CI and agent rules on `main` (`AGENTS.md`, "CI and pull requests") apply here as written below.
- Push fewer, complete commits. Every push re-runs hosted CI, so batch fixes instead of pushing each small change.
- Do not merge the PR. Do not create tags or releases. Do not touch any live installation, self-hosted runner, deployment, or `.github/workflows/*`. The owner reviews and merges.

### Checks: run all of them, not only focused tests

Install `subversion`, `git-lfs` and Node 20 if missing, then run `git lfs install`. Some sandboxes inject Git configuration through the environment; clear it first or web tests fail with "ambient Git configuration injection". Use a UTF-8 locale.

```bash
unset GIT_CONFIG_COUNT $(env | grep -o '^GIT_CONFIG_\(KEY\|VALUE\)_[0-9]*')
export LC_ALL=C.UTF-8 GIT_AUTHOR_NAME="Test User" GIT_AUTHOR_EMAIL=test@example.com \
       GIT_COMMITTER_NAME="Test User" GIT_COMMITTER_EMAIL=test@example.com
# Rust: format, lint, build, full workspace tests, production build
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace
cargo test --workspace
cargo build --locked --release --workspace
# Python checks that CI runs
python3 scripts/reliability-acceptance-matrix.py --self-test
python3 scripts/reliability-acceptance-matrix.py --check --report
python3 scripts/test_git_operation_request.py
python3 scripts/test_paired_branch_hooks.py -v NativeHookTests
python3 scripts/regression_guards.py --self-test
python3 scripts/regression_guards.py --check
# Web UI: typecheck, lint, unit tests, production build
cd web-ui && npm ci && npm run typecheck && npm run lint && npm test && npm run build && cd ..
```

Shipped images run **Git 2.39**: use no Git option or command newer than that (for example `git check-attr --source` broke LFS in the lab).

Hosted checks on your PR are the `CI` workflow ("Build & Test", on every push) and `Docker UI qualification` (on the pull request). Each push restarts them and they take a long time, so push complete work and do not push to re-run a flaky check: report it instead. The reviewer may also start the hand-run acceptance lab on your branch. Known sandbox-only failures, to report and not "fix": four `pair_refresh` real-engine driver tests that fail on a Git `ls-remote` preflight in some sandboxes; an occasional 5 s timeout in `notify::teams` `interleaved_pair_events`.

**Before every push**, run the fast gate at least: `cargo clippy --workspace -- -D warnings`, `cargo fmt --check` and `cargo test --workspace` (that is `make test-fast` on `main`). Run the full list above before you open the PR and before you ask for review.

**Local test receipt.** The PR body must have a heading `Local test receipt` giving the full 40-character SHA of the commit you tested and every command you ran with its result. Update it when you push again.

**If a local check cannot run** (no Docker, no network, a missing tool), publish the draft PR anyway and say exactly which commands you could not run and why. Never claim a check passed that you did not run, and never claim hosted CI passed before it has.

### Tests

- Real behaviour, real tools: tests use real `svn`/`svnadmin`/`svnserve` and real local bare Git repositories, as the existing tests under `crates/core/tests/` and `crates/personal/tests/` do. Assert real SVN contents, properties and log, and real Git refs and trees, not only counters or return codes.
- Do not add `#[ignore]`, do not skip, weaken or delete an existing test, and do not raise a timeout to make a test pass. A missing tool must report NOT RUN, never pass.
- Fault injection uses the existing debug-only, per-engine fault hooks or a new one in the same style. No process-global environment toggles, and no sleeps used as synchronisation.
- Keep `emit_evidence` case IDs and acceptance-lab row IDs stable. If you must rename one, update every catalog and report that names it (`docs/reliability/`, `scripts/`, `tests/acceptance-lab/catalog/`).

### Regression guards: make the fix stay fixed

Add `docs/reliability/regression-guards/{{ISSUE}}.json` listing the tests that prove this story (the format is at the top of `scripts/regression_guards.py`; `228.json` is an example). List at least one test per acceptance criterion that changes behaviour, each with a one-line `proves`. Each listed test that proves changed behaviour must fail on `origin/{{BASE}}` before your change and pass after it; say in the PR which ones you saw fail first. A test that proves behaviour the story keeps unchanged ("no behaviour change") is listed too and passes on both. For a unit test in `src/`, give its full module path (`svn::parser::tests::name`). `python3 scripts/regression_guards.py --check` must pass. Never edit or delete another issue's guard file; if your story changes a guarded behaviour on purpose, stop and say so in the PR.

### Text, docs and "locale" files

- The web UI has no per-language locale files. Every label the layouts share lives in `web-ui/src/layouts/textCatalogue.ts`, with an `existing` and a `plain` wording; add or change both together, and keep each `existing` string byte for byte unless the story says otherwise (the acceptance lab finds controls by those labels). Safety and truthful-status sentences are not catalogue entries; they stay identical in every layout.
- Update every doc the change makes untrue: `README.md`, `docs/`, `docs/coworker/`, `docs/personal-branch/`, `docs/troubleshooting.md`, `KNOWN_ISSUES.md`. Say plainly what is still not handled.

### Shared files: one owner each

The story below lists the files it **owns** and the files it must **not edit** (owned by another story running in parallel). You may make a one-line call-site change in a file another story owns only if the story text allows it, and you must name it in the PR description so the reviewer can watch the overlap. If you find you need more than that, stop at the failing test, open the draft PR, and say so.

### Database migrations

The schema is a numbered, embedded migration registry in `crates/core/src/db/schema.rs` (`MIGRATIONS`, `CURRENT_SCHEMA_VERSION`). Prefer additive `kv_state` records with serde defaults over a schema bump, because a newer schema version blocks rollback to an older binary. If you must add a migration, number it one above the highest version on `origin/{{BASE}}` at the moment you open the PR, and renumber it (and the tests that assert the version) if another migration merges first, so yours always sorts after everything already merged. Say in the PR why the migration is needed and what it means for rollback.

### Pull request description

Start with `Closes #{{ISSUE}}` and `Refs #61`. Include the `Local test receipt` heading described above. Then: what changed and why; the design in a few sentences; the files you own and any call-site change in a file you do not own; every command you ran with pass/fail counts, and every one you could not run; acceptance-lab rows the change affects; the regression-guard file and which listed tests you saw fail before the change; "Found, not fixed"; known limits; any schema or `kv_state` format change and its rollback effect.
