//! Database schema definitions and migration runner.
//!
//! Migrations are simple SQL strings applied in order. The `schema_version`
//! user-version pragma tracks which migrations have already been applied.

pub(crate) mod installed_team;

use rusqlite::{Connection, Transaction, TransactionBehavior};
use tracing::{debug, info};

use crate::errors::DatabaseError;

/// All migrations, in order. Each entry is `(version, description, sql)`.
/// Versions start at 1. The current schema version is stored in the SQLite
/// `user_version` pragma.
static MIGRATIONS: &[(u32, &str, &str)] = &[
    (
        1,
        "initial schema",
        r#"
        CREATE TABLE IF NOT EXISTS commit_map (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            svn_rev     INTEGER NOT NULL,
            git_sha     TEXT    NOT NULL,
            direction   TEXT    NOT NULL CHECK (direction IN ('svn_to_git', 'git_to_svn')),
            synced_at   TEXT    NOT NULL,
            svn_author  TEXT    NOT NULL DEFAULT '',
            git_author  TEXT    NOT NULL DEFAULT ''
        );

        CREATE INDEX IF NOT EXISTS idx_commit_map_svn_rev ON commit_map (svn_rev);
        CREATE INDEX IF NOT EXISTS idx_commit_map_git_sha ON commit_map (git_sha);

        CREATE TABLE IF NOT EXISTS sync_state (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            state        TEXT    NOT NULL,
            started_at   TEXT    NOT NULL,
            completed_at TEXT,
            details      TEXT
        );

        CREATE TABLE IF NOT EXISTS conflicts (
            id              TEXT PRIMARY KEY,
            file_path       TEXT NOT NULL,
            conflict_type   TEXT NOT NULL,
            svn_content     TEXT,
            git_content     TEXT,
            base_content    TEXT,
            svn_rev         INTEGER,
            git_sha         TEXT,
            status          TEXT NOT NULL DEFAULT 'detected',
            resolution      TEXT,
            resolved_by     TEXT,
            created_at      TEXT NOT NULL,
            resolved_at     TEXT
        );

        CREATE INDEX IF NOT EXISTS idx_conflicts_status ON conflicts (status);

        CREATE TABLE IF NOT EXISTS watermarks (
            source      TEXT PRIMARY KEY,
            value       TEXT NOT NULL,
            updated_at  TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS audit_log (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            action      TEXT NOT NULL,
            direction   TEXT,
            svn_rev     INTEGER,
            git_sha     TEXT,
            author      TEXT,
            details     TEXT,
            created_at  TEXT NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_audit_log_created_at ON audit_log (created_at);
        CREATE INDEX IF NOT EXISTS idx_audit_log_action ON audit_log (action);

        CREATE TABLE IF NOT EXISTS sync_records (
            id          TEXT PRIMARY KEY,
            svn_rev     INTEGER,
            git_sha     TEXT,
            direction   TEXT NOT NULL,
            author      TEXT NOT NULL DEFAULT '',
            message     TEXT NOT NULL DEFAULT '',
            timestamp   TEXT NOT NULL,
            synced_at   TEXT NOT NULL,
            status      TEXT NOT NULL DEFAULT 'pending'
        );

        CREATE INDEX IF NOT EXISTS idx_sync_records_direction ON sync_records (direction);
        CREATE INDEX IF NOT EXISTS idx_sync_records_synced_at ON sync_records (synced_at);

        CREATE TABLE IF NOT EXISTS kv_state (
            key         TEXT PRIMARY KEY,
            value       TEXT NOT NULL,
            updated_at  TEXT NOT NULL
        );
        "#,
    ),
    (
        2,
        "personal branch PR sync log",
        r#"
        CREATE TABLE IF NOT EXISTS pr_sync_log (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            pr_number       INTEGER NOT NULL,
            pr_title        TEXT NOT NULL DEFAULT '',
            pr_branch       TEXT NOT NULL DEFAULT '',
            merge_sha       TEXT NOT NULL,
            merge_strategy  TEXT NOT NULL DEFAULT 'unknown',
            svn_rev_start   INTEGER,
            svn_rev_end     INTEGER,
            commit_count    INTEGER NOT NULL DEFAULT 0,
            status          TEXT NOT NULL DEFAULT 'pending',
            error_message   TEXT,
            detected_at     TEXT NOT NULL,
            completed_at    TEXT
        );

        CREATE INDEX IF NOT EXISTS idx_pr_sync_log_merge_sha ON pr_sync_log (merge_sha);
        CREATE INDEX IF NOT EXISTS idx_pr_sync_log_status ON pr_sync_log (status);
        "#,
    ),
    (
        3,
        "add success column to audit_log",
        r#"
        ALTER TABLE audit_log ADD COLUMN success INTEGER NOT NULL DEFAULT 1;
        CREATE INDEX IF NOT EXISTS idx_audit_log_success ON audit_log (success);
        "#,
    ),
    (
        4,
        "import progress persistence",
        r#"
        CREATE TABLE IF NOT EXISTS import_progress (
            id               INTEGER PRIMARY KEY CHECK (id = 1),
            phase            TEXT NOT NULL DEFAULT 'idle',
            current_rev      INTEGER NOT NULL DEFAULT 0,
            total_revs       INTEGER NOT NULL DEFAULT 0,
            commits_created  INTEGER NOT NULL DEFAULT 0,
            batches_pushed   INTEGER NOT NULL DEFAULT 0,
            lfs_unique_count INTEGER NOT NULL DEFAULT 0,
            files_skipped    INTEGER NOT NULL DEFAULT 0,
            errors_json      TEXT NOT NULL DEFAULT '[]',
            started_at       TEXT,
            completed_at     TEXT,
            updated_at       TEXT NOT NULL DEFAULT ''
        );
        "#,
    ),
    (
        5,
        "multi-user auth: users, credentials, sessions",
        r#"
        CREATE TABLE IF NOT EXISTS users (
            id TEXT PRIMARY KEY,
            username TEXT NOT NULL UNIQUE,
            display_name TEXT NOT NULL,
            email TEXT NOT NULL,
            password_hash TEXT NOT NULL,
            role TEXT NOT NULL DEFAULT 'user',
            enabled INTEGER NOT NULL DEFAULT 1,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS user_credentials (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            service TEXT NOT NULL,
            server_url TEXT NOT NULL,
            username TEXT NOT NULL,
            encrypted_value TEXT NOT NULL,
            nonce TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            UNIQUE(user_id, service, server_url)
        );

        CREATE TABLE IF NOT EXISTS sessions (
            token TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            expires_at TEXT NOT NULL,
            created_at TEXT NOT NULL
        );
        "#,
    ),
    (
        6,
        "multi-repository support",
        r#"
        CREATE TABLE IF NOT EXISTS repositories (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL UNIQUE,
            svn_url TEXT NOT NULL,
            svn_branch TEXT NOT NULL DEFAULT '',
            svn_username TEXT NOT NULL DEFAULT '',
            git_provider TEXT NOT NULL DEFAULT 'github',
            git_api_url TEXT NOT NULL DEFAULT '',
            git_repo TEXT NOT NULL DEFAULT '',
            git_branch TEXT NOT NULL DEFAULT 'main',
            sync_mode TEXT NOT NULL DEFAULT 'direct',
            poll_interval_secs INTEGER NOT NULL DEFAULT 60,
            lfs_threshold_mb INTEGER NOT NULL DEFAULT 0,
            auto_merge INTEGER NOT NULL DEFAULT 1,
            enabled INTEGER NOT NULL DEFAULT 1,
            created_by TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        ALTER TABLE commit_map ADD COLUMN repo_id TEXT;
        ALTER TABLE sync_records ADD COLUMN repo_id TEXT;
        ALTER TABLE audit_log ADD COLUMN repo_id TEXT;
        ALTER TABLE conflicts ADD COLUMN repo_id TEXT;

        CREATE TABLE IF NOT EXISTS import_progress_new (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            repo_id TEXT,
            phase TEXT NOT NULL DEFAULT 'idle',
            current_rev INTEGER NOT NULL DEFAULT 0,
            total_revs INTEGER NOT NULL DEFAULT 0,
            commits_created INTEGER NOT NULL DEFAULT 0,
            batches_pushed INTEGER NOT NULL DEFAULT 0,
            lfs_unique_count INTEGER NOT NULL DEFAULT 0,
            files_skipped INTEGER NOT NULL DEFAULT 0,
            errors_json TEXT NOT NULL DEFAULT '[]',
            started_at TEXT,
            completed_at TEXT,
            updated_at TEXT NOT NULL DEFAULT ''
        );
        INSERT INTO import_progress_new (id, repo_id, phase, current_rev, total_revs, commits_created, batches_pushed, lfs_unique_count, files_skipped, errors_json, started_at, completed_at, updated_at)
            SELECT id, NULL, phase, current_rev, total_revs, commits_created, batches_pushed, lfs_unique_count, files_skipped, errors_json, started_at, completed_at, updated_at FROM import_progress;
        DROP TABLE import_progress;
        ALTER TABLE import_progress_new RENAME TO import_progress;
        "#,
    ),
    (
        7,
        "repository watermark columns",
        r#"
        ALTER TABLE repositories ADD COLUMN last_svn_rev INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE repositories ADD COLUMN last_git_sha TEXT NOT NULL DEFAULT '';
        ALTER TABLE repositories ADD COLUMN last_sync_at TEXT;
        ALTER TABLE repositories ADD COLUMN sync_status TEXT NOT NULL DEFAULT 'idle';
        ALTER TABLE repositories ADD COLUMN total_syncs INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE repositories ADD COLUMN total_errors INTEGER NOT NULL DEFAULT 0;
        "#,
    ),
    (
        8,
        "add parent_id for branch sync",
        r#"
        ALTER TABLE repositories ADD COLUMN parent_id TEXT;
        "#,
    ),
    (
        9,
        "encrypted secrets table",
        r#"
        CREATE TABLE IF NOT EXISTS encrypted_secrets (
            key TEXT PRIMARY KEY,
            ciphertext TEXT NOT NULL,
            nonce TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        "#,
    ),
    (
        10,
        "compound indexes for multi-repo queries and resolved conflict content",
        r#"
        CREATE INDEX IF NOT EXISTS idx_repositories_enabled_sync ON repositories(enabled, last_sync_at);
        CREATE INDEX IF NOT EXISTS idx_commit_map_repo_svn ON commit_map(repo_id, svn_rev);
        CREATE INDEX IF NOT EXISTS idx_commit_map_repo_git ON commit_map(repo_id, git_sha);
        ALTER TABLE conflicts ADD COLUMN resolved_content TEXT;
        "#,
    ),
    (
        11,
        "path rules and circuit breaker fields for repositories",
        r#"
        ALTER TABLE repositories ADD COLUMN allowed_paths TEXT;
        ALTER TABLE repositories ADD COLUMN blocked_patterns TEXT;
        ALTER TABLE repositories ADD COLUMN consecutive_errors INTEGER NOT NULL DEFAULT 0;
        "#,
    ),
    (
        12,
        "per-repo Teams webhook URL",
        r#"
        ALTER TABLE repositories ADD COLUMN teams_webhook_url TEXT;
        "#,
    ),
    (
        13,
        "durable repository scope_uuid for echo/checkpoint keys",
        r#"
        ALTER TABLE repositories ADD COLUMN scope_uuid TEXT;
        CREATE UNIQUE INDEX IF NOT EXISTS idx_repositories_scope_uuid ON repositories(scope_uuid);
        "#,
    ),
    (
        14,
        "canonical lineage identity and typed directional checkpoints",
        r#"
        CREATE TABLE IF NOT EXISTS canonical_lineage (
            scope_uuid TEXT NOT NULL,
            generation INTEGER NOT NULL,
            repo_id TEXT NOT NULL,
            svn_uuid TEXT NOT NULL,
            svn_root_url TEXT NOT NULL,
            svn_url TEXT NOT NULL,
            svn_branch_path TEXT NOT NULL,
            incarnation_created_rev INTEGER NOT NULL,
            copy_from_path TEXT,
            copy_from_rev INTEGER,
            git_baseline_sha TEXT,
            git_ref TEXT,
            projection_version TEXT NOT NULL DEFAULT '',
            policy_hash TEXT NOT NULL DEFAULT '',
            created_at TEXT NOT NULL,
            PRIMARY KEY (scope_uuid, generation),
            CHECK (generation > 0),
            CHECK (length(svn_uuid) > 0),
            CHECK (incarnation_created_rev > 0),
            CHECK (
                (copy_from_path IS NULL AND copy_from_rev IS NULL)
                OR (copy_from_path IS NOT NULL AND copy_from_rev IS NOT NULL AND copy_from_rev > 0)
            )
        );
        CREATE TABLE IF NOT EXISTS canonical_checkpoints (
            scope_uuid TEXT NOT NULL,
            generation INTEGER NOT NULL,
            direction TEXT NOT NULL CHECK (direction IN ('svn_to_git', 'git_to_svn')),
            handled_source_key TEXT NOT NULL,
            outcome TEXT NOT NULL CHECK (outcome IN (
                'applied_and_verified',
                'intentionally_filtered_no_target',
                'pending',
                'locally_published_not_remote',
                'unknown_reconciliation_required'
            )),
            target_git_sha TEXT,
            target_svn_rev INTEGER,
            reason TEXT,
            policy_snapshot TEXT,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (scope_uuid, generation, direction),
            CHECK (length(handled_source_key) > 0),
            CHECK (target_git_sha IS NULL OR length(target_git_sha) > 0),
            CHECK (target_svn_rev IS NULL OR target_svn_rev > 0),
            CHECK (
                outcome NOT IN ('intentionally_filtered_no_target')
                OR (target_git_sha IS NULL AND target_svn_rev IS NULL)
            ),
            CHECK (
                outcome != 'applied_and_verified'
                OR (
                    (direction = 'svn_to_git' AND target_git_sha IS NOT NULL)
                    OR (direction = 'git_to_svn' AND target_svn_rev IS NOT NULL)
                )
            )
        );
        CREATE TABLE IF NOT EXISTS canonical_mapping_outcomes (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            scope_uuid TEXT NOT NULL,
            generation INTEGER NOT NULL,
            direction TEXT NOT NULL CHECK (direction IN ('svn_to_git', 'git_to_svn')),
            source_key TEXT NOT NULL,
            outcome TEXT NOT NULL CHECK (outcome IN (
                'applied_and_verified',
                'intentionally_filtered_no_target',
                'pending',
                'locally_published_not_remote',
                'unknown_reconciliation_required'
            )),
            target_git_sha TEXT,
            target_svn_rev INTEGER,
            reason TEXT,
            policy_snapshot TEXT,
            created_at TEXT NOT NULL,
            UNIQUE (scope_uuid, generation, direction, source_key),
            CHECK (length(source_key) > 0),
            CHECK (target_git_sha IS NULL OR length(target_git_sha) > 0),
            CHECK (target_svn_rev IS NULL OR target_svn_rev > 0),
            CHECK (
                outcome NOT IN ('intentionally_filtered_no_target')
                OR (target_git_sha IS NULL AND target_svn_rev IS NULL)
            )
        );
        CREATE INDEX IF NOT EXISTS idx_canonical_mapping_outcomes_scope
            ON canonical_mapping_outcomes (scope_uuid, generation, direction);
        "#,
    ),
    (
        15,
        "users.auth_source: the directory or the local password signs an account in; sign-in entries in their own table",
        // The column and its first values are written by
        // [`add_users_auth_source`], which looks first: SQLite has no ADD
        // COLUMN IF NOT EXISTS, and this migration is applied again when a
        // database that already has the column is taken through the v13
        // upgrade path once more. The first values are written only when
        // the column is new, so an applying again never undoes a source an
        // administrator has chosen since.
        r#"-- users.auth_source: see add_users_auth_source

        -- Sign-in entries (who signed in and how, which names the directory
        -- has) are kept apart from the synchronization history, with their
        -- own id sequence: an attempt to sign in, which anyone can make,
        -- never takes an id, a count or a row of the history every signed-in
        -- user reads. Only administrators read this table.
        CREATE TABLE IF NOT EXISTS sign_in_audit (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            action      TEXT NOT NULL,
            author      TEXT,
            details     TEXT,
            created_at  TEXT NOT NULL,
            success     INTEGER NOT NULL DEFAULT 1
        );
        CREATE INDEX IF NOT EXISTS idx_sign_in_audit_action ON sign_in_audit (action);
        CREATE INDEX IF NOT EXISTS idx_sign_in_audit_created_at ON sign_in_audit (created_at);

        -- Sign-in entries earlier versions wrote to audit_log move here, in
        -- their order. The users.auth_source backfill has read its evidence
        -- from them before this runs.
        INSERT INTO sign_in_audit (action, author, details, created_at, success)
            SELECT action, author, details, created_at, success FROM audit_log
             WHERE action LIKE 'login\_%' ESCAPE '\' OR action LIKE 'ldap\_%' ESCAPE '\'
             ORDER BY id;
        DELETE FROM audit_log
         WHERE action LIKE 'login\_%' ESCAPE '\' OR action LIKE 'ldap\_%' ESCAPE '\';
        "#,
    ),
    (
        16,
        "Git tag sync: repositories.sync_tags, svn_tags_path and tag_sync_fingerprint; pair_tags",
        // The two repository columns are added by [`add_repository_tag_columns`],
        // which looks first, for the same reason as v15: this migration can be
        // applied again on the v13 upgrade path.
        r#"-- repositories.sync_tags, svn_tags_path, tag_sync_fingerprint: see add_repository_tag_columns

        -- One row for each Git tag name of a pair that tag sync has seen:
        -- the SVN copy the engine created for it (svn_path and
        -- svn_revision_created, both set or both NULL; only a row with them
        -- set is the engine's own copy), the tag it waits for or holds with a
        -- reason, and an SVN write in flight (intent_*). The intent is
        -- written before the SVN write and cleared when it is confirmed, so
        -- a crash between the two is settled from SVN at the next cycle.
        CREATE TABLE IF NOT EXISTS pair_tags (
            repo_id                   TEXT NOT NULL,
            name                      TEXT NOT NULL,
            git_target_sha            TEXT,
            svn_path                  TEXT,
            svn_revision_created      INTEGER,
            svn_source_revision       INTEGER,
            svn_copy_git_sha          TEXT,
            state                     TEXT NOT NULL
                CHECK (state IN ('created', 'waiting', 'held', 'pending')),
            reason                    TEXT,
            intent_id                 TEXT,
            intent_action             TEXT
                CHECK (intent_action IS NULL OR intent_action IN ('create', 'replace', 'delete')),
            intent_git_sha            TEXT,
            intent_svn_path           TEXT,
            intent_source_revision    INTEGER,
            intent_pre_write_revision INTEGER,
            updated_at                TEXT NOT NULL,
            PRIMARY KEY (repo_id, name),
            CHECK ((svn_path IS NULL) = (svn_revision_created IS NULL)),
            CHECK ((intent_id IS NULL) = (intent_action IS NULL)),
            CHECK ((intent_id IS NULL) = (state != 'pending'))
        );
        "#,
    ),
];

/// Operational schema version for ordinary startup. Candidate CopySession
/// `pair_lineages` / `pair_frontiers` / `pair_outcomes` SQL is not registered
/// here and must not be applied by [`run_migrations`].
pub const CURRENT_SCHEMA_VERSION: u32 = 16;

/// Bootstrap verified empty storage inside the startup owner's transaction.
pub(crate) fn initialize_empty_startup_in_transaction(
    conn: &Connection,
) -> Result<(), DatabaseError> {
    if conn.is_autocommit() || get_schema_version(conn)? != 0 {
        return Err(DatabaseError::Other(
            "fresh startup schema requires an empty reserved transaction".into(),
        ));
    }
    let has_storage: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%')",
        [],
        |row| row.get(0),
    )?;
    if has_storage {
        return Err(DatabaseError::Other(
            "fresh startup refuses existing partial storage".into(),
        ));
    }
    // The first schema and its owner are committed together. Remaining
    // migrations run only after the admitted handle retains that owner.
    let (version, _, sql) = MIGRATIONS[0];
    conn.execute_batch(sql)?;
    set_schema_version(conn, version)?;
    Ok(())
}

/// Run all pending migrations against `conn`.
///
/// Each migration's SQL batch and its `PRAGMA user_version` bump run in one
/// SQLite transaction. A newer `user_version` than [`CURRENT_SCHEMA_VERSION`]
/// is refused before any migration write.
pub fn run_migrations(conn: &Connection) -> Result<(), DatabaseError> {
    run_migrations_up_to(conn, CURRENT_SCHEMA_VERSION)
}

/// Apply registered migrations through `target_version` (capped at [`CURRENT_SCHEMA_VERSION`]).
pub fn run_migrations_up_to(conn: &Connection, target_version: u32) -> Result<(), DatabaseError> {
    let current_version = get_schema_version(conn)?;
    let capped_target = target_version.min(CURRENT_SCHEMA_VERSION);
    info!(
        current_version,
        target_version = capped_target,
        "checking database migrations"
    );
    refuse_future_schema(current_version)?;

    for &(version, description, sql) in MIGRATIONS {
        if version > capped_target {
            continue;
        }
        if version > current_version {
            if version >= 13 && defer_v13_migration_until_engine(conn)? {
                break;
            }
            apply_one_migration(conn, version, description, sql)?;
        }
    }

    Ok(())
}

/// v13 backfill runs at first sync-engine cycle for lone legacy v12 installs so
/// `Database::initialize` on an old on-disk file preserves `user_version` 12
/// until the engine is ready to migrate scoped KV without losing import cursors.
/// Multi-repository v12 databases still migrate during `initialize`.
/// True when operational v13 was skipped at `initialize` for a lone legacy file install.
pub(crate) fn v13_migration_deferred_for_engine(conn: &Connection) -> Result<bool, DatabaseError> {
    defer_v13_migration_until_engine(conn)
}

fn defer_v13_migration_until_engine(conn: &Connection) -> Result<bool, DatabaseError> {
    if !connection_is_file_backed(conn)? {
        return Ok(false);
    }
    if get_schema_version(conn)? != 12 {
        return Ok(false);
    }
    let repo_count: i64 =
        conn.query_row("SELECT COUNT(*) FROM repositories", [], |row| row.get(0))?;
    if repo_count != 1 {
        return Ok(false);
    }
    if repositories_table_has_scope_uuid_column(conn)? {
        return Ok(false);
    }
    let repo_id: String = conn.query_row(
        "SELECT id FROM repositories ORDER BY id LIMIT 1",
        [],
        |row| row.get(0),
    )?;
    let legacy_key = super::repo_scope_identity::legacy_last_git_sha_kv_key(&repo_id);
    let has_legacy: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM kv_state WHERE key = ?1)",
        [legacy_key.as_str()],
        |row| row.get(0),
    )?;
    Ok(has_legacy)
}

/// Deferred v13 applies only to real on-disk legacy installs (R01), not in-memory
/// adversarial replays that downgrade schema and call `initialize()` again.
fn connection_is_file_backed(conn: &Connection) -> Result<bool, DatabaseError> {
    let main_file: String = conn.query_row(
        "SELECT COALESCE(file, '') FROM pragma_database_list WHERE name = 'main'",
        [],
        |row| row.get(0),
    )?;
    Ok(!main_file.is_empty() && main_file != ":memory:")
}

fn repositories_table_has_scope_uuid_column(conn: &Connection) -> Result<bool, DatabaseError> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM pragma_table_info('repositories') WHERE name = 'scope_uuid'
        )",
        [],
        |row| row.get(0),
    )?;
    Ok(exists)
}

