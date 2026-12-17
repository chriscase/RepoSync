# Identity Mapping

RepoSync transparently maps author identities between SVN and Git so that commits always appear under the correct developer's name.

## The Challenge

SVN and Git represent identity differently:

| System | Format | Example |
|--------|--------|---------|
| SVN | Username only | `jsmith` |
| Git | Name + Email | `John Smith <jsmith@company.com>` |

Additionally, Git distinguishes between **Author** (who wrote the code) and **Committer** (who applied it to the repository).

## How RepoSync Handles It

### SVN → Git

When a commit by `jsmith` is synced from SVN to Git:

```
Git Author:    John Smith <jsmith@company.com>    ← original developer
Git Committer: RepoSync <sync@company.com>      ← daemon (audit trail)
Git Message:   "Original commit message"
               ""
               "Synced-from: svn r1234 by RepoSync"
```

The mapping from `jsmith` → `John Smith <jsmith@company.com>` comes from:
1. The authors.toml mapping file (checked first)
2. LDAP/Active Directory lookup (if configured)
3. GitHub API user lookup (if configured)
4. Fallback: `jsmith <jsmith@company.com>` (using configured email domain)

#### What the commit map records

Git can strip spaces, quotes and some punctuation from the edges of a
mapped name. For example, Git writes `"Ada  Example"` as `Ada  Example`,
keeping both interior spaces. If stripping leaves the name empty, Git
rejects the commit. That revision gets no new mapping or published commit.

Full import reads the exact `Name <email>` from each resulting Git commit.
After a Team push, RepoSync verifies the remote commit and tree, then reads
the author from that commit by its object ID. The Team push receipt and
`commit_map.git_author` store that identity. The original SVN username stays
in `source_svn_author`, `commit_map.svn_author`, the sync record and the
SVN-to-Git audit event.

If a push was interrupted, reconciliation uses the same commit object even
when the old journal has no Git author. The receipt, mapping, sync record
and checkpoints are saved together. An existing mapping for the same pair
and revision must match the verified push exactly, or reconciliation stays
on hold. Previously completed operations and historical mappings are left
as they were.

### Git → SVN

When a commit by `John Smith <jsmith@company.com>` is synced from Git to SVN:

```
SVN Author:    jsmith                              ← set via svn:author property
SVN Message:   "Original commit message"
               ""
               "Synced-from: git abc1234 by RepoSync"
```

The reverse mapping from `John Smith <jsmith@company.com>` → `jsmith` uses the same sources in reverse.

This requires the SVN server's `pre-revprop-change` hook to allow author modification. See [getting-started.md](getting-started.md#step-2-prepare-your-svn-server).

## Mapping File Format

`/etc/reposync/authors.toml`:

```toml
[authors]
# SVN username = { Git identity }
jsmith = { name = "John Smith", email = "jsmith@company.com", github = "johnsmith" }
janedoe = { name = "Jane Doe", email = "jane.doe@company.com", github = "janedoe" }
buildbot = { name = "Build Bot", email = "buildbot@company.com" }

[defaults]
# Fallback email domain for unmapped users
email_domain = "company.com"
```

The `github` field is optional and used for matching GitHub OAuth identities.

## LDAP Integration

For large organizations, configure LDAP for automatic lookups:

```toml
[identity]
mapping_file = "/etc/reposync/authors.toml"
email_domain = "company.com"
ldap_url = "ldaps://ldap.company.com:636"
ldap_base_dn = "dc=company,dc=com"
ldap_bind_dn = "cn=reposync,ou=services,dc=company,dc=com"
ldap_bind_password_env = "REPOSYNC_LDAP_PASSWORD"
```

LDAP lookup queries the `uid`, `cn` and `mail` attributes to build the mapping.

### Entries with several values, or none

A directory entry can hold more than one `mail` or `cn`, or none. RepoSync
always decides the same way, whatever order the server returns the values in:

