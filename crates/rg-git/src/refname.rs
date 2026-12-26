//! Validation for reference names that cross a Plombir Git trust boundary.
//!
//! gix validates the on-disk ref grammar, but callers also need to distinguish
//! a fully-qualified wire ref from the short branch spelling accepted by REST
//! endpoints. Keeping that distinction here prevents each transport from
//! inventing a slightly different precondition before it reaches gix or git.

use gix::bstr::ByteSlice;

/// Why a caller-supplied Git reference cannot be used by Plombir Git.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RefNameError {
    #[error("refname must be fully qualified under refs/")]
    NotFullyQualified,
    #[error("branch name must be unqualified")]
    QualifiedBranch,
    #[error("branch name must not start with '-'")]
    DashLeadingBranch,
    #[error(
        "a ref name must be at most {} bytes, `refs/heads/` included",
        MAX_REFNAME_BYTES
    )]
    TooLong,
    #[error("invalid refname: {0}")]
    Invalid(String),
}

/// The longest full name a new ref may have.
///
/// A pipeline, a pull request and a release each record a ref in a
/// `VARCHAR(255)` on MySQL. A longer one could be pushed there and was never
/// built, and a pull request from it answered `500`.
pub const MAX_REFNAME_BYTES: usize = 255;

/// Refuse a name too long for a ref that is about to be created. One that
/// already exists can still be read, pushed to and deleted, so this is not part
/// of [`validate_refname`].
pub fn check_new_refname_length(refname: &str) -> Result<(), RefNameError> {
    if refname.len() > MAX_REFNAME_BYTES {
        return Err(RefNameError::TooLong);
    }
    Ok(())
}

/// Validate one complete Git refname received from a protocol client.
///
/// `gix::validate::reference::name` owns Git's byte-level exclusions (`..`,
/// `@{`, control characters, `.lock`, repeated slashes, and the rest). The
/// additional `refs/` requirement keeps pseudo-refs such as `HEAD` out of a
/// receive-pack update, and the branch rule matches `git check-ref-format
/// --branch`: a short branch may not begin with `-` even though the same byte is
/// legal in another component of a general refname.
pub fn validate_refname(refname: &str) -> Result<(), RefNameError> {
    if !refname.starts_with("refs/") {
        return Err(RefNameError::NotFullyQualified);
    }

    gix::validate::reference::name(refname.as_bytes().as_bstr())
        .map_err(|error| RefNameError::Invalid(error.to_string()))?;

    if let Some(branch) = refname.strip_prefix("refs/heads/") {
        if branch.starts_with('-') {
            return Err(RefNameError::DashLeadingBranch);
        }
        gix::validate::reference::branch_name(refname.as_bytes().as_bstr())
            .map_err(|error| RefNameError::Invalid(error.to_string()))?;
    }

    Ok(())
}

/// Whether `refname`, in full, is a branch or a tag: the only refs somebody may
/// name to have built. The others are the server's own
/// ([`crate::ref_advertisement::is_server_owned`]), or nothing a workflow is
/// written for.
pub fn is_branch_or_tag(refname: &str) -> bool {
    refname.starts_with("refs/heads/") || refname.starts_with("refs/tags/")
}

/// Validate the short branch spelling accepted by Plombir Git's REST APIs.
pub fn validate_branch_name(branch: &str) -> Result<(), RefNameError> {
    if branch.starts_with("refs/") {
        return Err(RefNameError::QualifiedBranch);
    }
    validate_refname(&format!("refs/heads/{branch}"))
}

#[cfg(test)]
mod tests {
    use super::{validate_branch_name, validate_refname};

    #[test]
    fn both_ref_boundaries_reject_revspecs_and_ambiguous_branch_spellings() {
        for branch in ["main^", "@{-1}", "refs/heads/-x", "a..b"] {
            assert!(
                validate_branch_name(branch).is_err(),
                "contents branch {branch:?} must be rejected"
            );
        }

        for refname in ["main^", "@{-1}", "refs/heads/-x", "a..b"] {
            assert!(
                validate_refname(refname).is_err(),
                "receive-pack ref {refname:?} must be rejected"
            );
        }
        for refname in ["refs/heads/main^", "refs/heads/@{-1}", "refs/heads/a..b"] {
            assert!(
                validate_refname(refname).is_err(),
                "qualified hostile ref {refname:?} must be rejected"
            );
        }
    }

    #[test]
    fn ordinary_branches_and_non_branch_refs_remain_valid() {
        for branch in ["main", "feature/ref-validation", "release-2026.09"] {
            validate_branch_name(branch).unwrap();
            validate_refname(&format!("refs/heads/{branch}")).unwrap();
        }
        for refname in ["refs/tags/v1.2.3", "refs/notes/review"] {
            validate_refname(refname).unwrap();
        }
    }
}
