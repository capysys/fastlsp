//! How far the result of `check` can be relied on.
//!
//! An empty list of diagnostics says nothing by itself: the compiler may not have run yet, the
//! project may not load, or the server may have died. Every result therefore states whether it
//! covers its scope, and only [`CheckStatus::Complete`] allows calling code clean.

use serde::{Deserialize, Serialize};

/// Whether a result covers everything it claims to cover. Later variants are worse.
///
/// Anything that does not state its status counts as partial.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    /// The whole scope was checked in its current state.
    Complete,
    /// Some of the scope was not checked, or not to the end.
    #[default]
    Partial,
    /// The result may describe an earlier state of the files.
    Stale,
    /// Nothing was checked.
    Unavailable,
}

impl CheckStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Stale => "stale",
            Self::Unavailable => "unavailable",
        }
    }
}

/// A status with the reason for everything but [`CheckStatus::Complete`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub status: CheckStatus,
    pub reason: Option<String>,
}

impl Verdict {
    pub fn complete() -> Self {
        Self {
            status: CheckStatus::Complete,
            reason: None,
        }
    }

    pub fn partial(reason: impl Into<String>) -> Self {
        Self::because(CheckStatus::Partial, reason)
    }

    pub fn stale(reason: impl Into<String>) -> Self {
        Self::because(CheckStatus::Stale, reason)
    }

    pub fn unavailable(reason: impl Into<String>) -> Self {
        Self::because(CheckStatus::Unavailable, reason)
    }

    fn because(status: CheckStatus, reason: impl Into<String>) -> Self {
        Self {
            status,
            reason: Some(reason.into()),
        }
    }

    pub fn is_complete(&self) -> bool {
        self.status == CheckStatus::Complete
    }
}

/// What a result is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScopeKind {
    File,
    Directory,
}

/// The files a result is about. Set by the client, which selects them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckScope {
    pub kind: ScopeKind,
    pub path: String,
    /// Source files covered by the result.
    pub files_checked: usize,
    /// Source files that belong to the scope.
    pub files_total: usize,
    /// Cargo package that was compiled to check a file: all of its targets with the default
    /// features, but no other package that uses it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_status_is_never_complete() {
        assert_eq!(CheckStatus::default(), CheckStatus::Partial);
        assert!(!Verdict::partial("why").is_complete());
        let worst = [
            CheckStatus::Stale,
            CheckStatus::Complete,
            CheckStatus::Partial,
        ];
        assert_eq!(worst.into_iter().max(), Some(CheckStatus::Stale));
        assert_eq!(
            serde_json::to_value(CheckStatus::Unavailable).unwrap(),
            "unavailable"
        );
    }
}
