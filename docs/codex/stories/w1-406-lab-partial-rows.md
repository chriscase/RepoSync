## The story: give the acceptance lab's harness-only PARTIAL rows real verdicts (#406)

### Goal

The acceptance lab reports 17 PARTIAL rows on the full suite. Some are PARTIAL only because the harness cannot see the outcome. Turn each in-scope row into PASS through a real assertion, or leave it PARTIAL with one exact sentence saying what cannot be observed and why. Change harness code only.

### Background

The lab is self-contained: a real RepoSync daemon and web UI against Apache SVN, Gitea and OpenLDAP in Docker, driven by Playwright. Entry point `scripts/acceptance-lab.sh` (`test --suite smoke|full --candidate <full SHA> --seed 1`); harness in `tests/acceptance-lab/` (catalog `catalog/operations.json`, handlers `playwright/handlers.ts`, runtime `playwright/runtime.ts`, regression specs `specs/regressions/`, gate `src/ci-gate.mjs`). `docs/acceptance-lab/README.md` explains verdicts (PARTIAL is not PASS; retries are 0) and classifies each row. Hosted runs use the hand-started workflow `.github/workflows/acceptance-lab.yml` (do not edit it).

Rows in scope: `PAIR-CANCEL-IMPORT`, `PAIR-CANCEL-RESTART-GENERATION`, `PAIR-GENERATION`, `PAIR-LATE-PUBLISH`, `PAIR-RECOVERY-POSTWRITE`, `PAIR-RESTART-HELD`, `PAIR-RESTORE-PREWRITE`, `LAB_LOST_REPLY`, `GIT-CONCURRENT-TIP`, `WEB-SETUP`, `WEB-RECONNECT`. Also confirm the `GIT-MERGE-DAG` fix described in the README holds (it failed intermittently on a 25 s wait before the handler waited for both Git checkpoints).

`WEB-RECONNECT`: the shipped page has no WebSocket client; live status is HTTP polling (`web-ui/src/statusObservation.ts`), which already shows "Status unavailable / malformed" or "Status observation stale" when polling fails or ages past 45 s, and recovers on the next poll. Assert that the open dashboard shows that state while the daemon is down and recovers without reload afterwards, and update the row's contract text in the catalog and README to describe polling. That is a change to the row's wording, so say it clearly in the PR.

Out of scope (leave as they are): `PAIR-REFRESH-*` (refresh executes only on local `file://` SVN; issue #414), `LAB_GITEA_API_NOT_GHE` (by design), `LDAP-*`, `GIT-TAG-LIFECYCLE`, `GIT-LFS-ONGOING`, `LAB_PERSONAL_ROUNDTRIP`, `R01_SVNSERVE_POST_WRITE_RECOVERY`.

### Files

- **You own:** `tests/acceptance-lab/` (all of it), `docs/acceptance-lab/README.md`.
- **Do not edit:** any product code (`crates/`, `web-ui/`), `.github/workflows/`, `scripts/acceptance-lab.sh` unless a harness bug is there (then name it in the PR).

### Contracts and references

- `docs/acceptance-lab/README.md`: verdict rules and the per-row classification tables.
- `tests/acceptance-lab/catalog/operations.json`: each row's claimed contract (`SUPPORTED`, `SAFE_REFUSAL_REQUIRED`, `NOT_IMPLEMENTED`).
- `docs/reliability/` contracts for cancellation (`import-cancellation.md`), generation and recovery, which define what each PAIR row should observe.

### Acceptance criteria

- Each in-scope row is PASS with a real assertion of the outcome the row claims (state after a fault point or restart, both sides equal where the row claims sync), or PARTIAL with one sentence in the README naming the missing observation. No row becomes PASS by weakening its assertion or its contract.
- `WEB-RECONNECT` asserts the unavailable or stale state during the outage and recovery without reload; its contract text describes polling.
- A product defect found is not fixed here: report it in the PR and open an issue for it.
- The harness typechecks and its unit tests pass: `cd tests/acceptance-lab && npm ci && npm run typecheck && node --test src/*.test.mjs`. (`npm test` runs Playwright against a running lab; see the next line.)
- If Docker is available, run `scripts/acceptance-lab.sh test --suite full --candidate $(git rev-parse HEAD) --seed 1` and paste the totals. If not, say so; the reviewer will start the hosted lab on your branch.

### Done checks

House-rule checks that apply to harness-only changes (the Rust and web checks must still pass unchanged), draft PR with `Closes #406`, and a before/after table of the in-scope rows.
