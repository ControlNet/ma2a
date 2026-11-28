//! A committed join retains its projection work until all completion effects succeed.
use crate::{EnrollmentStage, actor::Actor, error::RuntimeError};

pub(crate) struct PendingEnrollment {
    pub(crate) owners: std::collections::BTreeSet<ma2a_core::EndpointId>,
    pub(crate) stage: EnrollmentStage,
}

impl Actor {
    pub(crate) async fn reconcile_enrollment(&mut self) -> Result<(), RuntimeError> {
        let result = self.reconcile_enrollment_inner().await;
        if let Err(error) = &result
            && error.is_retryable_background()
        {
            self.schedule_control_projection();
        }
        result
    }

    pub(crate) async fn reconcile_enrollment_inner(&mut self) -> Result<(), RuntimeError> {
        let Some(pending) = self.maintenance.enrollment.as_mut() else {
            return Ok(());
        };
        let owners = pending.owners.clone();
        pending.stage = EnrollmentStage::ControlLookup;
        #[cfg(test)]
        self.maintenance
            .check(crate::actor::maintenance::FaultPoint::EnrollmentCompletion)?;
        self.refresh_private_relay_access().await?;
        self.refresh_control_lookup().await?;
        if let Some(pending) = self.maintenance.enrollment.as_mut() {
            pending.stage = EnrollmentStage::RelayCandidates;
        }
        self.refresh_relay_candidates().await?;
        if let Some(pending) = self.maintenance.enrollment.as_mut() {
            pending.stage = EnrollmentStage::Publications;
        }
        if let Err(error) = self.refresh_local_control_publications().await {
            if error.is_deferred_publication() {
                Self::absorb_background("enrollment publication", Err(error))?;
            } else {
                return Err(error);
            }
        }
        // Scheduling is synchronous. It happens once, only after all projections converge.
        for owner in owners {
            self.schedule_control_round(
                crate::control_sync::ControlRoundTrigger::Explicit(
                    crate::control_sync::ControlRoundScope::peer(owner),
                ),
                None,
            );
        }
        self.maintenance.enrollment = None;
        if !self.has_pending_control_projection() {
            self.maintenance.control_projection_failures = 0;
        }
        Ok(())
    }
}
