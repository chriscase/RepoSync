//! Site-level verification of a legacy/team-install database (stub).

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SiteRefusal {
    #[error("svn_branch_replaced")]
    SvnBranchReplaced,
}