/// Apply deferred v13 scope identity and any later operational migrations
/// (v14 canonical lineage, v15 account sign-in source, v16 tag sync) when startup deferred them for a legacy install.
pub fn ensure_v13_migration(conn: &Connection) -> Result<(), DatabaseError> {
    if get_schema_version(conn)? >= CURRENT_SCHEMA_VERSION {
        return Ok(());
    }
    super::pair_refresh_operations::require_no_pair_refresh_hold(conn, None)?;
    if get_schema_version(conn)? < 12 {
        return Err(DatabaseError::MigrationFailed {
            version: 13,
            detail: "database must reach schema version 12 before v13 upgrade".into(),
        });
    }
    let in_tx = !conn.is_autocommit();
    for &(version, description, sql) in MIGRATIONS {
        if version <= get_schema_version(conn)? || version > CURRENT_SCHEMA_VERSION {
            continue;
        }
        if in_tx {
            apply_migration_body(conn, version, sql)?;
        } else {
            apply_one_migration(conn, version, description, sql)?;
        }
    }
    Ok(())
}

/// Refuse a schema written by a newer executable.
pub fn refuse_future_schema(found: u32) -> Result<(), DatabaseError> {
    if found > CURRENT_SCHEMA_VERSION {
        return Err(DatabaseError::UnsupportedSchema {
            found,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    Ok(())
}

/// Apply one migration SQL batch and its version bump in a single transaction.
fn apply_one_migration(
    conn: &Connection,
    version: u32,
    description: &str,
    sql: &str,
) -> Result<(), DatabaseError> {
    info!(version, description, "applying migration");
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).map_err(|e| {
        DatabaseError::MigrationFailed {
            version,
            detail: e.to_string(),
        }
    })?;
    apply_migration_body(&tx, version, sql)?;
    tx.commit().map_err(|e| DatabaseError::MigrationFailed {
        version,
        detail: e.to_string(),
    })?;
    debug!(version, "migration applied successfully");
    Ok(())
}

fn apply_migration_body(conn: &Connection, version: u32, sql: &str) -> Result<(), DatabaseError> {
    if version >= 13 {
        super::pair_refresh_operations::require_no_pair_refresh_hold(conn, None)?;
    }
    if version == 15 {
        add_users_auth_source(conn).map_err(|e| DatabaseError::MigrationFailed {
            version,
            detail: e.to_string(),
        })?;
    }
    if version == 16 {
        add_repository_tag_columns(conn).map_err(|e| DatabaseError::MigrationFailed {
            version,
            detail: e.to_string(),
        })?;
    }
    conn.execute_batch(sql)
        .map_err(|e| DatabaseError::MigrationFailed {
            version,
            detail: e.to_string(),
        })?;
    if version == 13 {
        super::repo_scope_identity::migrate_v13_scope_uuid(conn).map_err(|e| {
            DatabaseError::MigrationFailed {
                version,
                detail: e.to_string(),
            }
        })?;
    }
    set_schema_version(conn, version).map_err(|e| DatabaseError::MigrationFailed {
        version,
        detail: e.to_string(),
    })?;
    Ok(())
}

/// v15: `users.auth_source`, unless the column is already there. A new
/// column starts as `'local'` everywhere and is then filled from what
/// earlier versions left behind ([`backfill_users_auth_source`]).
fn add_users_auth_source(conn: &Connection) -> Result<(), rusqlite::Error> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('users') WHERE name = 'auth_source')",
        [],
        |row| row.get(0),
    )?;
    if !exists {
        conn.execute_batch(
            "ALTER TABLE users ADD COLUMN auth_source TEXT NOT NULL DEFAULT 'local'
                CHECK (auth_source IN ('local','ldap'));",
        )?;
        backfill_users_auth_source(conn)?;
    }
    Ok(())
}

