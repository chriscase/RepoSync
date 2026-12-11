//! Which password may sign an account in: the directory's or the local one.
//!
//! The rule, decided by the owner: a user the directory knows signs in with
//! the directory password only. A wrong directory password is a refusal; the
//! local password stored under the same name is not tried. Local accounts
//! (the built-in administrator, accounts an administrator created) keep
//! their local password, also while the directory cannot be reached.
//!
//! [`login_route`] is the whole decision. It is pure: the web login handler
//! gathers the three facts and acts on the answer.

use crate::ldap_auth::LdapAuthError;
use crate::models::AuthSource;

/// What the directory said about one sign-in attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LdapOutcome {
    /// The directory was not asked (directory sign-in is off).
    NotAttempted,
    /// The directory accepted the name and password.
    Authenticated,
    /// The directory has an entry for the name and did not accept the
    /// sign-in. Only a configuration that searches with a service account
    /// can say this.
    Rejected,
    /// The directory refused the bind and cannot say whether it has the
    /// name: without a service account the name and password are sent in
    /// one bind, and a wrong password and an unknown name get one answer.
    RejectedNameOrPassword,
    /// The service account searched and the directory has no such name.
    NotFound,
    /// The directory gave no answer about the name: unreachable, timed out,
    /// not configured, or the service account could not bind or search.
    Unavailable,
}

impl LdapOutcome {
    /// Classify the result of [`crate::ldap_auth::LdapConfig::authenticate`].
    pub fn from_result<T>(result: &Result<T, LdapAuthError>) -> Self {
        match result {
            Ok(_) => LdapOutcome::Authenticated,
            Err(
                LdapAuthError::InvalidCredentials { .. } | LdapAuthError::KnownUserBindFailed(_),
            ) => LdapOutcome::Rejected,
            Err(LdapAuthError::NameOrPasswordRejected) => LdapOutcome::RejectedNameOrPassword,
            Err(LdapAuthError::UserNotFound) => LdapOutcome::NotFound,
            Err(
                LdapAuthError::ConnectionFailed(_)
                | LdapAuthError::BindFailed(_)
                | LdapAuthError::SearchFailed(_)
                | LdapAuthError::Other(_),
            ) => LdapOutcome::Unavailable,
        }
    }

    /// Stable name used in audit entries.
    pub fn as_str(self) -> &'static str {
        match self {
            LdapOutcome::NotAttempted => "not_attempted",
            LdapOutcome::Authenticated => "authenticated",
            LdapOutcome::Rejected => "rejected",
            LdapOutcome::RejectedNameOrPassword => "rejected_name_or_password",
            LdapOutcome::NotFound => "not_found",
            LdapOutcome::Unavailable => "unavailable",
        }
    }
}

/// Why a sign-in is refused without looking at the local password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReason {
    /// The directory has the user and did not accept the sign-in.
    DirectoryRejected,
    /// A directory account, and the directory refused the name or password.
    DirectoryAccountRejected,
    /// A directory account the directory no longer has.
    DirectoryAccountNotFound,
    /// A directory account, and the directory gave no answer.
    DirectoryUnavailable,
    /// A directory account, and directory sign-in is switched off.
    DirectorySignInDisabled,
    /// Directory sign-in is on and no local account has this name.
    NoLocalAccount,
}

impl RefusalReason {
    /// Stable name used in audit entries.
    pub fn as_str(self) -> &'static str {
        match self {
            RefusalReason::DirectoryRejected => "directory_rejected",
            RefusalReason::DirectoryAccountRejected => "directory_account_rejected",
            RefusalReason::DirectoryAccountNotFound => "directory_account_not_found",
            RefusalReason::DirectoryUnavailable => "directory_unavailable",
            RefusalReason::DirectorySignInDisabled => "directory_sign_in_disabled",
            RefusalReason::NoLocalAccount => "no_local_account",
        }
    }
}

/// What the login handler does with one sign-in attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginRoute {
    /// The directory accepted the sign-in; the account is a directory one.
    AcceptDirectory,
    /// Refuse with the ordinary bad-password answer. The local password is
    /// not compared.
    Refuse(RefusalReason),
    /// Compare the local password. `fallback` is true when directory sign-in
    /// is on, so a success is a local sign-in beside the directory.
    TryLocal { fallback: bool },
}

