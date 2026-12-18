# Architecture

## System Overview

RepoSync is a server daemon that provides bidirectional synchronization between SVN and Git (GitHub) repositories. It runs as a background service on a VM, continuously monitoring both repositories for changes.

```
┌─────────────────────────────────────────────────────────────────┐
│                    RepoSync Daemon (Rust)                       │
│                                                                 │
│  ┌──────────┐   ┌──────────────┐   ┌────────────────────────┐  │
│  │ SVN      │   │ Sync Engine  │   │ GitHub                 │  │
│  │ Watcher  │──▶│ (State       │◀──│ Watcher                │  │
│  │ (polling │   │  Machine)    │   │ (webhooks + polling    │  │
│  │  + hooks)│   │              │   │  via GitHub API)       │  │
│  └──────────┘   └──────┬───────┘   └────────────────────────┘  │
│                         │                                       │
│  ┌──────────┐   ┌──────┴───────┐   ┌────────────────────────┐  │
│  │ Identity │   │ Conflict     │   │ Web UI                 │  │
│  │ Mapper   │   │ Resolution   │   │ (React dashboard       │  │
│  │ (LDAP/   │   │ Pipeline     │   │  served by Axum)       │  │
│  │  file)   │   │              │   │                        │  │
│  └──────────┘   └──────────────┘   └────────────────────────┘  │
│                                                                 │
│  ┌──────────────────────────────────────────────────────────┐   │
│  │ SQLite DB: commit map, sync state, conflicts, audit log │   │
│  └──────────────────────────────────────────────────────────┘   │
└─────────────────────────────────────────────────────────────────┘
```

## Sync Engine State Machine

The sync engine operates as a state machine with crash recovery:

```
IDLE ──(change detected)──▶ DETECTING
  ▲                            │
  │                     ┌──────┴──────┐
  │                     ▼             ▼
  │               NO_CONFLICT    CONFLICT_FOUND
  │                     │             │
  │                     ▼             ▼
  │               APPLYING      QUEUED_FOR_RESOLUTION
  │                     │             │
  │                     ▼             ▼ (user resolves)
  └────────────── COMMITTED    RESOLUTION_APPLIED ──▶ COMMITTED
```

Every state transition is logged to SQLite. On crash/restart, the daemon reads the last state and resumes.

## Echo Suppression

In Team polling, the last nonblank line must match the direction exactly:
- SVN copies end in `[reposync] synced from Git <7–40 hexadecimal digits>`.
- Git copies end in `[reposync] synced from SVN r<digits>`, or in the import block `[reposync] imported from SVN r<digits>` followed by `SVN-Author:` and `SVN-Date:` lines. No `sync_records` receipt is required: retention prunes receipts, and a missing one must never send an old copy back to SVN.

Quoting the marker in a revert or the middle of a message is ordinary work. The trailer writers, Personal mode, and schema are unchanged. An author on either side can still write an exact trailer as the last line, and that commit is then skipped.

## Conflict Resolution Pipeline

```
Change Detected on Both Sides
     │
     ▼
 Same files changed?
     │          │
    NO         YES
     │          │
     ▼          ▼
 Auto-apply   3-way merge attempt (base = last synced version)
 both sides        │
                   │
            ┌──────┴──────┐
         SUCCESS       CONFLICT
            │              │
            ▼              ▼
       Auto-apply    Queue for manual resolution
                           │
                     ┌─────┼─────┐
                     ▼     ▼     ▼
                   Slack  Email  Web UI
                           │
                     User resolves
                           │
                     Apply resolution
```

## Identity Mapping

SVN and Git represent author identity differently:

- **SVN**: Simple username string (`jsmith`)
- **Git**: Name + email (`John Smith <jsmith@company.com>`)
- **Git also has**: Separate Author vs Committer fields

RepoSync uses the Author/Committer distinction to preserve audit trail:

| Direction | Author field | Committer field |
|-----------|-------------|-----------------|
| SVN → Git | Original developer (mapped from SVN username) | RepoSync daemon |
| Git → SVN | `svn:author` set to mapped SVN username | N/A (SVN has no committer) |

## Database Schema

SQLite with WAL mode for concurrent reads:

- **commit_map**: Links SVN revisions to Git SHAs (bidirectional lookup)
- **sync_state**: Current sync engine state for crash recovery
- **conflicts**: Queue of unresolved conflicts with full diff content
- **watermarks**: Last synced position for each source (SVN rev, Git SHA)
- **audit_log**: Complete history of all sync operations

## Web Server

Axum-based HTTP server embedded in the daemon:

- **REST API**: JSON endpoints for status, conflicts, configuration, audit
- **WebSocket**: Real-time updates pushed to connected browsers
- **Static files**: Serves the React build from embedded assets
- **Webhooks**: Receives push events from GitHub and SVN hooks

## Crate Structure

```
reposync-core    # Shared library: sync logic, clients, identity, conflicts, DB
reposync-daemon  # Binary: daemon entry point, scheduler, signal handling
reposync-web     # Library: Axum server, REST API, WebSocket
reposync-cli     # Binary: management CLI (status, conflicts, identity, etc.)
```
