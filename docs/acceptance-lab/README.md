# Acceptance lab

This is the portable full-stack lab for issue #62. It runs the real RepoSync daemon and the shipped React bundle against synthetic LDAP, Apache SVN, and Gitea. It does not recreate the sync algorithm or mount the UI as a component test.

GitHub-hosted `ubuntu-24.04` is the runtime qualification host. A checkout on a developer Mac is not that qualification. Cursor Cloud and an Omarchy Ubuntu VM use this same launcher and are **NOT_RUN** until that host is exercised.

## One command

From a clean checkout, with Docker and the lab npm package installed:

```bash
npm --prefix tests/acceptance-lab ci --ignore-scripts
npm --prefix tests/acceptance-lab exec -- playwright install --with-deps chromium
scripts/acceptance-lab.sh test --suite smoke --candidate "$(git rev-parse HEAD)" --seed 1
```

`--suite` is `smoke`, `full`, or `soak`. `--candidate` must be the full lowercase SHA of `HEAD`. `--seed` is an integer. Add `--keep` to leave that run's stack up. `down`, `reset`, `report`, and `clean` require `--run-id` and fail closed. There is no latest-run pointer.

`prepare` builds images and does not start the stack. `up` starts one isolated stack. `test` prepares, starts, runs the suite, writes a report, and cleans up unless `--keep` is set.

The artifact directory is `$ACCEPTANCE_LAB_ARTIFACT_ROOT`, otherwise `$RUNNER_TEMP/acceptance-lab`, otherwise `/tmp/acceptance-lab`. It is rejected when it points inside the git checkout. Secrets stay in that run directory at mode `600` and are not part of the published evidence.

## What a run contains

Each invocation gets its own run id, Compose project, loopback ports, volumes, network, and artifact directory. The network is internal. SVN, Git, and LDAP use a per-run fixture CA inside the containers. Certificate checking stays on. The browser talks to the daemon on loopback HTTP. Cleanup checks the run id and `acceptance-lab.disposable=true` labels, then runs `docker compose down -v` for that project only. It does not prune the Docker host. Images are removed only when `ACCEPTANCE_LAB_REMOVE_IMAGES=1` and the tag contains the run id. The cached tags `rsacc-reposync:<candidate>` and `rsacc-*:lab` do not contain a run id, so a normal clean leaves them.

The daemon starts only after Gitea has issued an access token. The literal `test-token` is not used. Gitea answering that token is not GitHub Enterprise qualification. `GHE_QUALIFICATION` and `LIVE_ENTERPRISE` stay **NOT_RUN**. No command defaults to a company hostname.

## Identities

These are different commits. A passing smoke test on one of them does not qualify the others.

| Identity | SHA | What it is |
| --- | --- | --- |
| Frozen audit | `068562a90bfafd9b2a142cea524a89574814cba5` | Tree the operation audit inspected |
| Live main when this harness was written | `af394285869bdffa5f156c651cd1104027832749` | Parent is the audit SHA. Squash of PR 189 (`Refs #63 / Refs #89`). Not audited here |
| PR 194 head | `6c84adf858a8a2e5d7ac3a9f618bee1834f4d297` | Open Codex production lane. Not the candidate and not edited |
| Candidate | `git rev-parse HEAD` at launch | The tree the command actually tests |

The frozen catalog is `tests/acceptance-lab/catalog/operation-catalog.json`, SHA-256 `427f264e613486379eaaabf0d51bd7a3d79fb0297f6ee3654caf3342b80c4223`, 117 operations. The report field `audit_covers_candidate` is true only when the candidate SHA equals the audited SHA. The workflow is started by hand, so the candidate is the head of the branch it was started on. The report records the candidate and the audited SHA separately; the pull request head field stays empty.

The lab package lock is separate from `web-ui/package-lock.json`. Playwright `1.55.1`, TypeScript `5.8.3`, `@types/node` `22.14.0`. Lock SHA-256 `dac7b710a1408e7e09222325b3ef6d24572986c075f69f3c4db063dc9c2d606f`. `npm ci --ignore-scripts` does not download browsers; the Chromium install is a separate command. There is no root `Cargo.lock` and no root `rust-toolchain.toml` in this change. The daemon image builds with `CARGO_BUILD_JOBS=2`.

The harness compiler pin is official `rust:1.99.0-bookworm`, independent of the unchanged `Dockerfile.reliability` pin `1.98.1`. The original arm64 `1.98.1` preparation failed before service startup: digest `sha256:93ce27a88655056a51dbdd8f5f2d7ddc071c7b0070fb288a37b5a285fc83971e` supplied zero-byte rustup/rustc/cargo executables. Preserve that failed receipt; it is not an acceptance run. The replacement official image passed native arm64 compiler identity probes at digest `sha256:114c7a4425406451c2866b6aafe69fe29b1b298832db1277d411ac73c82d04d6`. `prepare` pulls that image and records its id, RepoDigest, and `rustc` / `cargo` version strings before the daemon build. That pulled compiler image must have a nonempty registry digest. Locally built lab images record their immutable id and the complete `RepoDigests` list, and an empty list is stored as empty. The image then copies the resolved `Cargo.lock`, its sha256, and `cargo metadata --locked` into `build-graph/` under the artifact root. Those files compare one lab build with the next. They are not committed, and they are not a shared root lock.

