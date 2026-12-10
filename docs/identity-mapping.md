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
value was missing, writes an audit entry with the action
`ldap_attribute_choice`. Its details name the attribute (`email` or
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
