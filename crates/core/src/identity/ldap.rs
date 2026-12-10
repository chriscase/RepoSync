//! LDAP-based identity resolution.
//!
//! Provides [`LdapResolver`] backed by a real `ldap3` client. Each lookup
//! opens a fresh connection, binds with the service-account credentials, runs
//! a scoped search, then unbinds.

use ldap3::{LdapConnAsync, LdapConnSettings, Scope, SearchEntry};

use crate::errors::IdentityError;
use crate::identity::mapper::GitIdentity;
use crate::ldap_auth::{escape_ldap_filter_value, select_value};
use tracing::{debug, info, warn};

/// LDAP resolver for looking up Git <-> SVN identities.
pub struct LdapResolver {
    url: String,
    base_dn: String,
    bind_dn: String,
    bind_password: String,
    /// Tracks whether at least one successful connection has been made.
    connected: bool,
}

impl LdapResolver {
    /// Create a new LDAP resolver.
    ///
    /// Connection is deferred until the first lookup.
    pub fn new(
        url: impl Into<String>,
        base_dn: impl Into<String>,
        bind_dn: impl Into<String>,
        bind_password: impl Into<String>,
    ) -> Self {
        let resolver = Self {
            url: url.into(),
            base_dn: base_dn.into(),
            bind_dn: bind_dn.into(),
            bind_password: bind_password.into(),
            connected: false,
        };
        info!(
            url = %resolver.url,
            base_dn = %resolver.base_dn,
            "created LdapResolver"
        );
        resolver
    }

    /// Open an LDAP connection and bind with the service-account credentials.
    async fn connect(&self) -> Result<ldap3::Ldap, IdentityError> {
        let settings = LdapConnSettings::new();
        let (conn, mut ldap) = LdapConnAsync::with_settings(settings, &self.url)
            .await
            .map_err(|e| IdentityError::LdapError(format!("connection failed: {}", e)))?;
        ldap3::drive!(conn);
        ldap.simple_bind(&self.bind_dn, &self.bind_password)
            .await
            .map_err(|e| IdentityError::LdapError(format!("bind failed: {}", e)))?
            .success()
            .map_err(|e| IdentityError::LdapError(format!("bind rejected: {}", e)))?;
        Ok(ldap)
    }

    /// Look up a Git identity by SVN / LDAP username.
    ///
    /// Searches `(uid={username})` under `base_dn` and returns a
    /// [`GitIdentity`] built from the `cn` and `mail` attributes.
    pub async fn lookup_by_username(
        &mut self,
        username: &str,
    ) -> Result<Option<GitIdentity>, IdentityError> {
        debug!(username, "LDAP lookup by username");
        let mut ldap = self.connect().await?;
        self.connected = true;

        let escaped = escape_ldap_filter_value(username);
        let filter = format!("(uid={})", escaped);

        let (entries, _res) = ldap
            .search(&self.base_dn, Scope::Subtree, &filter, vec!["cn", "mail"])
            .await
            .map_err(|e| IdentityError::LdapError(format!("search failed: {}", e)))?
            .success()
            .map_err(|e| IdentityError::LdapError(format!("search error: {}", e)))?;

        let _ = ldap.unbind().await;

        let entry = match entries.into_iter().next() {
            Some(e) => SearchEntry::construct(e),
            None => return Ok(None),
        };

        let values = |attr: &str| entry.attrs.get(attr).cloned().unwrap_or_default();
        let identity = identity_from_values(username, &values("cn"), &values("mail"));
        debug!(username, identity = ?identity, "LDAP resolved identity");
        Ok(identity)
    }