/// v16: `repositories.sync_tags` (off unless an administrator turns it on),
/// `repositories.svn_tags_path` (NULL: derived from a standard layout) and
/// `repositories.tag_sync_fingerprint` (what the last completed tag pass
/// saw; NULL: none), each unless the column is already there.
fn add_repository_tag_columns(conn: &Connection) -> Result<(), rusqlite::Error> {
    let has = |column: &str| -> Result<bool, rusqlite::Error> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('repositories') WHERE name = ?1)",
            [column],
            |row| row.get(0),
        )
    };
    if !has("sync_tags")? {
        conn.execute_batch(
            "ALTER TABLE repositories ADD COLUMN sync_tags INTEGER NOT NULL DEFAULT 0
                CHECK (sync_tags IN (0, 1));",
        )?;
    }
    if !has("svn_tags_path")? {
        conn.execute_batch("ALTER TABLE repositories ADD COLUMN svn_tags_path TEXT;")?;
    }
    if !has("tag_sync_fingerprint")? {
        conn.execute_batch("ALTER TABLE repositories ADD COLUMN tag_sync_fingerprint TEXT;")?;
    }
    Ok(())
}

/// Mark as `'ldap'` the accounts an earlier version is known to have created
/// or signed in through the directory. Earlier versions kept no mark; the
/// one trace used is a successful `ldap_attribute_choice` audit entry under
/// the account's exact name, written by the version just before v15 when a
/// directory attribute had several values or none.
///
/// The address earlier versions made up for an entry without mail
/// (`<name>@<domain of the base DN>`) is not used: a genuine local account
/// often has exactly that address. Nothing else tells a provisioned account
/// apart: earlier versions wrote no audit entry for a directory sign-in, and
/// its random password looks like any other hash. Every other account stays
/// `'local'` until the directory first says it has the name, or an
/// administrator changes it.
///
/// Like the automatic change at sign-in, this never takes the last enabled
/// local administrator, and it ends the sessions of the accounts it changes.
fn backfill_users_auth_source(conn: &Connection) -> Result<(), rusqlite::Error> {
    let has_table = |name: &str| -> Result<bool, rusqlite::Error> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
            [name],
            |row| row.get(0),
        )
    };
    // The entries are in `audit_log`, where earlier versions wrote them;
    // `sign_in_audit`, where they move, is read too should it exist already.
    let mut sources = Vec::new();
    for table in ["audit_log", "sign_in_audit"] {
        if has_table(table)? {
            sources.push(table);
        }
    }
    if sources.is_empty() {
        return Ok(());
    }
    let entries = sources
        .iter()
        .map(|table| {
            format!(
                "SELECT 1 FROM {table} a
                  WHERE a.action = 'ldap_attribute_choice'
                    AND a.success = 1
                    AND a.author = u.username"
            )
        })
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let evidence: Vec<String> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT u.id FROM users u
              WHERE EXISTS ({entries})
              ORDER BY u.created_at, u.id"
        ))?;
        let ids = stmt.query_map([], |row| row.get::<_, String>(0))?;
        ids.collect::<Result<_, _>>()?
    };
    let has_sessions = has_table("sessions")?;
    for id in evidence {
        let changed = conn.execute(
            &format!(
                "UPDATE users SET auth_source = 'ldap' WHERE id = ?1
                   AND (NOT (role = 'admin' AND enabled = 1)
                        OR {})",
                super::queries::LEAVES_A_LOCAL_ADMINISTRATOR_SQL
            ),
            [&id],
        )?;
        if changed > 0 && has_sessions {
            conn.execute("DELETE FROM sessions WHERE user_id = ?1", [&id])?;
        }
    }
    Ok(())
}

