//! LDAP authentication support.
//!
//! When configured, users can authenticate against a corporate LDAP/Active Directory
//! server. On first login, a local user account is auto-provisioned from LDAP attributes.

use ldap3::{LdapConnAsync, LdapConnSettings, Scope, SearchEntry};
use native_tls::TlsConnector;
use serde::{Deserialize, Serialize};
use tracing::debug;

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

/// LDAP server configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LdapConfig {
    /// LDAP server URL (e.g. "ldaps://ldap.example.com:3269").
    pub url: String,
    /// Base DN for user searches (e.g. "dc=corp,dc=example,dc=com").
    pub base_dn: String,
    /// Search filter template. `{0}` is replaced with the username.
    pub search_filter: String,
    /// LDAP attribute containing the user's display name.
    pub display_name_attr: String,
    /// LDAP attribute containing the user's email address.
    pub email_attr: String,
    /// LDAP attribute containing group membership.
    pub group_attr: String,
    /// Optional service account DN used to search for users.
    pub bind_dn: Option<String>,
    /// Optional service account password.
    pub bind_password: Option<String>,
    /// Whether to verify TLS certificates (default: true).
    #[serde(default = "default_tls_verify")]
    pub tls_verify: bool,
}

fn default_tls_verify() -> bool {
    true
}

/// Escape special characters in an LDAP filter value per RFC 4515.
pub fn escape_ldap_filter_value(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for c in input.chars() {
        match c {
            '\\' => escaped.push_str("\\5c"),
            '*' => escaped.push_str("\\2a"),
            '(' => escaped.push_str("\\28"),
            ')' => escaped.push_str("\\29"),
            '\0' => escaped.push_str("\\00"),
            _ => escaped.push(c),
        }
    }
    escaped
}

/// A user record returned after successful LDAP authentication.
#[derive(Debug, Clone)]
pub struct LdapUser {
    pub username: String,
    pub display_name: String,
    pub email: String,
    pub groups: Vec<String>,
    /// Every attribute where a value had to be picked among several, or
    /// made up because the directory had none. Empty for an ordinary entry.
    pub choices: Vec<AttributeChoice>,
    /// The entry's own names: the values of the attribute the search filter
    /// compares with the typed name (`uid` for `(uid={0})`). They can differ
    /// from the typed name when the filter also matches an alias. Empty when
    /// the filter names no such attribute or the entry has no value.
    pub directory_names: Vec<String>,
}

/// What is already known locally when a directory entry is read: the stored
/// account's values and the configured identity email domain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttributeContext {
    /// The local account name: the stored row's name, or the lower-cased
    /// login name for an account that does not exist yet. The fallback email
    /// is built from it. Empty means the name passed to `authenticate`.
    pub local_username: String,
    /// Email of the stored local account, if there is one.
    pub stored_email: Option<String>,
    /// Display name of the stored local account, if there is one.
    pub stored_display_name: Option<String>,
    /// `[identity] email_domain`, the domain commit attribution falls back to.
    pub email_domain: Option<String>,
}

/// Why a value was used for an attribute that had several values or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChoiceReason {
    /// Several values; the stored value is still one of them and was kept.
    KeptStored,
    /// Several values; the lowest by case-insensitive ordering was taken.
    LowestValue,
    /// No value; `username@email_domain` was used.
    DomainFallback,
    /// No value and no domain; the stored value was kept.
    KeptStoredMissing,
    /// No value, no domain and nothing stored; the email is empty.
    Empty,
    /// No value; the username was used.
    Username,
}

impl ChoiceReason {
    /// Stable name used in audit entries.
    pub fn as_str(self) -> &'static str {
        match self {
            ChoiceReason::KeptStored => "kept_stored",
            ChoiceReason::LowestValue => "lowest_value",
            ChoiceReason::DomainFallback => "email_domain_fallback",
            ChoiceReason::KeptStoredMissing => "kept_stored_missing",
            ChoiceReason::Empty => "empty",
            ChoiceReason::Username => "username",
        }
    }
}

