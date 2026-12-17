# Configuration Reference

RepoSync is configured via a TOML file, typically at `/etc/reposync/config.toml`.

## [daemon]

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `poll_interval_secs` | integer | `15` | Seconds between polling for new changes |
| `log_level` | string | `"info"` | Log level: trace, debug, info, warn, error |
| `data_dir` | string | `"/var/lib/reposync"` | Directory for SQLite database and state |

## [svn]

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `url` | string | yes | SVN repository URL (root, not trunk) |
| `username` | string | yes | SVN username for the sync service account |
| `password_env` | string | yes | Environment variable name containing SVN password |
| `layout` | string | no | `"standard"` (default) or `"custom"` |
| `trunk` | string | no | Custom trunk path (only with `layout = "custom"`) |
| `branches` | string | no | Custom branches path |
| `tags` | string | no | Custom tags path |

### Pair settings and refused cycles

Setup Apply requires a usable SVN URL even on first run. Pair creation,
edits and Setup Apply accept `allowed_paths` and `blocked_patterns` as JSON
arrays of strings (for example `["src/"]`) or strings encoding those arrays.
Omit a field to leave it alone, or send JSON `null` to clear it. `[]` also
means no restriction for that rule. The string `"null"` is not an array.
An invalid change returns HTTP 400 before saving. An unchanged legacy rule
can still be sent while editing another setting; it is not repaired for you.

Check the pair page for the first unusable Git branch, SVN URL/branch or
path rule. When an initialized pair is due, the scheduler refuses it before
Git or SVN preparation and records a failed `sync_refused` event under
`scheduler`. It records the problem once, even across restarts, then records
a different problem or a recurrence after observing corrected settings.
Fix the named setting and check the next due cycle. This does not clear
separate import, reconciliation or writer holds.

## [github]

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `api_url` | string | yes | GitHub API base URL. Use `https://api.github.com` for GitHub.com or `https://github.company.com/api/v3` for GHE |
| `repo` | string | yes | Repository in `owner/name` format |
| `token_env` | string | yes | Environment variable containing GitHub token |
| `webhook_secret_env` | string | no | Environment variable containing webhook secret |
| `default_branch` | string | no | Default branch name (default: `"main"`). It must be a branch name Git accepts, such as `main` or `release/2026.11`, not a full ref like `refs/heads/main`. The daemon refuses to start if it is not |
| `git_base_url` | string | no | Explicit Git clone base URL override. When omitted, derived automatically from `api_url` (`https://api.github.com` → `https://github.com`; `https://host/api/v3` → `https://host`). Set this only when your enterprise instance uses a non-standard clone endpoint. **Note:** Enterprise support is theoretical — pending live GHES/GHEC validation. |

## [identity]

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `mapping_file` | string | no | Path to the author mapping file, if used. Settings > Identity mappings and the setup wizard write this file (or `identity-mappings.toml` beside the configuration file when it is unset, which the mapper does not read). A running sync picks up a saved change on its next lookup. Saving from the server rewrites the file in its own format, so comments in it are not kept. If the file is deleted, running syncs keep the mappings they loaded until restart. |
| `email_domain` | string | no | Fallback domain for unmapped users. Also the email of a web account whose LDAP entry has no mail: `username@<email_domain>`. |
| `ldap_url` | string | no | LDAP server URL for automatic lookup |
| `ldap_base_dn` | string | no | LDAP base DN for searches |
| `ldap_bind_dn` | string | no | LDAP bind DN for authentication |
| `ldap_bind_password_env` | string | no | Environment variable with LDAP bind password |

### LDAP entries with several values, or none

