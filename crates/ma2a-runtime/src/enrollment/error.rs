use std::{error::Error, fmt};

/// Enrollment stages whose failures can be diagnosed without exposing invitation material.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EnrollmentStage {
    /// Dial, ALPN, or framed transfer; the network error identifies its substage.
    Exchange,
    /// Owner invite validation or redemption transaction.
    OwnerRedemption,
    /// Bootstrap decoding and chain validation.
    BootstrapValidation,
    /// Candidate membership and owner-address persistence.
    CandidatePersistence,
    /// Private lookup refresh from durable Store truth.
    ControlLookup,
    /// Relay candidate projection application.
    RelayCandidates,
    /// Signed address and relay publication.
    Publications,
    /// Initial targeted control scheduling.
    TargetedControl,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EnrollmentErrorKind {
    InvalidTicket,
    Expired,
    Cancelled,
    Conflict,
    SpaceFull,
    SpaceHistoryFull,
    AddressUnavailable,
    BootstrapUnavailable,
    Busy,
    Internal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Stable machine-readable classification of an enrollment failure.
pub struct EnrollmentErrorCode(EnrollmentErrorKind);

impl EnrollmentErrorCode {
    /// The invitation is unknown, malformed, or invalid for this candidate.
    pub const INVALID_TICKET: Self = Self(EnrollmentErrorKind::InvalidTicket);
    /// The invitation validity window has ended.
    pub const EXPIRED: Self = Self(EnrollmentErrorKind::Expired);
    /// The owner cancelled the invitation before redemption.
    pub const CANCELLED: Self = Self(EnrollmentErrorKind::Cancelled);
    /// Another candidate or request already consumed the invitation.
    pub const CONFLICT: Self = Self(EnrollmentErrorKind::Conflict);
    /// The Space already has as many members as its policy allows; the invitation stayed unused
    /// and the same redemption can be retried once a member leaves.
    pub const SPACE_FULL: Self = Self(EnrollmentErrorKind::SpaceFull);
    /// The Space's manifest history or revocation reserve is full; the invitation stayed unused
    /// and the candidate's request ID is released.
    pub const SPACE_HISTORY_FULL: Self = Self(EnrollmentErrorKind::SpaceHistoryFull);
    /// The Space owner has no usable published address yet; the invitation stayed unused and
    /// the same redemption can be retried once publication recovers.
    pub const ADDRESS_UNAVAILABLE: Self = Self(EnrollmentErrorKind::AddressUnavailable);
    /// The Space owner had no usable published address while building the bootstrap response after
    /// committing or replaying the invitation; only an exact retry of the same `RequestId` is safe.
    pub const BOOTSTRAP_UNAVAILABLE: Self = Self(EnrollmentErrorKind::BootstrapUnavailable);
    /// Too many redemptions are already waiting on their Space owners, or the owner was serving
    /// as many enrollments as it allows; nothing was done, so the same redemption can be retried
    /// once one of them ends.
    pub const BUSY: Self = Self(EnrollmentErrorKind::Busy);
}

#[derive(Debug)]
/// A typed failure returned by the enrollment API.
pub struct EnrollmentError(EnrollmentErrorKind, Option<EnrollmentStage>, Option<u64>);

impl EnrollmentError {
    /// Returns the stable classification for this failure.
    pub const fn code(&self) -> EnrollmentErrorCode {
        EnrollmentErrorCode(self.0)
    }
    pub(crate) const fn internal() -> Self {
        Self(EnrollmentErrorKind::Internal, None, None)
    }
    pub(crate) const fn busy() -> Self {
        Self(EnrollmentErrorKind::Busy, None, None)
    }
    pub(crate) const fn from_status(status: u8) -> Self {
        Self(
            match status {
                1 => EnrollmentErrorKind::InvalidTicket,
                2 => EnrollmentErrorKind::Expired,
                3 => EnrollmentErrorKind::Cancelled,
                4 => EnrollmentErrorKind::Conflict,
                5 => EnrollmentErrorKind::SpaceFull,
                6 => EnrollmentErrorKind::AddressUnavailable,
                7 => EnrollmentErrorKind::BootstrapUnavailable,
                8 => EnrollmentErrorKind::SpaceHistoryFull,
                _ => EnrollmentErrorKind::Internal,
            },
            None,
            None,
        )
    }

    pub(crate) fn at_stage(mut self, stage: EnrollmentStage) -> Self {
        self.1 = Some(stage);
        eprintln!(
            "enrollment failed at {stage:?}; committed_revision={:?}",
            self.2
        );
        self
    }

    pub(crate) const fn after_commit(mut self, revision: u64) -> Self {
        self.2 = Some(revision);
        self
    }

    /// Returns the local membership commit revision when completion failed afterwards.
    pub const fn committed_revision(&self) -> Option<u64> {
        self.2
    }

    /// Returns the diagnosed stage without ticket or protected material.
    pub const fn stage(&self) -> Option<EnrollmentStage> {
        self.1
    }

    /// Returns whether this failure is known to have taken no remote or local effect.
    pub(crate) const fn is_no_effect(&self) -> bool {
        if self.2.is_some() {
            return false;
        }
        matches!(
            (self.0, self.1),
            (
                EnrollmentErrorKind::Busy,
                None | Some(EnrollmentStage::Exchange)
            ) | (EnrollmentErrorKind::InvalidTicket, None)
                | (
                    EnrollmentErrorKind::InvalidTicket
                        | EnrollmentErrorKind::Expired
                        | EnrollmentErrorKind::Cancelled
                        | EnrollmentErrorKind::Conflict
                        | EnrollmentErrorKind::SpaceFull
                        | EnrollmentErrorKind::SpaceHistoryFull
                        | EnrollmentErrorKind::AddressUnavailable,
                    Some(EnrollmentStage::OwnerRedemption),
                )
        )
    }
}

impl fmt::Display for EnrollmentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(revision) = self.2 {
            return write!(
                formatter,
                "enrollment membership committed at revision {revision}; completion pending at {:?}",
                self.1
            );
        }
        formatter.write_str(match self.0 {
            EnrollmentErrorKind::InvalidTicket => "enrollment invitation is invalid",
            EnrollmentErrorKind::Expired => "enrollment invitation expired",
            EnrollmentErrorKind::Cancelled => "enrollment invitation was cancelled",
            EnrollmentErrorKind::Conflict => {
                "enrollment invitation was consumed by another candidate"
            }
            EnrollmentErrorKind::SpaceFull => {
                "Space already has as many members as its policy allows"
            }
            EnrollmentErrorKind::SpaceHistoryFull => {
                "Space manifest history is full and cannot admit another member"
            }
            EnrollmentErrorKind::AddressUnavailable => {
                "Space owner address is not published yet; retry once available"
            }
            EnrollmentErrorKind::BootstrapUnavailable => {
                "Space owner bootstrap address is unavailable after redemption; retry the exact same request once available"
            }
            EnrollmentErrorKind::Busy => {
                "too many invitation redemptions are pending; retry once one ends"
            }
            EnrollmentErrorKind::Internal => "enrollment exchange failed",
        })
    }
}

impl Error for EnrollmentError {}

#[cfg(test)]
mod tests {
    use super::{EnrollmentError, EnrollmentErrorCode, EnrollmentStage};

    #[test]
    fn space_history_full_status_is_distinct_and_no_effect() {
        let error = EnrollmentError::from_status(8).at_stage(EnrollmentStage::OwnerRedemption);
        assert_eq!(error.code(), EnrollmentErrorCode::SPACE_HISTORY_FULL);
        assert_ne!(error.code(), EnrollmentErrorCode::SPACE_FULL);
        assert_ne!(error.code(), EnrollmentErrorCode::CONFLICT);
        assert!(error.is_no_effect());
    }
}
