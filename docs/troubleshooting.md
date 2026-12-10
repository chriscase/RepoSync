# Troubleshooting

## Common Issues

### Daemon won't start

**Symptom**: `systemctl start reposync` fails

**Check logs**:
```bash
journalctl -u reposync -n 50 --no-pager
```

**Common causes**:
- Config file not found → verify path in service file
- Missing environment variables → check `/etc/reposync/env`
- Port already in use → check `ss -tlnp | grep 8080`
- Database permissions → verify `reposync` user owns data directory

### SVN authentication failure

**Symptom**: Logs show "SVN authentication failed"

**Debug**:
```bash
# Test SVN credentials manually
svn info --username sync-service --password "$REPOSYNC_SVN_PASSWORD" https://svn.company.com/repos/project
```

**Common causes**:
- Wrong password in env file
- SVN URL incorrect (check for trailing slash)
- Network/firewall blocking access to SVN server

### GitHub authentication failure

**Symptom**: Logs show "GitHub API returned 401"

**Debug**:
```bash
# Test GitHub token manually
curl -H "Authorization: token $REPOSYNC_GITHUB_TOKEN" https://api.github.com/user
# For GHE:
curl -H "Authorization: token $REPOSYNC_GITHUB_TOKEN" https://github.company.com/api/v3/user
```

**Common causes**:
- Token expired or revoked
- Token missing `repo` scope
- Wrong API URL (GitHub.com vs GHE)

### Author mapping not working

**Symptom**: Commits appear as wrong author or as the sync service account

**Debug**:
```bash
reposync identity list
```

**Common causes**:
- User not in authors.toml → add the mapping
- SVN pre-revprop-change hook not enabled → see getting-started.md
- Typo in SVN username in mapping file

### Commits not syncing

**Symptom**: Changes made on one side don't appear on the other

**Check sync status**:
```bash
reposync status
reposync audit --limit 10
```

**Common causes**:
- Daemon not running → `systemctl status reposync`
- Sync is paused due to unresolved conflict → `reposync conflicts list`
- Webhook not configured (relying on polling) → check poll interval
- Echo suppression false positive → check commit mapping table

### A pair stops with "could not be applied" or "unsupported_git_semantics"

In Team mode a pair stops at one change, and keeps everything after it pending,
when carrying that change would leave SVN and Git different. The message names
the path and the SVN revision or Git commit.

- **"Git would not hold SVN's content"**: a Git attribute or `core.autocrlf`
  rewrites the file when it is committed, usually a `text` or `eol` rule on a
  file with CRLF line endings. Remove the rule for that path in Git (or change
  the file in SVN), then let the next cycle retry. Nothing was pushed.
- **"is a link in SVN; Git reads a file of that name for its own rules"**: SVN
  holds a link named `.gitignore`, `.gitattributes` or `.gitmodules`. Git
  would read the file the link points at, which may be outside the
  repository, so RepoSync does not carry such a link. A Team full import
  fails on it and Team sync stops at that revision. Replace the link in SVN
  with an ordinary file, or remove it.
- **"Git would not hold what SVN stores"** during a Team full import: a
  `.gitattributes` file held in SVN, or the service's own Git configuration
  (for example `core.autocrlf` or an LFS filter), makes Git rewrite a file
  when it is committed. The message names the revision and the file. A full
  import replays every revision, so a later fix in SVN does not help: change
  the service's Git configuration if that is the cause; otherwise that history
  cannot be imported in full. An ignore rule held in SVN does not keep SVN
  files out of the import.
- **"svn_would_store_other_bytes"**: a Git commit changes a file that has an
  `svn:eol-style` or `svn:keywords` property in SVN, and SVN would store other
  bytes than Git holds: for example Git holds LF where the property says CRLF,
  or Git holds an expanded keyword such as `$Rev: 7 $` where SVN stores
  `$Rev$`. Nothing was written to SVN. Either remove the property in SVN, or
  skip the named commit and then commit the file to Git in the form SVN
  stores (a later fix in Git alone does not release the hold, because the
  held commit is checked again first). A file whose Git
  content already matches what SVN stores (keywords unexpanded) syncs normally.
- **"svn_externals"**: an SVN revision sets `svn:externals` on a folder in
  the pair's SVN path: it adds the property, changes its value, or adds a
  folder (new, copied or replaced) that has one. An external points at content
  that lives somewhere else, and Git cannot hold that, so RepoSync does not
  carry the revision and keeps the revisions after it pending. Nothing was
  written to Git, and Git commits do not cross to SVN while the pair is held.
  The message names the folder and the revision. Remove the property in SVN
  (`svn propdel svn:externals FOLDER`, then commit) from every folder in the
  pair's path that has one; the message lists them. The next cycle then
  carries the file changes of the held revision and of the revisions after it.
  - Use `svn propdel`. Setting the property to an empty value, or to comment
    lines only, ends this hold, but the property is still there and Git
    commits are still refused as described below.
  - A revision that changes another property of a folder that has an external
    (`svn:ignore`, or `svn:mergeinfo` from a merge) is not held.
  - A pair whose SVN path already had an external before RepoSync checked for
    them is not held by it: SVN revisions go on crossing to Git, without the
    external's content. The first revision that sets an external again, on any
    folder, holds the pair until every external in the path is removed, the
    older one included.
