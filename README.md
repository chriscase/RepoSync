# RepoSync

**Bidirectional SVN <-> Git synchronization bridge that just works.**

RepoSync synchronizes commits between SVN and Git repositories. It can run as a server daemon for entire teams or as a lightweight personal tool on your laptop. It watches both systems. In team mode it auto-merges non-conflicting changes and alerts you only when human intervention is needed.

## Why RepoSync?

Many enterprise teams are stuck on SVN but have access to GitHub Enterprise or GitHub.com. Existing tools don't solve the problem:

| Tool | Problem |
|------|---------|
| **git-svn** | Single-developer only, corrupts merge history, no daemon mode |
| **SubGit** | Commercial, requires disabling writes to both repos |
| **svn2git** | One-way migration only |

RepoSync fills this gap as a **free, open-source, production-grade** solution.

## Two Modes

RepoSync supports two distinct workflows depending on your needs:

### Team Mode

Full bidirectional sync for entire teams. Runs as a server daemon on a VM with a web dashboard, identity mapping across your whole team, and conflict notifications via Slack and email. This is the right choice when your team needs continuous, automatic synchronization between SVN and Git.

### Personal Branch Mode

Personal mode runs on your laptop. It mirrors SVN changes to your Git branch and sends changes from merged GitHub pull requests back to SVN.

See [docs/personal-branch/](docs/personal-branch/) for the full Personal Branch Mode documentation.

## Features

- **Bidirectional sync** -- SVN commits appear in Git, Git pushes appear in SVN
- **Server daemon** -- runs on a VM, watches both repos, syncs automatically (team mode)
- **Personal branch sync** -- runs on your laptop, PR-based workflow (personal mode)
- **Author identity mapping** -- SVN usernames mapped to Git name+email, seamlessly preserved
- **Automatic conflict resolution** -- non-overlapping changes merged automatically (team mode)
- **Web dashboard** -- React-based UI for monitoring sync status and resolving conflicts (team mode)
- **Conflict notifications** -- Slack and email alerts when human intervention needed (team mode)
- **GitHub Enterprise & GitHub.com** -- first-class support via GitHub API and webhooks
- **Configurable SVN layouts** -- standard (trunk/branches/tags) or custom paths
- **Direct auto-sync** -- changes flow between SVN and Git without a manual step
- **Crash recovery** -- transaction log ensures no data loss on restart
- **Docker & systemd** -- deploy however you prefer (team mode)

## Personal Branch Mode -- Quick Start

Create your Personal configuration with the interactive wizard.

```bash
reposync personal init
```

Before your first import, edit `~/.config/reposync/personal.toml`. Under `[personal]`, set `data_dir` to an absolute path you can write, such as `/home/alex/.local/share/reposync` for user `alex`. This directory holds your database and Git checkout. In the shell where you will run the bridge, set the environment variables named by the wizard.

Run the import command printed by the wizard. Its default, `reposync personal import --snapshot`, starts with the current SVN tree. Choose `reposync personal import --full` if you want the revision history. Once the import completes, start polling.

```bash
reposync personal start --foreground
```

`start` runs in the foreground. From another terminal, run `reposync personal status` to inspect the bridge or `reposync personal stop` to stop it. [Personal quick start](docs/personal-branch/quickstart.md)

## Team Mode -- Quick Start

### Prerequisites

- SVN client (`svn` CLI) installed
- Git installed
- `git-lfs` installed, if any pair has an LFS threshold or its Git repository uses Git LFS
- Network access to both your SVN server and GitHub

### Install

**From binary release:**
```bash
curl -fsSL https://github.com/chriscase/RepoSync/releases/latest/download/install.sh | bash
```

**From source:**
```bash
git clone https://github.com/chriscase/RepoSync.git
cd RepoSync
cargo build --release
npm ci --prefix web-ui
npm run build --prefix web-ui
mkdir -p target/release/static
cp -R web-ui/dist/. target/release/static/
export PATH="$PWD/target/release:$PATH"
```

The dashboard build uses Node.js 22 and npm. If you move the daemon, put the built `static/` directory beside its executable.

**Docker:**
```bash
docker pull ghcr.io/chriscase/reposync:latest
```

### Configure

