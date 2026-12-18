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

### Daemon refuses to start: "Another RepoSync writer holds the data directory"

**Symptom**: the daemon (or a `reposync` command that writes) exits at once with

```
Another RepoSync writer holds the data directory (host <name>, PID <n>, epoch <e>). ...
```

**What it means**: only one RepoSync process may write to a data directory. The
process that writes records its host name, PID and start time in the database
and removes that record when it stops cleanly (`systemctl stop`, `docker stop`,
SIGTERM or Ctrl+C). After a crash, a power loss, `kill -9`, or a stop that ran
out of time, the record stays. The next start reads it and must decide whether
that process is still running.

**RepoSync recovers on its own** when the record names this host and either:

- no process has that PID any more, or
- the PID now belongs to a different process. RepoSync compares the start time
  recorded by the holder with the start time of the process that has the PID
  now (Linux; same boot and same PID namespace). The log then shows
  `taking over stale writer fence lease: the holder's PID was reused by another process`.

**RepoSync keeps refusing** whenever the recorded process may still be running:

| Situation | Why it cannot be decided | What to do |
|---|---|---|
| The record names this host, the PID exists and has the recorded start time | That is the holder itself | A RepoSync process is running. Stop it first. |
| The record names this host and the PID exists, but the start times cannot be compared: the record was written by an older RepoSync (or an older RepoSync has run on this data directory since), on macOS, or in an earlier instance of a container (a restarted container has a new PID namespace) | Only the PID number is known, and here it belongs to some process or thread | Check that nothing else is running (below), then start again. The refusal ends once no process or thread has that PID number: on a host, when the process shown by `ps -p <n>` exits. In a container the number may never be free: see "When the PID in the message never goes away" below. |
| The record names another host | RepoSync cannot look at another machine, and never takes over from one | Stop RepoSync on that host. If the "other host" is this container under an earlier name, see the note on host names below. |

**Check that nothing else is running** before you start again:

```bash
# On the host named in the message
pgrep -a reposync
ps -p <n> -o pid,lstart,args      # what has that PID now

# Containers that mount the same data directory or volume
docker ps --filter volume=<volume-name>
```

Also check every other machine that mounts the same storage.

**When the PID in the message never goes away** (containers). In a container
the daemon normally has the same PID on every start: PID 1 when it is the
container's main process. A record left by an unclean stop then names a PID
that always exists, and "wait until the PID is free" does not apply.

- *The daemon starts with the PID that the record names* (the usual case after
  `docker kill` or a crash, followed by `docker start` of the same container).
  The daemon takes the record as its own and continues; it does not refuse.
  The one exception is a start that has to upgrade the database, typically the
  first start of a newer RepoSync version: an upgrade never proceeds over a
  record whose holder may be running, so it refuses with this message and
  names its own PID. Start the version that was running before, in the same
  container, let it come up, stop it cleanly (`docker stop -t 120`), and then
  start the new version.
- *The daemon starts with a different PID than the record names, and that PID
  belongs to something that is always there*: for example the record names
  PID 1 from when the daemon was the main process, and the container now runs
  an init (`init: true`, `tini`) or a wrapper as PID 1. RepoSync cannot tell
  that process from the old daemon and keeps refusing. Start the daemon the way
  it ran when the record was written (so that it has that PID again), let it
  come up, stop it cleanly, and then switch to the new way of starting it.

**A related refusal**: `native lease acquisition identity changed or became unknown`.
Where `/etc/machine-id` is a regular file owned by root that only root can
write, RepoSync also records the machine, boot and PID namespace of the
process that wrote the record. A container image without that file (the
`Dockerfile` in this repository adds none) does not write this second record.
The message appears on a start where the daemon has the PID
that the record names, but that second record was written in another boot or
another PID namespace (a restarted container has a new one), or `/etc/machine-id`
has changed or can no longer be read. The daemon then does not continue as
the holder.

- On a host, start RepoSync again. It gets another PID, and the ordinary rules
  above apply: it takes over once no process has the old PID.
- In a container where the daemon has the same PID on every start, there is no
  supported way to clear this today. A later start can succeed by chance
  (when the kernel gives the new container the same PID namespace number as
  the old one), but do not rely on it. Keep the message and ask for help.

