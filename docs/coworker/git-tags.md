# Git tags in SVN (Team mode)

**Availability: In tree** ([#416](https://github.com/chriscase/RepoSync/issues/416)).
Off for every pair until an administrator turns it on for that pair.

A Team pair can carry the Git tags of its repository to SVN. Each tag
becomes an SVN copy of the pair's branch, made at the SVN revision RepoSync
wrote for the tagged commit. Tags go one way only: an SVN tag (or any other
copy under the tags path) is never written to Git.

## What you see as a developer

With tag sync on for your pair:

| You do in Git | What SVN gets |
| --- | --- |
| Push a tag (lightweight or annotated) on a commit RepoSync already wrote to SVN | One revision that copies the pair's branch, at the commit's SVN revision, to `<tags path>/NAME`. |
| Push a tag on a commit that is on the branch but not in SVN yet | Nothing yet. The tag waits (`commit_not_synced_yet`) and is copied in the cycle after the commit reaches SVN. |
| Move a tag (`git tag -f NAME other-commit`, then force-push it) | One revision that replaces the copy RepoSync made with a copy at the new commit's revision. |
| Delete a tag (`git push origin :refs/tags/NAME`) | One revision that deletes the copy RepoSync made. |
| Push a tag on a commit of another branch, or on a tree or blob | Nothing. The tag is held with a reason (see below), once. |

- The SVN log message of a copy is the annotated tag's message (or
  `Tag NAME` for a lightweight tag), followed by a `[reposync]` line and two
  trailers: `RepoSync-Tag-Write` (the write's own id) and
  `RepoSync-Tag-Commit` (the tagged Git commit).
- The SVN author is the pair's service account, as for every revision
  RepoSync writes for a Git commit. The tagger is recorded in the audit log.
- Tags happen **after** the cycle's commits, and they never hold commits. A
  held tag, a tag waiting for its commit, or an SVN error while writing a tag
  leaves commit sync as it is.
- Only tags whose name is one plain segment of letters, digits, `.`, `_`,
  `+` and `-` (starting with a letter or digit, at most 200 characters) are
  carried. `release/1.0` (a nested name) and names with other characters are
  held with a reason rather than mapped to a different SVN path.

## What RepoSync never does to SVN tags

- It replaces or deletes only copies it created itself, recorded for the
  pair, and only while SVN still holds them as RepoSync left them.
- A tag path that already exists in SVN and that RepoSync did not create is
  **not** written over. The Git tag is held with `tag_exists_in_svn`; the
  SVN copy is left exactly as it is.
- A copy RepoSync made that someone changed in SVN since (a commit into the
  tag, or a replacement) is no longer touched: a move of the Git tag is held
  with `svn_tag_changed_outside`. When the Git tag is deleted, that hold is
  reported once and RepoSync stops tracking the copy; the copy stays in SVN.
- Each move or delete names the SVN revision RepoSync checked the copy at
  as the base of the commit (`svnmucc --revision`). If someone changes the
  copy between the check and the write, SVN refuses the commit and the tag
  is held with `svn_tag_changed_outside`; nothing is written.
- Nothing is written under a tags path that is, contains, or lies inside
  another pair's SVN branch in the same repository: every tag of the pair is
  held with `tags_path_overlaps_pair`.
- Turning tag sync off stops new tag writes. The copies already in SVN stay.
- Changing the tags path does not move copies already made. Tags written
  after the change use the new path.

## Held and waiting tags

The pair page shows a **Git tags to SVN** section listing every held or
waiting tag with its reason. A held tag is reported once in the audit log
(`tag_held`), not at every cycle. It is looked at again whenever something
it depends on changes (the Git tags, SVN's youngest revision, the commits
synced, the settings), so it clears by itself when its cause goes away (for
example, when a hand-made SVN tag in the way is removed, or the tag is moved
to a commit on the branch).

| Reason | Meaning | What to do |
| --- | --- | --- |
| `commit_not_synced_yet` (waiting) | The commit is on the pair's branch and not in SVN yet. | Nothing: it is copied once the commit is synced. |
| `tag_exists_in_svn` | SVN already has `<tags path>/NAME` and RepoSync did not create it. | Keep the SVN tag and use another Git tag name, or have the SVN tag removed if it should not exist. |
| `svn_tag_changed_outside` | The copy RepoSync made was changed in SVN since. | Decide in SVN what the tag should be. RepoSync leaves that path alone. |
| `commit_not_on_pair_branch` | The tagged commit is not on the pair's Git branch. | Tag a commit on the branch, or ignore it: such tags never reach SVN. |
| `commit_has_no_svn_revision` | The commit was handled without an SVN revision of its own (all its files filtered out, or skipped). | Tag the nearest commit that has one. |
| `tag_name_nested` | The tag name contains `/`. | Use a plain name, or ignore: nested names are not carried. |
| `tag_name_not_svn_safe` | The name has characters tag sync does not carry. | Use a plain name. |
| `tag_not_a_commit` | The tag points at a tree or a blob. | Nothing to carry. |
| `tags_path_overlaps_pair` | The tags path is, contains, or lies inside another pair's SVN branch in the same repository. | Set a tags path apart from every pair's branch. |

The same list is in [Troubleshooting](../troubleshooting.md#a-git-tag-does-not-reach-svn).

## For administrators

### Turning it on

On the pair page, in **Git tags to SVN**, tick **Sync Git tags to SVN**,
optionally set the SVN tags path, and save. Or with the API (administrator
session; see [Calling the API](README.md#calling-the-api-without-leaking-your-token)):

```bash
curl --fail-with-body -sS -H @"$HDR" "$BASE/api/repos/REPO_ID/tags"
curl --fail-with-body -sS -H @"$HDR" -H 'Content-Type: application/json' \
  -X PUT -d '{"sync_tags": true, "svn_tags_path": null}' "$BASE/api/repos/REPO_ID/tags"
```

`GET` (any signed-in user) returns `sync_tags`, `svn_tags_path`,
`effective_svn_tags_path`, `svn_tags_path_problem`, `held_count` and
`tags` (each with `name`, `state`, `reason`, `git_target_sha`, `svn_path`,
`svn_revision_created` and the source revision and commit of the copy).
`state` is `created`, `waiting`, `held`, or `pending` while a write is in
flight. `PUT` takes exactly `sync_tags` and, optionally,
`svn_tags_path`; any other field is refused. Each change is audited as
`tag_sync_settings_changed` with the administrator's name.

### The SVN tags path

Left empty, the tags path is derived from the pair's SVN branch path in a
standard layout: `trunk` and `branches/NAME` use the sibling `tags`
(`project/trunk` uses `project/tags`). For any other branch path, set it.
The path is relative to the pair's SVN address and must not be, contain, or
lie inside the pair's branch path, nor the SVN branch of any other pair of
the same repository (compared as repository URLs, so pairs registered at
different addresses of one repository are compared too; the same repository
reached through two different host names is not recognised). Tag sync cannot be turned on while no
valid path exists. Missing parent directories are created in the same
revision as the first copy.

### Fetching tags, and what a cycle costs

With tag sync off, the tag step fetches nothing and reads no tags. With it
on, each cycle fetches the remote's tags explicitly into a private namespace
of the pair's bridge clone (`refs/reposync/tags/*`); the clone's own
`refs/tags` are not written by this fetch.

The tag step runs at the end of the cycle, inside the cycle's writer window
(its SVN writes are RepoSync's, and a pair refresh must not start while it
reads the commit mapping). When nothing changed since the last completed
pass (the fetched tags, SVN's youngest revision, the commits synced, the
settings and the tag records), it costs the fetch, one Git listing and one
`svn info`, however many tags are held. Otherwise it lists the SVN tags
directory once and asks Git each reachability question once for all tags;
only the writes themselves cost a command per tag.

`svnmucc` (part of Subversion) is required: every tag write is one
`svnmucc` commit based on the revision it was checked at.

### The `[sync] sync_tags` service key

The service-wide `sync_tags` key in `reposync.toml` does not turn tag sync on
for any pair and has no effect in Team mode. Use the pair setting above.

### Audit entries

| Action | Written when |
| --- | --- |
| `tag_created` | A copy was made. Details: tag, SVN path and revision, the branch revision copied, tagger. |
| `tag_moved` | A copy was replaced for a moved tag. |
| `tag_deleted` | A copy was deleted for a deleted tag. |
| `tag_held` | A tag was first held, or its reason changed. |
| `tag_sync_settings_changed` | An administrator changed the pair's tag sync settings. |

### After a crash

Each tag write is recorded before it is sent to SVN, with its own id, and
the id goes into the SVN log message. If RepoSync stops between the two, the
next cycle looks at SVN: when the path holds a revision carrying that id, the
write is recorded as done; otherwise it is planned again. A copy is never
made over an existing path, so no tag is ever written twice.

### Upgrading to schema version 16

Tag sync needs schema version 16, which the daemon applies at startup. It
adds three pair columns, `repositories.sync_tags` (0 for every existing pair,
so tag sync stays off), `repositories.svn_tags_path` (empty) and
`repositories.tag_sync_fingerprint` (empty: what the last tag pass saw), and
the `pair_tags` table, which starts empty. No existing record is changed and
nothing is written to SVN or Git by the upgrade. Existing SVN tags are left
alone; when tag sync is turned on, a Git tag whose name an existing SVN tag
already has is held with `tag_exists_in_svn`, not written over.

A database at version 16 is refused by older executables. Removing a pair
also removes its `pair_tags` rows (an archived pair keeps them); the SVN
copies stay.