These commands assume the binaries are on your `PATH`. A source build places them in `target/release/`. To generate a new configuration, choose an existing directory you can write. The examples use `/etc/reposync`. If you already have a configuration file, edit it directly.

```bash
reposync init --output /etc/reposync/config.toml
$EDITOR /etc/reposync/config.toml
reposync validate --config /etc/reposync/config.toml
```

Set your SVN and GitHub details before validation. To use an author mapping file, set `mapping_file = "/etc/reposync/authors.toml"` in `[identity]` and create that file with your mappings. The full example includes this optional setting. [Example configuration](config.example.toml) · [Team getting started](docs/getting-started.md)

### Run

Before the first start on a fresh database, supply a unique, nonempty `REPOSYNC_ADMIN_PASSWORD` in the daemon's environment. The daemon uses it to create the initial `admin` account. Later starts keep the existing account password. The supplied systemd unit and the Docker command below read `/etc/reposync/env`. For a direct run, export the variable in the invoking shell.

**As a systemd service:**
```bash
sudo cp scripts/reposync.service /etc/systemd/system/
sudo systemctl enable reposync
sudo systemctl start reposync
```

**With Docker:**
```bash
docker run -d \
  --name reposync \
  -p 8080:8080 \
  -v /etc/reposync:/etc/reposync:ro \
  -v /var/lib/reposync:/var/lib/reposync \
  --env-file /etc/reposync/env \
  ghcr.io/chriscase/reposync:latest
```

**Directly:**
```bash
reposync-daemon --config /etc/reposync/config.toml
```

The daemon runs in the foreground and takes the environment variables named in the configuration from its shell. The supplied systemd service reads `/etc/reposync/env` for service launches. Use a second terminal for CLI commands and pass the same configuration path.

### Import the First Repository

Open the dashboard at the address configured by `[web].listen`. The generated configuration uses `http://127.0.0.1:3000` on the daemon host. The example below uses port 8080. Log in with the configured password or GitHub OAuth.

