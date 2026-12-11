## CI and pull requests

`.github/workflows/ci.yml` runs on pull requests targeting `main` and on
pushes to `main` only. Its pull request trigger uses `paths-ignore`
(`**/*.md`, `docs/**`, `confluence-docs/**`, `.github/ISSUE_TEMPLATE/**`),
so a docs-only change skips the build. Concurrency is per pull request
(workflow name plus the PR number, or `github.ref` when there is no PR
number) with `cancel-in-progress: true`. A new push cancels the older PR run.

The Build & Test job times out after 60 minutes. The local-test-receipt job
in `pr-hygiene.yml` times out after 2 minutes. A timeout means something
hung, so investigate rather than raise the limit.

Before every push, run `make test-fast`. The Makefile documents that as the
local gate: formatting, lint, and workspace tests, with no Docker, E2E
stack, or acceptance lab. It runs `make lint` then `make test`
(`cargo clippy --workspace -- -D warnings`, `cargo fmt --check`,
`cargo test --workspace`). Put a `Local test receipt` in the PR body with
the full commit SHA and the commands run. `pr-hygiene.yml` runs on every
pull request, including docs-only ones, and warns when that heading is
missing. The warning does not fail the check.

Push fewer, complete commits. Every push re-runs CI on GitHub-hosted
runners (`ubuntu-latest`), so batch fixes instead of pushing each small
change.

Docs-only changes do not need a full CI run.

Nothing in CI may depend on a person doing something by hand. All gating
checks are automated.
