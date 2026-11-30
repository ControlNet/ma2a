//! Durable per-Space local service exposure and upload staging records.

use ma2a_core::{
    SpaceId,
    service::{AgentId, ProxyHostPattern, ProxyRule, RootAccess, RootName, ServiceName},
};
use rusqlite::{OptionalExtension as _, params};

pub(crate) use crate::service_exposure_rows::withdraw_departed;
use crate::{
    Committed, Repository, StoreError,
    repository::increment_revision,
    service_exposure_rows::{
        access_code, bind_root, delete_exposure, forget_unbound_roots, load_exposures,
    },
};

/// One exported file root: a Runtime-wide name, its local directory, and per-Space access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileRootExposure {
    name: RootName,
    path: String,
    access: RootAccess,
}

impl FileRootExposure {
    /// Creates a root exposure. `path` must already be an absolute canonical directory.
    pub const fn new(name: RootName, path: String, access: RootAccess) -> Self {
        Self { name, path, access }
    }

    /// Returns the root name.
    pub const fn name(&self) -> &RootName {
        &self.name
    }

    /// Returns the local canonical directory.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// Returns the access mode in this Space.
    pub const fn access(&self) -> RootAccess {
        self.access
    }
}

/// One thing this Runtime serves inside one Space.
#[expect(
    clippy::exhaustive_enums,
    reason = "exposure kinds are a closed persisted vocabulary"
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalExposure {
    /// An exported file root.
    FilesRoot(FileRootExposure),
    /// One-shot Exec.
    Exec,
    /// Interactive Shell.
    Shell,
    /// One allowed proxy destination rule.
    Proxy(ProxyRule),
    /// Durable Processes for this Space's members.
    Process,
    /// One Agent this Space's members may use.
    Agent(AgentId),
    /// One hosted service this Space's members may call.
    Service(ServiceName),
}

impl LocalExposure {
    pub(crate) const fn kind(&self) -> u8 {
        match self {
            Self::FilesRoot(_) => 0,
            Self::Exec => 1,
            Self::Shell => 2,
            Self::Proxy(_) => 3,
            Self::Process => 4,
            Self::Agent(_) => 5,
            Self::Service(_) => 6,
        }
    }

    /// Returns the stable key identifying this exposure within its Space and kind.
    pub fn key(&self) -> String {
        match self {
            Self::FilesRoot(root) => root.name.as_str().to_owned(),
            Self::Exec | Self::Shell | Self::Process => String::new(),
            Self::Agent(agent) => agent.as_str().to_owned(),
            Self::Service(service) => service.as_str().to_owned(),
            Self::Proxy(rule) => {
                let host = match rule.host() {
                    ProxyHostPattern::Any => "*",
                    ProxyHostPattern::Exact(host) => host.as_str(),
                };
                let (start, end) = rule.ports();
                format!("{host}:{start}-{end}")
            }
        }
    }
}

/// One persisted exposure and the Space it belongs to.
#[non_exhaustive]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExposureRecord {
    /// The Space this exposure serves.
    pub space_id: SpaceId,
    /// What is served.
    pub exposure: LocalExposure,
}

