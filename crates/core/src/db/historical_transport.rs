//! Select registered read credentials without exposing them in a preview or receipt.
use std::path::Path;

use hmac::{Hmac, Mac};
use rusqlite::{Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use super::historical_enrollment::{
    read_legacy_pair_pins, read_planned_cutover_pins, LegacyPairPins,
};
use super::historical_review_key::ReviewSessionKey;
use super::offline_snapshot;
use crate::errors::DatabaseError;
use crate::git::remote_url::derive_git_remote_url;
use crate::legacy_svn_recovery::{
    verify_registered, HistoricalSvnSource, HistoricalSvnWitness, VerifiedHistoricalLineage,
};

pub struct RegisteredTransport {
    pair: LegacyPairPins,
    git_url: String,
    svn_username: String,
    svn_password: Option<String>,
    git_token: Option<String>,
    context_digest: Option<String>,
}

impl RegisteredTransport {
    /// Use only the endpoints and credentials read from this registration.
    pub async fn verify(
        &self,
        pair: &LegacyPairPins,
        source: HistoricalSvnSource,
        mirror: &Path,
        minimum_live_revision: Option<i64>,
    ) -> anyhow::Result<VerifiedHistoricalLineage> {
        anyhow::ensure!(
            pair == &self.pair,
            "the registered transport belongs to another pair or another observed state"
        );
        let witness = HistoricalSvnWitness {
            source,
            git_mirror: mirror.to_owned(),
            configured_git_url: self.git_url.clone(),
            credential_context_sha256: self.context_digest.clone(),
            minimum_live_revision,
        };
        verify_registered(
            pair,
            &witness,
            &self.svn_username,
            self.svn_password.as_deref(),
            self.git_token.as_deref(),
        )
        .await
    }
}

impl RegisteredTransport {
    /// An isolated client for this pair's registered SVN branch.
    pub(crate) fn svn_client(&self) -> anyhow::Result<crate::svn::SvnClient> {
        let url = crate::legacy_svn_recovery::branch_url(&self.pair)?;
        Ok(crate::svn::SvnClient::new_isolated_refresh(
            &url,
            &self.svn_username,
            self.svn_password.as_deref(),
        )?)
    }
    pub(crate) fn pair(&self) -> &LegacyPairPins {
        &self.pair
    }
    pub(crate) fn git_url(&self) -> &str {
        &self.git_url
    }
    pub(crate) fn git_token(&self) -> Option<&str> {
        self.git_token.as_deref()
    }
    pub(crate) fn context_digest(&self) -> Option<&str> {
        self.context_digest.as_deref()
    }
}

fn refuse(message: &str) -> DatabaseError {
    DatabaseError::Other(message.to_owned())
}

// A credential can reach a network transport only for an explicitly registered,
// credential-free HTTPS endpoint. Apply this before reading any secret.
fn network_target(raw: &str) -> Result<bool, DatabaseError> {
    let url = reqwest::Url::parse(raw).map_err(|_| refuse("invalid registered endpoint"))?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.as_str() != raw
    {
        return Err(refuse(
            "unsupported or credential-bearing registered endpoint",
        ));
    }
    match url.scheme() {
        "file" if url.host_str().is_none() && url.to_file_path().is_ok() => Ok(false),
        "https" if url.host_str().is_some() => Ok(true),
        _ => Err(refuse(
            "lineage recovery requires a local file endpoint or registered HTTPS endpoint",
        )),
    }
}

struct Secret {
    key: String,
    value: String,
    updated: String,
}

/// Which stored credential a review may use.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SecretLookup {
    /// The single-pair workflow: a root registration's own key, then the
    /// installation key. An own key that is present and empty was revoked.
    Root,
    /// The site workflow, as the installed release resolved credentials: the
    /// pair's own key, then each ancestor's for a branch pair, then the
    /// installation key. An empty key is the same as no key and falls
    /// through to the next one.
    Inherited,
}

