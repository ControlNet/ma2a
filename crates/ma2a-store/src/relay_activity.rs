use std::collections::BTreeSet;

use ma2a_core::{EndpointId, SpaceId};

use crate::relay_config::{check_advertisement_high_water, upsert_advertisement};
use crate::repository::increment_revision;
use crate::{RelayAdvertisementOutcome, Repository, StoreError, ValidatedRelayAdvertisement};

impl Repository {
    /// Commits a batch of private relay advertisements and reconciles active visibility in one
    /// Store transaction.
    ///
    /// # Errors
    /// Returns [`StoreError`] when any advertisement conflicts or persistence fails.
    pub fn commit_private_relay_publication(
        &mut self,
        provider_endpoint_id: EndpointId,
        (advertisements, active_spaces): (&[ValidatedRelayAdvertisement], &[SpaceId]),
    ) -> Result<(u64, bool), StoreError> {
        let transaction = self.immediate()?;
        let mut changed = false;
        for advance in advertisements {
            match check_advertisement_high_water(&transaction, advance)? {
                None => {
                    upsert_advertisement(&transaction, advance)?;
                    changed = true;
                }
                Some(
                    RelayAdvertisementOutcome::Idempotent { .. }
                    | RelayAdvertisementOutcome::Advanced { .. },
                ) => {}
                Some(
                    RelayAdvertisementOutcome::Rollback { .. }
                    | RelayAdvertisementOutcome::Fork { .. },
                ) => return Err(StoreError::ControlConflict),
            }
        }
        changed |= reconcile_activity_in_tx(&transaction, provider_endpoint_id, active_spaces)?;
        let revision = commit_revision(&transaction, changed)?;
        transaction.commit()?;
        Ok((revision, changed))
    }

    /// Reconciles active visibility for one provider without deleting accepted high-water rows.
    ///
    /// # Errors
    /// Returns [`StoreError`] when activity state cannot be read or committed.
    pub fn reconcile_private_relay_activity(
        &mut self,
        provider_endpoint_id: EndpointId,
        active_spaces: &[SpaceId],
    ) -> Result<(u64, bool), StoreError> {
        let transaction = self.immediate()?;
        let changed = reconcile_activity_in_tx(&transaction, provider_endpoint_id, active_spaces)?;
        let revision = commit_revision(&transaction, changed)?;
        transaction.commit()?;
        Ok((revision, changed))
    }
}

fn reconcile_activity_in_tx(
    transaction: &rusqlite::Transaction<'_>,
    provider_endpoint_id: EndpointId,
    active_spaces: &[SpaceId],
) -> Result<bool, StoreError> {
    let active_spaces = active_spaces.iter().copied().collect::<BTreeSet<_>>();
    let rows = {
        let mut statement = transaction.prepare(
            "SELECT space_id, active FROM relay_advertisement_state
             WHERE relay_endpoint_id = ?1",
        )?;
        statement
            .query_map([provider_endpoint_id.as_bytes().as_slice()], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, bool>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?
    };
    let mut changed = false;
    for (space_id, active) in rows {
        let space_id =
            SpaceId::try_from(space_id.as_slice()).map_err(|_| StoreError::SchemaMismatch {
                detail: "persisted relay advertisement Space identifier is invalid",
            })?;
        let desired = active_spaces.contains(&space_id);
        if active != desired {
            transaction.execute(
                "UPDATE relay_advertisement_state SET active = ?1
                 WHERE space_id = ?2 AND relay_endpoint_id = ?3",
                (
                    desired,
                    space_id.as_bytes().as_slice(),
                    provider_endpoint_id.as_bytes().as_slice(),
                ),
            )?;
            changed = true;
        }
    }
    Ok(changed)
}

fn commit_revision(
    transaction: &rusqlite::Transaction<'_>,
    changed: bool,
) -> Result<u64, StoreError> {
    if changed {
        increment_revision(transaction)
    } else {
        transaction
            .query_row(
                "SELECT revision FROM runtime_metadata WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .map_err(Into::into)
    }
}