/// One decision taken by [`select_attributes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttributeChoice {
    /// `"email"` or `"display_name"`.
    pub attribute: &'static str,
    /// How many usable values the directory entry had (0, or 2 and more).
    pub values: usize,
    /// The value used.
    pub chosen: String,
    pub reason: ChoiceReason,
}

/// The outcome of [`select_attributes`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedAttributes {
    pub display_name: String,
    pub email: String,
    pub groups: Vec<String>,
    pub choices: Vec<AttributeChoice>,
}

/// Values of one attribute with blanks removed.
fn usable(values: &[String]) -> Vec<&str> {
    values
        .iter()
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
        .collect()
}

fn same_ignoring_case(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The value [`select_value`] picked for one attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedValue {
    pub value: String,
    /// How many usable values the attribute had. More than one means the
    /// value was a choice.
    pub count: usize,
    /// The stored value was among several and was kept.
    pub kept_stored: bool,
}

/// Pick one value of a directory attribute that may hold several.
///
/// One value is used as it is. Among several, the stored value wins while it
/// is still one of them (compared without case); otherwise the lowest value
/// by case-insensitive ordering is taken, so the result does not depend on
/// the order the server returns them in. `None` means the entry had no
/// usable value (blank values do not count).
pub fn select_value(values: &[String], stored: Option<&str>) -> Option<SelectedValue> {
    let values = usable(values);
    let count = values.len();
    if count > 1 {
        if let Some(stored) = stored.map(str::trim).filter(|s| !s.is_empty()) {
            if values.iter().any(|v| same_ignoring_case(v, stored)) {
                return Some(SelectedValue {
                    value: stored.to_string(),
                    count,
                    kept_stored: true,
                });
            }
        }
    }
    let lowest = values
        .iter()
        .min_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)))?;
    Some(SelectedValue {
        value: lowest.to_string(),
        count,
        kept_stored: false,
    })
}

fn choice_among_several(attribute: &'static str, selected: &SelectedValue) -> AttributeChoice {
    AttributeChoice {
        attribute,
        values: selected.count,
        chosen: selected.value.clone(),
        reason: if selected.kept_stored {
            ChoiceReason::KeptStored
        } else {
            ChoiceReason::LowestValue
        },
    }
}

/// Turn the attribute values of one directory entry into the values stored
/// for the local account. Every path of [`LdapConfig::authenticate`] goes
/// through this function, so they agree.
///
/// * Email, several values: the stored email while it is still one of them,
///   otherwise the lowest value by case-insensitive ordering.
/// * Email, no value: `username@email_domain` when a domain is configured,
///   otherwise the stored email, otherwise empty. A stored email is never
///   replaced by an empty one.
/// * Display name: the same rule for several values; none means the username.
/// * Groups: passed through; none means an empty list.
pub fn select_attributes(
    username: &str,
    display_names: &[String],
    mails: &[String],
    groups: &[String],
    context: &AttributeContext,
) -> SelectedAttributes {
    let mut choices = Vec::new();

    let stored_email = context
        .stored_email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let email = match select_value(mails, stored_email) {
        Some(selected) => {
            if selected.count > 1 {
                choices.push(choice_among_several("email", &selected));
            }
            selected.value
        }
        None => {
            let domain = context
                .email_domain
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty());
            let (value, reason) = match (domain, stored_email) {
                (Some(domain), _) => (
                    format!("{}@{}", username, domain),
                    ChoiceReason::DomainFallback,
                ),
                (None, Some(stored)) => (stored.to_string(), ChoiceReason::KeptStoredMissing),
                (None, None) => (String::new(), ChoiceReason::Empty),
            };
            choices.push(AttributeChoice {
                attribute: "email",
                values: 0,
                chosen: value.clone(),
                reason,
            });
            value
        }
    };

    let display_name = match select_value(display_names, context.stored_display_name.as_deref()) {
        Some(selected) => {
            if selected.count > 1 {
                choices.push(choice_among_several("display_name", &selected));
            }
            selected.value
        }
        None => {
            choices.push(AttributeChoice {
                attribute: "display_name",
                values: 0,
                chosen: username.to_string(),
                reason: ChoiceReason::Username,
            });
            username.to_string()
        }
    };

    SelectedAttributes {
        display_name,
        email,
        groups: usable(groups).into_iter().map(str::to_string).collect(),
        choices,
    }
}

