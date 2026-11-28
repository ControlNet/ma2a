//! Monotonic cancellation grace tracking and recovery from persisted timestamps.

use std::{collections::HashSet, time::Duration};

use ma2a_core::service::{AgentTaskId, AgentTaskReason, AgentTaskState, ServiceError};
use ma2a_store::AgentTaskChange;

use super::AgentManager;

/// How long an instance has to confirm a cancellation before the task ends anyway.
pub(super) const CANCEL_GRACE: Duration = Duration::from_secs(10);

/// Computes a monotonic cancellation deadline for a persisted request discovered on recovery:
/// elapsed wall time reduces the 10 s grace when the wall clock is usable and at or past the
/// recorded stamp; an unavailable or rolled-back wall clock grants one full 10 s window from
/// `now`.
pub(super) fn recovery_cancel_deadline(
    now: tokio::time::Instant,
    wall_ms: Option<u64>,
    requested_at_ms: u64,
) -> tokio::time::Instant {
    let remaining = wall_ms
        .and_then(|wall| wall.checked_sub(requested_at_ms))
        .map_or(CANCEL_GRACE, |elapsed_ms| {
            CANCEL_GRACE.saturating_sub(Duration::from_millis(elapsed_ms))
        });
    now + remaining
}

impl AgentManager {
    /// Installs or clears the monotonic grace deadline for a committed cancellation outcome
    /// while still inside the serialized Store job so no maintenance sweep can observe the
    /// committed row ahead of its deadline.
    fn publish_cancel_outcome(
        &self,
        (task, change): (AgentTaskId, &AgentTaskChange),
        (requested_at, at_ms, wall_ms): (tokio::time::Instant, u64, Option<u64>),
    ) {
        match change {
            AgentTaskChange::Changed(record)
            | AgentTaskChange::Ended(record)
            | AgentTaskChange::Failed(record) => {
                if record.summary.state.is_terminal() {
                    self.task_ended(task);
                    self.coordination().cancel_deadlines.remove(&task);
                } else if let Some((_, stamp_ms)) = record.cancel {
                    let deadline = if stamp_ms == at_ms {
                        requested_at + CANCEL_GRACE
                    } else {
                        recovery_cancel_deadline(requested_at, wall_ms, stamp_ms)
                    };
                    self.coordination()
                        .cancel_deadlines
                        .entry(task)
                        .or_insert(deadline);
                }
            }
            AgentTaskChange::Refused | AgentTaskChange::Missing => {}
        }
    }

    /// Commits a task cancellation and arms its monotonic grace deadline while live.
    pub(in crate::agents) async fn commit_cancel(
        &self,
        task: AgentTaskId,
        reason: AgentTaskReason,
    ) -> Result<(AgentTaskChange, u64), ServiceError> {
        let manager = self.clone();
        let committed = self
            .store(move |repository| {
                let requested_at = tokio::time::Instant::now();
                let (at_ms, wall_ms) = manager.now_with_wall();
                let committed = repository.request_agent_cancel(task, (reason, at_ms))?;
                manager.publish_cancel_outcome(
                    (task, committed.value()),
                    (requested_at, at_ms, wall_ms),
                );
                manager.changed();
                Ok(committed)
            })
            .await?;
        let revision = committed.revision();
        Ok((committed.into_value(), revision))
    }

    /// Ends every task whose instance did not confirm its cancellation in time.
    pub(in crate::agents) async fn expire_cancels(&self) {
        let known_before: Vec<_> = self
            .coordination()
            .cancel_deadlines
            .keys()
            .copied()
            .collect();
        let Ok(live) = self.store(|repository| repository.live_agent_tasks()).await else {
            return;
        };
        let now_mono = tokio::time::Instant::now();
        let (now_ms, wall_ms) = self.now_with_wall();
        let mut live_cancelled = HashSet::new();
        let mut due = Vec::new();
        {
            let mut coordination = self.coordination();
            for record in live {
                let Some((_, requested_at_ms)) = record.cancel else {
                    continue;
                };
                if !matches!(
                    record.summary.state,
                    AgentTaskState::Running | AgentTaskState::Waiting
                ) {
                    continue;
                }
                let task = record.summary.id;
                live_cancelled.insert(task);
                let deadline = *coordination
                    .cancel_deadlines
                    .entry(task)
                    .or_insert_with(|| {
                        recovery_cancel_deadline(now_mono, wall_ms, requested_at_ms)
                    });
                if now_mono >= deadline {
                    due.push(task);
                }
            }
            for task in known_before {
                if !live_cancelled.contains(&task) {
                    coordination.cancel_deadlines.remove(&task);
                }
            }
        }
        if due.is_empty() {
            return;
        }
        let ended = self
            .store(move |repository| repository.expire_cancelled_agent_tasks(&due, now_ms))
            .await
            .map(ma2a_store::Committed::into_value)
            .unwrap_or_default();
        if !ended.is_empty() {
            self.changed();
        }
        for task in ended {
            self.coordination().cancel_deadlines.remove(&task);
            self.task_ended(task);
        }
    }
}
