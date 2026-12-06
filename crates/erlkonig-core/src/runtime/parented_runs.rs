//! The runs a node process committed for the agy children it parents, and
//! what selects a parented delivery profile (contract v0, goal fd6af1f2).
//! Made before the node's delivery starts and shared by its selection and
//! its placement: a parented profile is selected only for a run committed
//! in this process that still holds custody of its offers. A grant a
//! previous process left selects nothing until this process recovered its
//! runs and committed the next, and nothing at all when placement made no
//! node-owned delivery.
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
};

use anyhow::{Result, ensure};
use triblespace::core::id::Id;

use super::{delivery_authority::DeliveryIdentity, delivery_policy::Provisioned};

/// A run the node committed, and the binding saved at its commit.
#[derive(Clone, Copy)]
pub(super) struct Issued {
    pub(super) run: Id,
    pub(super) predecessor: Option<Id>,
}

/// Each parented child's committed run, until it ends: at most one per
/// child.
#[derive(Default)]
pub(super) struct ParentedRuns {
    issued: Mutex<HashMap<String, Issued>>,
    /// Spawn's state directory, once placement serves delivery.
    state_dir: OnceLock<PathBuf>,
}

impl ParentedRuns {
    pub(super) fn issued(&self) -> Result<MutexGuard<'_, HashMap<String, Issued>>> {
        self.issued
            .lock()
            .map_err(|_| anyhow::anyhow!("the node's delivery state is poisoned"))
    }

    /// Placement serves delivery from Spawn's `state_dir`: once, and only
    /// that one.
    pub(super) fn serve(&self, state_dir: &Path) -> Result<()> {
        let _ = self.state_dir.set(state_dir.to_owned());
        ensure!(
            self.state_dir.get().map(PathBuf::as_path) == Some(state_dir),
            "the node's parented runs belong to another state directory"
        );
        Ok(())
    }

    /// The binding `policy` selects for dispatch, if any. A profile the
    /// node parents selects its grant only while its run is the one this
    /// process committed for it and still holds custody of its offers;
    /// any other profile selects its current grant.
    pub(super) fn selects(&self, policy: &Provisioned) -> Result<Option<DeliveryIdentity>> {
        policy.current()
    }
}