/// Errors from LDAP operations.
#[derive(Debug, thiserror::Error)]
pub enum LdapAuthError {
    #[error("LDAP connection failed: {0}")]
    ConnectionFailed(String),

    #[error("LDAP bind failed: {0}")]
    BindFailed(String),

    #[error("LDAP search failed: {0}")]
    SearchFailed(String),

    #[error("user not found in LDAP")]
    UserNotFound,

    /// The directory has an entry for the name and refused its password.
    #[error("invalid credentials")]
    InvalidCredentials {
        /// The entry's own names, as [`LdapUser::directory_names`].
        directory_names: Vec<String>,
    },

    /// The directory refused a bind made from the name alone (no service
    /// account searched first). A wrong password and a name the directory
    /// does not have get this same answer.
    #[error("the directory rejected the name or the password")]
    NameOrPasswordRejected,

    /// The directory has an entry for the name, and the bind as that entry
    /// or the read of it afterwards did not complete.
    #[error("LDAP sign-in as a known user failed: {0}")]
    KnownUserBindFailed(String),

    #[error("LDAP error: {0}")]
    Other(String),
}

// ---------------------------------------------------------------------------
// Implementation
// ---------------------------------------------------------------------------

/// The values of an attribute. Attribute names are case-insensitive in LDAP,
/// and a server may return another spelling than the configured one.
fn attribute_values(
    attrs: &std::collections::HashMap<String, Vec<String>>,
    name: &str,
) -> Option<Vec<String>> {
    attrs.get(name).cloned().or_else(|| {
        attrs
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, values)| values.clone())
    })
}

impl LdapUser {
    /// Build the authenticated user from the raw values of its directory
    /// entry. `username` is the name typed at login; the fallback email uses
    /// `context.local_username` when that is set.
    pub fn from_values(
        username: &str,
        display_names: &[String],
        mails: &[String],
        groups: &[String],
        context: &AttributeContext,
    ) -> Self {
        let local = if context.local_username.is_empty() {
            username
        } else {
            context.local_username.as_str()
        };
        let selected = select_attributes(local, display_names, mails, groups, context);
        LdapUser {
            username: username.to_string(),
            display_name: selected.display_name,
            email: selected.email,
            groups: selected.groups,
            choices: selected.choices,
            directory_names: Vec::new(),
        }
    }
}

