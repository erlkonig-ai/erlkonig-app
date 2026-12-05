//! The node's own delivery for the agy children it parents (contract v0,
//! goal fd6af1f2). The node owns each child's process and notifications, so
//! no launch script provisions or binds for it.
//!
//! At commit the node provisions the child's `spawn-agy` profile from what it
//! holds itself: its own signer, the zooid workspace it serves, that
//! workspace's Orient receipt route, the persona the committed run speaks
//! as, an adapter that runs the `zooid` of the tool generation the node
//! launches from, and the node's pause. Nothing a declaration or a child
//! writes grants any of it. The run's claimed feeder tells the node the
//! conversation the run's own agy named, and the node binds it only while
//! the run still holds custody of its offers, replacing whichever binding
//! is current. A child that ends with no successor retires its profile.
use super::delivery_policy::{POLICY, PROFILES, Provisioned};
use crate::{paths::ensure_private_dir, status::write_atomic};
use anyhow::{Context, Result, bail, ensure};
use faculties::spawn::handoff::{Handoff, RECIPIENT_FILE};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};
use triblespace::core::id::Id;

/// Where the node keeps the adapter shims it wrote, by content.
const ADAPTERS: &str = "spawn-agy-adapters";
/// A profile's own pause: its zooid ended with no successor.
const RETIRED: &str = "retired";
/// The operator's pause for every profile this node provisions.
pub(super) const PAUSED: &str = "spawn-agy-delivery.paused";

/// Where the receipt route of the node's zooid workspace is read from.
pub(super) type ReceiptRoot = Box<dyn Fn() -> Result<[u8; 32]> + Send + Sync>;

pub(super) struct SpawnDelivery {
    data: PathBuf,
    signer: [u8; 32],
    workspace: Id,
    zooid: PathBuf,
    state_dir: PathBuf,
    receipt_root: ReceiptRoot,
}

/// The executable a zooid's launch runs as `tool`: an absolute path as it
/// is, otherwise the first executable file named so on the launch's PATH,
/// which starts with the node's own build. Its target, so a later
/// activation of another generation changes nothing already provisioned.
pub(super) fn resolve_tool(tool: &str, path: &str) -> Result<PathBuf> {
    let _ = (tool, path);
    bail!("tools are not resolved yet")
}

/// A committed child the node provisions for.
pub(super) struct Child<'a> {
    pub(super) name: &'a str,
    pub(super) persona: Id,
    pub(super) agy_home: &'a Path,
}

impl SpawnDelivery {
    pub(super) fn new(
        data: &Path,
        signer: [u8; 32],
        workspace: Id,
        zooid: &Path,
        state_dir: &Path,
        receipt_root: ReceiptRoot,
    ) -> Result<Self> {
        let _ = (data, signer, workspace, zooid, state_dir, receipt_root);
        bail!("node-owned delivery is not provisioned yet")
    }

    /// Provision `child`'s profile; its path.
    pub(super) fn provision(&self, child: &Child) -> Result<PathBuf> {
        let _ = child;
        bail!("node-owned delivery is not provisioned yet")
    }

    /// Bind run `run` of `name` to `conversation`, as its claimed feeder
    /// told it.
    pub(super) fn bind(&self, name: &str, run: Id, conversation: &str) -> Result<Id> {
        let _ = (name, run, conversation);
        bail!("node-owned delivery is not provisioned yet")
    }