fn stored_secret(conn: &Connection, key: &str) -> Result<Option<Secret>, DatabaseError> {
    Ok(conn
        .query_row(
            "SELECT key,value,updated_at FROM kv_state WHERE key=?1",
            [key],
            |r| {
                Ok(Secret {
                    key: r.get(0)?,
                    value: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                    updated: r.get(2)?,
                })
            },
        )
        .optional()?)
}

fn root_secret(
    conn: &Connection,
    prefix: &str,
    repo_id: &str,
    lookup: SecretLookup,
) -> Result<Option<Secret>, DatabaseError> {
    let mut owner = Some(repo_id.to_owned());
    let mut visited = std::collections::BTreeSet::new();
    while let Some(id) = owner.filter(|id| visited.insert(id.clone())) {
        match stored_secret(conn, &format!("{prefix}_{id}"))? {
            Some(s) if !s.value.is_empty() => return Ok(Some(s)),
            Some(_) if lookup == SecretLookup::Root => {
                return Err(refuse("registered read credential was explicitly revoked"))
            }
            _ => {}
        }
        if lookup == SecretLookup::Root {
            break;
        }
        owner = conn
            .query_row(
                "SELECT parent_id FROM repositories WHERE id=?1",
                [&id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
    }
    Ok(stored_secret(conn, prefix)?.filter(|s| !s.value.is_empty()))
}

fn network_context(
    conn: &Connection,
    svn: Option<&Secret>,
    git: Option<&Secret>,
    session: Option<&ReviewSessionKey>,
) -> Result<String, DatabaseError> {
    if svn.is_none() && git.is_none() && session.is_none() {
        return Ok(hex::encode(Sha256::digest(
            b"reposync-historical-anonymous-read-v1",
        )));
    }
    // The reviewed digest must change on replacement or revocation. An unkeyed
    // password hash in an operator receipt would allow offline guessing.
    let stored_key;
    let key = match session {
        Some(explicit) => explicit.bytes(),
        None => {
            stored_key = super::pair_refresh_credentials::fingerprint_key(conn).map_err(|_| {
                refuse("registered lineage verification refused: Create a private review key and supply --review-key-file for this authenticated legacy installation.")
            })?;
            &stored_key
        }
    };
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("SHA256 HMAC accepts a 32-byte key");
    mac.update(b"reposync-historical-registered-read-v2");
    mac.update(&[u8::from(session.is_some())]);
    for secret in [svn, git] {
        match secret {
            None => mac.update(&[0]),
            Some(secret) => {
                mac.update(&[1]);
                for field in [&secret.key, &secret.updated, &secret.value] {
                    mac.update(&(field.len() as u64).to_be_bytes());
                    mac.update(field.as_bytes());
                }
            }
        }
    }
    Ok(hex::encode(mac.finalize().into_bytes()))
}

pub(super) fn read_registered_transport(
    conn: &Connection,
    pair: &LegacyPairPins,
    session: Option<&ReviewSessionKey>,
) -> Result<RegisteredTransport, DatabaseError> {
    read_transport(conn, pair, session, SecretLookup::Root)
}

/// The registered read credentials of one pair of a site, resolved as the
/// installed release resolved them.
pub(super) fn read_site_pair_transport(
    conn: &Connection,
    pair: &LegacyPairPins,
    session: Option<&ReviewSessionKey>,
) -> Result<RegisteredTransport, DatabaseError> {
    read_transport(conn, pair, session, SecretLookup::Inherited)
}

fn read_transport(
    conn: &Connection,
    pair: &LegacyPairPins,
    session: Option<&ReviewSessionKey>,
    lookup: SecretLookup,
) -> Result<RegisteredTransport, DatabaseError> {
    let git_url = derive_git_remote_url(&pair.git_api_url, None, &pair.git_repo);
    let network_svn = network_target(&pair.svn_url)?;
    let network_git = network_target(&git_url)?;
    let svn = if network_svn {
        root_secret(conn, "secret_svn_password", &pair.repo_id, lookup)?
    } else {
        None
    };
    let git = if network_git {
        root_secret(conn, "secret_git_token", &pair.repo_id, lookup)?
    } else {
        None
    };
    let context_digest = if network_svn || network_git || session.is_some() {
        Some(network_context(conn, svn.as_ref(), git.as_ref(), session)?)
    } else {
        None
    };
    Ok(RegisteredTransport {
        pair: pair.clone(),
        git_url,
        svn_username: if network_svn {
            pair.svn_username.clone()
        } else {
            String::new()
        },
        svn_password: svn.map(|s| s.value),
        git_token: git.map(|s| s.value),
        context_digest,
    })
}

/// Read data used for a preview or pre-open digest check on a quiesced database.
pub fn read_offline_recovery_inputs(
    path: &Path,
    repo_id: &str,
    planned: bool,
    session: Option<&ReviewSessionKey>,
) -> Result<(LegacyPairPins, RegisteredTransport), DatabaseError> {
    offline_snapshot::with_recovery_snapshot(path, |conn| {
        let pins = if planned {
            read_planned_cutover_pins(conn, repo_id)?
        } else {
            read_legacy_pair_pins(conn, repo_id)?
        };
        let transport = read_registered_transport(conn, &pins, session)?;
        Ok((pins, transport))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> LegacyPairPins {
        LegacyPairPins {
            repo_id: "retained".into(),
            scope_uuid: String::new(),
            generation: 0,
            svn_url: "file:///fixture/svn".into(),
            svn_branch: "trunk".into(),
            svn_username: "configured-user".into(),
            git_provider: "gitea".into(),
            git_api_url: "file:///fixture/git".into(),
            git_repo: "group/team".into(),
            git_branch: "main".into(),
            last_svn_rev: 2,
            import_completion_svn_rev: None,
            import_log_entry_count: None,
            last_git_sha: "a".repeat(40),
            mappings: vec![],
            storage_sha256: "a".repeat(64),
        }
    }

    #[tokio::test]
    async fn local_recovery_never_reads_credentials_or_transfers_a_registered_transport() {
        let conn = Connection::open_in_memory().unwrap(); // No credential table.
        let original = pair();
        let transport = read_registered_transport(&conn, &original, None).unwrap();
        assert!(transport.git_token.is_none() && transport.svn_password.is_none());
        assert!(transport.svn_username.is_empty() && transport.context_digest.is_none());
        let mut other = original;
        other.svn_url = "https://different.invalid/svn".into();
        let result = transport
            .verify(
                &other,
                HistoricalSvnSource::PlannedCutover,
                Path::new("/unused"),
                None,
            )
            .await;
        assert!(result.err().unwrap().to_string().contains("another pair"));
    }

    #[test]
    fn only_canonical_registered_https_endpoints_may_receive_secrets() {
        assert!(network_target("https://example.invalid/svn").unwrap());
        for raw in [
            "https://name:password@example.invalid/svn",
            "https://example.invalid/svn?token=test",
            "https://example.invalid/svn#fragment",
            "https://example.invalid/x/../svn",
            "http://example.invalid/svn",
            "svn+ssh://example.invalid/project",
            "file://remote.invalid/svn",
        ] {
            assert!(network_target(raw).is_err());
        }
    }

    #[test]
    fn local_session_key_protects_existing_authenticated_legacy_credentials() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let first_path = dir.path().join("first");
        let second_path = dir.path().join("second");
        super::super::historical_review_key::create(&first_path).unwrap();
        super::super::historical_review_key::create(&second_path).unwrap();
        let first = super::super::historical_review_key::open(&first_path).unwrap();
        let second = super::super::historical_review_key::open(&second_path).unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE kv_state(key TEXT PRIMARY KEY,value TEXT,updated_at TEXT);
          INSERT INTO kv_state VALUES('secret_git_token_retained','fixture-git','t');
          INSERT INTO kv_state VALUES('secret_svn_password_retained','fixture-svn','t');",
        )
        .unwrap();
        let mut remote = pair();
        remote.git_api_url = "https://git.example.invalid".into();
        remote.svn_url = "https://svn.example.invalid/company".into();
        let read = |key| {
            read_registered_transport(&conn, &remote, Some(key))
                .unwrap()
                .context_digest
                .unwrap()
        };
        let approved = read(&first);
        assert_eq!(approved, read(&first));
        assert_ne!(approved, read(&second));
        conn.execute_batch(
            "UPDATE kv_state SET value='fixture-rotation' WHERE key='secret_git_token_retained'",
        )
        .unwrap();
        assert_ne!(approved, read(&first));
        conn.execute_batch("UPDATE kv_state SET value='' WHERE key='secret_git_token_retained'")
            .unwrap();
        assert!(read_registered_transport(&conn, &remote, Some(&first)).is_err());
        assert_eq!(
            conn.query_row("SELECT count(*) FROM kv_state", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            2
        );
    }

    #[test]
    fn authenticated_review_binds_the_selected_root_secret_and_its_source() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE kv_state(key TEXT PRIMARY KEY,value TEXT,updated_at TEXT);
            CREATE TABLE repositories(id TEXT PRIMARY KEY,parent_id TEXT);
            INSERT INTO repositories VALUES('retained',NULL),('child','retained'),('grandchild','child');
            INSERT INTO kv_state VALUES('secret_git_token','test-global','t');
            INSERT INTO kv_state VALUES('encryption_key','0000000000000000000000000000000000000000000000000000000000000000','t');").unwrap();
        let selected = || {
            root_secret(&conn, "secret_git_token", "retained", SecretLookup::Root)
                .unwrap()
                .unwrap()
        };
        let digest = || network_context(&conn, None, Some(&selected()), None).unwrap();
        let global = digest();
        assert_eq!(selected().value, "test-global");
        conn.execute_batch(
            "INSERT INTO kv_state VALUES('secret_git_token_retained','test-global','t')",
        )
        .unwrap();
        assert_ne!(global, digest());
        // In a site review a branch pair inherits the nearest ancestor's
        // key. An empty key is no key, as in the installed release: the
        // lookup falls through to the next ancestor, then the installation.
        let site = |id| {
            root_secret(&conn, "secret_git_token", id, SecretLookup::Inherited)
                .unwrap()
                .unwrap()
        };
        assert_eq!(site("grandchild").key, "secret_git_token_retained");
        conn.execute_batch(
            "INSERT INTO kv_state VALUES('secret_git_token_child','test-child','t')",
        )
        .unwrap();
        assert_eq!(site("grandchild").value, "test-child");
        assert_eq!(site("retained").key, "secret_git_token_retained");
        conn.execute_batch(
            "UPDATE kv_state SET value='' WHERE key='secret_git_token_child';
             INSERT INTO kv_state VALUES('secret_git_token_grandchild','','t')",
        )
        .unwrap();
        assert_eq!(site("grandchild").key, "secret_git_token_retained");
        assert_eq!(site("child").key, "secret_git_token_retained");
        // The single-pair workflow reads the pair's own key or the
        // installation's, never an ancestor's.
        let single = |id| root_secret(&conn, "secret_git_token", id, SecretLookup::Root);
        assert_eq!(single("unkeyed").unwrap().unwrap().key, "secret_git_token");
        assert!(single("child").is_err());
        let scoped = digest();
        conn.execute_batch(
            "UPDATE kv_state SET updated_at='u' WHERE key='secret_git_token_retained'",
        )
        .unwrap();
        assert_ne!(scoped, digest());
        let time = digest();
        conn.execute_batch(
            "UPDATE kv_state SET value='test-rotation' WHERE key='secret_git_token_retained'",
        )
        .unwrap();
        assert_ne!(time, digest());
        conn.execute_batch("UPDATE kv_state SET value='' WHERE key='secret_git_token_retained'")
            .unwrap();
        assert!(single("retained").is_err());
        // With every key of the chain empty the site review uses the
        // installation key, and nothing when that is empty too.
        assert_eq!(site("grandchild").key, "secret_git_token");
        conn.execute_batch("UPDATE kv_state SET value='' WHERE key='secret_git_token'")
            .unwrap();
        assert!(root_secret(
            &conn,
            "secret_git_token",
            "grandchild",
            SecretLookup::Inherited
        )
        .unwrap()
        .is_none());
    }
}