On a fresh Team database the daemon registers the SVN and Git repository from the configuration. As an administrator, open **Repositories**, select that registration, and find **SVN Import** on **Overview**. Use an empty Git repository for the new mirror. Choose **Start full history import** and wait for **SVN Import Complete**. Normal polling begins once RepoSync has verified the SVN revision and its Git commit. [Team import and verification](docs/getting-started.md#step-8-import-and-verify)

## Configuration

See [docs/configuration.md](docs/configuration.md) for the full configuration reference.

**Minimal config example (team mode):**
```toml
[daemon]
poll_interval_secs = 15
data_dir = "/var/lib/reposync"

[svn]
url = "https://svn.company.com/repos/project"
username = "sync-service"
password_env = "REPOSYNC_SVN_PASSWORD"

[github]
api_url = "https://github.company.com/api/v3"
repo = "org/project"
token_env = "REPOSYNC_GITHUB_TOKEN"

[identity]
mapping_file = "/etc/reposync/authors.toml"
email_domain = "company.com"

[web]
listen = "0.0.0.0:8080"
auth_mode = "simple"
admin_password_env = "REPOSYNC_ADMIN_PASSWORD"
```

## Author Mapping

RepoSync transparently maps identities between SVN and Git:

```toml
# authors.toml
[authors]
jsmith = { name = "John Smith", email = "jsmith@company.com" }
janedoe = { name = "Jane Doe", email = "jane.doe@company.com" }

[defaults]
email_domain = "company.com"
```

**SVN -> Git:** SVN username `jsmith` becomes Git author `John Smith <jsmith@company.com>`
**Git -> SVN:** Git author `John Smith` maps back to SVN user `jsmith`

The sync daemon is always visible as the Git committer for audit purposes.

## Architecture

```
+-------------------------------------------------+
|              RepoSync Daemon                    |
|                                                 |
|  SVN Watcher --> Sync Engine <-- Git Watcher    |
|  Identity Mapper   |   Conflict Resolution      |
|  Web UI (React) <--+   Notifications            |
|                                                 |
|  SQLite: commit map, conflicts, audit log       |
+---------+---------------------------+-----------+
          |                           |
     SVN Server              GitHub Enterprise
                             or GitHub.com
```

See [docs/architecture.md](docs/architecture.md) for the full technical design.

## CLI

### Team Mode Commands

```bash
reposync status                              # Show sync status
reposync conflicts list                      # List active conflicts
reposync conflicts resolve <id> --accept git # Resolve from CLI
reposync sync now                            # One cycle, only before any pair is registered
reposync identity lookup jsmith              # Look up one SVN user's Git identity
reposync audit --limit 20                    # Recent sync history
```

### Inspect an installed Team database before upgrading

Run the candidate CLI against a **consistent offline SQLite backup** from `legacy/team-install` or `legacy/team-install-hotfix`. These branches share the same database layout. Keep the original database and its sidecars together. A database file copied on its own from a live WAL-mode installation can omit committed history. Supply a checkpointed backup that includes those commits. Discarding journal files can invalidate a snapshot.

```bash
reposync upgrade-preflight --database /backups/team/reposync.db
```

The report identifies the installed v13 or v14 catalog and lists each registration by ID. It checks for retained Git/SVN checkpoints, mappings, sync records, revision-bearing audit entries and import progress. An exit status of zero means these checks found no retained or unattributed history. The command returns a failure status for missing historical identity, evidence of unknown origin or an unreadable, changed or unsupported snapshot. A poll timestamp alone is inconclusive. Both old daemons recorded one after empty and failed polls. Check the old deployment’s records for published work in this case. The command reads the supplied snapshot offline, without loading configuration or connecting to either remote.

For a pair with retained history, keep it paused. If the known-good installation is still available, rehearse the planned cutover below. If it has already been replaced, recovery needs an independently attributable pre-upgrade SVN backup, its original service URL and the matching team Git history. A saved SVN working copy can corroborate the original URL and UUID. [Historical Team upgrade follow-up](https://github.com/chriscase/RepoSync/issues/316)

### Rehearse SVN continuity for a Team upgrade

Use `recover-svn-lineage` to rehearse an upgrade for a pair that brings changes from company SVN into the team’s Git repository. Qualification covers both historical Team binaries against disposable repositories and a private-CA HTTPS fixture using Apache Subversion and Git smart HTTP with separate credentials. A company’s actual tenant, permissions, credential stores, branch history and cutover duration still need on-site rehearsal.

For a **planned cutover**, begin while you can identify the working old installation, its company SVN repository and the team’s Git repository. This live pair is the starting point for continuity going forward. You can use it without a historical SVN backup. Arrange a maintenance window. Pause the pair, stop the supervised RepoSync service and hold other CLI jobs or automation that can still write on behalf of this installation. Confirm the service and its children have exited and in-flight work has finished. Keep company SVN and team Git reachable. Ordinary new SVN revisions above the retained revision can wait for resumed sync. The named team Git ref must still point to the reviewed commit during this workflow. A changed Git ref, replaced SVN branch or changed historical evidence requires investigation. This workflow covers direct, unfiltered SVN-to-Git imports with a linear Git history. It holds copied branch origins, incomplete mappings with unproved changes, and other unsupported histories for separate review. For several pairs, or branches created by `svn copy`, use the site workflow below.

Keep a checkpointed copy of the old database before applying changes. Set `DATABASE` to the stopped installation’s `reposync.db`, `PAIR` to its registration UUID from `upgrade-preflight`, and `GIT_MIRROR` to a complete local **bare Git mirror** containing the configured branch and its full history. To prepare one, set `TEAM_GIT_URL` to the registered team repository and run `git clone --mirror --no-local "$TEAM_GIT_URL" "$GIT_MIRROR"` into a new directory. The bridge’s normal working checkout, a shallow clone, and mirrors that borrow objects from another directory do not qualify. These paths depend on the installation. The tool reads the registered company SVN location and branch from that database. Rehearse on an independently consistent database copy first. Measure preview and apply against repositories that represent the full imported history. Verification checks every relevant SVN branch revision through the original import boundary. It compares the complete versioned tree with each mapped Git tree. An empty initial trunk or later SVN revision without a Git commit is accepted only when its unchanged Git projection is independently verified. Preview reads them once. Apply repeats that work before and during the database transaction and keeps the local writer lock through the final pass. With a historical restore, each pass also reads the restored SVN tree. Use those measured times to plan the pause. Large imports can take substantially longer than the examples. The SVN client gives each native command up to five minutes, so a single large checkout or history request can also cause the preview to stop.

If the old bridge uses registered HTTPS credentials and has no existing credential review key, create a private key for this review. Use a private directory outside the stopped installation, SVN repository and Git mirror. This key allows the CLI to check that the same credentials were in use at review and apply without printing them or changing them in the original database.

```bash
mkdir -p -m 700 "$HOME/.local/state/reposync-review"
REVIEW_KEY="$HOME/.local/state/reposync-review/maintenance.key"
reposync recover-svn-lineage create-review-key --output "$REVIEW_KEY"
```

When using this key, append `--review-key-file "$REVIEW_KEY"` to both commands below. Keep that file private for the duration of the review. A different key or changed registered credentials invalidate the token. Local `file://` rehearsals require no key.

```bash
reposync recover-svn-lineage preview \
  --database "$DATABASE" --pair "$PAIR" --git-mirror "$GIT_MIRROR"
```

Preview is read-only. It checks the database, SVN and Git evidence and prints the verified revisions, full Git commit and tree IDs, a history digest, and one review token in the form `r<revision>.<sha256>`. Review those findings against the installation you intend to replace. If its provenance is uncertain, keep the pair paused. For an isolated apply rehearsal, set `REVIEWED_DIGEST` to the entire token you reviewed. Its revision is the lowest live SVN revision that apply may accept. A normal advance can proceed, while a rollback below that revision invalidates the review. Keep writers stopped throughout.

```bash
reposync recover-svn-lineage apply \
  --database "$DATABASE" --pair "$PAIR" --git-mirror "$GIT_MIRROR" \
  --reviewed-digest "$REVIEWED_DIGEST" --confirm-stopped-writers --attest-known-good-install
```

For **recovery after migration**, supply the migrated `reposync.db` and a separate SVN repository restored from an independently trusted pre-upgrade backup. Obtain `HISTORICAL_ROOT_URL` from records that tie the backup to the old service. Use its original repository root URL without credentials. A new copy of today’s repository cannot supply that provenance. Use the same backup and original URL for both commands.

```bash
reposync recover-svn-lineage preview \
  --database "$DATABASE" --pair "$PAIR" --git-mirror "$GIT_MIRROR" \
  --svn-backup "$RESTORED_SVN" --historical-root-url "$HISTORICAL_ROOT_URL"

reposync recover-svn-lineage apply \
  --database "$DATABASE" --pair "$PAIR" --git-mirror "$GIT_MIRROR" \
  --svn-backup "$RESTORED_SVN" --historical-root-url "$HISTORICAL_ROOT_URL" \
  --reviewed-digest "$REVIEWED_DIGEST" --confirm-stopped-writers --attest-trusted-backup
```

Planned apply performs the first migration of the old database and records the selected pair’s verified SVN identity in the same transaction. The single-pair workflow requires any other registrations to have no retained or ambiguous history requiring their own capture. If another pair needs continuity proof, the upgrade must preserve the original database until those pairs can be handled together. In restored-backup mode, apply records verified continuity on an already-migrated database. A changed digest or incomplete evidence requires a new review. The pair stays paused after apply. Review the result and check the expected SVN revision and team Git commit before using the normal pair controls to re-enable sync. Keep the database backup and reviewed evidence for the cutover record.

### Upgrade a whole legacy site together

Use the site commands when the stopped installation has more than one pair with retained history, or branch pairs whose SVN path was created by `svn copy`. The single-pair workflow above refuses both. The site workflow verifies every registered pair in one run, against one SVN repository UUID at one pinned HEAD revision, and enrolls all of them in one transaction or none.

It applies to an original, unmigrated `legacy/team-install` or `legacy/team-install-hotfix` database whose pairs all use one SVN repository root and one Git repository. It has no restored-backup mode. Every pair must be direct, unfiltered and paused.

1. Let the old bridge finish its work, pause every pair and stop the service as for a planned cutover. Team Git branches must stay where the old bridge left them until apply has finished: a new team commit invalidates the review. New company SVN revisions are allowed. They wait for the resumed sync.
2. Keep a checkpointed copy of the old database. Prepare one complete bare mirror of the team repository with `git clone --mirror --no-local "$TEAM_GIT_URL" "$GIT_MIRROR"`. It must contain every registered branch.
3. Run `reposync upgrade-preflight --database "$DATABASE"` on a consistent copy and note the registrations.
4. Preview. It is read-only.

```bash
reposync recover-svn-lineage site-preview \
  --database "$DATABASE" --git-mirror "$GIT_MIRROR"
```

The preview prints one block for each pair and, when every pair is verified, one review token in the form `r<revision>.<sha256>`. The revision is the pinned SVN HEAD. For a verified pair it prints the revision that created the SVN branch, the copy source and revision and the parent pair for a copied branch, the Git commit where the branch forks from its parent, the number of retained records and the SVN revision whose complete tree equals the Git branch tip. It then counts the commits of the pair's own Git history: those the old bridge wrote from SVN, those it carried to SVN, and those it did neither with. The last kind is listed by commit id. Such a commit was pushed, never carried by the old bridge (for example because that sync failed and a later cycle moved past it), and its content reached SVN some other way. It is accepted only because the two trees are equal, and it will not be replayed after the upgrade. Look at each listed commit before you apply. Commits that a branch received from its parent pair's branch by a merge or a fast-forward are counted separately and not listed. The block then names what the comparison accepted without the two sides being alike in every respect: the SVN properties the branch carries, which stay in SVN, the `svn:auto-props` rules in force for the branch, files that are executable on one side only with equal content, and SVN directories that hold no file. The block ends with the SVN revision and Git commit the pair will resume above. A pair that cannot be verified is printed as `REFUSED (<name>)` with one sentence and, for a refusal about files, revisions or stored records, up to twenty of them with what is wrong with each. One refused pair fails the whole preview, no token is printed and nothing is written. [Troubleshooting](docs/troubleshooting.md#recover-svn-lineage-site-preview-refuses-a-pair) lists each name. A registration that never published is reported as having no retained history and is left as it is.

5. Review the report against the installation you intend to replace, then apply with the whole token.

```bash
reposync recover-svn-lineage site-apply \
  --database "$DATABASE" --git-mirror "$GIT_MIRROR" \
  --reviewed-digest "$REVIEWED_DIGEST" --confirm-stopped-writers --attest-known-good-install
```

Apply repeats the complete verification inside the transaction that migrates the old database. It then records, for each verified pair, its SVN identity (repository UUID, branch path, creation revision, copy source and revision) and one `historical_site_lineage_enrolled` audit entry holding the reviewed evidence, the cursors the old bridge had stored and the cursors written in their place. Every pair is started from its proved point: the stored SVN cursor becomes the verified SVN revision, and the stored Git cursors become the Git branch tip, with a receipt stating that the tip's files are in SVN at that revision. The new engine therefore reads only SVN revisions and Git commits that arrive after that point. It does not need the old bridge's sync records, which the old service deleted after 90 days, and it never replays an older Git commit over newer SVN content. If any pair no longer matches the review, the database is left byte for byte as it was. Every pair stays paused. Start the new service, check each pair's expected SVN revision and Git commit, and re-enable the pairs with the normal controls. The workflow runs once: a second run reports `not_original_install`.

Append `--review-key-file "$REVIEW_KEY"` to both commands when the old bridge uses registered HTTPS credentials and has no credential review key, as in the single-pair workflow. A branch pair uses its own stored credential, then its parent pairs', then the installation's.

What the site run proves for each pair:

- The SVN branch path is one incarnation that was never replaced. It was created by a plain add, or by an unmodified copy of another registered pair's path at a revision inside that pair's own verified history.
- Every retained sync record names a revision of that branch and a commit in the registered Git branch. The old bridge's own SVN commits name their Git commits and its own Git commits name their SVN revisions. The old service deleted sync records older than 90 days. Where a record is gone, a bridge commit is recognized by the marker line in its message, and only when the revision or commit that line names exists in this pair's own SVN path or Git branch and nothing else claims it. A Git commit that only repeats a marker line, such as a cherry-pick of a bridge commit, is not taken for the bridge's own.
- The complete SVN tree at one revision, the frontier, equals the Git branch tip: the same paths, each a file or a link on both sides, and for each the bytes SVN stores equal to the bytes Git holds. Names are compared as they are, including spaces, `@` and non-ASCII letters. SVN content is read the way the current engine reads it, with keywords unexpanded and `svn:eol-style native` files with LF. SVN properties stay in SVN and are not compared, except that a branch with `svn:externals` is refused. A file with equal bytes that is executable on one side only is accepted and listed, unless the newest Git commit changed it. Each side keeps its bit until a change decides it, and a rename of the file is such a change. A directory without files exists only in SVN and is listed. The frontier is the last revision of the branch that is at or below the old bridge's SVN cursor or is one of the bridge's own commits. Every later revision is company work the old bridge had not read, and none of them is older than the frontier. Every Git commit above the old bridge's Git cursor is one the bridge wrote. This does not prove that the old bridge carried every older Git commit to SVN. It proves that the content of every commit is in SVN at the frontier, and the preview lists the commits the bridge did not carry.
- For a copied branch, the Git branch and the parent pair's Git branch share a commit whose files equal the SVN branch at its creation, and every record of the pair lies above it. That commit is reported as the fork. A later fast-forward or merge between the two branches does not move it.
- Each row the old full import kept for an imported revision names a revision of this SVN branch and a commit of the Git branch whose message names that revision, in the order of the revisions. The imported revisions are not checked out and compared again. Sync resumes from the frontier and the branch tip, where the complete trees are compared, and the current engine reads nothing older. File names, properties, keywords and empty directories in years of imported history therefore do not matter, and the time of the run does not grow with that history.

The site workflow has a tree comparison of its own. The single-pair workflow and pair refresh keep their stricter one, which also refuses ordinary SVN properties and many file names. The site comparison refuses a branch that carries `svn:externals`, a name the current engine does not write (a backslash, a colon, a control character, or a `.git` or `.svn` directory), a Git submodule, and any path whose kind or stored bytes differ, and it lists the paths. Rehearse on a copy of the real site to find such pairs before the maintenance window. The old full import wrote keyword files in expanded form. Where the Git branch tip still holds one, the pair is refused with the class `keyword expanded in Git` and the paths, and [Troubleshooting](docs/troubleshooting.md#keywords-in-expanded-form-in-git) gives the remedy: one team commit with the stored form, and one cycle of the old service. For a branch pair that cannot be verified and that no other pair was copied from, the fallback is to remove that registration from the old installation, upgrade the rest, and pair the branch again from a fresh import. Trunk has no such fallback, because the branch pairs are copies of it. A pair whose Git branch holds Git LFS pointer files is refused, which for trunk means the site cannot be upgraded this way.

### Personal Mode Commands

```bash
reposync personal init                           # Interactive setup wizard
reposync personal import --full                  # Import SVN history to GitHub
reposync personal start                          # Start sync daemon
reposync personal stop                           # Stop sync daemon
reposync personal status                         # Show sync dashboard
reposync personal log                            # Show sync history
reposync personal pr-log                         # Show PR sync history
reposync personal doctor                         # Run health checks
reposync personal conflicts list                 # List held paths and both source revisions
reposync personal reconcile                      # Preview with the daemon stopped
reposync personal reconcile --accept svn         # Keep SVN content on overlaps
reposync personal reconcile --accept git         # Keep Git content on overlaps
reposync personal reconcile --content-file FILE  # Supply one overlapping file
```

When SVN advances alongside a merged PR, Personal mode rebuilds disjoint SVN changes above the GitHub tip. Overlapping paths appear in the conflict list. [Handling conflicts](docs/personal-branch/troubleshooting.md#changes-on-both-sides-at-once)

## Development

### Test Environment

Spin up a complete isolated test environment with one command:

```bash
make test           # Unit tests only
make test-e2e       # E2E / integration tests (requires svn + svnadmin)
make test-all       # Unit tests + E2E / integration tests
```

### Building

```bash
cargo build                    # Debug build
cargo build --release          # Release build
cargo test                     # Unit tests
cargo clippy                   # Lint
```

### Project Structure

```
crates/
  core/       # Shared sync logic, SVN/Git clients, identity mapping, conflicts
  daemon/     # Server daemon binary (team mode)
  personal/   # Personal branch mode sync engine & binary
  web/        # Axum web server + REST API (team mode)
  cli/        # Command-line management tool (both modes)
web-ui/       # React frontend
tests/        # Integration & E2E tests with Docker Compose
docs/         # Documentation
  personal-branch/  # Personal branch mode docs
scripts/      # Install scripts, systemd units
```

## Contributing

Contributions are welcome! Please see [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines.

## License

MIT License. See [LICENSE](LICENSE) for details.