    /// `name` ended with no successor.
    pub(super) fn retire(&self, name: &str) -> Result<()> {
        let _ = name;
        bail!("node-owned delivery is not provisioned yet")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::core::id::genid;

    struct Node {
        _temp: tempfile::TempDir,
        data: PathBuf,
        state: PathBuf,
        zooid: PathBuf,
        home: PathBuf,
        signer: [u8; 32],
        workspace: Id,
        persona: Id,
    }

    fn node() -> Node {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let data = root.join("data");
        let state = root.join("state");
        let tools = root.join("tools");
        for dir in [&data, &state, &tools] {
            ensure_private_dir(dir).unwrap();
        }
        let zooid = tools.join("zooid");
        fs::write(&zooid, "#!/bin/sh\n").unwrap();
        Node {
            data,
            state,
            home: root.join("home").join("agy"),
            zooid,
            signer: [3; 32],
            workspace: *genid(),
            persona: *genid(),
            _temp: temp,
        }
    }

    fn delivery(node: &Node) -> SpawnDelivery {
        SpawnDelivery::new(
            &node.data,
            node.signer,
            node.workspace,
            &node.zooid,
            &node.state,
            Box::new(|| Ok([7; 32])),
        )
        .unwrap()
    }

    fn child<'a>(node: &'a Node, name: &'a str) -> Child<'a> {
        Child {
            name,
            persona: node.persona,
            agy_home: &node.home,
        }
    }

    fn profile(node: &Node, name: &str) -> Provisioned {
        let dir = node.data.join(PROFILES).join(name);
        Provisioned::load(&dir, Some(node.signer)).unwrap().unwrap()
    }

    /// The profile is the node's: its signer, workspace, the workspace's
    /// receipt route, the run's persona, an adapter that runs the node's
    /// own zooid, and the node's pause. The node's discovery finds it, and
    /// provisioning again changes nothing.
    #[test]
    fn a_committed_child_is_provisioned_from_what_the_node_holds() {
        let node = node();
        let delivery = delivery(&node);
        let dir = delivery.provision(&child(&node, "fed-one")).unwrap();
        assert_eq!(dir, node.data.join(PROFILES).join("fed-one"));
        let policy = profile(&node, "fed-one");
        assert_eq!(policy.provider, super::super::delivery_policy::Provider::SpawnAgy);
        assert_eq!(policy.workspace, node.workspace);
        assert_eq!(policy.persona, node.persona);
        assert_eq!(policy.receipt_root, [7; 32]);
        let adapter = policy.adapter.clone().unwrap();
        let shim = fs::read_to_string(&adapter).unwrap();
        assert!(shim.contains(&format!("{:?}", node.zooid.to_str().unwrap())), "{shim}");
        assert!(shim.contains("\"delivery-adapter\""), "{shim}");
        let recipient = faculties::spawn::handoff::Recipient::load(&dir).unwrap();
        assert_eq!(recipient.zooid, "fed-one");
        assert_eq!(recipient.state_dir, node.state);
        assert_eq!(recipient.agy_home, node.home);
        let (found, problems) = Provisioned::discover(&node.data, node.signer);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(found, [policy]);
        let before = fs::read(dir.join(POLICY)).unwrap();
        delivery.provision(&child(&node, "fed-one")).unwrap();
        assert_eq!(fs::read(dir.join(POLICY)).unwrap(), before);
        assert_eq!(found[0], profile(&node, "fed-one"), "the same policy digest");
    }

    /// A run that holds custody is bound to the conversation its agy
    /// named, and telling it again binds nothing new.
    #[test]
    fn a_run_in_custody_is_bound_once() {
        let node = node();
        let delivery = delivery(&node);
        delivery.provision(&child(&node, "fed-bound")).unwrap();
        let run = *genid();
        Handoff::new(&node.state, "fed-bound").open(run, 0).unwrap();
        let binding = delivery.bind("fed-bound", run, "c-first").unwrap();
        let current = profile(&node, "fed-bound").current().unwrap().unwrap();
        assert_eq!(current.binding, binding);
        assert_eq!(current.run, Some(run));
        assert_eq!(current.conversation, "c-first");
        assert_eq!(delivery.bind("fed-bound", run, "c-first").unwrap(), binding);
    }

    /// A run that does not hold custody is bound to nothing: one never
    /// opened, and one fenced.
    #[test]
    fn a_run_out_of_custody_is_bound_to_nothing() {
        let node = node();
        let delivery = delivery(&node);
        delivery.provision(&child(&node, "fed-out")).unwrap();
        let (never, fenced) = (*genid(), *genid());
        assert!(delivery.bind("fed-out", never, "c-never").is_err());
        let handoff = Handoff::new(&node.state, "fed-out");
        handoff.open(fenced, 0).unwrap();
        handoff.close(fenced).unwrap();
        assert!(delivery.bind("fed-out", fenced, "c-fenced").is_err());
        assert_eq!(profile(&node, "fed-out").current().unwrap(), None);
    }

    /// The successor's binding replaces its predecessor's and names it, so
    /// the predecessor's unresolved deliveries are looked up; the
    /// predecessor, fenced, binds nothing afterwards.
    #[test]
    fn a_successor_replaces_its_fenced_predecessor() {
        let node = node();
        let delivery = delivery(&node);
        delivery.provision(&child(&node, "fed-next")).unwrap();
        let handoff = Handoff::new(&node.state, "fed-next");
        let (first, second) = (*genid(), *genid());
        handoff.open(first, 0).unwrap();
        let old = delivery.bind("fed-next", first, "c-first").unwrap();
        handoff.close(first).unwrap();
        delivery.provision(&child(&node, "fed-next")).unwrap();
        handoff.open(second, 0).unwrap();
        let new = delivery.bind("fed-next", second, "c-second").unwrap();
        assert_ne!(new, old);
        let policy = profile(&node, "fed-next");
        let current = policy.current().unwrap().unwrap();
        assert_eq!((current.run, current.conversation.as_str()), (Some(second), "c-second"));
        let (_, predecessor) = policy
            .adapter_authority(&current.clone().into())
            .unwrap();
        let predecessor = predecessor.unwrap();
        assert_eq!(
            (predecessor.id, predecessor.run, predecessor.conversation.as_str()),
            (old, Some(first), "c-first")
        );
        assert!(delivery.bind("fed-next", first, "c-first").is_err());
        assert_eq!(profile(&node, "fed-next").current().unwrap().unwrap().binding, new);
    }

    /// While the node's delivery is paused nothing is bound; once it is
    /// not, the same run binds, once.
    #[test]
    fn a_bind_refused_while_paused_binds_once_resumed() {
        let node = node();
        let delivery = delivery(&node);
        delivery.provision(&child(&node, "fed-paused")).unwrap();
        let run = *genid();
        Handoff::new(&node.state, "fed-paused").open(run, 0).unwrap();
        fs::write(node.data.join(PAUSED), "").unwrap();
        assert!(delivery.bind("fed-paused", run, "c-paused").is_err());
        fs::remove_file(node.data.join(PAUSED)).unwrap();
        let binding = delivery.bind("fed-paused", run, "c-paused").unwrap();
        assert_eq!(delivery.bind("fed-paused", run, "c-paused").unwrap(), binding);
    }

    /// The adapter runs the zooid the node's launches run: the first on
    /// the launch PATH, resolved; an absolute one as it is; none found
    /// refuses.
    #[test]
    fn the_adapter_runs_the_zooid_the_launch_path_finds_first() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (own, installed, empty) = (root.join("own"), root.join("installed"), root.join("empty"));
        for dir in [&own, &installed, &empty] {
            fs::create_dir(dir).unwrap();
        }
        let generation = root.join("generation-7-zooid");
        for file in [&generation, &installed.join("zooid")] {
            fs::write(file, "#!/bin/sh\n").unwrap();
            fs::set_permissions(file, fs::Permissions::from_mode(0o755)).unwrap();
        }
        symlink(&generation, own.join("zooid")).unwrap();
        fs::write(empty.join("zooid"), "not executable").unwrap();
        let path = format!("{}:{}:{}", empty.display(), own.display(), installed.display());
        assert_eq!(resolve_tool("zooid", &path).unwrap(), generation);
        let absolute = installed.join("zooid");
        assert_eq!(resolve_tool(absolute.to_str().unwrap(), "").unwrap(), absolute);
        assert!(resolve_tool("zooid", &empty.display().to_string()).is_err());
    }

