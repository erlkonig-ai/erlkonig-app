//! The runs a node process committed for the hosted children it parents, and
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

use anyhow::{Context, Result, ensure};
use triblespace::core::id::Id;

use super::{delivery_authority::DeliveryIdentity, delivery_policy::Provisioned};

/// A run the node committed, and the binding saved at its commit.
#[derive(Clone)]
pub(super) struct Issued {
    pub(super) run: Id,
    pub(super) predecessor: Option<Id>,
    pub(super) rotation: Option<Rotation>,
}

/// A lookup-only proof for the lifetime of a single committed successor.
/// Kept with the run that may use it, never in the persistent grant (older
/// owners must still be able to read a grant after a rollback).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Rotation {
    pub(super) policy: [u8; 32],
    pub(super) binding: faculties::mcp::delivery::Binding,
    pub(super) adapter: PathBuf,
    pub(super) digest: String,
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
        let Some(identity) = policy.current()? else {
            return Ok(None);
        };
        if !policy.parented {
            return Ok(Some(identity));
        }
        let (Some(run), Some(name)) = (identity.run, policy.dir.file_name()) else {
            return Ok(None);
        };
        let name = name
            .to_str()
            .context("a parented profile's directory is not named by its zooid")?;
        if self
            .issued()?
            .get(name)
            .is_none_or(|issued| issued.run != run)
        {
            return Ok(None);
        }
        let Some(state_dir) = self.state_dir.get() else {
            return Ok(None);
        };
        Ok((custody(state_dir, name)? == Some(run)).then_some(identity))
    }
}

/// The run holding custody of `name`'s offers.
#[cfg(target_os = "linux")]
fn custody(state_dir: &Path, name: &str) -> Result<Option<Id>> {
    faculties::spawn::handoff::Handoff::new(state_dir, name).custody()
}

/// No node parents a hosted child here, so no run holds custody.
#[cfg(not(target_os = "linux"))]
fn custody(_state_dir: &Path, _name: &str) -> Result<Option<Id>> {
    Ok(None)
}