impl LdapConfig {
    /// Authenticate a user via LDAP bind.
    ///
    /// 1. Connect to the LDAP server.
    /// 2. If `bind_dn` is set, bind as service account and search for the user DN.
    /// 3. Otherwise, construct a DN from the username and base DN.
    /// 4. Rebind with the user's DN and password to verify credentials.
    /// 5. Search for the user's attributes.
    /// 6. Return an `LdapUser` on success, its attributes picked by
    ///    [`select_attributes`] with what `context` says is stored locally.
    pub async fn authenticate(
        &self,
        username: &str,
        password: &str,
        context: &AttributeContext,
    ) -> Result<LdapUser, LdapAuthError> {
        // A simple bind with a name and an empty password is an
        // unauthenticated bind (RFC 4513 section 5.1.2), which many servers
        // answer with success. It proves nothing, so it is never sent.
        // The directory is not asked, so nothing is learned about the name.
        if password.is_empty() {
            return Err(LdapAuthError::NameOrPasswordRejected);
        }

        // Build connection settings — optionally accept self-signed certificates.
        let mut tls_builder = TlsConnector::builder();
        if !self.tls_verify {
            tls_builder.danger_accept_invalid_certs(true);
            tls_builder.danger_accept_invalid_hostnames(true);
        }
        let tls_connector = tls_builder
            .build()
            .map_err(|e| LdapAuthError::ConnectionFailed(format!("TLS setup failed: {}", e)))?;
        let settings = LdapConnSettings::new().set_connector(tls_connector);
        let (conn, mut ldap) = LdapConnAsync::with_settings(settings, &self.url)
            .await
            .map_err(|e| LdapAuthError::ConnectionFailed(e.to_string()))?;

        // Drive the connection in the background.
        ldap3::drive!(conn);

        // Build the search filter by replacing `{0}` with the escaped username.
        let escaped_username = escape_ldap_filter_value(username);
        let search_filter = self.search_filter.replace("{0}", &escaped_username);

        // The attribute that holds the entry's own name.
        let name_attribute = self.name_attribute();

        // Step 1: Find the user DN.
        let (user_dn, directory_names) = if let (Some(bind_dn), Some(bind_pw)) =
            (self.bind_dn.as_deref(), self.bind_password.as_deref())
        {
            // Bind as service account first.
            ldap.simple_bind(bind_dn, bind_pw)
                .await
                .map_err(|e| LdapAuthError::BindFailed(format!("service account bind: {}", e)))?
                .success()
                .map_err(|e| {
                    LdapAuthError::BindFailed(format!("service account bind rejected: {}", e))
                })?;

            debug!(
                "LDAP: bound as service account, searching for user '{}'",
                username
            );

            let (entries, _result) = ldap
                .search(
                    &self.base_dn,
                    Scope::Subtree,
                    &search_filter,
                    vec![name_attribute.as_deref().unwrap_or("dn")],
                )
                .await
                .map_err(|e| LdapAuthError::SearchFailed(e.to_string()))?
                .success()
                .map_err(|e| LdapAuthError::SearchFailed(e.to_string()))?;

            if entries.is_empty() {
                return Err(LdapAuthError::UserNotFound);
            }

            let entry = SearchEntry::construct(entries.into_iter().next().unwrap());
            let names = self.directory_names(Some(&entry));
            (entry.dn, names)
        } else {
            // No service account — try common AD bind formats.
            // AD supports UPN (user@domain), DOMAIN\user, and DN-based bind.
            // Extract domain from base_dn: dc=mgc,dc=mentorg,dc=com → mgc.mentorg.com
            let domain = self
                .base_dn
                .split(',')
                .filter_map(|part| {
                    part.trim()
                        .strip_prefix("dc=")
                        .or_else(|| part.trim().strip_prefix("DC="))
                })
                .collect::<Vec<_>>()
                .join(".");

            // Try UPN format first (most common for AD): user@domain
            let upn = format!("{}@{}", username, domain);
            debug!("LDAP: trying UPN bind: {}", upn);

            let bind_result = ldap
                .simple_bind(&upn, password)
                .await
                .map_err(|e| LdapAuthError::BindFailed(e.to_string()))?;

            if bind_result.rc == 0 {
                // UPN bind succeeded — now search for user attributes
                let (entries, _) = ldap
                    .search(
                        &self.base_dn,
                        Scope::Subtree,
                        &search_filter,
                        self.entry_attributes(),
                    )
                    .await
                    .map_err(|e| LdapAuthError::SearchFailed(e.to_string()))?
                    .success()
                    .map_err(|e| LdapAuthError::SearchFailed(e.to_string()))?;

                // Auth succeeded but no entry in the search means an entry
                // with no attributes: the same fallbacks apply.
                let entry = entries.into_iter().next().map(SearchEntry::construct);
                let _ = ldap.unbind().await;
                return Ok(self.user_from_entry(username, entry.as_ref(), context));
            }

            // UPN failed — try DOMAIN\user format
            let netbios = domain.split('.').next().unwrap_or("DOMAIN").to_uppercase();
            let domain_user = format!("{}\\{}", netbios, username);
            debug!(
                "LDAP: UPN failed (rc={}), trying DOMAIN\\user: {}",
                bind_result.rc, domain_user
            );

            // Need a fresh connection for the retry
            drop(ldap);
            let mut tls_builder2 = TlsConnector::builder();
            if !self.tls_verify {
                tls_builder2.danger_accept_invalid_certs(true);
                tls_builder2.danger_accept_invalid_hostnames(true);
            }
            let tls_connector2 = tls_builder2
                .build()
                .map_err(|e| LdapAuthError::ConnectionFailed(format!("TLS: {}", e)))?;
            let settings2 = LdapConnSettings::new().set_connector(tls_connector2);
            let (conn2, mut ldap2) = LdapConnAsync::with_settings(settings2, &self.url)
                .await
                .map_err(|e| LdapAuthError::ConnectionFailed(e.to_string()))?;
            ldap3::drive!(conn2);

            let bind_result2 = ldap2
                .simple_bind(&domain_user, password)
                .await
                .map_err(|e| LdapAuthError::BindFailed(e.to_string()))?;

            if bind_result2.rc != 0 {
                // Neither bind form says whether the directory has the name.
                return Err(LdapAuthError::NameOrPasswordRejected);
            }

            // DOMAIN\user bind succeeded — search for attributes
            let search_filter2 = self.search_filter.replace("{0}", &escaped_username);
            let (entries, _) = ldap2
                .search(
                    &self.base_dn,
                    Scope::Subtree,
                    &search_filter2,
                    self.entry_attributes(),
                )
                .await
                .map_err(|e| LdapAuthError::SearchFailed(e.to_string()))?
                .success()
                .map_err(|e| LdapAuthError::SearchFailed(e.to_string()))?;

            let entry = entries.into_iter().next().map(SearchEntry::construct);
            let _ = ldap2.unbind().await;
            return Ok(self.user_from_entry(username, entry.as_ref(), context));
        };

        debug!("LDAP: attempting bind for user DN '{}'", user_dn);

        // Step 2: Bind as the user to verify credentials (service account path).
        // From here on the directory is known to have the user, so no
        // failure may be read as "the directory does not know this name".
        let bind_result = ldap
            .simple_bind(&user_dn, password)
            .await
            .map_err(|e| LdapAuthError::KnownUserBindFailed(e.to_string()))?;

        if bind_result.rc != 0 {
            debug!("LDAP: user bind failed with rc={}", bind_result.rc);
            return Err(LdapAuthError::InvalidCredentials { directory_names });
        }

        // Step 3: Search for user attributes.
        let (entries, _result) = ldap
            .search(
                &self.base_dn,
                Scope::Subtree,
                &search_filter,
                self.entry_attributes(),
            )
            .await
            .map_err(|e| LdapAuthError::KnownUserBindFailed(format!("attribute search: {}", e)))?
            .success()
            .map_err(|e| LdapAuthError::KnownUserBindFailed(format!("attribute search: {}", e)))?;

        let _ = ldap.unbind().await;

        if entries.is_empty() {
            // The service account found the entry a moment ago.
            return Err(LdapAuthError::KnownUserBindFailed(
                "the user cannot read its own entry".into(),
            ));
        }

        let entry = SearchEntry::construct(entries.into_iter().next().unwrap());
        Ok(self.user_from_entry(username, Some(&entry), context))
    }