There is no command yet that clears the record by force. If RepoSync still
refuses after you have confirmed that no other RepoSync process exists
anywhere, keep the full message and ask for help (see [Getting Help](#getting-help))
rather than editing the database.

**Prevent it**:

- Let the daemon stop cleanly. It releases the data directory after it has
  finished or stopped the running sync cycle and import, which can take up to
  about two minutes. Docker waits 10 seconds by default before it kills the
  container: set `stop_grace_period: 2m` (Compose) or `docker stop -t 120`.
- Make sure the stop signal reaches the daemon. Run it as the container's main
  process, or under an init that forwards signals (`init: true`, `tini`). A
  wrapper that stays in between can swallow or shorten the stop: `runuser` and
  `su` kill their child two seconds after SIGTERM. Drop privileges with
  something that replaces itself with the daemon instead, such as
  `exec setpriv --reuid=reposync --regid=reposync --init-groups reposync-daemon ...`.
- A recreated container gets a new random host name, and a record left by the
  previous one then names "another host". A fixed host name (`hostname:` in
  Compose) avoids that, but only use one that is unique among every machine and
  container that can mount the data directory. Never give two of them the same
  name: RepoSync tells writers apart by host name and process number, and two
  containers with one name and the same process number are not kept apart on
  storage where the lock file does not reach both.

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

### Git fails with "The Git server answered with a redirect"

**Symptom**: A clone, fetch, `ls-remote` or push fails and the error ends with
"The Git server answered with a redirect. RepoSync does not follow redirects
on a command that carries the pair's Git token, so the registered Git URL must
be the repository's final URL". Git's own line above it reads
`The requested URL returned error: 301` (or 302, 303, 307, 308).

**Cause**: The pair's Git token is sent only to the host of the registered Git
URL. A redirect would carry it to whatever address the server names, so
RepoSync runs Git with `http.followRedirects=false` and refuses the redirect.
A pair whose registered URL used to work through a redirect stops with this
error after an upgrade.

The first clone of a pair refuses a redirect to another host even when the
pair has no token; that refusal reads `cannot redirect from '...' to '...'`
and has the same fix.

Git hooks in the bridge checkout do not run on the commands that carry the
token (fetch, checkout, reset and the like). On a syncing Team pair no hook
runs on the branch push either: RepoSync uploads the Git LFS objects of each
commit itself, checks them, and then pushes with hooks off, so a pre-push
hook that an import left in the checkout, or one in a shared `core.hooksPath`
directory, cannot refuse the push. That holds for both pushes ongoing sync
makes: the push of a new commit, and the push that is resumed after an
uncertain outcome (`push_outcome_uncertain`) was reconciled, which uploads the
recorded commit's objects again first. The commands of ongoing sync that start Git
LFS also run with hooks off, which keeps Git LFS from writing its hooks into
the checkout or into a shared hooks directory. An import with an LFS threshold
and the publication of a late pair still install Git LFS's hooks and upload
through its pre-push hook.

**Fix**: Register the URL the server redirects to. The usual cases:

- The URL is `http://` and the server redirects to `https://`. Register the
  `https://` URL.
- The repository or its owner was renamed or moved, and the host redirects
  the old name. Register the current name.
- A front end redirects to another host name or port. Register that one.

```bash
# Shows the redirect and where it leads, without sending a token
curl -sI "https://git.example.com/acme/app.git/info/refs?service=git-upload-pack" | grep -i '^location'
```

### Git LFS objects go to the wrong server, or a `.lfsconfig` is ignored

**Symptom**: A repository's committed `.lfsconfig` names an LFS server
(`lfs.url`, `lfs.pushurl`, `remote.<name>.lfsurl`), but RepoSync downloads and
uploads LFS objects at the Git remote's own LFS endpoint
(`<remote URL>.git/info/lfs`), and the transfer fails or the objects are not
where the team expects.

**Cause**: A Git command that carries the pair's token does not let repository
content choose its LFS server. A server named in `.lfsconfig` could answer
with a transfer address on the pair's own Git host, and Git LFS would send the
token to that address. RepoSync therefore pins the LFS endpoint for those
commands to what the checkout's own Git configuration says, and Git
configuration outranks `.lfsconfig`.

**Fix**: If the LFS server in `.lfsconfig` is the right one, an administrator
sets it in the pair's checkout (or in the daemon user's global Git
configuration). RepoSync keeps a value set there:

```bash
git -C <data_dir>/repos/<pair id>/git-repo config lfs.url https://lfs.example.com/acme/app/info/lfs
```

That server is then trusted to direct LFS transfers. It receives the pair's
token only if it is on the same host and port as the Git remote.

### A user cannot sign in to the web UI with LDAP enabled

The users page (Sign-in column) shows whether the account is a directory or a
local account. The sign-in log (Audit Log page, Log: **Sign-in**;
administrators only) shows the decision: `login_refused_directory`
with a `reason`, or `login_local_fallback` for a local sign-in beside the
directory. The rule is in
[identity-mapping.md](identity-mapping.md#which-password-signs-an-account-in).

- **Directory user, `directory_rejected`**: the directory has the name and
  refused the password. A local password for the same name is never tried.
  Reset the password in the directory, or unlock the account there. Nothing in
  RepoSync needs to change.
- **A local account with the same name as a directory user**: its local
  password stops working the first time the directory says it has the name:
  any sign-in attempt with a bind account, the first successful directory
  sign-in without one. An administrator can make it a directory account at
  once (users page, Edit, Sign-in: Directory). The person
  signs in with the directory password. If the local account belongs to
  somebody else, rename one of them: create a local account under another
  name and disable this one.
- **Directory account, `directory_unavailable`**: the directory could not be
  reached, or the bind account was refused. Directory accounts cannot sign in
  until it answers again. Local accounts, such as `admin`, still sign in with
  their local password: use one to check the LDAP settings (the LDAP page,
  Test Connection). Look in the daemon log for `LDAP auth failed`.
- **Directory account, `directory_account_not_found`**: the person was removed
  from the directory, or the search filter or base DN no longer finds them.
  Fix the directory or the settings. To give the person access without the
  directory, an administrator makes the account local with a new password
  (`PUT /api/users/<id>` with `"auth_source": "local"` and `"password"`).
- **Directory account, `directory_sign_in_disabled`**: LDAP sign-in is off and
  directory accounts have no usable local password. Enable it again, or make
  the account local as above.
- **Saving the LDAP settings with sign-in disabled answers 409**: no enabled
  administrator is a local account, so disabling would lock every
  administrator out. Create a local administrator first.
- **Changing an administrator answers 409**: it is the last enabled
  administrator with a local password, the only way in while the directory
  is unreachable or LDAP sign-in is off. The rule holds with LDAP sign-in on
  or off; administrators who are directory accounts do not count. Make
  another administrator local first.
- **A user was signed out**: an account that becomes a directory account (by
  an administrator, or the first time the directory says it has the name)
  loses its sessions. It signs in again with the directory password.
- **A disabled account**: it gets the ordinary refusal for a wrong password,
  and `account is disabled` only after its correct password.
- **The audit log shows no sign-in entries**: they are in the sign-in log,
  which administrators choose on the Audit Log page (Log: **Sign-in**) or
  read with `GET /api/audit/sign-in`; other users cannot read it.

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
  file with CRLF line endings. Remove the rule for that path in Git with a team
  commit, then let the next cycle retry. Changing the file again in SVN does
  not release the pair, because the stopped revision is still retried first.
  Nothing was pushed.
  - With **"the Git commit changes '<path>', a path this SVN revision did not
    change"**: the commit RepoSync made for an SVN revision must change
    exactly the paths that revision changed, and it stages only those. Here
    another path was staged in the pair's checkout as well, which means
    something other than RepoSync wrote to the index of
    `<data_dir>/repos/<pair id>/git-repo`. The local commit was removed and
    the checkout was put back; the next cycle retries. Do not run Git
    commands in that checkout while the service is running.
  - With **"the Git checkout differs from the new commit"**: after the commit
    for an SVN revision was made, a file in the pair's checkout
    (`<data_dir>/repos/<pair id>/git-repo`) does not hold what that commit
    holds. The message names the first such path as Git reports it (` M` for
    changed content, ` D` for a missing file). Either a file the revision did
    not change no longer has the bytes of its commit, which means something
    other than RepoSync wrote in the checkout, or Git's rules rewrite one of
    the revision's own files. The path can be a submodule's: its directory in
    the checkout is missing or has files in it. The local commit was removed
    and nothing was pushed; the next cycle retries. If the message repeats,
    stop the service and put the checkout back (`git status` there shows the
    paths; `git reset --hard` restores files, and an empty directory at a
    submodule's path restores a submodule entry). Do not run Git commands in
    that checkout while the service is running.
  - A `text` or `eol` rule that comes into force over a file Git already
    stores with other line endings does not stop the pair, whether the rule
    arrives as a `.gitattributes` revision in SVN or as a Git commit. The
    commit RepoSync makes for an SVN revision holds exactly the paths that
    revision changed, so RepoSync does not renormalise the file: it keeps its
    stored bytes, the same in SVN and in Git, and later changes to other files
    cross in both directions. Git can show such a file as modified in a
    clone, though nobody changed it, until someone commits it with the rule's
    line endings (`git add --renormalize .`); that is an ordinary team commit
    and syncs to SVN, which then holds the new line endings. The pair stops
    only when an SVN revision changes such a file with line endings the rule
    rewrites ("Git would not hold SVN's content", above).
- **"a Git submodule"**, or **"was deleted in SVN and is still in the Git
  commit"** at a path where Git holds a submodule: the SVN revision changes
  or deletes a file where a Git commit that was skipped put a submodule, or
  adds a file inside one. A commit made from SVN never adds, removes or
  changes a submodule entry, so the revision is refused on every cycle and
  Git is left as it is. Changing SVN again (putting the file back, deleting
  the added file) does not release the pair: the refused revision is still
  the next one to carry. What works is a team commit in Git that removes the
  submodule:
  - after a refused **deletion**, neither side then holds anything at the
    path, and the pair runs again on the next cycle;
  - where SVN **changed the file** at the path or **added a file inside** it,
    that Git commit and the SVN revision both changed the path. The pair then
    stops with a conflict on the submodule's path, which is resolved like any
    other conflict.

  When SVN deletes a folder that holds a submodule in Git, or a folder whose
  own place a submodule took, the revision syncs: Git loses the files SVN
  deleted and keeps the submodule entry.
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
- **"lfs_unavailable"**: the change needs Git LFS and the `git lfs` command
  cannot be run on the RepoSync host, or its filters could not be set up in
  the pair's checkout. It is raised for a Git commit that holds a Git LFS
  pointer, for an SVN change to a file that a `.gitattributes` rule gives to
  LFS, and for any change on a pair whose `lfs_threshold_mb` is above 0.
  Nothing was written to either side. Install `git-lfs` for the user the
  service runs as (`apt-get install git-lfs`, `dnf install git-lfs`, or
  https://git-lfs.com) and check that `git lfs version` answers; the next
  cycle retries. The container image installs it.
- **"lfs_object_missing"**: a Git commit holds a file as a Git LFS pointer and
  RepoSync could not download that object from the Git remote with the pair's
  token, or the bytes it got do not have the SHA-256 and length the pointer
  names. Pointer text is never written to SVN, so nothing was written and no
  mapping was recorded. The message names the path, the object and Git LFS's
  own error. Usual causes: the commit was pushed without its object
  (`git push --no-verify`, or a clone without `git lfs install`), the token
  may not read LFS objects, or the Git host does not serve LFS for the
  repository. Upload the object from a clone that has it
  (`git lfs push --all origin`); the next cycle retries. If the object is
  lost, skip the named commit: later commits are carried, and a later commit
  that stores the file again brings it to SVN.
- **"lfs_object_too_large"**: the pointer names an object above 1 GiB, which is
  the most RepoSync carries to SVN for one LFS file. The size is read from the
  pointer, so nothing was downloaded and nothing was written to SVN. Skip the
  named commit; the file then exists in Git only.
- **"lfs_pointer_not_canonical"**: a Git commit holds, at a path under a Git
  LFS rule, text that Git LFS itself reads as a pointer and that is not in the
  form Git LFS writes: a `version` line from before Git LFS's release
  (`https://hawser.github.com/spec/v1`, `http://git-media.io/v/2`), a missing
  final newline, Windows line endings, blank lines, a size with leading zeros,
  or extension lines. RepoSync replaces only pointers in the usual form by
  their object and never writes pointer text to SVN, so nothing was downloaded
  or written. Skip the named commit. After the skip the file stays in Git
  exactly as the developer committed it, and SVN does not have it: RepoSync
  does not rewrite it, upload anything for it or carry it later on its own,
  and the SVN revisions it carries to Git leave it as it is. A later Git
  commit that changes the file is carried like any other: one that stores it
  as an ordinary Git LFS pointer (commit the real content in a clone with Git
  LFS installed, or `git add --renormalize <path>` in a clone that has the
  object) brings the object's bytes to SVN, and one that stores it as a plain
  file (after exempting the path from the LFS rule) brings that file. While
  the hold is active, SVN revisions still cross to Git.
- **"lfs_pointer_text_in_svn"**: an SVN revision holds, as a file's content,
  the text of a Git LFS pointer, at a path that a `.gitattributes` rule in Git
  gives to Git LFS. Git would store that text as a pointer to an object nobody
  has. The local commit was removed and nothing was pushed. Exempt the path
  from Git LFS in Git (a line such as `/dir/file.bin !filter !diff !merge`
  after the rule in `.gitattributes`); the next cycle then carries the
  revision as the text it is. The same text at a path under no LFS rule is
  ordinary text and is carried both ways.
- **"lfs_tracking_failed"**: an SVN file is above the pair's `lfs_threshold_mb`
  and RepoSync could not put it under Git LFS: `.gitattributes` could not be
  written, or another rule in Git (a `filter` set in a `.gitattributes` file
  in a subfolder) outranks the rule RepoSync adds for that path. Nothing was
  committed or pushed. Remove the conflicting rule in Git, or raise the
  threshold.
- **"lfs_pointer_not_committed"**: after committing an SVN revision locally,
  a file that Git's attributes give to LFS was in the commit as the file
  itself and not as a pointer, which happens when the LFS filter configured
  in the pair's checkout is not Git LFS's own. The local commit was removed
  and nothing was pushed. Run `git lfs install --local --skip-repo --force` in
  `<data_dir>/repos/<pair id>/git-repo` as the service user: it sets the
  filters and writes no hooks. (When the cause is pointer text that SVN itself
  holds, the hold is `lfs_pointer_text_in_svn`.)
- **"lfs_upload_failed"**: the Git LFS objects of an SVN revision could not be
  uploaded to the Git remote, so the branch was not pushed and the local
  commit was removed. The message carries Git LFS's own error. Check that the
  Git host serves LFS for the repository, that the pair's token may write to
  it, and that the host's LFS size limit admits the file. The same name is
  given when the upload fails before a resumed push (after a
  `push_outcome_uncertain` hold was reconciled): the recorded commit is then
  kept, the branch is not pushed, and the next cycle tries again.
- **"recorded_remote_tip_unavailable"**: a push is being resumed (after a
  `push_outcome_uncertain` hold was reconciled), and the pair's checkout
  cannot read the commit the remote branch was at when the push was recorded.
  RepoSync needs that commit to know which Git LFS objects the push
  publishes. It fetches from the remote first; the hold is raised when the
  commit still cannot be read, and the message says whether the fetch itself
  failed. Nothing was pushed and the recorded commit is kept. This is not an
  upload failure and it does not need another reconciliation: the resume
  stays authorized, every cycle fetches again, and the push goes ahead on the
  first cycle that can read the commit. If the fetch fails, fix what its
  error names (the remote unreachable, the pair's token refused). If the
  fetch succeeds and the hold stays, the checkout's object store is damaged:
  stop the service and run `git fsck` in
  `<data_dir>/repos/<pair id>/git-repo`.
- **"git_control_name_link"**: the Git commit would carry a symbolic link
  named `.gitignore`, `.gitattributes` or `.gitmodules` at any depth. Use an
  ordinary file for rules, or give the link a different name.
- **"svn_eol_style_mixed_endings"**: the Git edit mixes line endings in
  a file marked `svn:eol-style native`. Save the file with LF throughout.
  Unmarked files still carry their exact bytes.
- **"svn_file_where_git_has_folder"**: SVN still holds a file where Git
  needs a folder, for example after skipping a submodule. The file has
  not been removed. Restore it as a file first. If you want a folder,
  make the ordinary file-to-folder change in a separate commit.

  Each of these three holds stops **that commit** before publication.
  Review all its paths with the operator. Skipping excludes the entire
  commit, not just the path in the message. Send the corrected files and
  any other needed changes in a later commit and verify both trees.
  A later Git commit alone does not bypass an earlier pending commit.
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

### `recover-svn-lineage site-preview` refuses a pair

**Symptom**: the site preview or apply of a legacy Team upgrade prints `REFUSED (<name>)` for a pair, or stops with `Site verification refused (<name>)`.

One refused pair refuses the whole site. Nothing is written, and the old database can still be started with the old binaries. The names are fixed. Raw SVN, Git and SQLite messages are kept out of the report because they can hold private locations.

"Pair the branch again from a fresh import" means: remove that registration in the old installation, run the site workflow for the remaining pairs, and register the branch as a new pair in the upgraded installation. This works for a branch pair that no other pair was copied from. It does not work for trunk, or for any pair that other pairs were copied from: once its registration is gone, each of those pairs is refused as `copy_source_unregistered`. Where the advice below is to pair again and the refused pair is trunk, the choice is between the other remedy the row gives and setting the whole site up again in a new installation of the current release (a fresh import of trunk, then each branch as a new pair). Keep the old installation as it is until you have decided.

| Name | Meaning | What to do |
| --- | --- | --- |
| `not_original_install` | The database is not an original, unmigrated legacy/team-install catalog. | Run the site workflow on the stopped original database, before any newer binary has opened it. Restore the checkpointed copy if it was migrated by mistake. |
| `database_not_quiet` | The database records an unfinished writer window, refresh or import journal. | Start the old service once so it finishes or clears its work, pause every pair and stop it again. |
| `unattributed_history` | The database holds history, cursors or identity records that name no current registration. | Old single-repository rows or cursors of a deleted registration remain. They need a manual review of the old deployment before any upgrade. |
| `no_registered_pairs` | The database has no registered pair. | Nothing to verify. |
| `several_repositories` | The pairs do not all use one SVN repository root and one Git repository. | The site workflow covers one SVN repository and one Git repository. Handle other pairs separately. |
| `git_mirror_unusable` | The supplied directory is not a complete, standalone bare Git mirror. | Create a new mirror with `git clone --mirror --no-local`. A working checkout, a shallow clone or a mirror that borrows objects does not qualify. |
| `source_changed_during_review` | SVN, Git or the database differs from the reviewed evidence, or changed while it was read. | Run `site-preview` again and review the new report. Keep team Git branches frozen until apply has finished. |
| `registration` | The registration's identifier, endpoints, branch names or credential context are not supported. | Check the pair in the old installation. Branch names may hold letters, digits, `-`, `_` and `.`, and endpoints must be `https` or local `file` URLs without credentials. |
| `pair_filtered_or_indirect` | The pair is not a direct, unfiltered pair. | Pairs with path filters or another sync mode are outside this workflow. |
| `pair_not_paused` | The pair is not paused. | Pause the pair in the old installation, let the service finish and stop it. |
| `unfinished_work` | The pair has an unresolved conflict or an unfinished import. | Resolve or dismiss the conflict, or let the import finish, in the old installation. |
| `pairs_share_endpoint` | Two registered pairs use the same Git branch, or the same or nested SVN paths. | Each pair would see the other's commits as new work. Both are refused. Remove all but one of these registrations in the old installation, upgrade, and register the others again on their own branch and path. |
| `unsupported_sync_record` | A retained sync record is not a complete applied SVN-to-Git or Git-to-SVN mapping. | The old database holds a record this workflow does not understand. Pair the branch again from a fresh import. |
| `import_mapping_mismatch` | A retained full-import mapping does not belong to this pair's SVN branch and Git branch, or a retained sync record contradicts it. | The old full import kept one row for each imported revision, and the old service never deleted them. The preview lists each row that fails as `r<revision> -> <first eight digits of the commit>` with the reason: the revision is not one of this SVN branch or is above the stored SVN cursor, the commit is not in the Git branch, its message does not end in `[reposync] imported from SVN r<revision>`, the commits do not follow each other in the order of their revisions, the row is not an SVN-to-Git row, a revision is mapped twice, or a retained sync record gives the revision another commit. The imported revisions themselves are not compared with their commits, so old file names, properties, keywords and empty directories in the imported history do not cause this, and a mapping whose sync record the old service deleted after 90 days is not refused for that. The listed rows mean that the Git branch was rewritten after the import (compare the listed commits with `git log` of the branch), or that the database belongs to another installation or was restored from another time. Find out which. If the wrong database was supplied, run the workflow on the right one. If the Git branch was rewritten on purpose, the old installation's records no longer describe it: for a branch pair, pair the branch again from a fresh import. For trunk, set the site up again as described above this table. |
| `cursor_contradiction` | Two stored copies of one cursor disagree. | The old installation stored two different values for one cursor. Start it once and let the pair sync, or pair the branch again. |
| `cursor_missing` | The pair has retained history but no usable SVN revision and Git commit cursor. | The pair never completed a first sync or import. Complete it in the old installation or remove the registration. |
| `svn_history_unreadable` | The registered SVN branch could not be read at the pinned revision of the one site repository. | Check that the registered SVN branch exists and is readable with the registered credential, and that every pair points at the same repository. |
| `svn_branch_replaced` | The SVN branch path, or one of its parent directories, was replaced, copied over or restored from its own history. | The path is not the one the old bridge synced. Pair the branch again from a fresh import. |
| `history_predates_branch` | A retained cursor or mapping is older than the current SVN branch path, which was deleted and recreated or recorded against other history. | The preview lists the revision that created the current path and each stored cursor, sync record or full-import mapping that is older. The path was deleted and created again after the old bridge synced it. Pair the branch again from a fresh import. |
| `mapping_outside_branch_history` | A retained mapping names a revision that did not change this SVN branch. | The old bridge recorded revisions of another path for this pair. Pair the branch again from a fresh import. |
| `sync_record_mismatch` | The retained sync records contradict each other or the stored SVN cursor. | The retained records are inconsistent. Pair the branch again from a fresh import. |
| `svn_history_mismatch` | A revision recorded as the bridge's own commit does not name the recorded Git commit. | SVN history or its log messages were changed after the old bridge wrote them. Investigate before any upgrade. |
| `git_ref_unreadable` | The registered Git branch could not be read, or the mirror and the registered repository disagree about its tip. | Refresh the mirror and check the branch exists in the registered repository with the registered token. |
| `git_history_mismatch` | The Git branch does not contain the recorded commits, or they do not name their recorded SVN revisions. | The Git branch was rewritten, replaced or is not the one the old bridge wrote. Investigate. Pair the branch again if the rewrite was intended. |
| `unsynced_git_commits` | The Git branch has commits above the stored Git cursor that are not the old bridge's own, or that cursor is not in the branch. | Start the old service, let it carry the team commits to SVN, pause and stop it, refresh the mirror and preview again. The old bridge never carries a commit whose message holds a `[reposync]` line, such as a cherry-pick of one of its own commits from another branch, or one of two commits that name the same SVN revision. Make that change in SVN by hand, let the old service sync that revision, then pause, stop and preview again: the commit is then reported as one the old bridge never carried and is not replayed. |
| `interleaved_pending_revision` | An SVN revision the old bridge had not handled precedes one of its own commits. | A company revision above the old bridge's SVN cursor is older than a revision the bridge committed. The old service stopped between the two. The bridge's own revisions are not counted as waiting, also when their sync records were deleted after 90 days. Start the old service and let it sync the waiting revision, then pause and stop it and preview again. |
| `unproven_bridge_revision` | An SVN revision above the stored SVN cursor carries the old bridge's marker, but no retained record and no single commit of the Git branch proves it is the bridge's own. | The log message holds a `[reposync] synced from Git <id>` line. Either a person copied that line into a company commit, or the Git commit it names is no longer in the branch, or its eight digits match several commits. The old bridge skips such a revision and never carries it to Git, and the new engine would apply it as company work. Find out which case it is. For a copied line, remove the line from the log message with `svn propedit --revprop -r <revision> svn:log` where the repository allows it, start the old service so it syncs the revision, pause and stop it and preview again. Otherwise pair the branch again from a fresh import. |
| `git_cursor_unproven` | The stored Git-to-SVN cursor is not a commit of the Git branch at or below the stored Git cursor. | The `last_git_sha_<pair>` value does not name a commit the old bridge could have left there: the Git branch was rewritten, or the value was edited. If the branch was rewritten, see `git_history_mismatch`. Otherwise start the old service, let the pair carry one team commit to SVN, which rewrites both Git cursors, then pause, stop, refresh the mirror and preview again. |
| `import_on_copied_branch` | A full import was recorded for a branch whose SVN path began as a copy. | The preview lists the revision that created the path, its copy source, and the range of the full-import mappings. The old bridge imported the path's own history, and the path is a copy of another one. The site workflow verifies a copied branch from its parent pair and has no rule for one that was also imported. Pair the branch again from a fresh import. |
| `content_differs` | The files of the SVN branch at its verified frontier and of the Git branch tip differ. | The preview lists up to twenty paths, each with its class: `only in SVN`, `only in Git`, `content differs`, `keyword expanded in Git`, or a link on one side and a file on the other. Content is compared as SVN stores it: a file with `svn:keywords` is compared with its keywords unexpanded, and a file with `svn:eol-style native` with LF line ends. `keyword expanded in Git` names a file that carries `svn:keywords` and whose Git copy is the SVN file with the keywords filled in (`$Id: file.c 42 2019-03-01 ann $` where SVN stores `$Id$`). The old full import wrote such files that way, so a trunk it imported can have this for every keyword file, and so can each branch pair created from it. The remedy is under "Keywords in expanded form in Git" below. For the other classes, a common cause is a team commit the old bridge passed over after a failed sync, or skipped because its message holds a `[reposync]` line: the old bridge will not carry it later. Make the listed paths equal by a change on one side, start the old service and let it sync that change, pause and stop it, refresh the mirror and preview again. Or pair the branch again from a fresh import. |
| `executable_bit_differs` | The newest Git commit changed a file that is executable on one side only. | The old bridge carried the bytes of an executable file and not its executable bit. Elsewhere that is accepted and reported. For a file the newest Git commit itself changed, apply would have to record that SVN holds the file as Git does, which is not so. The preview lists each file and the side that marks it executable. For `executable in Git only`, run `svn propset svn:executable '*' <file>` in an SVN working copy of the branch and commit. For `executable in SVN only`, run `svn propdel svn:executable <file>` and commit. Start the old service and let it read that revision, pause and stop it and preview again. |
| `svn_externals_present` | The SVN branch carries svn:externals, which the current engine does not sync. | The preview lists each directory that carries the property (`.` is the branch itself). The current engine stops a pair whose SVN branch has an external definition, so the upgraded pair would not sync. Remove the property in SVN (`svn propdel svn:externals <directory>`) and commit, start the old service and let it read that revision, pause and stop it and preview again. If the externals are needed, this branch cannot be a synced pair: remove its registration in the old installation and run the site workflow for the remaining pairs. |
| `path_name_unsupported` | The SVN branch holds a name the current engine does not write to Git. | The preview lists each path. The current engine does not write a name that holds a backslash, a colon or a control character, a path with a `.git` or `.svn` directory in it, or a link named `.gitignore`, `.gitattributes` or `.gitmodules`. Spaces, `+`, `@` and non-ASCII letters are fine. Rename or remove the path in SVN, start the old service and let it sync that revision, pause and stop it, refresh the mirror and preview again. |
| `git_entry_unsupported` | The Git branch holds a submodule or a name the current engine does not write to SVN. | The preview lists each path. It is a submodule entry, a name that is not UTF-8, or a name of the kind listed under `path_name_unsupported`. Remove or rename it with a team commit, start the old service and let it carry that commit, pause and stop it, refresh the mirror and preview again. |
| `svn_tree_incomplete` | The SVN branch could not be checked out completely with the registered credential. | The verification checks out the whole branch with the pair's registered SVN credential and requires every file and directory to be there. Part of the branch is hidden from that account by the server's path permissions, or the checkout failed. Give the account read access to the whole branch, or check the SVN server, and preview again. |
| `handled_state_present` | The old database already holds handled-commit records for this pair that the installed release never wrote. | The `kv_state` table holds a `handled_git_baseline_<pair>`, `handled_git_no_target_<pair>_...` or `handled_svn_no_target_<pair>_...` row. The installed releases never wrote these, so a newer binary or a manual edit touched this database. Restore the checkpointed copy of the original database and preview again. |
| `copy_modified_at_creation` | The revision that copied the SVN branch also changed files inside it. | The branch was created from an edited working copy. Pair the branch again from a fresh import. |
| `copy_source_unregistered` | The SVN branch is a copy of a path that is not a registered pair. | Register the source path as a pair in the old installation first, or pair the branch again from a fresh import. |
| `copy_source_differs_from_recorded_parent` | The SVN branch is a copy of a different pair's path than the parent the database recorded. | The branch pair was created under the wrong parent. Pair the branch again under the pair it was copied from. |
| `parent_without_copy` | The database records a parent pair, but the SVN branch was not created as a copy. | The SVN branch was created by hand without `svn copy`. Pair the branch again from a fresh import. |
| `copy_source_outside_parent_history` | The SVN branch was copied from a revision older than the parent pair's current SVN path. | The parent path was replaced after the copy. Pair both again from a fresh import. |
| `git_branch_unrelated_to_parent` | The Git branch does not fork from the parent pair's Git branch. | The Git branch and the parent pair's Git branch have no commit in common. The Git branch was not created from the parent pair's branch. Pair the branch again from a fresh import. |
| `copy_point_differs_from_git_fork` | The files of the SVN branch at its creation and of the Git commit where its branch forks from the parent differ. | No commit that the Git branch shares with its parent pair's branch holds the files the SVN branch had when it was copied. Every shared commit is tried, so a later fast-forward or merge between the two branches does not cause this. The preview lists the paths that differ at the newest shared commit on the branch's first-parent line. A file that the shared commit holds with keywords in expanded form, as the old import wrote it, does not count as a difference here. The Git branch was created from history the parent's SVN path never matched. Pair the branch again from a fresh import. |
| `parent_pair_refused` | The pair this branch was copied from was not verified. | Fix the parent pair first. This pair is checked again once the parent verifies. |

`site-apply` can also stop with `The review digest does not match the current evidence`. The token given to `--reviewed-digest` is not the one a preview of the current state prints. The token was shortened or mistyped, or a team Git branch, the SVN history below the reviewed revision, a stored credential or the old database changed after the preview. Nothing was written. Run `site-preview` again, review the new report and apply with the whole new token. The same check inside the database transaction reports `source_changed_during_review`.

A refusal about files, revisions or stored records lists up to twenty of them under `The paths, revisions or records this is about:` and the number of further ones. Fix the listed ones, preview again and the next ones are listed.

#### Keywords in expanded form in Git

The old full import wrote each file as `svn export` gives it, with `svn:keywords` filled in. The current engine holds Git against the bytes SVN stores, where a keyword is `$Id$`. A file listed as `keyword expanded in Git` differs from SVN in those keyword texts and in nothing else. The site workflow refuses it at the branch tip, because the two sides do not hold the same bytes there and the upgrade records that they do. After an upgrade the current engine would hold every later Git edit of such a file.

To make the sides equal, for each refused pair:

1. In a clone of the team repository, on the pair's Git branch, replace each listed file with the bytes SVN stores. `svn export --ignore-keywords --native-eol LF <branch URL> <new directory>` gives all of them. Copy the listed files over the ones in the clone, commit and push. This is an ordinary team commit and it changes only the keyword texts. The preview lists twenty files at a time. Where many files carry `svn:keywords`, do them all in one commit instead: `svn propget -R svn:keywords <branch URL>` names every such file, or copy the whole export over the clone and check with `git diff --stat` that only keyword files changed before committing.
2. Start the old service with the pair enabled and let it run one cycle for the pair. It takes the commit to its SVN working copy, which shows no change because SVN already stores these bytes, so it commits nothing to SVN and moves its Git cursor past the commit.
3. Pause every pair, stop the service, refresh the mirror and preview again. If the old service carried an SVN change to such a file in between, it can write the expanded form again; when the preview lists the file again, repeat these steps for it.

The same applies to trunk and to every branch pair whose Git branch still holds such files: each Git branch needs its own commit. The older commits keep the expanded form. That is accepted: the preview compares the branch tip, and for a copied branch it accepts and lists such files in the fork commit under `Keywords in expanded form in the Git fork commit`.

What the comparison accepts, and what the preview says about it:

- File names are compared as they are. Spaces, `+`, `@` and non-ASCII letters are ordinary. `.gitattributes` and `.gitignore` are files like any other, and a link is a link with its target.
- SVN properties stay in SVN, as in ordinary sync: `svn:mergeinfo`, `svn:ignore`, `svn:eol-style`, `svn:keywords`, `svn:mime-type` and any other except `svn:externals`. The preview line `SVN properties` counts them. A later SVN merge that changes files and `svn:mergeinfo` syncs its files, and one that changes only `svn:mergeinfo` changes nothing in Git. Properties on directories above the branch are not part of the branch and are not counted.
- `svn:auto-props rules in force for this branch` lists each `svn:auto-props` rule set on the branch, on a directory in it or on a directory above it up to the repository root, with that directory, as they are at the SVN revision the preview pinned. It is not a refusal. SVN applies these rules to a file that is new in SVN, also when the engine adds it from a Git commit. After the upgrade, a new file from Git that SVN would store with other bytes than Git holds under such a rule (`svn:eol-style` on a file with CRLF line ends, `svn:keywords` on a file that holds an expanded keyword) is held by name as `svn_would_store_other_bytes` and nothing is written to SVN. A rule that only sets a property and leaves the bytes alone, such as `svn:mime-type`, changes nothing for sync. Rules in a user's own SVN client configuration are not visible here.
- `Executable on one side only, with equal content` lists files whose bytes are equal and whose executable bit differs. The old bridge never set `svn:executable` for a script a team commit added. After the upgrade each such file keeps its bit on each side: an edit of its content from either side syncs the content and changes no bit. The bit is carried once a change decides it: `svn propset svn:executable` or `svn propdel` in SVN, or a mode change in Git. A rename is such a change, because the renamed file arrives as a new file with the bit of the side it comes from. After `svn mv` of a file that is executable in Git only, the renamed file is `100644` in Git. After a Git rename of a file that is executable in SVN only, the renamed file has no `svn:executable` in SVN. Make the sides agree first if the bit matters. Pair refresh compares the bit and refuses such a branch until the sides agree.
- `Directories without files, in SVN only` lists directories of the SVN branch that hold no file. Git cannot hold them and sync ignores them. A file added there later from either side syncs.

A pair with Git LFS configured (`lfs_threshold_mb` above 0) is compared like any other, blob against stored bytes. If the old bridge stored a file through LFS, Git holds a pointer and LFS lines in the root `.gitattributes` where SVN holds the file itself, and the pair is refused as `content_differs` with those paths listed. The site workflow does not read LFS objects, and neither does it tell a pointer from any other file. This is a known limit: one pair with LFS pointer files refuses the whole site. For a branch pair that no other pair was copied from, pair the branch again from a fresh import. For trunk, or a pair other pairs were copied from, that remedy is not usable, as described above the table, and there is no in-place remedy: such a site cannot be upgraded with the site workflow as it is.

If the old full import left files out of Git, such as files at the top of trunk whose names start with a dot, they are listed under `content_differs` as `only in SVN`. Add them to the Git branch with a team commit that holds the same bytes, start the old service so it reads that commit (it finds nothing to commit to SVN and moves on), pause and stop it, refresh the mirror and preview again.

The count `came from the parent pair's branch by a merge or fast-forward` names Git commits of a branch that its parent pair's branch also holds. They are the parent's history and are not listed as commits the old bridge never carried.

The preview line `The old bridge never carried these commits` is not a refusal. It lists Git commits the old bridge neither wrote nor carried to SVN, for example a team commit whose sync failed once and was passed over. The trees are equal, so their content is in SVN, and apply starts the pair above them so they are never replayed. If one of them should not be in SVN in its current form, fix that in the old installation before applying.

After a successful site apply no pair is expected to be held with `svn_identity_changed` or `ambiguous_checkpoint`. If one is, keep it paused, compare SVN and Git with its `historical_site_lineage_enrolled` audit entry, and report it.

### A Git tag does not reach SVN

Tag sync is off for every pair until an administrator turns it on for the
pair (pair page, **Git tags to SVN**). With it on, the same section lists each
held or waiting tag with its reason, and `reposync audit` shows one
`tag_held` entry when a tag is first held. Tags never hold commit sync. A held
tag is looked at again whenever the tags, SVN or the synced commits change,
and clears by itself once its cause is gone.

- **`commit_not_synced_yet`** (waiting): the commit is on the pair's branch
  but not in SVN yet. Nothing to do; if it stays, see "Commits not syncing".
- **`tag_exists_in_svn`**: `<tags path>/NAME` exists in SVN and RepoSync did
  not create it. RepoSync never writes over it. Keep it and use another Git
  tag name, or remove it in SVN if it should not exist; the next cycle then
  copies the Git tag.
- **`svn_tag_changed_outside`**: the copy RepoSync made was committed to or
  replaced in SVN since (or between RepoSync's check and its write, which SVN
  then refused), so RepoSync will not move or delete it. Decide in SVN what
  that tag should hold. Removing the path in SVN lets the next cycle copy the
  Git tag again. If the Git tag is deleted meanwhile, RepoSync stops tracking
  the copy and leaves it in SVN.
- **`commit_not_on_pair_branch`**: the tagged commit is not on the pair's Git
  branch. Such a tag never reaches SVN; tag a commit on the branch instead.
- **`commit_has_no_svn_revision`**: the commit was synced without an SVN
  revision of its own (every file it changed is filtered out, or it was
  skipped). Tag the nearest commit that has one.
- **`tag_name_nested`**: the name contains `/`. Nested names are not carried.
- **`tag_name_not_svn_safe`**: only letters, digits, `.`, `_`, `+` and `-`
  (first a letter or digit, at most 200 characters) are carried.
- **`tag_not_a_commit`**: the tag names a tree or a blob.
- **`tags_path_overlaps_pair`**: the tags path is, contains, or lies inside
  another pair's SVN branch in the same repository. Set a tags path apart
  from every pair's branch.
- **No tag at all is written** and the daemon log has `tag sync pass ended early`: the
  pair's tags path is not valid (set it in **Git tags to SVN**), or an SVN
  write failed (for example the service account may not write under the tags
  path, or `svnmucc` is not installed). A failed write is checked against
  SVN at the next cycle and never repeated blindly.

See [Git tags in SVN](coworker/git-tags.md).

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