| The entry has | Commit identity (`reposync identity lookup`, sync) | Web login with LDAP |
|---|---|---|
| Several `mail` values | The lowest value, compared without regard to case. | The email already stored for the account, while the directory still lists it. Otherwise the lowest value. |
| No `mail` | `username@<email_domain>`, with the username as the name. Without `email_domain` the user is not mapped. | Login succeeds. The email is `username@<email_domain>`. Without `email_domain` the stored email is kept, and a new account has an empty email. A stored email is never replaced by an empty one. |
| Several display names | The lowest value. | The stored name while the directory still lists it, otherwise the lowest value. |
| No display name | The username. | The username. |
| No groups | Not used. | An empty list. The role of a new account is `user`. |

A web login that had to choose among several values, or fall back because a
value was missing, writes an entry to the sign-in log (see below) with the
action `ldap_attribute_choice`. Its details name the attribute (`email` or
`display_name`), how many values the entry had, the value used and the reason
(`kept_stored`, `lowest_value`, `email_domain_fallback`, `kept_stored_missing`,
`empty` or `username`).

For an entry with several `mail` values, the web account and the commit
identity agree from the first login on. They can differ when the account
stored its email before a lower value was added to the entry: the account
keeps its email, commits use the lowest value. Add the user to the mapping
file to fix the commit identity.

When several directory entries carry the same `mail`, a Git commit with that
email is not attributed to any of them. A warning is logged and the next step
of the lookup applies: the part of the email before `@` becomes the SVN
username. Add the email to the mapping file to name the right user.

### One account per name at web login

Directory names do not distinguish case, so `Alice` and `alice` are one
person. Web login finds the local account without regard to case and reuses
it, with the name, role and enabled state it already has. A new account is
stored under the lower-cased name.

An installation that already holds two accounts differing only by case keeps
both. Nothing is merged or deleted. An LDAP login uses the account spelled
exactly as typed; when no account is spelled that way it uses the oldest of
them. An administrator can disable the account that should not be used.
Signing in with a local password still needs the name exactly as stored.

### Which password signs an account in

Each web account is either a **directory** account or a **local** account.
The users page shows this in its Sign-in column ("Directory" or "Local"), and
`GET /api/users` returns it as `auth_source` (`ldap` or `local`).

With LDAP sign-in enabled:

- A user the directory knows signs in with the directory password only. When
  the directory has the name and refuses the password, sign-in is refused.
  The local password stored under the same name is not tried.
- When the directory says it has the name (it accepts the sign-in, or, with a
  bind account, finds the entry and refuses the password), every account of
  that name, compared without regard to case, becomes a directory account and
  stays one. Its local password stops working from that moment, also while
  the directory is unreachable later, and its open sessions end: it signs in
  again with the directory password. The sign-in log records
  `login_source_changed` for each account changed. The one exception is the
  last enabled local administrator, which stays local (`login_source_kept`)
  so someone can still sign in during an outage.
- "The name" is the typed name and the entry's own name. When the search
  filter also matches another name for the entry (an alias, for example
  `(|(uid={0})(mail={0}))` and a sign-in as `bob@corp.example.com`), the
  entry's own name is the value of the first attribute the filter compares
  with the typed name (`uid` here, `sAMAccountName` for a typical Active
  Directory filter), and the local account `bob` becomes a directory account
  too. A successful sign-in under an alias still creates or uses the account
  of the typed name.
- Spaces before and after the typed name are dropped before anything else,
  as the directory ignores them when it compares names. The users API
  refuses to create a name that begins or ends with a space.
- A local account whose name the directory does not have (such as the
  built-in `admin`) signs in with its local password. The sign-in log records
  `login_local_fallback`.
- While the directory cannot be reached (down, timed out, service account
  refused, enabled with no server set), local accounts still sign in with
  their local password. Directory accounts are refused until the directory
  answers again.
- An empty password is always refused, and is never sent to the directory.