    /// Reverse lookup: find an SVN username by Git email.
    ///
    /// Searches `(mail={email})` under `base_dn` and returns the `uid`
    /// attribute of the matching entry. When several entries carry the
    /// address the answer is `None`, so the caller's fallback applies.
    pub async fn lookup_by_email(&mut self, email: &str) -> Result<Option<String>, IdentityError> {
        debug!(email, "LDAP reverse lookup by email");
        let mut ldap = self.connect().await?;
        self.connected = true;

        let escaped = escape_ldap_filter_value(email);
        let filter = format!("(mail={})", escaped);

        let (entries, _res) = ldap
            .search(&self.base_dn, Scope::Subtree, &filter, vec!["uid"])
            .await
            .map_err(|e| IdentityError::LdapError(format!("search failed: {}", e)))?
            .success()
            .map_err(|e| IdentityError::LdapError(format!("search error: {}", e)))?;

        let _ = ldap.unbind().await;

        let uids: Vec<Vec<String>> = entries
            .into_iter()
            .map(|e| {
                SearchEntry::construct(e)
                    .attrs
                    .remove("uid")
                    .unwrap_or_default()
            })
            .collect();
        let uid = uid_from_entries(email, &uids);

        debug!(email, uid = ?uid, "LDAP resolved uid");
        Ok(uid)
    }

    /// Return whether at least one successful connection has been made.
    pub fn is_connected(&self) -> bool {
        self.connected
    }
}

/// The Git identity of one directory entry.
///
/// A `mail` with several values gives the lowest by case-insensitive
/// ordering, the value a first web login records for the same entry. An entry
/// without `mail` gives `None`, so the mapper's `email_domain` fallback
/// applies. `cn` follows the same rule and falls back to the username.
fn identity_from_values(username: &str, cns: &[String], mails: &[String]) -> Option<GitIdentity> {
    let email = select_value(mails, None)?.value;
    let name = select_value(cns, None)
        .map(|selected| selected.value)
        .unwrap_or_else(|| username.to_string());
    Some(GitIdentity { name, email })
}

/// The username for an email, given the `uid` values of every entry the
/// directory returned for it. One entry names the user. Several entries are
/// ambiguous: no one is named and a warning is logged.
fn uid_from_entries(email: &str, uids_per_entry: &[Vec<String>]) -> Option<String> {
    match uids_per_entry {
        [] => None,
        [uids] => select_value(uids, None).map(|selected| selected.value),
        several => {
            warn!(
                email,
                entries = several.len(),
                "several directory entries share this email; LDAP reverse lookup names no one"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    #[test]
    fn reverse_lookup_with_several_entries_names_no_one() {
        let one = [strings(&["dupmail-a"])];
        assert_eq!(
            uid_from_entries("ambiguous@lab.invalid", &one),
            Some("dupmail-a".to_string())
        );
        let two = [strings(&["dupmail-a"]), strings(&["dupmail-b"])];
        assert_eq!(uid_from_entries("ambiguous@lab.invalid", &two), None);
        let reversed = [strings(&["dupmail-b"]), strings(&["dupmail-a"])];
        assert_eq!(uid_from_entries("ambiguous@lab.invalid", &reversed), None);
        assert_eq!(uid_from_entries("nobody@lab.invalid", &[]), None);
        // One entry without a uid names no one either.
        assert_eq!(uid_from_entries("x@lab.invalid", &[vec![]]), None);
    }

    #[test]
    fn forward_lookup_picks_one_mail_whatever_the_server_order() {
        let forward = identity_from_values(
            "twomail",
            &strings(&["Two Mail"]),
            &strings(&["twomail.b@lab.invalid", "twomail.a@lab.invalid"]),
        );
        let reverse = identity_from_values(
            "twomail",
            &strings(&["Two Mail"]),
            &strings(&["twomail.a@lab.invalid", "twomail.b@lab.invalid"]),
        );
        assert_eq!(
            forward,
            Some(GitIdentity {
                name: "Two Mail".into(),
                email: "twomail.a@lab.invalid".into(),
            })
        );
        assert_eq!(forward, reverse);
    }

    #[test]
    fn forward_lookup_without_mail_leaves_the_fallback_to_the_mapper() {
        assert_eq!(
            identity_from_values("nomail", &strings(&["No Mail"]), &[]),
            None
        );
        assert_eq!(
            identity_from_values("u", &[], &strings(&["u@lab.invalid"])),
            Some(GitIdentity {
                name: "u".into(),
                email: "u@lab.invalid".into(),
            })
        );
    }

    #[test]
    fn test_resolver_construction() {
        let resolver = LdapResolver::new(
            "ldap://ldap.example.com",
            "dc=example,dc=com",
            "cn=admin,dc=example,dc=com",
            "password",
        );
        assert!(!resolver.is_connected());
    }
}
