//! The node owner's one explicit destination for native peer observations.

use anyhow::{Result, bail};
use faculties::schemas::config::config;
use std::collections::BTreeSet;
use triblespace::core::{
    clock::{epoch_now, mono_now},
    collection::CollectionHandle,
    metadata,
    repo::StorageFlush,
};
use triblespace::prelude::*;
use triblespace_net::{
    health::HealthSnapshot,
    health_record::{self, Recorder},
};

use crate::{
    node_schema::HEALTH_REPORTING,
    node_store::{ConfigView, NodeStore, report_destination, reporting_revisions},
};

impl ConfigView {
    pub(crate) fn health_destination(&self) -> Result<Option<CollectionHandle>> {
        let facts = self.facts()?;
        let mut choices = BTreeSet::new();
        for revision in reporting_revisions(&facts, HEALTH_REPORTING) {
            let mut roots = find!(root: CollectionHandle,
                pattern!(&facts, [{ revision @ config::selects: ?root }]))
            .peekable();
            if roots.peek().is_none() {
                choices.insert(None);
            }
            choices.extend(roots.map(Some));
        }
        match choices.len() {
            0 | 1 => Ok(choices.into_iter().next().flatten()),
            _ => bail!(
                "conflicting node health destinations; explicitly select one or disable reporting"
            ),
        }
    }
}

impl NodeStore {
    pub(crate) fn set_health_destination(
        &mut self,
        expected: &ConfigView,
        root: Option<CollectionHandle>,
    ) -> Result<()> {
        if self.config_changed(expected)? {
            bail!("node configuration changed since inspection");
        }
        if let Some(handle) = root {
            report_destination(expected.observed.snapshot(), handle, &self.writer)?;
        }
        if expected.health_destination().is_ok_and(|current| current == root) {
            return Ok(());
        }
        let previous = reporting_revisions(&expected.facts()?, HEALTH_REPORTING);
        self.writer.commit(
            &mut self.pile,
            self.config,
            entity! {
                config::anchor: HEALTH_REPORTING,
                config::selects?: root,
                metadata::supersedes*: previous,
            },
        )?;
        self.pile.flush()?;
        Ok(())
    }
}

/// Keep episode continuity within one destination and owner session.
#[derive(Default)]
pub(crate) struct Reporter {
    active: Option<(CollectionHandle, Recorder)>,
}

impl Reporter {
    pub(crate) fn publish(
        &mut self,
        node: &mut NodeStore,
        health: Option<&HealthSnapshot>,
    ) -> Result<()> {
        let view = node.config()?;
        let Some(root) = view.health_destination()? else {
            self.active = None;
            return Ok(());
        };
        let collection = report_destination(view.observed.snapshot(), root, &node.writer)?;
        // Restore the updated recorder only after successful publication. A
        // failed write must never seed the next sample's recovery episode.
        let previous = self.active.take().filter(|(old, _)| *old == root);
        let fresh = previous.is_none();
        // The observer is the node's identity: its legacy key, or H on a
        // switched node (`endpoint_key`), never the retained key.
        let mut recorder = previous
            .map(|(_, recorder)| recorder)
            .unwrap_or_else(|| match &node.writer {
                crate::node_keys::NodeWriter::Legacy(key) => Recorder::new(key.verifying_key()),
                crate::node_keys::NodeWriter::Keyed(keyed) => Recorder::new_keyed(keyed.handle()),
            });
        let mut report = match health {
            Some(health) => recorder.record_measurements(
                epoch_now(),
                health_record::measurements(health, mono_now()),
            )?,
            None => recorder.record(
                epoch_now(),
                [health_record::Condition {
                    component: health_record::Component::Host,
                    collection: None,
                    peer: None,
                    state: health_record::State::Unknown,
                    alert: false,
                }],
            )?,
        };
        if fresh {
            report += health_record::vocabulary();
            // A switched node's observer is named by H, which no reader can
            // relate to the placement name Spawn uses for this host (goal
            // 7df30368). Say the placement name beside it, once per session,
            // as Spawn's own `host` attribute: a name the viewer's peer view
            // reads, never the observer's identity, never an authority. A
            // legacy observer's endpoint already is its placement name.
            if let crate::node_keys::NodeWriter::Keyed(keyed) = &node.writer {
                let observer = entity! { health_record::attrs::endpoint_key: keyed.handle() };
                let anchor = observer.root().expect("observer entity has one root");
                report += entity! { ExclusiveId::force_ref(&anchor) @
                    faculties::schemas::spawn::spawn::host: node.writer.place(),
                };
            }
        }
        node.writer.commit(&mut node.pile, collection, report)?;
        node.pile.flush()?;
        recorder.confirm_published();
        self.active = Some((root, recorder));
        Ok(())
    }
}