This pin does not build or modify the product `Dockerfile`, which remains `rust:1.83-bookworm`. A newer lab compiler does not show that the product image or its MSRV builds. Hosted run [38183172933](https://github.com/chriscase/RepoSync/actions/runs/38183172933) remains the Cargo 1.83.0 result: it failed while parsing `getrandom` 0.4.3 (`edition2024`) before any service started. That result belongs to the product toolchain owner. The first hosted run, [38182857210](https://github.com/chriscase/RepoSync/actions/runs/38182857210), remains the entrypoint-context failure.

## Suites and honest results

`smoke` must pass its executed smoke operations and the harness gates. `full` fails while any selected row is `NOT_RUN`, `PARTIAL`, `FAIL`, or `SKIP`, or a workflow the product claims to support is not `PASS`. `PARTIAL` is not `PASS`. Playwright retries are `0`. A later pass after a retry is flaky and is not a clean `PASS`. An omitted required case fails the gate. Explicit `NOT_RUN` rows stay visible.

`NOT_RUN` includes the company-installed version (`R21`), a pinned historical binary, coordinated update-from-parent success, re-anchor success, GitHub Enterprise, a live enterprise run, Cursor Cloud, the Omarchy VM, and production fault hooks. Those hooks are not added to another owner's files. The external fault proxy can show a lost reply only as far as the proxy itself goes; it is not an in-process crash hook and it is not distributed rollback.

Safe refusal can pass while the successful workflow stays unqualified. Pair refresh execution and re-anchor are not implemented on the audited tree. A refusal is not evidence that the successful workflow works. Group membership does not grant an admin role; that gap stays visible.

The real-engine suite is invoked for `full` and `soak` only, without `REPOSYNC_REAL_ENGINE_USE_COMPOSE`. Its allowlisted `PARTIAL` rows in the existing CI gate are not acceptance `PASS` rows. `team_mode_e2e.rs` is not edited or treated as executed.

## Resources

Public GitHub-hosted Ubuntu runners are documented as 4 vCPUs, 16 GB RAM, and 14 GB SSD. The workflow prints `nproc`, `/proc/meminfo`, and `df` so the report can be compared with that shape. The lab starts at two Cargo jobs and one browser worker. An out-of-memory error, a full disk, or a timeout is an infrastructure failure. It is not a product `PASS`. Soak is a separate result from functional correctness.

A scheduled soak is not installed. There is no cron, no paid runner, and no self-hosted runner. `workflow_dispatch` can run `soak` on the public Ubuntu host when someone chooses that input.

## Cursor Cloud

**NOT_RUN.** When a cloud environment is available, qualification is:

1. Open this repository at the candidate SHA with a clean checkout.
2. Install Docker, Node 22, `npm --prefix tests/acceptance-lab ci --ignore-scripts`, and Chromium via `npm --prefix tests/acceptance-lab exec -- playwright install --with-deps chromium`.
3. Run `scripts/acceptance-lab.sh test --suite smoke --candidate "$(git rev-parse HEAD)" --seed 1`.
4. Publish the run's `publish/` directory. Do not point the artifact root at the checkout.
5. Leave the active project environment otherwise unchanged.

Until those steps have a recorded run id and report, Cursor Cloud is not qualified.

## Omarchy VM

**NOT_RUN.** The same `scripts/acceptance-lab.sh` command is the Omarchy entry point, inside a disposable Ubuntu VM that does not share host credentials, SSH agents, or company mounts. Runner registration is a separate private-control task and is not part of this workflow.

## Workflow

`.github/workflows/acceptance-lab.yml` runs the lab on a GitHub-hosted `ubuntu-24.04` runner. It is started by hand only (`workflow_dispatch`), with a `suite` (smoke, full, soak) and an integer `seed`. No push, pull request or schedule starts it. Start it from the Actions page, or with:

```bash
gh api -X POST repos/OWNER/REPO/actions/workflows/acceptance-lab.yml/dispatches \
  -f ref=BRANCH -f 'inputs[suite]=full' -f 'inputs[seed]=1'
```

A full run takes about 50 minutes. Its jobs are the harness regressions, the daemon image build, the real-engine suite (full and soak only), the browser and stack run, the manual-poll profile run (full only), and the candidate report. The report job prints the totals and every executed row to its log and uploads `report.json` and `report.md`. The run is red while any selected row is not a clean `PASS`, so a red run on a branch is the lab reporting, and is not by itself a broken workflow. On a pull request those red checks appear on the commit the run was started on.

Soak, native, live and GitHub Enterprise qualification stay **NOT_RUN**.

### The manual-poll profile

`LAB_PAIR_DELETE_GIT_SIDE_ONLY`, `LAB_PAIR_DELETE_SVN_SIDE_ONLY`, `LAB_PAIR_DELETE_SIDE_REFUSED_DURING_SYNC` and `LAB_PAIR_DELETE_SIDE_UNAUTHORIZED` carry `"profile": "archive199_manual_poll"` in `catalog/operations.json`. They need a daemon whose global `[daemon] poll_interval_secs` is 3600 instead of 30, so that the only cycle that runs is the one their webhook starts, and they need that daemon to be less than 30 minutes old with one browser worker. `ACCEPTANCE_LAB_ARCHIVE199_MANUAL_POLL=1` makes the launcher render that timer for the whole stack. The default cases wait on the 30 second timer and a full default run outlives the 30 minute budget, so the two sets cannot share a stack.

The workflow therefore starts the lab twice on a full run. The `browser` job runs every row without a profile. The `browser-archive199` job sets the variable and runs only the four profile rows on a stack of its own. Locally:

```bash
ACCEPTANCE_LAB_ARCHIVE199_MANUAL_POLL=1 scripts/acceptance-lab.sh test --suite full --candidate "$(git rev-parse HEAD)" --seed 1
```

The report job joins the two (`ci-gate.mjs aggregate --profile-evidence`). The profile evidence must name the same candidate, suite and seed, must come from a profile stack, and must be a different run from the main evidence. A profile row counts only from the profile report, and any other row only from the main report. A case that appears in both, or in the wrong one, is a `FAIL`. Without the profile report the four rows are `NOT_RUN`. The launcher's own report in a profile run gates the four rows only (`aggregate.mjs --profile`).

### Baseline on the reliability epic, 2026-12-09

Two full seed-1 runs on the epic plus this harness change. They do not qualify a release.

| Run | Candidate | Browser cases | Engine | Report |
| --- | --- | --- | --- | --- |
| [48347866386](https://github.com/chriscase/RepoSync/actions/runs/48347866386) | `5961f756` | 105 passed, 40 failed | 23 PASS, 1 PARTIAL | FAIL |
| [48359423632](https://github.com/chriscase/RepoSync/actions/runs/48359423632) | `bebedda0` | 110 passed, 35 failed | 23 PASS, 1 PARTIAL | 139 PASS, 35 FAIL, 13 PARTIAL, 366 NOT_RUN |

Between the runs, five handlers that still expected the old refusals were changed to assert the sync that exists since #389 to #394: `GIT-EXECUTABLE`, `GIT-SYMLINK`, `SVN-SYMLINK`, `SVN-PROPS-EOL-KEYWORDS-EXECUTABLE` (executable bit and a keyword file, not `svn:eol-style`) and `SVN-PROP-ONLY-REV`. Their contract in `catalog/operations.json` is now `SUPPORTED`. The frozen audit catalog is not edited. All five passed in the second run.

The 35 failing rows of the second run, by cause as read from the job log:

| Cause | Rows |
| --- | --- |
| The handler ends in a declared gap: the product has no decided contract, or the workflow is not claimed. Several of these now observe a write (`unchanged=false`), which is not judged. | `LAB_PERSONAL_ROUNDTRIP`, `GIT-EOL`, `GIT-LFS-ONGOING`, `GIT-TAG-LIFECYCLE`, `SVN-MOVE`, `SVN-COPY`, `SVN-REPLACE`, `SVN-EXTERNALS`, `SVN-EMPTY-REV`, `SVN-TAG-COPY`, `SVN-MERGE-NORMAL`, `SVN-MERGE-REVERSE`, `SVN-MERGE-CHERRY`, `SVN-MERGEINFO-ONLY`, `LDAP-DUP-OR-MISSING-ATTR`, `LDAP-FALLTHROUGH`, `WEB-RECONNECT` |
| The handler predates late pairing and pair refresh as built. A preview answers 200 where the handler expects a refusal, and refresh refuses the lab's non-local SVN URL. | `PAIR-LATE-EXISTING-SVN`, `PAIR-PARENT-AHEAD`, `PAIR-BOTH-DIVERGED`, `PAIR-REANCHOR`, `WEB-PAIR-AND-REFRESH`, `PAIR-REFRESH-EXECUTE`, `PAIR-REFRESH-STALE-AND-REPEAT` |
| The case needs the separate manual-poll profile (`ACCEPTANCE_LAB_ARCHIVE199_MANUAL_POLL=1`), which this workflow does not set. | `LAB_PAIR_DELETE_GIT_SIDE_ONLY`, `LAB_PAIR_DELETE_SVN_SIDE_ONLY`, `LAB_PAIR_DELETE_SIDE_REFUSED_DURING_SYNC`, `LAB_PAIR_DELETE_SIDE_UNAUTHORIZED` |
| The harness snapshot reads the registration after it was deleted and stops on its missing scope UUID. | `PAIR-MANAGED-REMOVE`, `WEB-DELETE-NAV`, `WEB-BACK-RELOAD-DEEPLINK` |
| The daemon answered `database is locked` while the fixture was being set up. | `PAIR-REFRESH-PREVIEW` |
| Not diagnosed. | `LAB_SCOPES`, `GIT-CONCURRENT-TIP`, `PAIR-REMOTE-DELETE-EXPLICIT` |

Follow-up on the same day, not yet confirmed by a hosted run:

| Rows | Finding | Change |
| --- | --- | --- |
| `PAIR-MANAGED-REMOVE`, `WEB-DELETE-NAV`, `WEB-BACK-RELOAD-DEEPLINK` | Harness. | Absence is asserted with `removedRegistration` (no stored row, no working directory, not listed by the API). The snapshot still fails on a stored row without a scope UUID. `WEB-DELETE-NAV` removes the pair through the page. |
| `LAB_PAIR_DELETE_*` | Harness and workflow. | Run by the manual-poll profile job, described above. |
| `PAIR-REFRESH-PREVIEW`, `PAIR-REFRESH-EXECUTE`, `PAIR-REFRESH-STALE-AND-REPEAT`, `PAIR-REANCHOR`, `PAIR-PARENT-AHEAD`, `PAIR-BOTH-DIVERGED` | Harness out of date. The preview is read-only and answers 200. Executing an update or a re-anchor through `POST /api/repos/:id/refresh` works only on a local `file://` SVN URL (`docs/coworker/refresh.md`); on the lab's https SVN it answers 400 `refresh refuses a non-local SVN URL` before any claim or journal. | The handlers assert the preview's pins, pending commits, conflicts and digest, then the exact refusal with both remotes, the checkpoints and the refresh journals unchanged. `PAIR-REANCHOR`, `PAIR-PARENT-AHEAD` and `PAIR-BOTH-DIVERGED` end in the refusal by design and carry the contract `SAFE_REFUSAL_REQUIRED`. `PAIR-REFRESH-EXECUTE` and `PAIR-REFRESH-STALE-AND-REPEAT` report PARTIAL: the first row is the successful update, which the lab does not run (the v2 prepare and execute route is not driven), and in the second the old digest meets the same local-only refusal a current digest would, so the stale-digest refusal is not observed. |
| `PAIR-LATE-EXISTING-SVN` | Harness out of date. The direct preview answers 200 and reports the existing target; the direct publish answers 400 `existing_svn_target_blocks_publish`. | The handler asserts both, with both branches unchanged. Contract `SAFE_REFUSAL_REQUIRED`. The reviewed reconciliation of an existing target is recorded and not judged. |
| `WEB-PAIR-AND-REFRESH` | Harness out of date, then a product defect. The scheduler wrote the pair's Git token into `remote.origin.url` before every sync cycle, and the reviewed pair preview refuses a credential-bearing origin, so the page's preview answered 400 for any parent the scheduler had already synced. | The pair is created through the page's reviewed dialog and the page's preview and re-anchor buttons are used. The page sends only `execute: false`; the row claims no more than that. The parent keeps syncing while the dialog is open: a preview refused because the parent moved, or a publish refused with `parent repository is busy`, is followed by a new preview, at most three times, and each refusal is recorded. The daemon now keeps the token in memory, hands it to Git through the subprocess environment, and removes a token an older daemon left in the origin URL the next time it prepares that workdir. |
| `WEB-RECONNECT` | The shipped dashboard polls a scoped `GET /api/status` every five seconds; it does not resubscribe a WebSocket. The executable catalog (`operations.json`) now describes HTTP polling; the original frozen audit and its historical results have not been rewritten. | Start at “Status observed” with the recorded position. During restart require “Status unavailable / malformed” or “Status observation stale” to be visible on the status line. The dashboard retries a failed status read twice with backoff, so the warning appears only after three failed attempts in a row, about three seconds into an outage, and renders after the request that failed. The handler therefore records every text and visibility the status line takes, with a `MutationObserver` installed before the restart, and reads that record after recovery instead of sampling on a failed request. Require an unchanged restart snapshot, a new once-receipted SVN change, a matching scoped HTTP response from the page, its new revision and Git hash on screen and “Status observed” again without navigation, reload or another login. The two harness-created sockets still check closure and admission separately; they never prove UI recovery. |
| `GIT-MERGE-DAG` | Harness. The handler waited for the first new SVN revision, but a merge of two branches writes one revision per parent and moves the Git checkpoints after the last. If the repeat baseline is read between the two, the idle check sees the second revision as a write. The daemon log of the failing runs was not kept for this case, so this cause is read from the handler and from the engine's own merge test, not from those runs. | The handler waits until both Git checkpoints name the merge commit, `side.txt` and `main.txt` hold their bytes in SVN, and each parent commit has exactly one receipt in its own revision. Only then is the repeat baseline read. A revision written for the merge commit itself must come after both parents' revisions; between the two parents Git fixes no order, so none is asserted. The single-commit history cases wait for the Git checkpoints the same way. |
| `PAIR-REMOTE-DELETE-EXPLICIT` | Harness out of date. Opt-in remote deletion now needs `/removal/review` and `/removal/approve`. | See the remote-delete paragraph below. |
| `GIT-EOL`, `SVN-MOVE`, `SVN-COPY`, `SVN-REPLACE`, `SVN-MERGE-NORMAL`, `SVN-MERGE-REVERSE`, `SVN-MERGE-CHERRY`, `SVN-MERGEINFO-ONLY`, `SVN-TAG-COPY`, `SVN-EMPTY-REV` | Harness had no contract. Product: revisions outside the pair's SVN path left no record. | Contract `SUPPORTED`. Each handler performs the operation and passes only when the whole SVN path and the whole Git tree hold the same paths, bytes, executable bits and links, one more change on each side crosses, and a repeat trigger is idle. A tag copy or other outside-path revision needs exactly one `svn_to_git_no_target` audit row with every checkpoint unchanged. `SVN-REPLACE` and `SVN-MERGE-REVERSE` also need the earlier Git commit (the old bytes, the merge) to remain in the branch's history. `SVN-TAG-COPY` is the catalog's scenario, a new pair pointed at `tags/1.0`: the handler tags trunk, changes trunk again, registers a second Team pair on `tags/1.0` with an empty Git repository of its own and its scheduler off, and imports it as a snapshot pinned at the tag revision. It passes only when the import completes, the whole Git tree of that pair equals the tag (and so not the later trunk), its one mapping is the tag revision, and it has not moved after trunk took one more change on each side. A refusal fails the row, because no refusal of a tag path is documented. That the pair on trunk records the tag revision with one no-target row is checked on the way and is not what the row claims. Ongoing sync of a tag path is not exercised. `GIT-EOL` does not stage the `svn_would_store_other_bytes` hold. |
| `SVN-EXTERNALS` | Product: a revision that set `svn:externals` was treated as a property-only change and passed silently. | Contract `SAFE_REFUSAL_REQUIRED`. The handler needs the named hold `svn_externals` with Git unchanged, then its release once the property is removed, then both sides equal. |
| `LAB_SCOPES` | Harness. The fixture stored a bare pattern where the daemon needs a JSON list, so the daemon skipped the repository. The daemon accepts such a value when it is saved, which is a product weakness. | The fixture stores a list and asserts the filter's audit row. |
| `GIT-CONCURRENT-TIP` | Harness. The lab cannot place a push between the daemon's `ls-remote` and its fetch, and the old handler expected two ordinary commits to be refused. | The handler proves that two commits pushed around a webhook publish once each and in order, and reports `PARTIAL`: the refusal `remote_changed_during_inspection` is not staged. |
| `LDAP-DUP-OR-MISSING-ATTR` | Product had no rule: a second `mail` value gave whichever the server listed first, a missing `mail` gave an empty or a made-up email depending on the bind mode, and a name typed in another case made a second user. The seed had no entry with two `mail` values. | Contract `SUPPORTED`. The rule is in `docs/identity-mapping.md`. The seed gains `twomail` with two `mail` values. The handler logs in as `twomail` twice and as `TWOMAIL` once, then as `nomail`, and passes only with one user row and role `user` for each, the same recorded email on every login (one of the two values, or `nomail@lab.invalid`), an `ldap_attribute_choice` audit entry for each, and `reposync identity lookup` giving the stored email. The chosen email is recorded as an observation. `LDAP-FALLTHROUGH` is unchanged and still ends in its gap. |
| `LDAP-FALLTHROUGH` | Product: a refused LDAP password fell through to the local password stored under the same name (issue #415). The handler ran two identity lookups and ended in a gap. | Contract `SUPPORTED`. The rule is in `docs/identity-mapping.md`: a user the directory knows signs in with the directory password only. The seed gains `samename`. The handler gives `samename` a local account with another password (creating it, or on a later run making the existing account local again through the users API), then passes only when: the reference refusal is a plain wrong password of the local administrator; `alice` signs in with the directory password; the local administrator signs in locally with the directory enabled (`login_local_fallback`); the local password of `samename` is refused at the first contact (`login_refused_directory`, `directory_rejected`), which makes the account a directory account (`login_source_changed`, cause `directory_rejected`); an empty password is refused; with the directory unreachable (the `LDAP-OUTAGE` URL) the administrator still signs in, and `samename` (with its local and its directory password) and `alice` are refused (`directory_unavailable`); once the directory is back `alice` signs in again, `samename` signs in with the directory password into the one existing account, and its local password stays refused. Every refusal has the body of the reference refusal. `SAMENAME_PASSWORD` is added to the `secrets.env` of a run prepared before it existed; the directory of such a run has no `samename` entry, and the row then ends in a gap. No audit entry may hold a password. |
| `GIT-LFS-ONGOING` | Product: a Git commit that held a Git LFS pointer was held with `unsupported_git_semantics`, and an SVN file above the threshold could be committed whole when the checkout had no LFS filters. Harness: the lab images had no `git-lfs`, Gitea did not serve LFS, the pair had no threshold, and the handler wrote an unrelated SVN file and ended in a gap. | Contract `SUPPORTED`. The reposync and observer images install `git-lfs`, Gitea runs with `LFS_START_SERVER`, and this row's pair is registered with `lfs_threshold_mb: 1`. The handler adds a 2 MiB LFS binary in Git, modifies it in Git, edits it in SVN and adds a 1.5 MiB file in SVN. After each step it passes only when the Git tip stores a complete pointer whose oid and size are the SHA-256 and length of SVN's bytes, a new clone pulls every object and `git lfs fsck` passes, the step made exactly one SVN revision, one Git commit and one mapping, and a repeat trigger is idle; at the end both sides hold the same files and Git's `.gitattributes` is SVN's plus one rule for `/big.dat`. The holds (`lfs_unavailable`, `lfs_object_missing`, `lfs_upload_failed`) are proven by engine tests, not staged in the lab. `GIT-TAG-LIFECYCLE` has its own branch and still ends in its gap. Not yet confirmed by a hosted run: the Gitea LFS setting and the lab images are untested here. |

The two runs did not fail the same rows. `GIT-MERGE-DAG` failed only in the first run and `PAIR-REFRESH-PREVIEW` only in the second. In the first run `database is locked` stopped two other cases (`PAIR-REFRESH-STALE-AND-REPEAT`, and an import inside `LAB_PAIR_DELETE_SVN_SIDE_ONLY` before that case reached its profile check). That answer comes from the daemon under the lab's load and is a product observation, not a harness fault. The evidence scan also reports failure because it withholds every Playwright `trace.zip`, as described below.

The recorded checksum of the frozen catalog (`427f264e…`, in `operation-catalog.sha256`, `operations.json` and above) does not match the file, which hashes to `8d6301bf64898253e8bcdf6a24adfbbd2334f32d606119488c70ec3e248d2a6b` on the epic as well. Nothing enforces it and neither file is changed here; the report states the live hash.

The engine `PARTIAL` row is `R01_SVNSERVE_POST_WRITE_RECOVERY`. The artifacts of these runs expire after 14 days. The job logs hold the totals.

Publication withholds compressed archives, including `trace.zip`, until they are unpacked, sanitized, and scanned. The publisher emits only verified extracted diagnostics. A compressed entry that contains a secret fails the scan. Readable diagnostics that do not contain the secret can remain after the archive itself is withheld.

`scripts/real-engine-scenario-suite.sh` is not edited by this harness. It can still exit at its build step before it writes a summary, and it does not stamp the candidate, run id, or build graph into that summary. `scripts/acceptance-lab.sh` keeps older summaries, adopts only a summary that appeared during the current invocation, binds the candidate, run id, and build-graph hash it has, and returns the process exit. A preexisting passing summary plus a current build failure produces no current PASS rows. That does not make the unreserved suite record the identity itself.

## What #406 can and cannot observe

These are verdict conditions, not results from a new full run. Missing observations remain **PARTIAL / UNQUALIFIED**, not a pass; a violated assertion still fails.

| Row | Why evidence is partial |
| --- | --- |
| `PAIR-CANCEL-IMPORT` | The API acknowledges cancellation but there is no controlled phase boundary to verify terminal cancellation, child cleanup and preserved checkpoints. |
| `PAIR-CANCEL-RESTART-GENERATION` | The old operation still holds the import and the immediate restart is refused, so a later worker and its isolation from the old generation cannot be observed. |
| `PAIR-GENERATION` | The fixture never changes generation, so it cannot distinguish old from current echo receipts or prove state preservation across a bump. |
| `PAIR-LATE-PUBLISH` | Copy and ordered replay receipts are final-state evidence only because no barrier interrupts copy or replay to check recovery and activation timing. |
| `PAIR-RECOVERY-POSTWRITE` | A read-response loss does not put a database failure after a confirmed remote commit, so exactly-once recovery after that write is unobserved. |
| `PAIR-RESTART-HELD` | A read-response loss creates no durable reconciliation hold that can be checked across a process restart. |
| `PAIR-RESTORE-PREWRITE` | Reading the current backup does not restore the old database and binary before a new external write, so rollback preservation is untested. |
| `LAB_LOST_REPLY` | The proxy consumes a response to a read, not a successful write, so write confirmation after a lost reply remains unobserved. |
| `GIT-CONCURRENT-TIP` | Queuing a second tip does not force it between advertisement and fetch, so the inspection-time refusal cannot be asserted. |
| `WEB-SETUP` | The daemon has already created the administrator, so rendering setup after login cannot prove the first-run connection, apply, import and cancellation flow. |
| `WEB-RECONNECT` | A restart shorter than three failed attempts in a row never shows the warning; then even a fresh new position proves only the recovery half. |

`GIT-MERGE-DAG` must wait even if just one of the two Git checkpoints lags while both parents already have their SVN receipts and bytes. The regression fixtures exercise each lag independently; repeated real-stack qualification is still required.

## Reading a failure

Fault control is published by its own loopback forwarder across the internal
and publish bridges. The fault proxy remains on the internal bridge. Startup
requires a healthy controller and retains its stats and both services' logs.
The read-loss cases require a healthy scoped OPTIONS request, a new one-response
drop, and unchanged snapshots. They remain PARTIAL: a lost response to a read
does not qualify a post-write recovery, held restart, or full WebDAV commit.

Fresh fixture targets must be accessible, private, empty Git repositories.
Their RepoSync registrations start disabled. The harness supplies credentials,
starts exactly one full import, matches its durable operation ID and completion,
and verifies the r1 mappings, receipt and directional checkpoints before enabling
polling. It does not replay or reset a failed import. Terminal status and outcome
details are captured immediately; complete service logs are scrubbed and retained.
The earlier import failures lacked terminal cause evidence, so the fixture ordering
fix must be checked by a new hosted run; it is not a production import repair claim.

The follow-up to the `78a06db` review exercises SVN revision gaps with actual
sibling-path commits between two confirmed content revisions. Empty-to-project
qualification additionally requires an explicit no-target receipt and cursor;
quietly omitting the outside revision does not qualify that catalog row.
SVN refusal checks allow the operator's intentional source revision, require
unchanged destination/mappings/checkpoints, and require an exact daemon failure
audit row. `SVN-PROP-ONLY-REV` sets only `svn:eol-style` on an existing file; since the 2026-12-09 baseline it asserts that the revision is consumed, and no catalog handler uses the refusal check.

The remaining branch-admission cases seed real SVN-derived Git refs and verify
preview pins, no-copy/no-child/no-journal behavior, copyfrom provenance, replay
receipts, directional checkpoints, parent isolation and idle repeat.
The publish journal records one handled Git endpoint per cycle; a cycle may
drain both pending commits. Per-commit receipts and the intermediate SVN tree
prove individual replay. Historical SVN reads pin both the operative and peg
revision so absence and bytes come from that path at that revision, including
after deletion or recreation at HEAD. Observer errors remain fatal.

The remote-delete oracle uses three real managed child pairs. Explicit false
flags remove only one registration and must preserve its Git ref and SVN path.
Explicit true flags on the plain route must be refused with `review_required`
and leave everything in place. The case then reviews the exact targets
(`/removal/review`), requires an approval that differs from the review to be
refused, approves with the review pin (`/removal/approve`), and requires the
removal of exactly the selected child ref/path and registration. Full remote head and SVN
branch inventories, retained parent/sibling/kept bytes, directional checkpoints
and the exact SVN deletion revision prove preservation. Provider read errors,
root/busy refusals, missing preconditions and retained targets are failures.
The case retains every API response and before/after observations; a refusal
or an unchanged SVN tip alone cannot qualify remote deletion.
SVN-read and outbound Git checkpoints remain separate;
a verified Git-to-SVN echo does not have to advance the SVN-read cursor.
Late-pair publish remains PARTIAL unless crash and pre-final activation timing are also
exercised. LDAP group-role and logout use complete API bodies; observed role
refusal does not implement group mapping, and logout does not qualify expiry or
disabled-user revocation. The browser login asserts the actual 401 and the error
span inside the login form, then requires a successful login. A separate
Chromium locator regression covers the `lab.invalid` banner collision.

Scrubbed per-case observations are retained under `observations/` in the
published evidence, alongside Playwright annotations. Regression fixtures and
negative controls remain implementation checks, not runtime qualification.

Every simulated Git push event leaves a `git-webhook-<repo>` observation with
the daemon's HTTP status and its `triggered` answer. The daemon answers 200 with
`triggered: false` for a push that matched no pair, and the cases judge the
status only, so a mis-scoped event shows in the evidence as `triggered: false`.

`publish/report.md` lists the suite result, whether the audit SHA covers the candidate, and each operation. Infrastructure failures stay infrastructure failures. Product failures stay on their existing owners. This branch already contains four Personal production files, `crates/cli/src/personal/mod.rs`, `import.rs`, `daemon_ctl.rs`, and `crates/personal/src/engine.rs`, so that a fresh personal database is initialized, import commits on the configured branch, and Git-to-SVN errors keep their cause. Those files are part of this draft. The harness repair does not add further production Rust. It does not patch the web UI, shared lockfiles, or PR 194 to make a red case green.

### Accounting correction design

The following additive fields are this correction's design. No enumerated
historical 40-test accounting contract was recovered. The report schema remains
`reposync.acceptance-lab.report.v1` and existing fields and consumers remain.

`selected_suite_result`, `selected_suite_counts`, and `selected_suite_ids`
describe the selected executors: smoke selects 16 browser cases; full selects
141 browser cases plus 21 engine cases; soak selects its 2 browser cases.
Harness controls are excluded from these executor counts and still gate the
result through `gate_failed`. A selected executor result also fails on omission,
unexpected skip, zero discovery, runner/parse errors, retries or assertion failure.
This subset result does not qualify the whole release.

`counts`, `rows`, and `r_coverage` continue to include the whole obligation union,
including the 18 synthetic harness controls. `overall` is PASS only when every
retained obligation and every additional reported row is PASS, no row is
UNQUALIFIED, and all controls above pass. FAIL, PARTIAL, NOT_RUN, SKIP, unknown
status, missing required rows, or duplicate row identities prevent that PASS.
`full_qualification` remains NOT_RUN for smoke/soak and follows the whole-plan
result for full. The legacy `suite_result` and CLI/CI exit still require the
whole plan for full; smoke/soak gate their selected executors and harness controls.
The launcher continues to stamp these existing fields into run identity.

`catalog/qualification-plan.json` retains all 519 obligations from source
`1e4de1de99012c5c879d4e73d3700e6ea39df81d`: the operation catalog, acceptance
matrix, frozen audit and mandatory harness controls. Missing catalog entries
become visible NOT_RUN rows rather than disappearing. New catalog entries are
also included. Retiring/replacing an accepted obligation requires an explicit
reviewed plan amendment. Reports include the plan schema, SHA-256 and required
count. Markdown lists every JSON row, including the 325 matrix-only obligations.

The qualification plan also retains each case's criterion associations. Removing
a catalog/matrix entry cannot remove its R-criterion coverage. Raw self-test,
Playwright and engine observations are validated before merging identities:
duplicate identities and invalid statuses become FAIL observations and visible
`input_validation_errors`, independent of input order. Unmapped engine results
remain in rows, counts and Markdown; an unmapped engine PASS stays UNQUALIFIED
until its mapping is reviewed. These corrections address the reserved verifier's
three P2 findings on `8011806`; that review was BLOCK and did not execute a
candidate or establish hosted qualification.

Re-review of `adaf2fb` remained BLOCK on unannotated Playwright tests and
duplicate operation declarations. Missing/malformed identities now remain
blocking diagnostics; an unannotated observation is retained as a FAIL row.
Catalog IDs are checked before joining executions, and matrix/audit declarations
are checked within each declaration list while shared references across criteria
remain valid. The adjacent audit also rejects conflicting status metadata,
hidden first-attempt failures, contradictory outcome/error fields, ambiguous
result containers, reported unavailable engine tools and overall/count discrepancies. Playwright and
self-test identities must belong to their declared evidence source. Valid
legacy engine aliases, normal Playwright outcome fields and mirrored annotations
remain accepted. Empty executor selections cannot qualify the whole plan.

If all full executors and controls passed, the counterfactual result would be
180 PASS / 339 NOT_RUN / overall FAIL. That is not an actual historical run.
The verified historical `05fe87bb` full run instead recorded 131 PASS / 34 FAIL /
15 PARTIAL / 339 NOT_RUN, overall FAIL, with 141 browser cases attempted once
and engine 16 PASS / 5 PARTIAL. It does not qualify the current source head.

Run the accounting regressions with
`node --test tests/acceptance-lab/src/report-accounting.test.mjs`. They process
synthetic JSON in temporary directories without invoking fixture executables,
the launcher, browser, Docker, SVN, Git or the production engine. Their success
is implementation evidence; hosted full seed-1 qualification remains NOT_RUN.


### Repair verification after the 418ed374 review

The CI harness-regression job checks missing or conflicting identity metadata,
failed compiler identity commands, and isolation setup/trigger failures before
building the daemon. Evidence and report identities must include candidate,
suite, seed and run ID. Repeated agreeing identity copies in a publish bundle
remain supported.

The isolation smoke case uses two valid repository-scoped Git users and distinct
SVN users. Both repositories exercise both sync directions. The negative source
change must be committed before triggering; a server access-log refusal must
identify the daemon IP and the target repository. Git's unauthenticated 401
challenge is not a refusal receipt. SVN refusal must identify Alice attempting
Bob's repository. Git-to-SVN recovery verifies both stored Git checkpoints against
the pending source SHA; the observer selects the UUID-scoped key when the schema
contains `scope_uuid`, and the repository-ID key on the older schema. A missing
UUID-scoped value never falls back to a legacy mirror. The SVN-read cursor need
not equal the new SVN revision.
Restoring the correct credential must publish the pending
change with one source receipt, and a repeated trigger must be idle. The wrong
Git-token case keeps the correct user's permission intact to detect stale token
selection. Provisioning and observer reads still use the lab admin credentials;
this does not qualify admin-token rotation or real-engine/live isolation.

Local harness regressions (Node, Bash and the SQLite CLI required; no Docker daemon
or browser download required):

```sh
npm --prefix tests/acceptance-lab ci --ignore-scripts
npm --prefix tests/acceptance-lab run typecheck
node tests/acceptance-lab/src/identity-check.mjs
npm --prefix tests/acceptance-lab exec -- playwright test -c tests/acceptance-lab/playwright.regression.config.ts --grep-invert 'annotated pass then fails'
bash tests/acceptance-lab/src/fail-closed-check.sh
```

The deliberately failing Playwright fixture inside the final command must exit
nonzero; the enclosing regression must succeed only after aggregation and
enforcement both reject it. These synthetic checks do not count as runtime
qualification. Full, real-engine, old-install and live tiers remain unqualified.

### Full-suite continuation and engine lock setup

Fixture authentication is paced using a run-local login budget: at most eight
requests in a rolling 61-second window, with the same budget used by API and
browser logins. The budget survives Playwright worker restarts. It does not
retry refusals or disable the daemon's authentication rate limiter. Successful
fixture session tokens are added to the run's scrub list.

The service-bind case uses the reachable LDAP TLS endpoint, verifies healthy
user logins before and after the fault, checks that the wrong-bind configuration
was accepted, and requires both a 401 and the daemon's observed LDAP service-bind
rejection. A throttle response or failed setup cannot qualify that case.

Published-file polling treats an absent SVN path or Git blob as not ready;
transport, authentication, and other observer errors still fail. Relative paths
permit dotfiles and reject traversal. Local reset/rebase fixtures never push;
the SVN symlink fixture commits a real `svn:special` node. Refresh fixtures first
establish a child through the production branch-pair API and verify its parent,
remote branches, and pins. Admission failures remain failures, and unsupported
refresh/re-anchor execution is not promoted to PASS.

The browser catalog uses one worker in default execution mode. A failed case
keeps its failed result, while later cases run after the worker restarts. Shared
lab pairs are found by their persisted repository identity and matching remotes
when the worker's in-memory cache is empty; ambiguous or mismatched pairs fail.
Later cases can still encounter state left by an earlier failure, so those
failures must be interpreted with their logs and prerequisite history.

`LAB_GITEA_API_NOT_GHE` records `PARTIAL` / `UNQUALIFIED` after the synthetic
Gitea API check. It does not throw solely because the fixture is not GHE.
Authentication or provider-identity errors still fail. GitHub Enterprise and
live qualification stay unqualified, and a PARTIAL row still blocks full PASS.

Additional local checks (no Docker or browser download):

```sh
node tests/acceptance-lab/src/engine-lock-check.mjs
node tests/acceptance-lab/src/continuation-check.mjs
```

The continuation check executes an instrumented copy of the shipped catalog
registration: the GHE case stays unqualified, a real failure stays FAIL, and a
later case must execute. The lock checks reject missing, wrong-candidate or
modified graph data before installing a lock or writing a success receipt.