These rules apply to commit identity and to web login with LDAP (configured in
Settings, not in this file). Details are in
[identity-mapping.md](identity-mapping.md#entries-with-several-values-or-none).

- Several `mail` values: the lowest value, compared without regard to case. A
  web account keeps the email it already stores while the directory still
  lists it. The order the server returns the values in does not matter.
- No `mail`: web login still succeeds and the email is
  `username@<email_domain>`, the address commit attribution falls back to.
  Without `email_domain` the stored email is kept and a new account has an
  empty email. It is the same whether or not a bind account is configured.
- Several display names follow the same rule. No display name means the
  username. No groups means an empty list, and a new account has the role
  `user`.
- Web login treats `Alice` and `alice` as one account and stores new accounts
  lower-cased. Accounts that already differ only by case are both kept: the
  one spelled as typed is used, otherwise the oldest.
- When several directory entries carry one email, a Git commit with that
  email is not attributed to any of them through LDAP.
- Each choice or fallback at web login is written to the sign-in log
  (administrators only) as `ldap_attribute_choice`.

### Which password signs a web account in

With LDAP sign-in enabled, a user the directory knows signs in with the
directory password only: when the directory refuses the password, the local
password stored under the same name is not tried. Local accounts the
directory does not know, such as the built-in `admin`, keep their local
password, also while the directory is unreachable. Directory accounts are
refused while it is unreachable, and while LDAP sign-in is disabled. An empty
password is always refused. The full rule, the audit entries and the upgrade
to schema version 15 are in
[identity-mapping.md](identity-mapping.md#which-password-signs-an-account-in).
Schema version 16 adds per-pair Git tag sync; see
[Git tags in SVN](coworker/git-tags.md#upgrading-to-schema-version-16).

## [web]

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `listen` | string | yes | Address to listen on (e.g., `"0.0.0.0:8080"`) |
| `session_secret_env` | string | yes | Environment variable for session cookie secret |
| `auth_mode` | string | yes | `"simple"`, `"github_oauth"`, or `"both"` |
| `admin_password_env` | string | depends | Required when auth_mode includes "simple" |
| `github_oauth_client_id_env` | string | depends | Required for GitHub OAuth |
| `github_oauth_client_secret_env` | string | depends | Required for GitHub OAuth |
| `github_oauth_allowed_org` | string | no | Restrict access to members of this org |

## [notifications]

| Key | Type | Required | Description |
|-----|------|----------|-------------|
| `slack_webhook_url_env` | string | no | Slack incoming webhook URL env var |
| `email_smtp` | string | no | SMTP server address (host:port) |
| `email_from` | string | no | Sender email address |
| `email_recipients` | array | no | List of recipient email addresses |

## [sync]

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `mode` | string | `"direct"` | Leave this at `"direct"`. PR-gated sync is not implemented: `"pr"` is accepted but does not change how sync pushes, and pair refresh refuses any value other than `"direct"`. The pair page and setup wizard do not offer this choice. |
| `auto_merge` | boolean | `true` | Attempt 3-way merge for non-overlapping changes. This is the service-wide switch: when it is `false`, no pair auto-merges. When it is `true`, a pair whose own auto-merge setting is off still holds every conflict for review. The pair setting applies to scheduled sync and to publishing a late branch pair; the `sync now` command uses only this service setting, and is refused once any pair is registered (use Sync Now in the service). |
| `sync_branches` | array of strings | `[]` | Branch names to synchronize. An empty list selects all branches. |
| `sync_tags` | boolean | `true` | Has no effect. Team mode tag sync is a per-pair setting, off by default; see [Git tags in SVN](coworker/git-tags.md). |

### [sync.pr] (not applied)

These keys are accepted but have no effect, because PR-gated sync is not implemented.

| Key | Type | Default | Description |
|-----|------|---------|-------------|
| `title_prefix` | string | `"[svn-sync]"` | Title prefix for a sync PR |
| `labels` | array of strings | `[]` | Labels for a sync PR |
| `reviewers` | array of strings | `[]` | Reviewers to request |
| `auto_merge` | boolean | `false` | Merge the PR when checks pass |

## Git LFS and the pair's LFS threshold

`lfs_threshold_mb` is a setting of each pair, not of this file: it is the
"LFS Threshold" field of the pair's page and of `POST /api/repos`. `0` (the
default) sets no threshold.

- With a threshold above 0, an SVN file larger than that many MiB is stored
  in Git as a Git LFS pointer. RepoSync adds a `.gitattributes` rule for that
  one path; the rule is kept in Git only. A change of the threshold applies to
  files that SVN adds or changes afterwards. Nothing already in Git is
  converted either way.
- Whatever the threshold, a file that a `.gitattributes` rule in Git gives to
  LFS stays in LFS when SVN edits it, and a Git commit that holds an LFS
  pointer reaches SVN as the file's real bytes.
- The Git commit RepoSync makes for an SVN revision changes exactly the paths
  that revision changed, and `.gitattributes` when RepoSync adds the rule for
  a file above the threshold. Every other file is in that commit as it was in
  the commit before. So a file that Git stores whole although a rule gives its
  path to LFS (the rule was committed later and the file was not converted)
  stays whole in Git, however many SVN revisions are carried. It becomes a
  pointer when an SVN revision writes that file, or when someone converts it
  in Git (`git add --renormalize`); SVN holds the file's bytes in every case.
- `git-lfs` must be installed on the RepoSync host for any of this
  (`git lfs version` must answer for the service user). The container image
  includes it. Without it, a pair with a threshold, or a change that touches
  an LFS file, is held with `lfs_unavailable` and nothing is written.
- The Git host must serve Git LFS for the repository, and the pair's token
  must be allowed to read and write LFS objects. Objects go to the Git
  remote's own LFS endpoint; a committed `.lfsconfig` does not change that.
- One LFS object carried to SVN may be at most 1 GiB. It is held in memory
  while its revision is prepared, and a copy stays in the pair's checkout
  under `.git/lfs`. The size is read from the pointer: a larger object is
  never downloaded.
- The pair's own checkout does not turn pointers into files. After a Git
  change, an LFS file in `<data_dir>/repos/<pair id>/git-repo` holds the
  pointer text; SVN gets the object's bytes, which RepoSync downloads and
  checks itself. Do not run `git lfs pull` there. RepoSync needs only the LFS
  filters in that checkout and writes no Git hooks for ongoing sync.
- Pointer text in a file that no `.gitattributes` rule gives to LFS is
  ordinary text and is carried both ways as it is.

The holds are listed in [Troubleshooting](troubleshooting.md#a-pair-stops-with-could-not-be-applied-or-unsupported_git_semantics).

## Authors Mapping File

The `authors.toml` file maps SVN usernames to Git identities:

```toml
[authors]
svn_username = { name = "Full Name", email = "email@company.com", github = "github_username" }

[defaults]
email_domain = "company.com"
```

The `github` field is optional and used for GitHub OAuth identity matching.

## Environment Variables

All sensitive values are stored in environment variables (never in config files):

| Variable | Description |
|----------|-------------|
| `REPOSYNC_SVN_PASSWORD` | SVN service account password |
| `REPOSYNC_GITHUB_TOKEN` | GitHub PAT or App token |
| `REPOSYNC_WEBHOOK_SECRET` | GitHub webhook secret |
| `REPOSYNC_ADMIN_PASSWORD` | Web dashboard password |
| `REPOSYNC_SESSION_SECRET` | Session cookie signing secret |
| `REPOSYNC_SLACK_WEBHOOK` | Slack incoming webhook URL |
| `REPOSYNC_LDAP_PASSWORD` | LDAP bind password |
| `REPOSYNC_OAUTH_CLIENT_ID` | GitHub OAuth App client ID |
| `REPOSYNC_OAUTH_SECRET` | GitHub OAuth App secret |
