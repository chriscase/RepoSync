//! Identity mapping engine for translating between SVN usernames and Git
//! author identities.
//!
//! The mapping hierarchy is:
//! 1. Explicit TOML mapping file (highest priority)
//! 2. LDAP lookup (if configured)
//! 3. Fallback: derive email from SVN username + email domain

pub mod ldap;
pub mod mapper;
pub mod mapping_file;

pub use mapper::{GitIdentity, IdentityMapper};

/// The literal `Name <email>` from this commit, without signature normalization
/// or mailmap substitution. Only the timestamp and UTC offset are discarded.
pub(crate) fn stored_git_author(
    repo: &git2::Repository,
    oid: git2::Oid,
) -> Result<String, git2::Error> {
    let field = repo.find_commit(oid)?.header_field_bytes("author")?;
    field
        .as_str()
        .and_then(|header| header.rsplitn(3, ' ').nth(2))
        .filter(|identity| identity.ends_with('>') && identity.contains(" <"))
        .map(str::to_owned)
        .ok_or_else(|| git2::Error::from_str("malformed or non-UTF-8 Git author header"))
}
