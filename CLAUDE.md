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

## CI run policy (standing rule)

CI must never run its full suite on every push. A push to a branch that is not a promotion branch runs only the lightest fast checks: unit tests and lint at most.

Heavy suites, emulator jobs, end-to-end tests, and the full quality, consumer, export and audio gates run only at ready-for-merge or promotion events. Those events are a pull request marked ready to merge with the `ready-for-merge` label, a promotion pull request into main, integration or staging (for example integration to main), and a merge to main. This is the tiered CI Chris approved on December 11, 2026, based on the 7-day CI audit. Don't add a workflow, job or trigger that breaks it.

No CI gate may depend on Chris doing anything by hand. Every gating check must be automated, deterministic and fast. Labels that agents apply, such as `ready-for-merge`, count as automated. Real-phone and other hands-on testing happens outside CI and never blocks a merge or promotion.