impl Repository {
    /// Adds or updates one exposure after checking the resulting list inside one write transaction.
    ///
    /// # Errors
    /// Returns [`StoreError::SpaceNotFound`] for an unknown Space or one whose stored chain no
    /// longer lists this Endpoint, and a conflict when a root name is already bound to a
    /// different local directory.
    pub fn expose_service_checked<E>(
        &mut self,
        (space_id, exposure): (SpaceId, &LocalExposure),
        check: impl FnOnce(&[ExposureRecord]) -> Result<(), E>,
    ) -> Result<Result<Committed<()>, E>, StoreError> {
        let transaction = self.immediate()?;
        // The same membership test as `withdraw_departed`, so consent is never recorded for
        // a Space it would withdraw.
        let space_exists = transaction
            .query_row(
                "SELECT 1 FROM spaces WHERE space_id = ?1
                 AND (NOT EXISTS (SELECT 1 FROM endpoints)
                     OR EXISTS (SELECT 1 FROM members JOIN endpoints
                         ON members.endpoint_id = endpoints.endpoint_id
                         WHERE members.space_id = ?1))",
                [space_id.as_bytes().as_slice()],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !space_exists {
            return Err(StoreError::SpaceNotFound);
        }
        let (root_name, root_access, proxy) = match exposure {
            LocalExposure::FilesRoot(root) => {
                bind_root(&transaction, root)?;
                (
                    Some(root.name.as_str()),
                    Some(access_code(root.access)),
                    None,
                )
            }
            LocalExposure::Exec
            | LocalExposure::Shell
            | LocalExposure::Process
            | LocalExposure::Agent(_)
            | LocalExposure::Service(_) => (None, None, None),
            LocalExposure::Proxy(rule) => (None, None, Some(rule)),
        };
        let proxy_host = proxy.map(|rule| match rule.host() {
            ProxyHostPattern::Any => "*".to_owned(),
            ProxyHostPattern::Exact(host) => host.as_str().to_owned(),
        });
        transaction.execute(
            "INSERT OR REPLACE INTO service_exposures
             (space_id, kind, exposure_selector, root_name, root_access, proxy_host, port_start, port_end)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                space_id.as_bytes().as_slice(),
                exposure.kind(),
                exposure.key(),
                root_name,
                root_access,
                proxy_host,
                proxy.map(|rule| rule.ports().0),
                proxy.map(|rule| rule.ports().1),
            ],
        )?;
        let records = load_exposures(&transaction)?;
        if let Err(error) = check(&records) {
            return Ok(Err(error));
        }
        let revision = increment_revision(&transaction)?;
        transaction.commit()?;
        Ok(Ok(Committed::new(revision, ())))
    }

    /// Adds or updates one exposure for a Space this Endpoint currently belongs to.
    ///
    /// # Errors
    /// Returns [`StoreError::SpaceNotFound`] for an unknown Space or one whose stored chain no
    /// longer lists this Endpoint, and a conflict when a root name is already bound to a
    /// different local directory.
    pub fn expose_service(
        &mut self,
        space_id: SpaceId,
        exposure: &LocalExposure,
    ) -> Result<Committed<()>, StoreError> {
        match self.expose_service_checked((space_id, exposure), |_| {
            Ok::<(), std::convert::Infallible>(())
        })? {
            Ok(committed) => Ok(committed),
            Err(never) => match never {},
        }
    }

    /// Removes one exposure; an unreferenced file root is forgotten with its last exposure.
    ///
    /// # Errors
    /// Returns [`StoreError`] when the change cannot be committed.
    pub fn unexpose_service(
        &mut self,
        space_id: SpaceId,
        exposure: &LocalExposure,
    ) -> Result<Committed<bool>, StoreError> {
        let transaction = self.immediate()?;
        let removed = delete_exposure(&transaction, space_id, exposure)?;
        let revision = if removed {
            forget_unbound_roots(&transaction)?;
            increment_revision(&transaction)?
        } else {
            current_revision(&transaction)?
        };
        transaction.commit()?;
        Ok(Committed::new(revision, removed))
    }

    /// Removes the matching exposure in one write transaction and returns what was removed.
    ///
    /// # Errors
    /// Returns [`StoreError`] when the exposure list cannot be read or the delete fails.
    pub fn unexpose_matching(
        &mut self,
        space_id: SpaceId,
        matches: impl Fn(&LocalExposure) -> bool,
    ) -> Result<Committed<Option<LocalExposure>>, StoreError> {
        let transaction = self.immediate()?;
        let found = load_exposures(&transaction)?
            .into_iter()
            .find(|record| record.space_id == space_id && matches(&record.exposure))
            .map(|record| record.exposure);
        let Some(exposure) = found else {
            let revision = current_revision(&transaction)?;
            transaction.commit()?;
            return Ok(Committed::new(revision, None));
        };
        delete_exposure(&transaction, space_id, &exposure)?;
        forget_unbound_roots(&transaction)?;
        let revision = increment_revision(&transaction)?;
        transaction.commit()?;
        Ok(Committed::new(revision, Some(exposure)))
    }

    /// Lists every exposure in canonical order with the revision of the same read.
    ///
    /// # Errors
    /// Returns [`StoreError`] when a persisted row is malformed.
    pub fn service_exposures(&self) -> Result<Committed<Vec<ExposureRecord>>, StoreError> {
        let transaction = self.connection.unchecked_transaction()?;
        let revision = current_revision(&transaction)?;
        let records = load_exposures(&transaction)?;
        transaction.commit()?;
        Ok(Committed::new(revision, records))
    }
}

pub(crate) fn current_revision(connection: &rusqlite::Connection) -> Result<u64, StoreError> {
    Ok(connection.query_row(
        "SELECT revision FROM runtime_metadata WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?)
}
