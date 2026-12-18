# Ordinary sync

*Back to the [guide index](README.md).*

Day to day, you work on a paired Git branch the normal way. RepoSync's
scheduler replays your new commits to the paired SVN branch and replays new SVN
revisions back to Git. You do not need to call anything for that to happen.

## What you do

1. Commit on the paired Git branch.
2. Push with an ordinary **fast-forward** push. Your push adds commits on top of
   what is already on the remote branch. Do not use `--force` or
   `--force-with-lease` on a paired branch.
3. If `git push` is rejected as non-fast-forward, **stop**. Do not "fix" it with a
   force push. Fetch, look at what is on the remote, and integrate with a merge
   or a new commit. Rewriting a paired branch is covered in
   [History rewrites and SVN merges](history-rewrites-and-svn-merges.md).

```bash
git fetch origin
git status -sb                       # how far ahead/behind are you?
git log --oneline origin/feature/widget..HEAD   # what you are about to publish
git push origin feature/widget       # plain push: fast-forward only
```

That plain `git push` is the safe default because the Git host itself refuses a
non-fast-forward update unless you override it. (Whether the *host* also refuses
an override is a server-side rule; see [Branch policy](branch-policy-and-hooks.md).)

## What RepoSync does with your push

**In tree.** The scheduler wakes on a timer (`poll_interval_secs`; the example
configuration uses 15 seconds) and runs one sync cycle per managed repository
that is due (see the pair interval below).
In a cycle, the team engine fetches the remote branch into an inspection area
and checks it **before** it resets its own checkout or writes to SVN. A push
that adds commits on top of what RepoSync has already handled is admitted and
replayed. A push that is not a descendant of what RepoSync has handled is
**rejected for replay and the pair is held**. The rejection reasons are listed
in [Status and reconciliation](status-and-reconciliation.md#why-a-pair-gets-held).

A pair can have its own poll interval. On the timer, a pair whose interval is
longer than the service interval is inspected once that interval has passed since
its last cycle started, rounded to the nearest timer wake. A cycle that failed
counts too, so a failing slow pair is retried after its interval. An interval
shorter than one and a half service intervals behaves as the service interval,
because the timer cannot wake more often than that. A pair added from the
Repositories page gets 300 seconds unless you change it, so without a webhook an
SVN commit can take about five minutes to reach Git.

A webhook or a manual sync request inspects every pair at once and does not wait
for any pair's interval, and the cycles it starts count as each pair's last start.
The record of last starts is kept in memory, so after a daemon restart every pair
is inspected on the first timer wake.

RepoSync's ordinary Git publication goes through a plain (non-force) push
method. The setup and import paths differ from each other, so they are not
lumped together:

- **Journaled import publication** (a snapshot import, or a full import with an
  operation record) publishes its first commit set with
  `--force-with-lease=refs/heads/<branch>:`. The empty expected value means Git
  creates the branch only if it is absent and refuses if it already exists. That
  is a creation, not a rewrite. Later batches are plain pushes.
- **An older un-journaled full-import path**, used when no repository and
  operation record are present, pushes its first batch with a plain `git push --force`.
- **Setup "Reset & Reimport"** (admin-only) deletes RepoSync's local clone and
  first force-pushes a new empty reset commit to the configured branch; it then
  prepares and starts the reimport. That push rewrites the configured branch.

None of these is part of ordinary sync. How they relate to a branch rule is in
[branch policy](branch-policy-and-hooks.md#what-rules-will-and-will-not-interfere-with-reposync).

Sources: [scheduler tick loop][scheduler-loop], [config example][config-example],
[the #66 history-containment contract][c66], [ordinary Git push][git-push],
[journaled import lease][import-force], [snapshot import call][import-snap],
[full-import first batch][import-full], [un-journaled `--force`][import-legacy],
[setup reset & reimport][reset-reimport].

## Which kinds of files sync

**In tree, sandbox-tested.** On a Team pair, both sides hold the same bytes for
every file, in the form SVN stores them.

| What you commit | What happens |
|---|---|
| Text, binary and empty files without translation properties, any line endings | Carried both ways, byte for byte. |
| Executable bit (`chmod +x`, `svn:executable`) | Carried both ways. |
| Symbolic links | Carried both ways as links (`svn:special` in SVN). A target longer than 1024 bytes, or one SVN cannot store, holds the pair. |
| A file, folder or link replaced by another kind | Carried both ways. Replacing a folder that still holds SVN content your commit did not delete holds the pair. An SVN file blocking a Git folder after a skip also holds the pair. |
| Files with `svn:keywords` | Git holds the unexpanded form (`$Id$`), which is what SVN stores. Do not commit expanded keywords. |
| Files with `svn:eol-style` | Git holds SVN's stored line endings. Use LF throughout for native files; mixed endings hold the pair. A Git commit that SVN would store differently is held before anything is written to SVN. |
| Files in Git LFS (`filter=lfs` in `.gitattributes`) | Carried both ways as the file's real bytes: SVN never holds pointer text. Git to SVN: RepoSync downloads the object, checks that its SHA-256 and length are the pointer's, and writes those bytes to SVN. A missing or damaged object holds the pair with `lfs_object_missing` before anything is written to SVN; a commit whose object is lost can be skipped. SVN to Git: an edit to a file that Git keeps in LFS is committed as a new pointer, and the object is uploaded before the branch is pushed. A commit that only moves a file into LFS changes nothing in SVN and makes no revision. The RepoSync host needs `git-lfs`; without it the pair holds with `lfs_unavailable`. One object may be at most 1 GiB; a pointer that declares more is held with `lfs_object_too_large` without a download, and skipping the commit releases the pair. |
| SVN files above the pair's LFS threshold (`lfs_threshold_mb` above 0) | Git stores the file as an LFS pointer, under a `.gitattributes` rule for that one path (`/dir/file.bin filter=lfs ...`), which exists in Git only. Other files of the same extension stay ordinary files. Raising or lowering the threshold later converts nothing that is already in Git. |
| A file Git stores whole although a `.gitattributes` rule gives its path to LFS (the rule was committed later and the file was not converted) | Stays in Git exactly as it is while other changes are carried in either direction; SVN holds its bytes. A Git commit made from an SVN revision changes only the paths that revision changed. An SVN revision that edits the file is committed as an LFS pointer with its object uploaded; so is a conversion you commit in Git, which changes nothing in SVN. |
| Pointer text under a filter other than `lfs`, or a pointer that is cut short | Held with `unsupported_git_semantics`. |
| Under an LFS rule, a pointer in a form Git LFS accepts and does not write (an old `version` line, no final newline, Windows line endings, blank lines, a size with leading zeros, extension lines) | Held with `lfs_pointer_not_canonical`; nothing is downloaded and SVN never receives pointer text. Skipping the commit releases the pair: the file then stays in Git as it was committed and SVN does not have it, until a later Git commit stores it as an ordinary LFS pointer or a plain file, which is carried. SVN revisions carried to Git meanwhile do not touch it. |
| Pointer text in a file that no LFS rule covers | Ordinary text, carried both ways as it is. SVN-side pointer text at a path that Git gives to LFS is held with `lfs_pointer_text_in_svn`. |
| Git submodules | Not carried. A commit that adds a submodule or moves its pointer holds the pair until an operator skips it. An SVN revision never adds, removes or changes a submodule entry in Git: one that changes or deletes a file at a submodule's path, or adds a file inside it, is refused until a Git commit removes the submodule. One that deletes a folder around a submodule, or a folder a submodule took the place of, syncs and leaves the submodule entry. |
| `svn copy` of a file or folder, from inside or outside the pair's SVN path | Git gets the copies as new files with the same bytes. Git does not record where they were copied from. |
| `svn move` or rename | Git gets the old path deleted and the new path added, in one commit. |
| A file or folder replaced in one SVN revision (deleted and added again) | Git gets the new content. |
| `svn merge` (a whole branch, one revision, or a reverse merge) | Git gets one ordinary commit with the file changes the merge made. `svn:mergeinfo` stays in SVN only. A revision that records a merge and changes no file makes no Git commit. |
| An SVN tag or branch copy, or any other revision outside the pair's SVN path | Nothing is written to Git. The audit log gets one `svn_to_git_no_target` row naming the revisions, and the pair goes on syncing. |
| `svn:externals` | Not carried. A revision that sets `svn:externals` on a folder in the pair's SVN path (adds it, changes its value, or adds a folder that has one) holds the pair with `svn_externals` until every such property is removed in SVN with `svn propdel`. While any folder in the path has the property, even an empty one or one from before RepoSync checked, Git commits are not written to SVN (`unsupported SVN external or special node`); SVN revisions that leave the externals alone still cross to Git. The import refuses them. |
| A link named `.gitignore`, `.gitattributes` or `.gitmodules` | Refused in both directions at any depth. |

A Git `.gitattributes` rule or a `core.autocrlf` setting that rewrites line
endings stops the pair instead of syncing different bytes. The Git commit made
for an SVN revision holds exactly the paths that revision changed, so a file
that comes under a `text` or `eol` rule introduced later, from SVN or from
Git, is not renormalised by RepoSync. That alone does not stop the pair: the
file keeps its stored bytes on both sides and other changes go on crossing.
Git can show the file as modified in a clone until the team commits it with
the rule's line endings (`git add --renormalize .`), which syncs to SVN like
any commit. The pair stops when an SVN revision then changes that file with
line endings the rule rewrites. Git LFS file locks
are not used, and a committed `.lfsconfig` does not choose the LFS server. Pairs imported before
this behaviour hold expanded keywords in Git, and an edit to such a file is
held. Personal mode, snapshot import, pair refresh and late pairing still refuse
links, and do not download LFS objects as Team sync does. The hold names are explained in
[Troubleshooting](../troubleshooting.md#a-pair-stops-with-could-not-be-applied-or-unsupported_git_semantics).

## Can I make it sync now?

`POST /api/repos/{repo_id}/sync` exists and any signed-in user may call it. Read
its result literally:

```bash
curl --fail-with-body -sS -X POST -H @"$HDR" "$BASE/api/repos/REPO_ID/sync"
# => {"ok":true,"message":"Sync triggered","repo_name":"…","enabled":…,"queued":…,"not_queued_reason":…,"retry_after_secs":…,"import_phase":"…"}
```

At the pinned commit, this handler checks that the repository exists, refuses if
an import is active or unresolved or if removal is in progress, writes an audit-log
row, and returns. At that commit nothing read the audit row, so the request started
no cycle.

Two later changes, newer than that pin:

- It refuses with 400 if the pair's stored Git branch, SVN URL or branch, allowed
  paths or blocked patterns are ones scheduled sync cannot use. The reply names the
  setting.
  The pair's detail (`GET /api/repos/{repo_id}`) carries the same text as
  `"sync_configuration_problem"`, and the pair page shows it as a notice.
- For a pair with sync turned on, it records a request and wakes the scheduler. The
  pair's poll wait is skipped once, when its next cycle starts. Every hold, pause and
  busy check still applies, and a request that cannot start within 15 minutes expires.
  Calling again while a request waits wakes the scheduler but does not extend it.
  For 30 seconds after a requested cycle starts, a new call is not queued: the reply
  says `"queued": false` and gives `"retry_after_secs"`.
  The reply's `"queued": true` says the request was recorded, not that a cycle ran or
  finished.
- When the request is not queued, the reply says `"queued": false`, and
  `"not_queued_reason"` and `"message"` say why: `disabled` (sync is turned off),
  `paused` (sync is paused after an error; resume it first), `held` (an unconfirmed
  commit or push must be reconciled first), `publishing` (a branch pair is being published
  for this repository, as its parent or as the new pair, and has not finished or been
  reconciled), `refreshing` (a pair refresh holds this repository as the branch pair or its
  parent, an authenticated refresh holds every repository while it runs, or a refresh
  record needs inspection), `not_imported` (the pair has never been
  imported; run the import first), `import_unfinished` (an import is unfinished or needs
  reconciling), `not_checked` (the import state could not be read; ask again), `too_soon` (the 30-second gap) or `not_recorded` (the request could not
  be stored). The audit entry says the same.

To see what happened, read [status](status-and-reconciliation.md#reading-the-status), not this reply.

Source: [`trigger_sync`][trigger-sync].

## Webhooks that already exist

**In tree.** The web server has `POST /webhook/github` and `POST /webhook/svn`.
They are separate from the authenticated API above. What the handlers do today:

| Behavior | GitHub / Gitea push | SVN post-commit |
| --- | --- | --- |
| Authenticity check | HMAC signature header checked before the body is parsed, **if** a webhook secret is configured; a bad or missing signature gets `401`. With no secret configured the handler logs a warning and accepts the payload | Shared-secret header checked before the body is parsed, **if** configured; otherwise accepted with a warning |
| Scope | Acts only on a push to `github.default_branch` of `github.repo`, or to an enabled pair's Git branch in that pair's repository. Repository names are matched without regard to case; branch names are matched exactly. Other repositories, other branches, tags and payloads without a repository are acknowledged with `triggered: false`. Polling still inspects every pair, so an ignored push only loses the early inspection | No repository scope: any revision only prompts an inspection |
| Duplicate delivery IDs | When a secret is configured, an `X-GitHub-Delivery` / `X-Gitea-Delivery` that already queued an inspection is acknowledged as `duplicate delivery ignored`. Refused or out-of-scope deliveries do not reserve their ID. Without a secret, IDs are not trusted and not recorded | Same, using the optional `X-Webhook-Delivery` header |
| Bursts | Never waits for the scheduler. The scheduler folds every signal queued before an inspection starts into that one inspection; a signal arriving while it runs queues one more. When the queue is full, the delivery reports `sync already pending` | Same |
| What it does on a valid event | Queues one "inspect now" signal for the scheduler and broadcasts a UI notification | Same |
| `forced`, `before`, `after` | `forced` is reported back as a **hint** (`forced_hint`, `inspection: polling_safety_gate`); none of them is used to reset or advance anything | n/a |
| Stale or out-of-order events | The event is not replayed; it only prompts an inspection of the current remote state, so a stale event costs at most one extra inspection | Same |
| Scheduler unreachable | `500`, and the delivery ID is forgotten so a redelivery is acted on | Same |

The response's `triggered` field is `true` when that delivery queued a signal.
Several queued signals still cost one inspection, so `triggered: true` does not
mean a separate inspection ran for that delivery. The delivery log is in memory, holds the last 4096 IDs and is
cleared by a restart; at worst a redelivery then prompts one more inspection.

So a webhook is only an accelerator: the same history inspection that polling
performs is what decides whether to replay. A forced push is caught by polling
even if no webhook arrives. Accepting payloads when no secret is configured is
kept for existing installations; configure `github.webhook_secret_env` and
`svn.webhook_secret_env`. This guide does not tell you to create or change a
webhook.

Sources: [`github_webhook`][gh-webhook], [`svn_webhook`][svn-webhook],
[scheduler webhook tick][scheduler-webhook].

## Where the work is *not* done by sync

- A **late pair** (a Git branch that existed before it was paired) is an admission
  decision with a review step, not a normal sync. See [SVN-origin rule and pairing](svn-origin-and-pairing.md).
- Pulling a parent's newer work into a long-lived pair is a **refresh**, not a
  sync and not a rebase. See [Requesting a refresh](refresh.md).

[scheduler-loop]: https://github.com/chriscase/RepoSync/blob/ade6f9cb383f76d65c6610ef21eec2199f6c23b5/crates/daemon/src/scheduler.rs#L333-L351
[scheduler-webhook]: https://github.com/chriscase/RepoSync/blob/ade6f9cb383f76d65c6610ef21eec2199f6c23b5/crates/daemon/src/scheduler.rs#L345-L351
[config-example]: https://github.com/chriscase/RepoSync/blob/ade6f9cb383f76d65c6610ef21eec2199f6c23b5/config.example.toml#L4-L6
[c66]: https://github.com/chriscase/RepoSync/blob/ade6f9cb383f76d65c6610ef21eec2199f6c23b5/docs/reliability/contracts/66-history-containment.md
[git-push]: https://github.com/chriscase/RepoSync/blob/ade6f9cb383f76d65c6610ef21eec2199f6c23b5/crates/core/src/git/client.rs#L578-L580
[import-force]: https://github.com/chriscase/RepoSync/blob/ade6f9cb383f76d65c6610ef21eec2199f6c23b5/crates/core/src/import.rs#L2625-L2634
[trigger-sync]: https://github.com/chriscase/RepoSync/blob/ade6f9cb383f76d65c6610ef21eec2199f6c23b5/crates/web/src/api/repos.rs#L1178-L1226
[gh-webhook]: ../../crates/web/src/api/webhooks.rs
[svn-webhook]: ../../crates/web/src/api/webhooks.rs
[import-snap]: https://github.com/chriscase/RepoSync/blob/ade6f9cb383f76d65c6610ef21eec2199f6c23b5/crates/core/src/import.rs#L3121-L3135
[import-full]: https://github.com/chriscase/RepoSync/blob/ade6f9cb383f76d65c6610ef21eec2199f6c23b5/crates/core/src/import.rs#L3846-L3860
[import-legacy]: https://github.com/chriscase/RepoSync/blob/ade6f9cb383f76d65c6610ef21eec2199f6c23b5/crates/core/src/import.rs#L3884-L3930
[reset-reimport]: https://github.com/chriscase/RepoSync/blob/ade6f9cb383f76d65c6610ef21eec2199f6c23b5/crates/web/src/api/setup.rs#L1468-L1572