/// Read the current schema version from the SQLite `user_version` pragma.
fn get_schema_version(conn: &Connection) -> Result<u32, DatabaseError> {
    let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    Ok(version)
}

/// Set the schema version via the SQLite `user_version` pragma.
fn set_schema_version(conn: &Connection, version: u32) -> Result<(), DatabaseError> {
    conn.pragma_update(None, "user_version", version)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_migrations_run_idempotently() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations(&conn).unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
        assert_eq!(MIGRATIONS.last().map(|m| m.0), Some(CURRENT_SCHEMA_VERSION));
        assert!(MIGRATIONS
            .iter()
            .all(|(v, _, _)| *v <= CURRENT_SCHEMA_VERSION));
    }

    #[test]
    fn test_midway_failure_rolls_back_sql_and_user_version() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);

        let err = apply_one_migration(
            &conn,
            CURRENT_SCHEMA_VERSION + 1,
            "intentional midway failure",
            "CREATE TABLE probe_should_rollback (id INTEGER PRIMARY KEY);\n\
             SELECT * FROM __reposync_missing_table__;",
        )
        .unwrap_err();
        match err {
            DatabaseError::MigrationFailed { version, detail } => {
                assert_eq!(version, CURRENT_SCHEMA_VERSION + 1);
                assert!(
                    detail.contains("__reposync_missing_table__")
                        || detail.contains("no such table"),
                    "unexpected migration error detail: {detail}"
                );
            }
            other => panic!("expected MigrationFailed, got {other:?}"),
        }

        assert_eq!(get_schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
        let leftover: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'probe_should_rollback'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(leftover, 0, "partial SQL must roll back with user_version");
    }

    fn insert_v14_user(conn: &Connection, name: &str) {
        conn.execute(
            "INSERT INTO users (id, username, display_name, email, password_hash, created_at, updated_at)
             VALUES (?1, ?1, ?1, '', 'hash', 't', 't')",
            [name],
        )
        .unwrap();
    }

    fn auth_source(conn: &Connection, name: &str) -> String {
        conn.query_row(
            "SELECT auth_source FROM users WHERE username = ?1",
            [name],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn v14_database_upgrades_to_v15_and_classifies_existing_accounts() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations_up_to(&conn, 14).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), 14);
        let has_column = |conn: &Connection| -> bool {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('users') WHERE name='auth_source')",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert!(!has_column(&conn));

        for name in ["admin", "carol", "twomail", "nomail", "refused", "Eve"] {
            insert_v14_user(&conn, name);
        }
        // The only trace an earlier version left of a directory sign-in.
        conn.execute_batch(
            "INSERT INTO audit_log (action, author, details, created_at, success) VALUES
               ('ldap_attribute_choice', 'twomail', '{}', 't', 1),
               ('ldap_attribute_choice', 'twomail', '{}', 't', 1),
               ('ldap_attribute_choice', 'nomail', '{}', 't', 1),
               ('ldap_attribute_choice', 'refused', '{}', 't', 0),
               ('ldap_attribute_choice', 'eve', '{}', 't', 1),
               ('ldap_attribute_choice', NULL, '{}', 't', 1),
               ('login', 'carol', '{}', 't', 1);",
        )
        .unwrap();

        run_migrations(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
        assert!(has_column(&conn));
        // The sign-in entries moved to their own table, in their order,
        // after the backfill read them; everything else stayed.
        let authors = |conn: &Connection, table: &str| -> Vec<Option<String>> {
            conn.prepare(&format!("SELECT author FROM {table} ORDER BY id"))
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let moved = vec![
            Some("twomail".to_string()),
            Some("twomail".to_string()),
            Some("nomail".to_string()),
            Some("refused".to_string()),
            Some("eve".to_string()),
            None,
        ];
        assert_eq!(authors(&conn, "sign_in_audit"), moved);
        assert_eq!(authors(&conn, "audit_log"), vec![Some("carol".to_string())]);

        assert_eq!(auth_source(&conn, "twomail"), "ldap");
        assert_eq!(auth_source(&conn, "nomail"), "ldap");
        // No evidence of a directory sign-in: local until the next one.
        assert_eq!(auth_source(&conn, "admin"), "local");
        assert_eq!(auth_source(&conn, "carol"), "local");
        // A failed entry and another account's name are not evidence.
        assert_eq!(auth_source(&conn, "refused"), "local");
        assert_eq!(auth_source(&conn, "Eve"), "local");

        // Nothing else of the rows changed.
        let kept: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM users WHERE password_hash = 'hash' AND role = 'user' AND enabled = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(kept, 6);

        // A row written without the column is a local account, and only the
        // two known values are stored.
        insert_v14_user(&conn, "later");
        assert_eq!(auth_source(&conn, "later"), "local");
        assert!(conn
            .execute(
                "UPDATE users SET auth_source = 'kerberos' WHERE username = 'later'",
                [],
            )
            .is_err());
        assert_eq!(auth_source(&conn, "later"), "local");

        // Running again changes nothing.
        run_migrations(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
        assert_eq!(auth_source(&conn, "twomail"), "ldap");
        assert_eq!(authors(&conn, "sign_in_audit"), moved);

        // Nor does applying v15 again to a database that already has the
        // column: an account that became a directory account since stays one.
        conn.execute(
            "UPDATE users SET auth_source = 'ldap' WHERE username = 'carol'",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 14).unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), CURRENT_SCHEMA_VERSION);
        assert_eq!(auth_source(&conn, "carol"), "ldap");
        assert_eq!(auth_source(&conn, "twomail"), "ldap");
        assert_eq!(auth_source(&conn, "admin"), "local");

        // An administrator made twomail local since: the evidence is not
        // read again, so that choice stands.
        conn.execute(
            "UPDATE users SET auth_source = 'local' WHERE username = 'twomail'",
            [],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 14).unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(auth_source(&conn, "twomail"), "local");
        assert_eq!(authors(&conn, "sign_in_audit"), moved, "moved once");
        assert_eq!(authors(&conn, "audit_log"), vec![Some("carol".to_string())]);
    }

    fn insert_v14_account(conn: &Connection, name: &str, email: &str, role: &str) {
        conn.execute(
            "INSERT INTO users (id, username, display_name, email, password_hash, role, created_at, updated_at)
             VALUES (?1, ?1, ?1, ?2, 'hash', ?3, 't', 't')",
            [name, email, role],
        )
        .unwrap();
    }

    #[test]
    fn v15_backfill_does_not_take_a_made_up_looking_address_as_evidence() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations_up_to(&conn, 14).unwrap();
        conn.execute_batch(
            "INSERT INTO kv_state (key, value, updated_at)
             VALUES ('ldap_base_dn', 'DC=corp, dc=Example,dc=com', 't');",
        )
        .unwrap();
        // `<name>@<base DN domain>` is what earlier versions made up for a
        // directory entry without mail, and also what many genuine local
        // accounts have. It is not evidence.
        insert_v14_account(&conn, "Dora", "dora@corp.example.com", "user");
        insert_v14_account(&conn, "root", "root@corp.example.com", "admin");
        insert_v14_account(&conn, "boss", "boss@corp.example.com", "admin");
        // An attribute-choice entry is, and that account loses its sessions.
        insert_v14_account(&conn, "erin", "erin@corp.example.com", "user");
        conn.execute_batch(
            "INSERT INTO audit_log (action, author, details, created_at, success)
               VALUES ('ldap_attribute_choice', 'erin', '{}', 't', 1);
             INSERT INTO sessions (token, user_id, expires_at, created_at)
               VALUES ('erin-token', 'erin', '9999', 't'), ('dora-token', 'Dora', '9999', 't');",
        )
        .unwrap();

        run_migrations(&conn).unwrap();
        for name in ["Dora", "root", "boss"] {
            assert_eq!(auth_source(&conn, name), "local", "{name}");
        }
        assert_eq!(auth_source(&conn, "erin"), "ldap");
        let sessions: Vec<String> = conn
            .prepare("SELECT token FROM sessions ORDER BY token")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(sessions, vec!["dora-token".to_string()]);
    }

    #[test]
    fn v15_backfill_reads_attribute_choice_entries_already_in_the_sign_in_table() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations_up_to(&conn, 14).unwrap();
        insert_v14_account(&conn, "admin", "", "admin");
        insert_v14_account(&conn, "erin", "", "user");
        insert_v14_account(&conn, "dora", "", "user");
        conn.execute_batch(
            "CREATE TABLE sign_in_audit (
                id INTEGER PRIMARY KEY AUTOINCREMENT, action TEXT NOT NULL, author TEXT,
                details TEXT, created_at TEXT NOT NULL, success INTEGER NOT NULL DEFAULT 1);
             INSERT INTO sign_in_audit (action, author, details, created_at, success)
               VALUES ('ldap_attribute_choice', 'erin', '{}', 't', 1);
             INSERT INTO audit_log (action, author, details, created_at, success)
               VALUES ('ldap_attribute_choice', 'dora', '{}', 't', 1);",
        )
        .unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(auth_source(&conn, "erin"), "ldap");
        assert_eq!(auth_source(&conn, "dora"), "ldap");
        assert_eq!(auth_source(&conn, "admin"), "local");
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM sign_in_audit", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 2);
    }

    #[test]
    fn v15_backfill_without_a_base_dn_uses_the_attribute_choice_entries_only() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations_up_to(&conn, 14).unwrap();
        insert_v14_account(&conn, "dora", "dora@", "user");
        insert_v14_account(&conn, "admin", "", "admin");
        // The only local administrator, signed in through the directory once.
        conn.execute_batch(
            "INSERT INTO audit_log (action, author, details, created_at, success)
             VALUES ('ldap_attribute_choice', 'admin', '{}', 't', 1);",
        )
        .unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(auth_source(&conn, "dora"), "local");
        assert_eq!(
            auth_source(&conn, "admin"),
            "local",
            "the last enabled local administrator is kept"
        );
    }

    #[test]
    fn v15_database_is_refused_by_an_executable_that_stops_at_v14() {
        // What a v14 executable does with this database: the same check,
        // with 14 as the newest version it supports.
        let conn = Connection::open_in_memory().unwrap();
        run_migrations_up_to(&conn, 15).unwrap();
        let found = get_schema_version(&conn).unwrap();
        assert_eq!(found, 15);
        assert!(
            found > 14,
            "a v14 executable refuses any user_version above 14"
        );
        // And this executable refuses the version after its own.
        conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION + 1)
            .unwrap();
        assert!(matches!(
            run_migrations(&conn),
            Err(DatabaseError::UnsupportedSchema { found, supported })
                if found == CURRENT_SCHEMA_VERSION + 1 && supported == CURRENT_SCHEMA_VERSION
        ));
        assert_eq!(auth_source_default(&conn), "'local'");
    }

    #[test]
    fn v15_database_upgrades_to_v16_with_tag_sync_off() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations_up_to(&conn, 15).unwrap();
        conn.execute(
            "INSERT INTO repositories (id, name, svn_url, created_at, updated_at)
             VALUES ('pair', 'pair', 'file:///repo', 't', 't')",
            [],
        )
        .unwrap();
        let tag_table = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table' AND name = 'pair_tags'",
                [],
                |row| row.get(0),
            )
            .unwrap()
        };
        assert_eq!(tag_table(&conn), 0);

        run_migrations(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), 16);
        assert_eq!(tag_table(&conn), 1);
        let settings = |conn: &Connection| -> (i64, Option<String>) {
            conn.query_row(
                "SELECT sync_tags, svn_tags_path FROM repositories WHERE id = 'pair'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        // An existing pair keeps tag sync off and has no tags path, and no
        // tag pass has run for it.
        assert_eq!(settings(&conn), (0, None));
        let fingerprint: Option<String> = conn
            .query_row(
                "SELECT tag_sync_fingerprint FROM repositories WHERE id = 'pair'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(fingerprint, None);
        assert!(conn
            .execute(
                "UPDATE repositories SET sync_tags = 2 WHERE id = 'pair'",
                []
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO pair_tags (repo_id, name, state, updated_at)
                 VALUES ('pair', 'v1', 'unknown', 't')",
                [],
            )
            .is_err());
        // A copy is recorded with its revision, and an intent with its state.
        assert!(conn
            .execute(
                "INSERT INTO pair_tags (repo_id, name, svn_path, state, updated_at)
                 VALUES ('pair', 'v1', 'tags/v1', 'created', 't')",
                [],
            )
            .is_err());
        assert!(conn
            .execute(
                "INSERT INTO pair_tags (repo_id, name, state, intent_id, intent_action, updated_at)
                 VALUES ('pair', 'v1', 'held', 'op', 'create', 't')",
                [],
            )
            .is_err());

        // Applied again on the v13 path, v16 keeps what was set since.
        conn.execute_batch(
            "UPDATE repositories SET sync_tags = 1, svn_tags_path = 'tags' WHERE id = 'pair';
             INSERT INTO pair_tags (repo_id, name, svn_path, svn_revision_created, state, updated_at)
               VALUES ('pair', 'v1', 'tags/v1', 7, 'created', 't');",
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 15).unwrap();
        run_migrations(&conn).unwrap();
        assert_eq!(get_schema_version(&conn).unwrap(), 16);
        assert_eq!(settings(&conn), (1, Some("tags".into())));
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM pair_tags", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    fn auth_source_default(conn: &Connection) -> String {
        conn.query_row(
            "SELECT dflt_value FROM pragma_table_info('users') WHERE name='auth_source'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    #[test]
    fn test_future_user_version_is_refused() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations(&conn).unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        let err = run_migrations(&conn).unwrap_err();
        match err {
            DatabaseError::UnsupportedSchema { found, supported } => {
                assert_eq!(found, 99);
                assert_eq!(supported, CURRENT_SCHEMA_VERSION);
            }
            other => panic!("expected UnsupportedSchema, got {other:?}"),
        }
        assert_eq!(get_schema_version(&conn).unwrap(), 99);
        let candidate_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name LIKE 'pair_%' AND name <> 'pair_tags'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(candidate_tables, 0);
    }

    #[test]
    fn test_tables_created() {
        let conn = Connection::open_in_memory().unwrap();
        run_migrations(&conn).unwrap();

        let tables: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .filter_map(|r| r.ok())
                .collect()
        };

        assert!(tables.contains(&"commit_map".to_string()));
        assert!(tables.contains(&"sync_state".to_string()));
        assert!(tables.contains(&"conflicts".to_string()));
        assert!(tables.contains(&"watermarks".to_string()));
        assert!(tables.contains(&"audit_log".to_string()));
        assert!(tables.contains(&"sync_records".to_string()));
        assert!(tables.contains(&"kv_state".to_string()));
        assert!(tables.contains(&"pr_sync_log".to_string()));
        assert!(tables.contains(&"import_progress".to_string()));
        assert!(tables.contains(&"repositories".to_string()));
        assert!(tables.contains(&"canonical_lineage".to_string()));
        assert!(tables.contains(&"canonical_checkpoints".to_string()));
        assert!(tables.contains(&"canonical_mapping_outcomes".to_string()));
        let candidate_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name LIKE 'pair_%' AND name <> 'pair_tags'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(candidate_tables, 0);
    }
}
