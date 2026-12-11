//! SQLite persistence layer for RepoSync.
//!
//! Provides a [`Database`] handle with WAL-mode journaling, automatic schema
//! migrations, and query helpers for every table used by the sync engine.

pub mod conflict_apply;
pub mod conflict_repo_attribution;
pub mod credential_seeding;
pub mod git_push_operations;
pub mod historical_enrollment;
pub mod historical_review_key;
pub mod historical_transport;
pub mod import_operations;
pub mod late_pair_publish_operations;
pub mod legacy_site_enrollment;
pub mod lineage_checkpoints;
pub mod managed_remove;
mod offline_snapshot;
pub mod ordinary_writer_windows;
mod pair_refresh_competing_journals;
pub mod pair_refresh_credentials;
pub mod pair_refresh_operations;
pub mod pair_tags;
pub mod personal_scope;
pub mod queries;
pub mod repo_scope_identity;
pub mod schema;
pub(crate) mod startup;
mod startup_rollback;
pub mod svn_commit_operations;
pub mod team_cycle_mapping_operations;
pub mod upgrade_preflight;
pub mod watermark_recovery;

pub(crate) mod opened_file;

#[cfg(feature = "reliability-fixture")]
pub mod candidate_authority;
#[cfg(feature = "reliability-fixture")]
pub mod candidate_dto;
#[cfg(feature = "reliability-fixture")]
pub mod candidate_evidence;
#[cfg(feature = "reliability-fixture")]
pub mod candidate_migration;
#[cfg(feature = "reliability-fixture")]
pub mod candidate_readers;

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use rusqlite::Connection;
use tracing::{debug, info};

use crate::errors::DatabaseError;
use opened_file::OpenedDatabaseFile;

/// Main database handle wrapping a SQLite connection.
///
/// The connection is opened in WAL mode for concurrent-read performance and
/// uses `PRAGMA foreign_keys = ON`. The inner connection is wrapped in a
/// `Mutex` so that `Database` is `Send + Sync`, enabling use inside `Arc`.
pub struct Database {
    conn: Mutex<Connection>,
    opened_file: Option<OpenedDatabaseFile>,
    startup_owner: Option<startup::StartupOwner>,
    #[cfg(test)]
    test_force_echo_split_fail: Mutex<bool>,
}

impl Drop for Database {
    fn drop(&mut self) {
        if let Some(owner) = self.startup_owner.take() {
            owner.retire(self);
        }
    }
}

impl Database {
    /// Open (or create) a SQLite database at `path`.
    ///
    /// The database is configured with WAL journaling mode and foreign key
    /// enforcement immediately after opening.
    pub fn new<P: AsRef<Path>>(path: P) -> Result<Self, DatabaseError> {
        let path = path.as_ref();
        info!(path = %path.display(), "opening database");
        let prior_file = OpenedDatabaseFile::capture(path);

        let conn = Connection::open(path)?;
        let connected_file = OpenedDatabaseFile::attest(&conn, path, prior_file);

        // Refuse an incompatible layout without checkpointing its WAL on close.
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        // Refuse a future schema before WAL checkpoint or other writes.
        let existing_version: u32 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        schema::refuse_future_schema(existing_version)?;
        if schema::installed_team::pending(&conn, existing_version)? {
            return Err(DatabaseError::Other(
                "installed team schema requires owned startup".into(),
            ));
        }

        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            false,
        )?;
        // Enable WAL mode for better concurrent read performance.
        conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        conn.execute_batch("PRAGMA busy_timeout = 5000;")?;