/// Decide how one sign-in attempt is handled.
///
/// * `ldap_enabled`: directory sign-in is switched on.
/// * `ldap_outcome`: what the directory said. Ignored while sign-in through
///   the directory is off.
/// * `user_row_source`: the sign-in source of the stored account with this
///   name (found without regard to case), or `None` when there is none.
///
/// | directory            | no account | `local` account | `ldap` account |
/// |----------------------|------------|-----------------|----------------|
/// | off                  | local (fails: nothing stored) | local | refuse |
/// | accepted             | accept     | accept          | accept         |
/// | has user, rejected   | refuse     | refuse          | refuse         |
/// | rejected, name unknowable | refuse | local          | refuse         |
/// | has no such user     | refuse     | local           | refuse         |
/// | no answer            | refuse     | local           | refuse         |
///
/// An `ldap` account never signs in with its stored hash, in any row.
pub fn login_route(
    ldap_enabled: bool,
    ldap_outcome: LdapOutcome,
    user_row_source: Option<AuthSource>,
) -> LoginRoute {
    if !ldap_enabled {
        return match user_row_source {
            Some(AuthSource::Ldap) => LoginRoute::Refuse(RefusalReason::DirectorySignInDisabled),
            Some(AuthSource::Local) | None => LoginRoute::TryLocal { fallback: false },
        };
    }
    match (ldap_outcome, user_row_source) {
        (LdapOutcome::Authenticated, _) => LoginRoute::AcceptDirectory,
        (LdapOutcome::Rejected, _) => LoginRoute::Refuse(RefusalReason::DirectoryRejected),
        (_, None) => LoginRoute::Refuse(RefusalReason::NoLocalAccount),
        (_, Some(AuthSource::Local)) => LoginRoute::TryLocal { fallback: true },
        (LdapOutcome::RejectedNameOrPassword, Some(AuthSource::Ldap)) => {
            LoginRoute::Refuse(RefusalReason::DirectoryAccountRejected)
        }
        (LdapOutcome::NotFound, Some(AuthSource::Ldap)) => {
            LoginRoute::Refuse(RefusalReason::DirectoryAccountNotFound)
        }
        // Enabled without an answer, whatever the caller recorded.
        (LdapOutcome::Unavailable | LdapOutcome::NotAttempted, Some(AuthSource::Ldap)) => {
            LoginRoute::Refuse(RefusalReason::DirectoryUnavailable)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUTCOMES: [LdapOutcome; 6] = [
        LdapOutcome::NotAttempted,
        LdapOutcome::Authenticated,
        LdapOutcome::Rejected,
        LdapOutcome::RejectedNameOrPassword,
        LdapOutcome::NotFound,
        LdapOutcome::Unavailable,
    ];
    const SOURCES: [Option<AuthSource>; 3] =
        [None, Some(AuthSource::Local), Some(AuthSource::Ldap)];

    const LOCAL: LoginRoute = LoginRoute::TryLocal { fallback: false };
    const FALLBACK: LoginRoute = LoginRoute::TryLocal { fallback: true };

    fn refuse(reason: RefusalReason) -> LoginRoute {
        LoginRoute::Refuse(reason)
    }

    /// The whole table, written out: 2 x 6 x 3 combinations.
    fn expected(enabled: bool, outcome: LdapOutcome, source: Option<AuthSource>) -> LoginRoute {
        use AuthSource::{Ldap, Local};
        use LdapOutcome::*;
        match (enabled, outcome, source) {
            // Directory sign-in off: the outcome does not matter.
            (false, _, None) => LOCAL,
            (false, _, Some(Local)) => LOCAL,
            (false, _, Some(Ldap)) => refuse(RefusalReason::DirectorySignInDisabled),

            (true, Authenticated, None) => LoginRoute::AcceptDirectory,
            (true, Authenticated, Some(Local)) => LoginRoute::AcceptDirectory,
            (true, Authenticated, Some(Ldap)) => LoginRoute::AcceptDirectory,

            (true, Rejected, None) => refuse(RefusalReason::DirectoryRejected),
            (true, Rejected, Some(Local)) => refuse(RefusalReason::DirectoryRejected),
            (true, Rejected, Some(Ldap)) => refuse(RefusalReason::DirectoryRejected),

            (true, RejectedNameOrPassword, None) => refuse(RefusalReason::NoLocalAccount),
            (true, RejectedNameOrPassword, Some(Local)) => FALLBACK,
            (true, RejectedNameOrPassword, Some(Ldap)) => {
                refuse(RefusalReason::DirectoryAccountRejected)
            }

            (true, NotFound, None) => refuse(RefusalReason::NoLocalAccount),
            (true, NotFound, Some(Local)) => FALLBACK,
            (true, NotFound, Some(Ldap)) => refuse(RefusalReason::DirectoryAccountNotFound),

            (true, Unavailable, None) => refuse(RefusalReason::NoLocalAccount),
            (true, Unavailable, Some(Local)) => FALLBACK,
            (true, Unavailable, Some(Ldap)) => refuse(RefusalReason::DirectoryUnavailable),

            (true, NotAttempted, None) => refuse(RefusalReason::NoLocalAccount),
            (true, NotAttempted, Some(Local)) => FALLBACK,
            (true, NotAttempted, Some(Ldap)) => refuse(RefusalReason::DirectoryUnavailable),
        }
    }

    #[test]
    fn every_combination_takes_the_route_the_table_names() {
        let mut checked = 0;
        for enabled in [false, true] {
            for outcome in OUTCOMES {
                for source in SOURCES {
                    assert_eq!(
                        login_route(enabled, outcome, source),
                        expected(enabled, outcome, source),
                        "enabled={enabled} outcome={outcome:?} source={source:?}"
                    );
                    checked += 1;
                }
            }
        }
        assert_eq!(checked, 36);
    }

    #[test]
    fn a_user_the_directory_rejected_never_reaches_the_local_password() {
        for source in SOURCES {
            assert_eq!(
                login_route(true, LdapOutcome::Rejected, source),
                refuse(RefusalReason::DirectoryRejected)
            );
        }
    }

    #[test]
    fn a_directory_account_never_reaches_the_local_password() {
        for enabled in [false, true] {
            for outcome in OUTCOMES {
                let route = login_route(enabled, outcome, Some(AuthSource::Ldap));
                assert!(
                    !matches!(route, LoginRoute::TryLocal { .. }),
                    "enabled={enabled} outcome={outcome:?} gave {route:?}"
                );
            }
        }
    }

    #[test]
    fn a_local_account_keeps_its_password_unless_the_directory_has_the_name() {
        for outcome in [
            LdapOutcome::RejectedNameOrPassword,
            LdapOutcome::NotFound,
            LdapOutcome::Unavailable,
        ] {
            assert_eq!(
                login_route(true, outcome, Some(AuthSource::Local)),
                FALLBACK
            );
        }
        assert_eq!(
            login_route(false, LdapOutcome::NotAttempted, Some(AuthSource::Local)),
            LOCAL
        );
    }

    #[test]
    fn only_a_directory_acceptance_signs_in_through_the_directory() {
        for enabled in [false, true] {
            for outcome in OUTCOMES {
                for source in SOURCES {
                    let accepted =
                        login_route(enabled, outcome, source) == LoginRoute::AcceptDirectory;
                    assert_eq!(accepted, enabled && outcome == LdapOutcome::Authenticated);
                }
            }
        }
    }

    #[test]
    fn directory_errors_are_classified_by_what_the_directory_knows() {
        let outcome = |error: LdapAuthError| LdapOutcome::from_result::<()>(&Err(error));
        assert_eq!(
            LdapOutcome::from_result(&Ok(())),
            LdapOutcome::Authenticated
        );
        assert_eq!(
            outcome(LdapAuthError::InvalidCredentials {
                directory_names: vec!["alice".into()]
            }),
            LdapOutcome::Rejected
        );
        assert_eq!(
            outcome(LdapAuthError::KnownUserBindFailed("x".into())),
            LdapOutcome::Rejected
        );
        assert_eq!(
            outcome(LdapAuthError::NameOrPasswordRejected),
            LdapOutcome::RejectedNameOrPassword
        );
        assert_eq!(outcome(LdapAuthError::UserNotFound), LdapOutcome::NotFound);
        for error in [
            LdapAuthError::ConnectionFailed("x".into()),
            LdapAuthError::BindFailed("x".into()),
            LdapAuthError::SearchFailed("x".into()),
            LdapAuthError::Other("x".into()),
        ] {
            assert_eq!(outcome(error), LdapOutcome::Unavailable);
        }
    }
}
