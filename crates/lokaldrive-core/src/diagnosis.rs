//! Why an item does not go to Drive or come from it, and what this stops.

use crate::api::RemoteCause;
use crate::api::RemoteError;

/// The failures of one item, while the others pass, before it is given up.
pub(crate) const MAX_ATTEMPTS: u32 = 8;

/// Why a job failed. Each client has its own text for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FailureReason {
    /// The account has no right to do this.
    AccessDenied,
    /// Another device changes the item at the same time.
    ChangedMeanwhile,
    /// Drive has a problem, or refuses this request.
    DriveError,
    /// The account has no space.
    DriveFull,
    /// The folder on Drive has too many items, or is too deep.
    FolderLimit,
    /// The content on this device cannot be read or written.
    LocalFile,
    /// The database of this device gives an error.
    LocalState,
    /// The Google login does not work.
    Login,
    Network,
    /// Drive asks to slow down.
    RateLimited,
}

impl FailureReason {
    /// The name in the database.
    #[must_use = "it only gives the name"]
    pub const fn code(self) -> &'static str {
        match self {
            Self::AccessDenied => return "access_denied",
            Self::ChangedMeanwhile => return "changed_meanwhile",
            Self::DriveError => return "drive_error",
            Self::DriveFull => return "drive_full",
            Self::FolderLimit => return "folder_limit",
            Self::LocalFile => return "local_file",
            Self::LocalState => return "local_state",
            Self::Login => return "login",
            Self::Network => return "network",
            Self::RateLimited => return "rate_limited",
        }
    }

    /// The reason of an item given up. The code of another version is a failure of Drive.
    pub(crate) fn from_code(code: &str) -> Self {
        return [
            Self::AccessDenied,
            Self::ChangedMeanwhile,
            Self::FolderLimit,
            Self::LocalFile,
        ]
        .into_iter()
        .find(|reason| return reason.code() == code)
        .unwrap_or(Self::DriveError);
    }

    pub(crate) const fn scope(self) -> Scope {
        match self {
            Self::AccessDenied | Self::FolderLimit => return Scope::Refused,
            Self::ChangedMeanwhile | Self::LocalFile => return Scope::Item,
            Self::DriveError => return Scope::Unclear,
            Self::DriveFull => return Scope::Contents,
            Self::LocalState | Self::Login | Self::Network | Self::RateLimited => return Scope::Everything,
        }
    }
}

/// What a failure stops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    /// The jobs that send a content.
    Contents,
    Everything,
    /// This item: another try can work.
    Item,
    /// This item: another try gives the same answer.
    Refused,
    /// This item or Drive: the other items tell.
    Unclear,
}

/// The failure of one job.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{detail}")]
pub struct Failure {
    /// For the logs, not for the user.
    pub detail: String,
    pub reason: FailureReason,
}

impl Failure {
    pub(crate) fn new<E>(
        error: &E,
        reason: FailureReason,
    ) -> Self
    where
        E: ToString,
    {
        return Self {
            detail: error.to_string(),
            reason,
        };
    }

    pub(crate) fn of_drive(error: &RemoteError) -> Self {
        return Self::new(error, reason_of(error));
    }
}

/// An item that waits after a failure, as the user sees it. The fields give the order of the list.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ItemFailure {
    pub name: String,
    /// Nothing tries again before an action of the user.
    pub needs_user: bool,
    pub reason: FailureReason,
    /// The number of the other items that wait for this one.
    pub waiting: usize,
}

const fn reason_of(error: &RemoteError) -> FailureReason {
    if error.no_answer {
        return FailureReason::Network;
    }
    match error.cause {
        RemoteCause::AccessDenied => return FailureReason::AccessDenied,
        RemoteCause::AlreadyExists | RemoteCause::Cancelled | RemoteCause::InvalidValue | RemoteCause::Other => {
            return FailureReason::DriveError;
        }
        RemoteCause::DriveFull => return FailureReason::DriveFull,
        RemoteCause::FolderLimit => return FailureReason::FolderLimit,
        RemoteCause::LocalFile => return FailureReason::LocalFile,
        RemoteCause::LoginFailed | RemoteCause::LoginNotReady | RemoteCause::LoginRefused => {
            return FailureReason::Login;
        }
        RemoteCause::RateLimited => return FailureReason::RateLimited,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_without_an_answer_is_the_network() {
        let reason = |error: &RemoteError| return Failure::of_drive(error).reason;
        assert_eq!(
            reason(&RemoteError::no_answer("unreachable")),
            FailureReason::Network
        );
        assert_eq!(
            reason(&RemoteError::transient("server error")),
            FailureReason::DriveError
        );
    }

    #[test]
    fn the_reason_of_an_item_given_up_comes_back_from_its_code() {
        for reason in [
            FailureReason::AccessDenied,
            FailureReason::ChangedMeanwhile,
            FailureReason::DriveError,
            FailureReason::FolderLimit,
            FailureReason::LocalFile,
        ] {
            assert_eq!(
                FailureReason::from_code(reason.code()),
                reason
            );
        }
        assert_eq!(
            FailureReason::from_code("of_a_newer_version"),
            FailureReason::DriveError
        );
    }
}