    /// The attribute the search filter compares with the typed name: the
    /// first `(<attribute>={0})` in it. `uid` for `(uid={0})`,
    /// `sAMAccountName` for `(&(objectClass=user)(sAMAccountName={0}))`.
    pub fn name_attribute(&self) -> Option<String> {
        let at = self.search_filter.find("={0})")?;
        let start = self.search_filter[..at].rfind('(')? + 1;
        let name = self.search_filter[start..at].trim();
        (!name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == ';'))
        .then(|| name.to_string())
    }

    /// The attributes read from a signed-in user's entry.
    fn entry_attributes(&self) -> Vec<String> {
        let mut attributes = vec![
            self.display_name_attr.clone(),
            self.email_attr.clone(),
            self.group_attr.clone(),
        ];
        attributes.extend(self.name_attribute());
        attributes
    }

    /// The entry's own names ([`LdapUser::directory_names`]).
    fn directory_names(&self, entry: Option<&SearchEntry>) -> Vec<String> {
        self.name_attribute()
            .and_then(|name| entry.and_then(|e| attribute_values(&e.attrs, &name)))
            .unwrap_or_default()
            .into_iter()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .collect()
    }

    /// True when a service account is configured, so the user's entry is
    /// searched for before the user's password is sent. Only then can the
    /// directory tell an unknown name from a wrong password.
    pub fn searches_before_bind(&self) -> bool {
        self.bind_dn.is_some() && self.bind_password.is_some()
    }

    /// Build the user from one directory entry (or from none, when the bind
    /// succeeded but the search returned nothing) through
    /// [`select_attributes`].
    fn user_from_entry(
        &self,
        username: &str,
        entry: Option<&SearchEntry>,
        context: &AttributeContext,
    ) -> LdapUser {
        let values = |attr: &str| -> Vec<String> {
            entry
                .and_then(|e| attribute_values(&e.attrs, attr))
                .unwrap_or_default()
        };
        let mut user = LdapUser::from_values(
            username,
            &values(&self.display_name_attr),
            &values(&self.email_attr),
            &values(&self.group_attr),
            context,
        );
        user.directory_names = self.directory_names(entry);
        user
    }

    /// Test LDAP connectivity by attempting a bind (service account or anonymous).
    pub async fn test_connection(&self) -> Result<String, LdapAuthError> {
        let settings = LdapConnSettings::new();
        let (conn, mut ldap) = LdapConnAsync::with_settings(settings, &self.url)
            .await
            .map_err(|e| LdapAuthError::ConnectionFailed(e.to_string()))?;

        ldap3::drive!(conn);

        if let (Some(bind_dn), Some(bind_pw)) =
            (self.bind_dn.as_deref(), self.bind_password.as_deref())
        {
            ldap.simple_bind(bind_dn, bind_pw)
                .await
                .map_err(|e| LdapAuthError::BindFailed(format!("service account bind: {}", e)))?
                .success()
                .map_err(|e| {
                    LdapAuthError::BindFailed(format!("service account bind rejected: {}", e))
                })?;
        }

        let _ = ldap.unbind().await;

        Ok("LDAP connection successful".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_empty_password_is_refused_without_contacting_the_directory() {
        // Nothing listens here; reaching the network would be a connection
        // error, not a rejection.
        for (bind_dn, bind_password) in [
            (None, None),
            (
                Some("cn=svc,dc=example,dc=com".to_string()),
                Some("s".to_string()),
            ),
        ] {
            let config = LdapConfig {
                url: "ldap://127.0.0.1:1".into(),
                base_dn: "dc=example,dc=com".into(),
                search_filter: "(uid={0})".into(),
                display_name_attr: "cn".into(),
                email_attr: "mail".into(),
                group_attr: "memberOf".into(),
                bind_dn,
                bind_password,
                tls_verify: true,
            };
            let result = config
                .authenticate("alice", "", &AttributeContext::default())
                .await;
            assert!(
                matches!(result, Err(LdapAuthError::NameOrPasswordRejected)),
                "got {result:?}"
            );
        }
    }

    #[test]
    fn the_name_attribute_is_the_first_one_the_filter_compares_with_the_typed_name() {
        let config = |filter: &str| LdapConfig {
            url: String::new(),
            base_dn: String::new(),
            search_filter: filter.into(),
            display_name_attr: "cn".into(),
            email_attr: "mail".into(),
            group_attr: "memberOf".into(),
            bind_dn: None,
            bind_password: None,
            tls_verify: true,
        };
        let name = |filter: &str| config(filter).name_attribute();
        assert_eq!(name("(uid={0})").as_deref(), Some("uid"));
        assert_eq!(
            name("(&(objectClass=user)(sAMAccountName={0}))").as_deref(),
            Some("sAMAccountName")
        );
        assert_eq!(name("(|(uid={0})(mail={0}))").as_deref(), Some("uid"));
        assert_eq!(name("(objectClass=person)"), None);
        assert_eq!(name("(cn=*{0}*)"), None);
        assert_eq!(
            config("(uid={0})").entry_attributes(),
            strings(&["cn", "mail", "memberOf", "uid"])
        );
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| v.to_string()).collect()
    }

    fn context(
        stored_email: Option<&str>,
        stored_display_name: Option<&str>,
        email_domain: Option<&str>,
    ) -> AttributeContext {
        AttributeContext {
            local_username: String::new(),
            stored_email: stored_email.map(str::to_string),
            stored_display_name: stored_display_name.map(str::to_string),
            email_domain: email_domain.map(str::to_string),
        }
    }

    fn select(
        display_names: &[&str],
        mails: &[&str],
        groups: &[&str],
        context: &AttributeContext,
    ) -> SelectedAttributes {
        select_attributes(
            "twomail",
            &strings(display_names),
            &strings(mails),
            &strings(groups),
            context,
        )
    }

    #[test]
    fn two_mail_values_give_the_same_email_in_either_server_order() {
        let none = context(None, None, Some("example.com"));
        let forward = select(
            &["Two Mail"],
            &["b@example.com", "A@example.com"],
            &[],
            &none,
        );
        let reverse = select(
            &["Two Mail"],
            &["A@example.com", "b@example.com"],
            &[],
            &none,
        );
        assert_eq!(forward.email, "A@example.com");
        assert_eq!(reverse.email, forward.email);
        assert_eq!(
            forward.choices,
            vec![AttributeChoice {
                attribute: "email",
                values: 2,
                chosen: "A@example.com".into(),
                reason: ChoiceReason::LowestValue,
            }]
        );
        assert_eq!(reverse.choices, forward.choices);
    }

    #[test]
    fn a_stored_email_still_in_the_directory_is_kept() {
        let stored = context(Some("B@Example.com"), None, None);
        for mails in [
            ["a@example.com", "b@example.com"],
            ["b@example.com", "a@example.com"],
        ] {
            let selected = select(&["Two Mail"], &mails, &[], &stored);
            assert_eq!(selected.email, "B@Example.com");
            assert_eq!(selected.choices.len(), 1);
            assert_eq!(selected.choices[0].reason, ChoiceReason::KeptStored);
            assert_eq!(selected.choices[0].values, 2);
        }
    }

    #[test]
    fn a_stored_email_no_longer_in_the_directory_gives_way_to_the_lowest_value() {
        let stored = context(Some("old@example.com"), None, None);
        let selected = select(
            &["Two Mail"],
            &["c@example.com", "b@example.com"],
            &[],
            &stored,
        );
        assert_eq!(selected.email, "b@example.com");
        assert_eq!(selected.choices[0].reason, ChoiceReason::LowestValue);
    }

    #[test]
    fn a_single_mail_value_replaces_the_stored_email_without_a_choice() {
        let stored = context(Some("old@example.com"), Some("Old Name"), None);
        let selected = select(&["New Name"], &["new@example.com"], &[], &stored);
        assert_eq!(selected.email, "new@example.com");
        assert_eq!(selected.display_name, "New Name");
        assert!(selected.choices.is_empty());
    }

    #[test]
    fn no_mail_with_a_domain_is_the_commit_attribution_address() {
        let selected = select(
            &["No Mail"],
            &[],
            &[],
            &context(None, None, Some("lab.invalid")),
        );
        assert_eq!(selected.email, "twomail@lab.invalid");
        assert_eq!(
            selected.choices,
            vec![AttributeChoice {
                attribute: "email",
                values: 0,
                chosen: "twomail@lab.invalid".into(),
                reason: ChoiceReason::DomainFallback,
            }]
        );
        // Blank values are no values.
        let blank = select(
            &["No Mail"],
            &["", "  "],
            &[],
            &context(None, None, Some("lab.invalid")),
        );
        assert_eq!(blank.email, "twomail@lab.invalid");
    }

    #[test]
    fn no_mail_without_a_domain_is_empty_for_a_new_account() {
        for domain in [None, Some(""), Some("  ")] {
            let selected = select(&["No Mail"], &[], &[], &context(None, None, domain));
            assert_eq!(selected.email, "");
            assert_eq!(selected.choices[0].reason, ChoiceReason::Empty);
        }
    }

    #[test]
    fn no_mail_never_blanks_a_stored_email() {
        let selected = select(
            &["No Mail"],
            &[],
            &[],
            &context(Some("kept@example.com"), None, None),
        );
        assert_eq!(selected.email, "kept@example.com");
        assert_eq!(selected.choices[0].reason, ChoiceReason::KeptStoredMissing);
        // With a domain the fallback address is used, which is not empty either.
        let with_domain = select(
            &["No Mail"],
            &[],
            &[],
            &context(Some("kept@example.com"), None, Some("lab.invalid")),
        );
        assert_eq!(with_domain.email, "twomail@lab.invalid");
    }

    #[test]
    fn display_name_follows_the_same_rule_and_falls_back_to_the_username() {
        let none = context(None, None, None);
        let two = select(&["Zed Name", "alpha Name"], &["a@example.com"], &[], &none);
        assert_eq!(two.display_name, "alpha Name");
        assert_eq!(two.choices[0].attribute, "display_name");
        assert_eq!(two.choices[0].reason, ChoiceReason::LowestValue);

        let kept = select(
            &["alpha Name", "Zed Name"],
            &["a@example.com"],
            &[],
            &context(None, Some("Zed Name"), None),
        );
        assert_eq!(kept.display_name, "Zed Name");
        assert_eq!(kept.choices[0].reason, ChoiceReason::KeptStored);

        let missing = select(
            &[],
            &["a@example.com"],
            &[],
            &context(None, Some("Old"), None),
        );
        assert_eq!(missing.display_name, "twomail");
        assert_eq!(
            missing.choices,
            vec![AttributeChoice {
                attribute: "display_name",
                values: 0,
                chosen: "twomail".into(),
                reason: ChoiceReason::Username,
            }]
        );
    }

    #[test]
    fn groups_pass_through_and_none_is_an_empty_list() {
        let none = context(None, None, None);
        let selected = select(&["N"], &["a@example.com"], &[], &none);
        assert!(selected.groups.is_empty());
        assert!(selected.choices.is_empty());
        let some = select(&["N"], &["a@example.com"], &["cn=b", "cn=a", "cn=b"], &none);
        assert_eq!(some.groups, strings(&["cn=b", "cn=a", "cn=b"]));
        assert!(some.choices.is_empty());
    }

    #[test]
    fn the_fallback_email_uses_the_local_account_name() {
        let ctx = AttributeContext {
            local_username: "nomail".into(),
            email_domain: Some("lab.invalid".into()),
            ..Default::default()
        };
        let user = LdapUser::from_values("NOMAIL", &strings(&["No Mail"]), &[], &[], &ctx);
        assert_eq!(user.username, "NOMAIL");
        assert_eq!(user.email, "nomail@lab.invalid");
        assert_eq!(user.display_name, "No Mail");
    }

    #[test]
    fn attribute_names_match_without_case() {
        let mut attrs = std::collections::HashMap::new();
        attrs.insert("displayName".to_string(), strings(&["A"]));
        assert_eq!(
            attribute_values(&attrs, "displayname"),
            Some(strings(&["A"]))
        );
        assert_eq!(attribute_values(&attrs, "mail"), None);
    }
}
