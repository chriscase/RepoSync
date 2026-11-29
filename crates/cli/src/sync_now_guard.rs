//! `reposync sync now` builds one engine from the configuration file alone. It knows
//! nothing about registered pairs: their Git checkouts, credentials, path rules, import
//! and removal holds, or their own checkpoints. Once the service has registered a pair
//! (it registers the configuration file's pair on its first start), that engine would at
//! best fail to find its checkout and at worst sync from its own, older checkpoints. So
//! the command runs only on a data directory with no registered pair.

use anyhow::{Context, Result};
use reposync_core::db::Database;

/// Why `sync now` must not run on this data directory, or `None` when it may.
pub fn refusal(db: &Database) -> Result<Option<String>> {
    let pairs = db
        .list_repositories()
        .context("could not read the registered pairs; nothing was run")?;
    if pairs.is_empty() {
        return Ok(None);
    }
    let count = match pairs.len() {
        1 => "1 registered pair".to_string(),
        n => format!("{n} registered pairs"),
    };
    Ok(Some(format!(
        "This data directory has {count}, and `reposync sync now` does not use a pair's \
         stored settings, credentials or holds. Nothing was run. Start the service and use \
         Sync Now on the pair's page, or POST /api/repos/<id>/sync."
    )))
}

#[cfg(test)]
mod tests {
    use super::refusal;
    use reposync_core::db::Database;
    use reposync_core::models::Repository;

    fn db() -> (tempfile::TempDir, Database) {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = Database::new(tmp.path().join("reposync.db")).unwrap();
        db.initialize().unwrap();
        (tmp, db)
    }

    fn pair(id: &str, enabled: bool) -> Repository {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": id,
            "svn_url": "https://svn.example.test/repo", "svn_branch": "trunk",
            "svn_username": "", "git_provider": "github",
            "git_api_url": "https://api.github.com", "git_repo": format!("org/{id}"),
            "git_branch": "main", "sync_mode": "direct", "poll_interval_secs": 60,
            "lfs_threshold_mb": 0, "auto_merge": true, "enabled": enabled,
            "created_by": null,
            "created_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
        }))
        .unwrap()
    }

    #[test]
    fn a_data_directory_without_pairs_may_run() {
        let (_tmp, db) = db();
        assert_eq!(refusal(&db).unwrap(), None);
    }

    #[test]
    fn any_registered_pair_refuses_even_a_disabled_one() {
        let (_tmp, db) = db();
        db.insert_repository(&pair("only", false)).unwrap();
        let text = refusal(&db).unwrap().expect("refused");
        assert!(text.contains("1 registered pair,"), "{text}");
        assert!(text.contains("Nothing was run"), "{text}");
        assert!(text.contains("/api/repos/<id>/sync"), "{text}");

        db.insert_repository(&pair("second", true)).unwrap();
        let text = refusal(&db).unwrap().expect("refused");
        assert!(text.contains("2 registered pairs"), "{text}");
    }
}