- **"unsupported SVN external or special node"**: a Git commit could not be
  written to SVN because a folder in the pair's SVN path has an
  `svn:externals` property, whatever its value and however long it has been
  there. Nothing was written to SVN. The Git commit stays pending and the
  message repeats each cycle; SVN revisions still cross to Git. Remove the
  property from every folder that has one (`svn propdel svn:externals FOLDER`,
  then commit). To find them: `svn propget -R svn:externals URL`.
- **"git_submodule"**: a Git commit adds a submodule or moves its pointer. The
  message names the path, the Git commit, and the commit the submodule points
  at. Submodules do not cross to SVN and nothing was written. Skip the named
  commit and the pair continues with the
  commits after it; SVN will not hold the submodule. Every later commit that
  moves the submodule's pointer is held the same way; a commit that removes
  the submodule is not. The `.gitmodules` file is an ordinary file: it is
  skipped with the commit that adds it, and a later edit to it crosses to SVN.
  Known limit: when the submodule arrived through a side branch that was
  merged after the main branch moved on, the skip does not work cleanly. If
  the skip is refused as "non_contiguous", selecting the earlier commits it
  lists as well is accepted, but those commits then never reach SVN, and the
  merge commit is held next and needs a second skip. If it is refused as
  "unproven_ancestry", the pair stays held. A submodule commit made locally
  and then merged with the service's own commits by `git pull` is not
  affected.
- **"has a target SVN cannot store"**: a Git link whose target is empty,
  longer than 1024 bytes, not UTF-8, or holds a NUL byte or a line break.
  Change the link in Git, or skip the commit.
- **"svn_folder_holds_other_content"**: a Git commit replaces a folder with a
  file or a link, and SVN still holds a file in that folder that the commit
  does not remove (for example one outside the pair's path rules). RepoSync
  does not delete SVN content Git does not have. Move or delete the named file
  in SVN, then let the next cycle retry. Nothing was written to SVN. The same
  reason is given when a Git commit deletes a file and SVN holds a folder at
  that path. Empty folders and properties set on the folder itself do not
  count as content: they go with the folder when it is replaced.
- **"this Git checkout cannot hold links (core.symlinks is false)"**: an SVN
  revision adds a link and the service's Git checkout is on a file system or
  configuration without links. Nothing was pushed.

What crosses, in both directions:

- A regular file: its exact bytes, and the executable bit (`100755` in Git is
  `svn:executable` in SVN), including a change of only the bit.
- A symbolic link (`120000` in Git, `svn:special` in SVN): the link itself with
  its exact target. The target is carried as text and never opened, so a link
  that is dangling, absolute or points outside the repository crosses unchanged
  and nothing it points at is read or copied.
- A path that changes between a file, a link and a folder in one commit or
  revision arrives as one revision or commit on the other side.

A Team full import (the import that brings every SVN revision into Git) holds
the same form: each imported commit has the files as SVN stores them (keywords
unexpanded, `svn:eol-style native` files with LF) and each SVN link as a Git
link with the same target, at the revision where it appears, changes or goes
away. Sync then continues in both directions with no rewrite of those files.
SVN externals are still refused.

A pair imported before this change keeps what that import wrote: Git holds
keywords in expanded form there. An SVN edit to such a file arrives with the
keyword lines changed to the stored form, and a Git edit to it is held as
"svn_would_store_other_bytes" as described above.

Snapshot import, pair refresh, late pair publish and Personal mode still refuse
an SVN tree that holds a link, and still write keywords in expanded form.

### Webhook not received

**Symptom**: Changes sync only on poll interval, not immediately

**Debug**:
- Verify webhook is configured in GitHub repo settings
- Check webhook delivery log in GitHub (Settings → Webhooks → Recent Deliveries)
- Verify daemon is accessible from GitHub (firewall, DNS)
- Check webhook secret matches

### Database corruption

**Symptom**: "database disk image is malformed" error

**Recovery**:
```bash
# Stop daemon
sudo systemctl stop reposync

# Attempt recovery
sqlite3 /var/lib/reposync/reposync.db ".recover" | sqlite3 /var/lib/reposync/reposync-recovered.db

# Replace and restart
mv /var/lib/reposync/reposync.db /var/lib/reposync/reposync.db.corrupt
mv /var/lib/reposync/reposync-recovered.db /var/lib/reposync/reposync.db
sudo systemctl start reposync
```

## Getting Help

- Check logs: `journalctl -u reposync -f` or `docker logs reposync`
- CLI diagnostics: `reposync status` and `reposync validate --config /etc/reposync/config.toml`
- File an issue: https://github.com/chriscase/RepoSync/issues