        // Checkpoint any pending WAL data on startup to recover from
        // previous unclean shutdowns (SIGKILL, power loss, etc.).
        if let Err(e) = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);") {
            tracing::warn!("WAL checkpoint on startup failed: {}", e);
        }

        // Verify database integrity on startup.
        match conn.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0)) {
            Ok(ref result) if result == "ok" => {
                debug!("database integrity check passed");
            }
            Ok(result) => {
                tracing::warn!(result = %result, "database integrity check failed");
            }
            Err(e) => {
                tracing::warn!("database integrity check error: {}", e);
            }
        }

        debug!("database opened successfully with WAL mode");
        let opened_file = connected_file
            .and_then(|identity| OpenedDatabaseFile::attest(&conn, path, Some(identity)));
        Ok(Self {
            conn: Mutex::new(conn),
            opened_file,
            startup_owner: None,
            #[cfg(test)]
            test_force_echo_split_fail: Mutex::new(false),
        })
    }

    /// Open existing current-schema WAL storage for authenticated pair refresh
    /// recovery. This entrance never creates storage, migrates, checkpoints,
    /// seeds credentials, repairs journals or obtains a writer lease.
    pub fn open_existing_for_pair_refresh_recovery(
        path: impl AsRef<Path>,
    ) -> Result<Self, DatabaseError> {
        let path = path.as_ref();
        startup_rollback::require_safe_unrecovered_open(path)?;
        // Resolve platform ancestor aliases before NOFOLLOW; the named final
        // component was already required to be regular, owned and unaliased.
        // No SQLite connection/reservation exists during this canonicalization.
        let canonical_path = path.canonicalize()?;
        let path = canonical_path.as_path();
        startup_rollback::require_safe_unrecovered_open(path)?;
        let prior = OpenedDatabaseFile::capture(path).ok_or_else(|| {
            DatabaseError::Other("recovery requires existing native database storage".into())
        })?;
        startup_rollback::require_safe_unrecovered_open(path)?;
        let conn = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        // Neither a refused inspection nor the returned recovery handle may
        // checkpoint committed WAL evidence on last-connection close. Keep
        // this flag enabled for the returned connection's entire lifetime.
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        let opened_file = OpenedDatabaseFile::attest(&conn, path, Some(prior))
            .ok_or_else(|| DatabaseError::Other("recovery database identity changed".into()))?;
        let version: u32 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version != schema::CURRENT_SCHEMA_VERSION
            || schema::installed_team::pending(&conn, version)?
        {
            return Err(DatabaseError::Other(
                "recovery requires an already current database schema".into(),
            ));
        }
        let journal: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        if !journal.eq_ignore_ascii_case("wal") {
            return Err(DatabaseError::Other(
                "recovery requires existing WAL storage".into(),
            ));
        }
        let integrity: String = conn.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if integrity != "ok" {
            return Err(DatabaseError::Other(
                "recovery database integrity check refused".into(),
            ));
        }
        conn.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000; PRAGMA wal_autocheckpoint = 0;",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
            opened_file: Some(opened_file),
            startup_owner: None,
            #[cfg(test)]
            test_force_echo_split_fail: Mutex::new(false),
        })
    }

    /// Open an in-memory database (useful for testing).
    pub fn in_memory() -> Result<Self, DatabaseError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        Ok(Self {
            conn: Mutex::new(conn),
            opened_file: None,
            startup_owner: None,
            #[cfg(test)]
            test_force_echo_split_fail: Mutex::new(false),
        })
    }

    pub(crate) fn opened_file(&self) -> Result<&OpenedDatabaseFile, DatabaseError> {
        self.opened_file.as_ref().ok_or_else(|| {
            DatabaseError::Other(
                "pair refresh resources require a known file-backed database".into(),
            )
        })
    }

    #[cfg(test)]
    pub(crate) fn test_force_next_echo_split_fail(&self) {
        *self.test_force_echo_split_fail.lock().unwrap() = true;
    }

    #[cfg(test)]
    pub(crate) fn take_test_force_echo_split_fail(&self) -> bool {
        let mut guard = self.test_force_echo_split_fail.lock().unwrap();
        let value = *guard;
        *guard = false;
        value
    }

    /// Run all schema migrations to bring the database up to date.
    pub fn initialize(&self) -> Result<(), DatabaseError> {
        info!("initializing database schema");
        let conn = self.conn();
        schema::run_migrations(&conn)?;
        conflict_repo_attribution::attribute_null_conflict_repo_ids(&conn)?;
        debug!("database schema is up to date");
        Ok(())
    }

    /// Upgrade deferred v13 scope identity for legacy v12 installs (see [`schema::ensure_v13_migration`]).
    pub fn ensure_repository_scope_schema_upgrade(&self) -> Result<(), DatabaseError> {
        let conn = self.conn();
        schema::ensure_v13_migration(&conn)
    }

    /// Ordinary daemon writer startup owns the local lock and durable lease,
    /// and completes operational scope migration before exposing UUID readers.
    ///
    /// The returned [`crate::data_dir::DataDirOwner`] must be held for the
    /// process lifetime. Additional SQLite connections to the same file are
    /// allowed in-process; a second process cannot take the owner.
    ///
    /// CLI and Personal writers use the owned `open_cli_writer` and
    /// `open_personal_writer` entrances. `Database::new` is an unowned handle.
    pub fn open_with_exclusive_owner(
        data_dir: impl AsRef<Path>,
    ) -> Result<(Self, crate::data_dir::DataDirOwner), DatabaseError> {
        let data_dir = data_dir.as_ref();
        std::fs::create_dir_all(data_dir)?;
        let lock = crate::data_dir::acquire(data_dir)?;
        let canonical_data_dir = data_dir.canonicalize()?;
        let data_dir = canonical_data_dir.as_path();
        let path = data_dir.join("reposync.db");
        startup_rollback::require_safe_unrecovered_open(&path)?;
        let mut installed_team_file = None;
        if path.try_exists()? {
            let prior = OpenedDatabaseFile::capture(&path);
            // Open read-only before ordinary startup can checkpoint, migrate,
            // seed credentials or claim a replacement lease. The local lock is
            // retained through startup; the lease claim rechecks in its writer
            // transaction before a new epoch can be created.
            let probe = Connection::open_with_flags(
                &path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )?;
            probe.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )?;
            probe.execute_batch("BEGIN;")?;
            pair_refresh_operations::require_no_authenticated_startup_hold(&probe)?;
            let version: u32 = probe.pragma_query_value(None, "user_version", |row| row.get(0))?;
            schema::refuse_future_schema(version)?;
            let installed = schema::installed_team::pending(&probe, version)?;
            if installed || version < schema::CURRENT_SCHEMA_VERSION {
                // Schema changes affect every repository, including disabled
                // and paused rows. Establish quiet before any checkpoint or
                // migration; current-schema startup keeps its existing policy.
                startup::require_quiet(&probe)?;
            }
            if installed {
                installed_team_file = Some(
                    OpenedDatabaseFile::attest(&probe, &path, prior).ok_or_else(|| {
                        DatabaseError::Other("installed team database identity changed".into())
                    })?,
                );
            }
        }
        startup_rollback::require_safe_unrecovered_open(&path)?;
        if let Some(prior) = installed_team_file {
            let db = Self::open_reserved_startup(&path, Some(prior))?;
            let claim = crate::writer_fence::claim_for_ordinary_startup(&db, &lock, data_dir)?;
            let owner = crate::data_dir::DataDirOwner {
                lock,
                fence: claim.into_daemon_guard(data_dir),
            };
            db.conn().execute_batch("PRAGMA journal_mode=WAL;")?;
            db.initialize()?;
            return Ok((db, owner));
        }
        let db = Self::new(path)?;
        db.initialize()?;
        let deferred_scope_upgrade = {
            let conn = db.conn();
            schema::v13_migration_deferred_for_engine(&conn)?
        };
        if deferred_scope_upgrade {
            // A failed migration must leave its committed WAL evidence intact
            // when this connection closes on the error path.
            db.conn().set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )?;
        }
        let fence = crate::writer_fence::claim(&db, data_dir)?;
        let owner = crate::data_dir::DataDirOwner { lock, fence };
        if !deferred_scope_upgrade {
            return Ok((db, owner));
        }

        // WriterFenceGuard::drop opens another database and checkpoints it.
        // Keep exclusion and the lease through process exit if migration fails
        // or unwinds, rather than running that retirement on uncertain storage.
        let owner = std::mem::ManuallyDrop::new(owner);
        let migration = db.immediate_transaction(|tx| {
            owner.lock.require_current(data_dir)?;
            db.opened_file()?.require_unaliased_owner(tx)?;
            crate::writer_fence::require_owned_current_readonly(tx)?;
            pair_refresh_operations::require_no_authenticated_startup_hold(tx)?;
            pair_refresh_operations::require_no_pair_refresh_hold(tx, None)?;
            ordinary_writer_windows::require_globally_quiet_for_refresh(tx)?;
            schema::ensure_v13_migration(tx)
        });
        if let Err(error) = migration {
            tracing::warn!(%error, "scope migration refused; retaining startup ownership until process exit");
            return Err(error);
        }
        let owner = std::mem::ManuallyDrop::into_inner(owner);
        if let Err(error) = db.conn().set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            false,
        ) {
            // Migration is already committed and the owner is now ordinary
            // RAII state. A conservative close policy does not undo startup.
            tracing::warn!(%error, "scope migration complete; checkpoint-on-close remains disabled");
        }
        Ok((db, owner))
    }

    /// Obtain a lock on the underlying connection.
    ///
    /// Prefer using the typed query methods on [`Database`] over raw SQL
    /// whenever possible.
    ///
    /// # Deadlock hazard
    ///
    /// The returned `MutexGuard` holds a `std::sync::Mutex` lock, which is
    /// **NOT re-entrant**. While you hold this guard, you must NOT call any
    /// other `Database` method (e.g. `self.get_repository()`,
    /// `self.list_commit_map()`) because those methods internally call
    /// `self.conn()` — the thread will deadlock permanently, and because
    /// all web requests share this mutex via `validate_session`, the entire
    /// server will freeze.
    ///
    /// If the Mutex is poisoned (a previous holder panicked), the lock is
    /// recovered rather than propagating a panic.
    pub fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("database mutex was poisoned, recovering");
            poisoned.into_inner()
        })
    }

    /// Execute a closure inside a SQLite transaction. If the closure returns
    /// `Ok`, the transaction is committed; otherwise it is rolled back.
    pub fn transaction<F, T>(&self, f: F) -> Result<T, DatabaseError>
    where
        F: FnOnce(&Connection) -> Result<T, DatabaseError>,
    {
        // Immediate, like every write in this module: a deferred transaction
        // that reads and then writes fails at once with "database is locked"
        // when another of the daemon's connections commits in between, and
        // the busy timeout does not apply to that failure.
        self.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate, f)
    }

    pub(crate) fn immediate_transaction<F, T>(&self, f: F) -> Result<T, DatabaseError>
    where
        F: FnOnce(&Connection) -> Result<T, DatabaseError>,
    {
        self.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate, f)
    }

    fn transaction_with_behavior<F, T>(
        &self,
        behavior: rusqlite::TransactionBehavior,
        f: F,
    ) -> Result<T, DatabaseError>
    where
        F: FnOnce(&Connection) -> Result<T, DatabaseError>,
    {
        let mut conn = self.conn();
        let tx = conn.transaction_with_behavior(behavior)?;
        let result = f(&tx)?;
        tx.commit()?;
        Ok(result)
    }
}

