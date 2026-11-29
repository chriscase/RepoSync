# Conflict decisions: what is recorded (#73, step 1)

RepoSync does not yet write a conflict's resolution to SVN or Git. This step makes the
record of a decision exact, so that a later applier has something trustworthy to work
from, and so that nobody reads a recorded decision as an applied one.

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