Keep at least one local administrator whose name the directory does not
have. If the directory has an entry named like a local administrator (for
example `admin`), that administrator is a directory user as well: while the
directory answers, only the directory password signs it in. Once an enabled
local administrator exists, the users API refuses (409) to demote, disable or
make a directory account of the last one, whether LDAP sign-in is on or off:
administrators who are directory accounts do not count, as they cannot sign
in while the directory is down or LDAP sign-in is off. The check and the
change are one database statement, so two administrators demoting each
other at the same moment cannot both succeed.

With LDAP sign-in disabled, local accounts sign in with their local password
and directory accounts are refused. A directory account has no usable local
password: an account created by a directory sign-in has a random one, and an
account that was local before keeps a hash nobody should rely on. So that
nobody is locked out, LDAP sign-in cannot be switched off while no enabled
administrator is a local account (the save is refused with 409).

Every refusal answers `401` with the same body as an ordinary wrong password,
and makes exactly one password comparison of the same cost, whether or not
an account was compared: an unknown name, a name that differs from a local
account's only by case, a directory account, an empty password. A disabled
account gets the same answer; it is told `account is disabled` only after
its correct password (or after the directory accepted it). Disabling an
account ends its open sessions, and a session of a disabled or removed
account signs nobody in. A refusal without a local password check is written
to the sign-in log as `login_refused_directory`, with the reason
(`directory_rejected`, `directory_account_rejected`,
`directory_account_not_found`, `directory_unavailable`,
`directory_sign_in_disabled`) and what the directory answered. Only the name
of a stored account is written: a typed name that matches no account is not
recorded, even when the directory has it. No audit entry holds a password.

The sign-in entries (`login_refused_directory`, `login_local_fallback`,
`login_source_changed`, `login_source_kept`, `ldap_attribute_choice`: every
`login_*` and `ldap_*` action) name accounts and say which names the
directory has. They are kept in a sign-in log of their own, apart from the
audit log of synchronization history, with their own numbering, and only
administrators read it: in the web UI on the Audit Log page (Log:
**Sign-in**), through the API with `GET /api/audit/sign-in` (same parameters
and answer as `GET /api/audit`; `403` for other users; a `repo_id` filter
matches nothing, as sign-in entries belong to no repository). `GET
/api/audit` lists the synchronization history only, for administrators too.

So a sign-in attempt, which anyone can make, changes nothing another user
can read: no entry, total, entry number (`id`) or gap between numbers of the
audit log, no error count or time, and not the error boundary of
`GET /api/status` (`error_observation.through_id`). Sign-in entries are never
failures. The sign-in log keeps its newest 1000 entries and the audit log its
own newest 1000, and entries older than the retention period (90 days) leave
both, so a flood of sign-in attempts (limited to 10 a minute per address)
pushes out older sign-in entries only, never synchronization history.

How "the directory knows the user" is decided depends on the LDAP settings:

| LDAP settings | Unknown name | Known name, wrong password |
|---|---|---|
| Bind DN and bind password set (search, then bind) | The service account's search finds no entry: a local account may use its local password. | The search found the entry and the bind as that entry failed: refused. |
| No bind account (direct bind as `user@domain`, then `DOMAIN\user`) | The directory answers both cases the same way, so RepoSync cannot tell them apart. A local account may use its local password; a directory account is refused. | Same as on the left. |

Without a bind account, a local account that has the same name as a directory
user therefore keeps its local password until that user signs in once with
the directory password, which makes it a directory account. Configure a bind
account to have the directory decide from the first attempt.

A user's own settings page does not offer a password change for a directory
account, and the users API refuses to set a local password for one (400):
change the password in the directory.

An administrator changes the type of an account in the users page: Edit,
then Sign-in. Choosing **Directory** makes a local account a directory
account at once (`login_source_changed`, cause `administrator`); its local
password is no longer used, and its open sessions end. Choosing **Local** for a directory account, for
instance for a person who left the directory but still needs access, asks for
a new local password. Through the API, an administrator sends
`"auth_source": "ldap"`, or both a new password and `"auth_source": "local"`:

