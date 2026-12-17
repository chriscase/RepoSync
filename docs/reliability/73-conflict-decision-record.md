# Conflict decisions: what is recorded and what is applied (#73)

By default RepoSync records a conflict decision and writes nothing to SVN or Git. The
record is exact: who decided, on which version of the conflict, and the edited text.

With `sync.apply_conflict_decisions = true` the sync engine also writes the decision to
both repositories. That part is described under [Applying a decision](#applying-a-decision).

## Reading a conflict

`GET /api/conflicts/{id}` now also returns:

- `version`: a token for the row as read (its SVN revision, Git commit, the three stored
  texts, its status and its type). A later detection that refreshes the row changes it.
- `resolved_content`: the text stored with a manual-edit decision, or `null`.

## Recording a decision

`POST /api/conflicts/{id}/resolve` takes:

| Field | Meaning |
| --- | --- |
| `resolution` | `accept_svn`, `accept_git` or `custom`. |
| `merged_content` | Required with `custom`, refused with the other two. It is stored exactly as sent. An empty string records an empty file. `content` is accepted as another name. |
| `expected_version` | Optional. The `version` from the read the decision was made on. The web page always sends it. |

Replies:

- `200` with `"applied": false`, `"content_stored"` and `"resolved_by"`. The message says
  RepoSync did not write the resolution to SVN or Git.
- `400` for an unknown resolution, `custom` without `merged_content`, or `merged_content`
  with a side.
- `404` when the conflict does not exist.
- `409` when the conflict is already resolved or dismissed, or when `expected_version` is
  not the row's current version. Nothing is changed. Read the conflict again.

`POST /api/conflicts/{id}/defer` follows the same `404` and `409` rules, so a recorded
decision can no longer be turned back into a deferral.

`resolved_by` is the signed-in user's name. On an installation with only the admin
password and no users it is `legacy`.

## What did not change

- A conflict that is not resolved or dismissed still holds its pair. Recording `resolved`
  releases the hold; if the two sides still differ, the next cycle records a new conflict.
- A request without `expected_version` is still accepted, for existing scripts.
- The command-line and Personal-mode conflict paths are untouched. They can still overwrite
  a recorded decision, and they leave any stored text in place, so a decision changed from
  the command line can show text from an earlier manual edit. The later applier must not
  trust the text unless the resolution is `custom`.

## The page

The page sends the version of the read on which you first chose a decision or opened the
editor, not of a later background refresh. If the conflict changes meanwhile it says so,
and a refused decision clears the choice and the edited text so you start from the new one.

## Applying a decision

Off by default. Set `apply_conflict_decisions = true` under `[sync]` and restart the
service to turn it on.

### What can be applied

A decision is handed to the engine only when all of these hold. Otherwise it stays a
record, and the reply says `"apply_requested": false`.

- The conflict belongs to a paired repository (not Personal mode).
- It is a content conflict (both sides changed the same file) or an edit against a delete
  (one side changed the file, the other deleted it).
- RepoSync holds the text of every side that still has the file: both sides for a content
  conflict, exactly one for an edit against a delete. Binary files, files over 1 MiB,
  files that are not valid UTF-8, LFS pointers and SVN special files have no stored text.
- The path has none of the characters `*`, `?`, `[` or `\`.
- The content to write is at most 1 MiB and has no NUL byte.

If the file's SVN properties cannot be read, the cycle fails before anything is written or
recorded, and the next cycle asks again.

A file with the SVN property `svn:keywords` or `svn:eol-style` passes these checks but is
refused when the engine picks the request up: SVN returns such a file differently from how
it is written, so the result could not be verified. The request is closed as `superseded`
with that reason, nothing is written, and the conflict is held again.

`GET /api/conflicts/{id}` says this up front as `"apply_available"`.

### What happens

1. Recording the decision stores an apply request with the conflict exactly as decided:
   path, SVN revision, Git commit, both texts, and the content to write. Nothing is
   written to either repository yet. State: `requested`.
2. The next cycle detects the conflict again. If every conflict held for the path is
   exactly the conflict in the request, and every other conflict the cycle would hold has
   a matching request too, the cycle is allowed to run. State: `applying`. The request now lists the pending SVN
   revisions and Git commits that touch the path.
3. SVN to Git: each listed revision is applied to Git without its change to the path, and
   the decided content is written to the path instead. The commit and push are the
   ordinary journaled ones. A revision that then changes nothing in Git is recorded as
   having no Git content.
4. Git to SVN: each listed commit is written to SVN with the decided content at the
   path in place of the commit's own. The SVN commit is the ordinary journaled one. A
   commit that then changes nothing in SVN is recorded as having no SVN change.
5. A later cycle verifies. Once none of the listed revisions and commits is pending any
   more, both repositories are read back. If both hold the decided content the state is
   `applied`; if a side differs it is `failed` and the detail says which. Until then the
   state stays `applying`, also when both sides already look right. A side that cannot be
   read is tried again on the next cycle. So `applied` appears one cycle after the writes.

If a newer change to the same file is already waiting when the request would be
verified, the heads can no longer show whether the decision arrived. The request is then
closed as `unverified`: RepoSync finished its part and could not read the result back.

A `failed` can be wrong when something outside RepoSync rewrites the file on the way in:
Git attributes that normalise line endings, or the LFS threshold turning the file into a
pointer, or SVN auto-props that set `svn:eol-style` or `svn:keywords` on a file a decision
puts back into SVN. Check the two files before acting on it.

Both original histories are kept. The SVN revision and the Git commit that conflicted stay
in their repositories; the decision adds a commit on the side that needed one.

### An edit against a delete

Accepting the side that deleted the file is a decision to delete it: the request stores
no content, and the engine removes the file from the side that still has it. Accepting
the side that kept the file, or a manual edit, puts that content on both sides, which
brings the file back where it was deleted. The page says which of these a choice means
before it is recorded.

A stored conflict has no text for a deleted file, and also none for a file that is binary
or too large. So before a cycle is allowed to run, the engine reads the side recorded as
deleted at the conflict's own revision or commit and requires the path to be missing
there. If it is present, the request is closed as `superseded` and nothing is written. If
that read fails, the cycle fails before anything is written and the next cycle asks again.

A delete decision is verified the same way as content: `applied` needs the path missing
on both sides, and `failed` says which side still has it.

Rolling back to a version from before this step while a delete decision is `applying` is
not safe: the older version does not know the request means "delete" and would write an
empty file to the remaining side. Let open requests finish, or turn the setting off and
wait for `applied`, before rolling back.

### When the conflict changed

If either side changes the file between the decision and the cycle, the detected conflict
no longer matches. The request is closed as `superseded`, nothing is written for it, and
the new conflict is held for a new decision. If that happens while a request is already
`applying`, part of it may be written; the detail says so.

### After an interruption

The decided content is looked up by SVN revision and Git commit, not by detecting the
conflict again. After the SVN to Git direction is complete the conflict is no longer
detectable, so a cycle that starts after a stop or restart still writes the decided
content to SVN.

A stop part way through the SVN to Git direction, with several SVN revisions on the path,
is different: the next cycle detects a conflict again, now against the decided content
already in Git. That is not the conflict in the request, so the request is closed as
`superseded` with a note that part of it may be written, and the new conflict is held for
a new decision. Nothing is lost on either side. A commit or push whose outcome is uncertain is held by the existing
reconciliation rules, as for any other sync.

### Turning it off

With the setting off, new decisions are only recorded and a `requested` one is not picked
up. A request that is already `applying` is still finished: stopping half way would let
the remaining direction sync the commit's own content over the decided content.

### From the command line

`reposync conflicts resolve <id> --accept svn|git` records a decision the same way the page
does. It is refused when the conflict is already resolved or dismissed, and nothing is
changed. With the setting on it asks the engine to write the chosen side, under the same
rules as above. The decision is recorded as made by `cli`. It makes no version check: it decides the conflict as stored at that moment,
which may be newer than what `conflicts show` printed. It needs the data directory's
writer lock, so it runs while the service is stopped, and the request is picked up by the
first cycle after the service starts again. `reposync personal conflicts resolve` records only.

`reposync conflicts resolve <id> --content-file <path>` records a manual edit: the file's
text is the resolved content, stored exactly as the page's manual edit stores it. Give
either `--accept` or `--content-file`, not both. The file must be a regular file (not a pipe or device) holding UTF-8
text with no NUL byte, at most 1 MiB; otherwise the command stops and nothing is changed.
On a conflict the engine cannot apply, the edit is recorded only, as with `--accept`. An empty file
decides that the file is empty, not that it is deleted. The Personal command has no
`--content-file`.

### Not handled

- Property and binary conflicts: never handed to the engine.
- Renames as such. A rename away from a file the other side edited is held as an edit
  against a delete, and can be decided as one: the old path is deleted or restored as
  decided and the new path crosses over as usual. The page says "deleted" although the
  file was renamed, and the other side's edit is not carried into the new path.
- A file one side edited and then deleted, or deleted and added again, in separate
  pending revisions. The page offers
  the decision, the engine closes it as `superseded` with that reason, and nothing is
  written. Settle the file by hand in both repositories.
- An edit against a delete where the remaining file has no stored text (binary, too
  large), or where both sides ended up without the file.
- Auto-merge. It does not merge anything today; every same-file change is held.
- A conflict detected for a path with an open request, where a different conflict on
  another path is undecided, waits until every held conflict has a matching decision.
- Decisions recorded before the setting was turned on are not applied.

## RS-07 evidence and remaining gaps

Scope: the paired Team engine with applying enabled, disposable standard-layout
SVN, bare Git and SQLite. The checks below map to the nine RS-07 items in
[#73](https://github.com/chriscase/RepoSync/issues/73), in order. PASS is
limited to the stated proof. An item with an outstanding part is NOT HANDLED
as a whole. This is not a claim about a live installation.

1. **PASS: hold at the proven frontier.**
   `rs73_overlapping_shared_file_edits_surface_persisted_conflict_without_acknowledgement`
   checks both histories, trees, checkpoints and mappings through a restart.
   `rs73_held_pair_resumes_with_later_work_once` adds work behind the hold and
   checks its exact mapping and quiet retries after the decision.
2. **NOT HANDLED: exact inputs for every path and type.**
   `with_applying_on_a_decision_is_handed_to_the_engine_with_the_exact_conflict`
   proves the paired text receipt; `a_decision_made_on_an_earlier_read_is_refused_after_the_conflict_changes`
   checks stale versions. A common base is stored only when proved, and
   opaque inputs do not have stored text.
3. **NOT HANDLED: journaled automatic results.**
   Manual and side choices use the ordinary journaled paths.
   `rs73_a_manual_edit_is_written_to_both_repositories` and
   `rs73_a_missed_git_write_fails_readback_without_republication` distinguish
   verified success from a real mismatch. No automatic result is written.
4. **NOT HANDLED: full real-layout matrix.**
   `rs73_accepting_svn_writes_the_svn_text_to_git`,
   `rs73_accepting_git_writes_the_git_text_to_svn`,
   `rs73_proven_svn_absence_allows_exact_restoration`,
   `rs73_present_svn_child_refuses_a_delete_decision` and
   `rs73_a_decision_interrupted_between_git_and_svn_is_finished_after_restart`
   cover the supported choices. Nonoverlap auto-merge, binary/property
   resolution and rename-aware application remain outside this path. The
   older ignored flat-layout test is not counted here.
5. **NOT HANDLED: eliminate boolean-only auto-merge.**
   `rs73_property_read_error_leaves_the_request_retryable` separates requested,
   applying and verified states; the auto-merge helper still returns a boolean.
6. **PASS: exact manual text, including empty.** The UI test
   `posts an empty manual edit as an empty string, with the version it was decided on`,
   API test `an_empty_manual_edit_is_stored_as_empty_and_a_missing_one_is_refused`
   and engine test `rs73_an_intentionally_empty_manual_edit_empties_the_file_on_both_sides`
   cover consecutive boundaries, not one browser-driven test.
7. **NOT HANDLED: mandatory version and identity on every request.**
   The conflict ID scopes the resource, the web page sends the version,
   and `rs73_a_decision_is_not_applied_to_a_conflict_that_changed` covers
   a stale decision. The API still allows clients to omit the version.
8. **NOT HANDLED: separate reconciliation status in the UI.**
   `ConflictDecisionRecord.test.ts` checks “says what happened to it by the
   server state, never more”, including record-only, requested, applying,
   applied, failed, superseded and unverified. A separate journal
   reconciliation state is not part of that display.
9. **PASS: real local API plus independent engine evidence.**
   `a_manual_edit_is_stored_byte_for_byte_with_the_user_who_decided`
   verifies the HTTP request, bytes and actor. The engine tests in items
   1 and 3 check the actual repository and checkpoint effects separately.

The two fault cases use debug test support scoped to one engine cycle.
A failed property read leaves the original request untouched. A silent
write omission is different: the cycle can finish with no new content
on either side, and only the next read-back discovers the mismatch.
A terminal `failed` verdict does not automatically retry that write or
hold the pair. Inspect both sides before settling it manually.