/// Start a write transaction that takes the write lock up front and so waits
/// for another connection's write (up to the busy timeout). A deferred
/// transaction that reads before it writes does not wait: SQLite fails it at
/// once when another connection has committed since its read.
pub(crate) fn write_transaction(conn: &Connection) -> rusqlite::Result<rusqlite::Transaction<'_>> {
    rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_in_memory_database() {
        let db = Database::in_memory().expect("failed to create in-memory db");
        db.initialize().expect("failed to initialize schema");
    }

    #[test]
    fn test_file_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let db = Database::new(&path).expect("failed to create file db");
        db.initialize().expect("failed to initialize schema");
        assert!(path.exists());
    }

    #[test]
    fn test_transaction_commit() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();

        db.transaction(|conn| {
            conn.execute(
                "INSERT INTO watermarks (source, value, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params!["test", "42", "2025-01-01T00:00:00Z"],
            )?;
            Ok(())
        })
        .unwrap();

        let val: String = db
            .conn()
            .query_row(
                "SELECT value FROM watermarks WHERE source = ?1",
                rusqlite::params!["test"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(val, "42");
    }

    #[test]
    fn test_transaction_rollback() {
        let db = Database::in_memory().unwrap();
        db.initialize().unwrap();

        let result: Result<(), DatabaseError> = db.transaction(|conn| {
            conn.execute(
                "INSERT INTO watermarks (source, value, updated_at) VALUES (?1, ?2, ?3)",
                rusqlite::params!["rollback_test", "99", "2025-01-01T00:00:00Z"],
            )?;
            Err(DatabaseError::NotFound {
                entity: "test".into(),
                id: "forced".into(),
            })
        });
        assert!(result.is_err());

        let count: i64 = db
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM watermarks WHERE source = ?1",
                rusqlite::params!["rollback_test"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
}