    /// A zooid that ended with no successor dispatches nothing more, but
    /// its grant stays as evidence; its next context, provisioned again,
    /// binds as its successor.
    #[test]
    fn retirement_stops_dispatch_and_keeps_the_grant_for_the_next_context() {
        let node = node();
        let delivery = delivery(&node);
        let dir = delivery.provision(&child(&node, "fed-rest")).unwrap();
        let handoff = Handoff::new(&node.state, "fed-rest");
        let (first, later) = (*genid(), *genid());
        handoff.open(first, 0).unwrap();
        let old = delivery.bind("fed-rest", first, "c-first").unwrap();
        handoff.close(first).unwrap();
        delivery.retire("fed-rest").unwrap();
        assert_eq!(profile(&node, "fed-rest").current().unwrap(), None);
        assert!(dir.join(super::super::delivery_policy::GRANT).is_file());
        delivery.retire("fed-rest").unwrap();
        delivery.provision(&child(&node, "fed-rest")).unwrap();
        handoff.open(later, 0).unwrap();
        let new = delivery.bind("fed-rest", later, "c-later").unwrap();
        let policy = profile(&node, "fed-rest");
        let current = policy.current().unwrap().unwrap();
        let (_, predecessor) = policy.adapter_authority(&current.into()).unwrap();
        assert_eq!(predecessor.map(|p| p.id), Some(old));
        assert_ne!(new, old);
        delivery.retire("never-provisioned").unwrap();
    }
}