```bash
curl -X PUT https://reposync.example/api/users/<id> \
  -H "Authorization: Bearer <admin token>" -H 'Content-Type: application/json' \
  -d '{"auth_source": "local", "password": "<new local password>"}'
```

The account becomes a directory account again as soon as the directory says
it has the name.

#### Upgrading to schema version 15

The account type and the sign-in log are new in schema version 15, which
the daemon applies at startup. Sign-in entries an earlier version wrote to
the audit log (`ldap_attribute_choice`) move to the sign-in log, after the
account types are read from them as described below; their entry numbers
are new ones of the sign-in log. Earlier versions did not record which accounts the directory had
signed in, and they offered every account a local password change. So an
account a directory sign-in created earlier may hold a local password its
user set. The upgrade marks an account as a directory account only when the
audit log holds a successful `ldap_attribute_choice` entry under the
account's exact name (written by the version before 15 at a directory
sign-in when an attribute had several values or none). Its sessions end.

Nothing else reliably tells such an account apart. Earlier versions wrote no
audit entry for a directory sign-in, and a provisioned account's random
password looks like any other. The address earlier versions made up for an
entry without `mail` (`<name>@<domain of the base DN>`) is not used: genuine
local accounts often have exactly that address. The last enabled local
administrator is never changed. The trace is read once, when the column is
added; applying version 15 again does not undo changes made since.

**Review the users page after the upgrade.** Every account a directory
sign-in created in an earlier version shows as "Local" unless the trace above
exists, and behaves like a local one until the directory first says it has
its name: during a directory outage, and without a bind account whenever the
bind is refused, a local password its user once set still signs it in. The
first time the directory answers that it has the name (any sign-in attempt
with a bind account; a successful one without), the account becomes a
directory account. To close that window at once, check each "Local" account:
if the person signs in with the directory password (the name is in the
directory and nobody set a local password for it on purpose), set it to
**Directory** on the users page (Edit, Sign-in). Keep local only the
accounts that are meant to work without the directory, such as `admin`.

**Check for names with spaces around them.** Since version 15 spaces before
and after a typed name are dropped before anything else, so an account whose
stored name begins or ends with a space (which earlier versions let an
administrator create) can no longer sign in with its local password: no
typed name reaches it. Rename such an account on the users page, or create a
new one under the trimmed name and disable the old one. Until then it still
counts as an enabled local administrator if it is one, so the users API may
let you demote, disable or make a directory account of the only local
administrator who can actually sign in: rename or replace such an
administrator first.

A database at version 15 is refused by older executables. Version 16 (per-pair
Git tag sync, [upgrade note](coworker/git-tags.md#upgrading-to-schema-version-16))
leaves the account type and the sign-in log unchanged.

## Lookup Priority

1. **Explicit mapping file** — fastest, always checked first
2. **LDAP/AD** — queried for unknown users, results cached
3. **GitHub API** — query user by username
4. **Fallback generation** — `username@configured-domain.com`

Lookups never fail silently. Unknown users are mapped with a warning in the log.

## Managing Mappings

### Via CLI

```bash
reposync identity list                           # Show all mappings
reposync identity add jsmith "John Smith" jsmith@company.com
reposync identity remove old_user
```

### Via Web UI

Navigate to Configuration → Identity Mapping in the web dashboard.

### Via File

Edit `/etc/reposync/authors.toml` directly. The daemon reloads it automatically on change.

## Security Considerations

- The sync daemon commits on behalf of developers using Git's Author/Committer distinction
- All synced commits include a `Synced-from:` trailer identifying the sync origin
- The daemon's Git committer identity provides a clear audit trail
- On the SVN side, the `svn:author` is set to the original developer, with a message trailer noting the sync
- LDAP bind credentials are stored as environment variables, never in config files
