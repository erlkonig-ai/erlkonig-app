use super::*;
use crate::runtime::Runtime;
use crate::{
    init,
    node_store::{NodeSettings, NodeStore},
    paths::Layout,
    pile_upgrade::StartupControl,
};
use anyhow::bail;
use ed25519_dalek::SigningKey;
use faculties::orient::WakeTint;
use faculties::relations::{ProfileInput, person_fragment};
use faculties::schemas::{archive_v3, blockdag, relations, spawn as schema};
use faculties::spawn::{
    DeclareWish, DespawnRequest, Exit, Place, PlaceWish, Renderer, SettleRequest, SpawnRequest,
    UnitSpec, WaiterSpec,
};
use std::{
    path::Path,
    process::{Child, Command},
    thread,
    time::{Duration, Instant},
};
use triblespace::core::collection::{
    AdmissionPolicy, CollectionPolicy, CollectionRead, CollectionRecord, CollectionRecordSelector,
    CollectionStoreExt,
};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::core::signing::SigningPublicKey;
use triblespace::prelude::*;

const PUBLISHER: &str = "Fixture publisher";

#[cfg(feature = "embedded-drive")]
mod embedded_residents;
#[cfg(unix)]
mod incomplete_read;
mod recurring;
#[cfg(unix)]
mod workspace_drain;

#[cfg(unix)]
#[test]
fn each_hosted_launch_pins_the_current_zooid_for_its_hook_and_shim() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let alias = root.join("current");
    let mut launch = LaunchConfig::under_home(&root);
    launch.spawn = "zooid".into();
    launch.path = alias.display().to_string();
    let provision = PlacementExecutor::new(*genid(), root.clone(), Provider::Agy, launch)?;
    for release in ["first", "second"] {
        let dir = root.join(release);
        std::fs::create_dir(&dir)?;
        let tool = dir.join("zooid");
        std::fs::write(&tool, "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(tool, std::fs::Permissions::from_mode(0o700))?;
    }
    symlink(root.join("first"), &alias)?;
    let first = provision.hosted_launch(None)?;
    std::fs::remove_file(&alias)?;
    symlink(root.join("second"), &alias)?;
    let second = provision.hosted_launch(None)?;
    assert_eq!(Path::new(&first.spawn), root.join("first/zooid"));
    assert_eq!(Path::new(&second.spawn), root.join("second/zooid"));
    assert!(first.parent_owned && second.parent_owned);
    assert_eq!(provision.launch.spawn, "zooid");
    Ok(())
}

#[derive(Default)]
struct FixtureLauncher {
    starts: Mutex<Vec<(String, String)>>,
    child: Mutex<Option<(String, Child)>>,
}

impl Launcher for FixtureLauncher {
    fn start(&self, unit: &UnitSpec) -> Result<()> {
        let mut command = Command::new("/bin/bash");
        command
            .arg(&unit.script)
            .current_dir(&unit.workdir)
            .env_clear();
        if unit.unit == faculties::spawn::unit_for("fixture-active")
            || unit.unit == faculties::spawn::unit_for("fixture-recurring") {
            let mut active = self.child.lock().unwrap();
            ensure!(
                active.is_none(),
                "fixture launcher received a duplicate active unit"
            );
            *active = Some((unit.unit.clone(), command.spawn()?));
            self.starts
                .lock()
                .unwrap()
                .push((unit.unit.clone(), String::new()));
            return Ok(());
        }
        let output = command.output()?;
        ensure!(
            output.status.success(),
            "fixture executor failed: {:?}",
            output
        );
        self.starts
            .lock()
            .unwrap()
            .push((unit.unit.clone(), String::from_utf8(output.stdout)?));
        Ok(())
    }

    fn start_waiter(&self, _: &WaiterSpec) -> Result<()> {
        bail!("fixture executor does not roll over")
    }

    fn state(&self, unit: &str) -> Result<String> {
        if let Some((owned, child)) = self.child.lock().unwrap().as_mut() {
            if owned == unit && child.try_wait()?.is_none() {
                return Ok("active".into());
            }
        }
        Ok("inactive".into())
    }

    fn stop(&self, unit: &str) -> Result<()> {
        if let Some((owned, child)) = self.child.lock().unwrap().as_mut() {
            if owned == unit && child.try_wait()?.is_none() {
                child.kill()?;
            }
        }
        Ok(())
    }
}

impl Drop for FixtureLauncher {
    fn drop(&mut self) {
        if let Some((_, mut child)) = self.child.get_mut().unwrap().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct FixtureWake;

impl Renderer for FixtureWake {
    fn tint(&self, _: &Storage, _: &str) -> Result<WakeTint> {
        Ok(WakeTint::default())
    }

    fn wake(&self, _: &Storage, _: Option<&WakeTint>, _: usize, _: Option<Id>) -> Result<String> {
        Ok("Synthetic wake for the fixture executor.".into())
    }
}

struct Scratch {
    layout: Layout,
    signer: SigningKey,
    provision: PlacementExecutor,
    launcher: Arc<FixtureLauncher>,
    /// Whether this node's Spawn route is a keyed successor, so that its
    /// Storage runs as the node's typed `self.key`.
    typed: bool,
}

/// The typed ML-DSA-44 public key blob of a switched scratch node, read
/// from its own key file: independent of anything the app reports.
fn typed_key(layout: &Layout) -> Result<triblespace::core::blob::Blob<SigningPublicKey>> {
    match triblespace::core::signing_key_file::load_any(&layout.default_key())? {
        triblespace::core::signing_key_file::LoadedKey::Typed(signer) => Ok(signer.public_key()),
        triblespace::core::signing_key_file::LoadedKey::Legacy(_) => {
            bail!("{} is not a typed key", layout.default_key().display())
        }
    }
}

/// A keyed successor whose READ and WRITE are each one ML-DSA-44
/// quorum binding over `roots` at threshold 1: the keyed form of the
/// one-of-two policy the pair's legacy collections keep.
fn successor_descriptor(
    name: &str,
    roots: &[triblespace::core::blob::Blob<SigningPublicKey>],
) -> Result<Fragment> {
    use triblespace::core::capability::capability_action;
    use triblespace::core::collection::successor::quorum_binding;
    use triblespace::core::collection::{ACTION_READ, ACTION_WRITE};
    let read = quorum_binding(
        entity! { capability_action: ACTION_READ },
        roots.iter().cloned(),
        1,
    )?;
    let write = quorum_binding(
        entity! { capability_action: ACTION_WRITE },
        roots.iter().cloned(),
        1,
    )?;
    Ok(triblespace::core::collection::descriptor::named_with_policies::<
        blobencodings::SimpleArchive,
    >(name, read + write))
}

impl Scratch {
    /// An unswitched node: every collection on `policy`, the legacy path.
    fn configure(
        layout: Layout,
        signer: SigningKey,
        policy: CollectionPolicy,
        person: Id,
        history: &Fragment,
        maintenance_enabled: bool,
    ) -> Result<Self> {
        Self::configure_with(layout, signer, policy, None, person, history, maintenance_enabled)
    }

    /// A switched node alone, with its own key on every migrated route.
    fn configure_switched(
        layout: Layout,
        signer: SigningKey,
        policy: CollectionPolicy,
        person: Id,
        history: &Fragment,
        maintenance_enabled: bool,
    ) -> Result<Self> {
        let roots = [typed_key(&layout)?];
        Self::configure_with(layout, signer, policy, Some(&roots), person, history, maintenance_enabled)
    }

    fn configure_with(
        layout: Layout,
        signer: SigningKey,
        policy: CollectionPolicy,
        roots: Option<&[triblespace::core::blob::Blob<SigningPublicKey>]>,
        person: Id,
        history: &Fragment,
        maintenance_enabled: bool,
    ) -> Result<Self> {
        let typed = roots.is_some();
        // A switched node's configuration is its keyed successor.
        let mut node = if typed {
            NodeStore::open_node(&layout.default_pile(), &layout.default_key())?
        } else {
            NodeStore::open(&layout.default_pile(), signer.clone())?
        };
        let view = node.config()?;
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )?;
        let mut workspace = crate::workspace::Workspace::new("Placement fixture");
        let mut route = |name: &str| -> Result<_> {
            Ok(match roots {
                Some(keys) => node
                    .pile
                    .register_collection::<blobencodings::SimpleArchive>(successor_descriptor(name, keys)?)?,
                None => node.pile.collection(name, policy.clone())?,
            })
        };
        let archive = route("archive")?;
        let spawn = route("spawn")?;
        let relations = route("relations")?;
        let messages = route("message")?;
        workspace
            .routes
            .insert(schema::DEFAULT_SCOPE_ID, spawn.handle());
        workspace
            .routes
            .insert(blockdag::DEFAULT_SCOPE_ID, archive.handle());
        workspace
            .routes
            .insert(relations::DEFAULT_SCOPE_ID, relations.handle());
        workspace.routes.insert(
            faculties::schemas::message::DEFAULT_SCOPE_ID,
            messages.handle(),
        );
        node.writer
            .commit(&mut node.pile, archive, history.clone())?;
        let (profile, _, _) = person_fragment(
            person,
            ProfileInput {
                label: PUBLISHER.into(),
                ..Default::default()
            },
        )?;
        node.writer.commit(&mut node.pile, relations, profile)?;
        // These are direct fixture writes. Ordinary publishers keep their
        // own attachments usable as part of the Faculty write.
        let upkeep = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        for root in [archive, relations] {
            match node.writer.clone() {
                // A switched node's store believes H's keyed ATTACHes only.
                crate::node_keys::NodeWriter::Keyed(keyed) => {
                    upkeep.block_on(faculties::storage::ensure_downstream_keyed(
                        &mut node.pile,
                        root,
                        &[],
                        keyed.signer(),
                    ))?;
                }
                crate::node_keys::NodeWriter::Legacy(_) => {
                    upkeep.block_on(faculties::storage::ensure_downstream(
                        &mut node.pile,
                        root,
                        &signer,
                    ))?;
                }
            }
        }
        let view = node.config()?;
        workspace.id = node.put_workspace(&view, &workspace)?;
        node.close()?;

        let mut launch = LaunchConfig::under_home(&layout.dir);
        launch.faculties = if cfg!(target_os = "macos") {
            "/usr/bin/true"
        } else {
            "/bin/true"
        }
        .into();
        launch.local = Some(vec![
            "/usr/bin/printf".into(),
            "fixture resume=%s\\n".into(),
            "{resume}".into(),
        ]);
        let mut provision =
            PlacementExecutor::new(workspace.id, layout.dir.clone(), Provider::Local, launch)?;
        let launcher = Arc::new(FixtureLauncher::default());
        provision.launcher = launcher.clone();
        provision.renderer = Some(Arc::new(FixtureWake));
        Ok(Self {
            layout,
            signer,
            provision,
            launcher,
            typed,
        })
    }

    /// This node's typed key, from its own key file.
    fn typed_key(&self) -> Result<triblespace::core::blob::Blob<SigningPublicKey>> {
        typed_key(&self.layout)
    }

    /// This node's NodeStore, as the runtime opens it.
    fn node(&self) -> Result<NodeStore> {
        if self.typed {
            NodeStore::open_node(&self.layout.default_pile(), &self.layout.default_key())
        } else {
            NodeStore::open(&self.layout.default_pile(), self.signer.clone())
        }
    }

    fn fixture_spawn(&self) -> Result<Spawn> {
        let mut node = self.node()?;
        let workspace = node
            .config()?
            .runtime_workspace(self.provision.workspace)?
            .with_context(|| {
                format!(
                    "zooid workspace {:X} is unavailable",
                    self.provision.workspace
                )
            })?;
        node.close()?;
        let storage = if self.typed {
            // A switched node's Storage runs as its typed self.key; the
            // retained key's public half is its placement name only.
            Storage::shared_local(self.layout.default_pile(), Some(self.layout.default_key()))
                .with_workspace(
                    workspace,
                    faculties::storage::NodeId::Keyed {
                        public: self.typed_key()?,
                        place: Some(self.signer.verifying_key()),
                    },
                )
        } else {
            // Before the switch the active signer is still the legacy key.
            Storage::shared_local(
                self.layout.default_pile(),
                Some(crate::node_keys::content_key(&self.layout.default_key())?),
            )
            .with_workspace(workspace, self.signer.verifying_key())
        };
        Ok(
            Spawn::new(storage, self.provision.launch.clone())
                .with_launcher(self.launcher.clone()),
        )
    }

    fn start(&self) -> Result<Runtime> {
        let control = StartupControl::new(false).with_placement_executor(self.provision.clone());
        Runtime::start_controlled_with_guard(&self.layout, &control, Arc::new(|| Ok(())))
    }
}

/// Seed an existing named zooid (core + stored name) before calling `Spawn::spawn`
/// with an explicit `name`, matching `faculties >= 11ede008` where `name` only
/// addresses an already-existing zooid or persona while remaining compatible with
/// earlier `faculties` pins.
pub(super) fn seed_named_zooid(spawn: &Spawn, name: &str, brief: &str) -> Result<()> {
    if spawn.show(name).is_ok() {
        return Ok(());
    }
    let (mut seeded, zooid, _) = faculties::spawn::spawn_core(brief)?;
    seeded += faculties::spawn::name_fragment(zooid, name, None);
    let storage = spawn.storage();
    // As Spawn itself publishes on this line: as the node, through the keyed
    // writer on a switched node, whose Spawn route is a keyed successor the
    // retained key may not write.
    storage.with_authored(|authored, runtime| {
        let node = authored.key().id();
        let collection = storage.open_collection_write_as(
            authored.store(),
            schema::DEFAULT_SCOPE_ID,
            &node,
            runtime,
        )?;
        authored.commit(collection, seeded)?;
        authored.ensure_downstream(collection)?;
        Ok(())
    })
}

fn publish(spawn: &Spawn, name: &str, place: PlaceWish) -> Result<faculties::spawn::Spawned> {
    publish_with_rights(spawn, name, place, None)
}

fn publish_with_rights(spawn: &Spawn, name: &str, place: PlaceWish, rights: Option<schema::Rights>) -> Result<faculties::spawn::Spawned> {
    let brief = format!("Non-model fixture {name}");
    seed_named_zooid(spawn, name, &brief)?;
    spawn.spawn(&SpawnRequest {
        name: Some(name.into()),
        brief: Some(brief),
        spawner: PUBLISHER.into(),
        place,
        declare: DeclareWish {
            launch: faculties::spawn::LaunchWish { rights, ..Default::default() },
            ..Default::default()
        },
        occurrence: None,
    })
}

fn publish_with_project(fixture: &Scratch, spawn: &Spawn, name: &str, project_id: Id) -> Result<()> {
    let mut rights = schema::Rights::primary(spawn.storage())?;
    let mut node = fixture.node()?;
    let extra = node.config()?.workspace(project_id)?.context("missing project")?;
    node.close()?;
    for handle in extra.routes.values() {
        rights.read.insert(*handle);
        rights.write.insert(*handle);
        rights.delegate.insert(*handle);
    }
    publish_with_rights(spawn, name, PlaceWish::Here, Some(rights))?;
    Ok(())
}

fn wait_for_start(runtime: &Runtime) -> crate::status::ZooidStart {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = runtime.status();
        if let Some(started) = status.last_zooid_start {
            return started;
        }
        assert!(Instant::now() < deadline, "placement timed out: {status:?}");
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn standalone_local_cannot_run_a_narrowed_declaration() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (layout, signer) = scratch_identity(&dir.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let fixture = Scratch::configure_switched(
        layout, signer, policy, genid().id, &Fragment::empty(), false,
    )?;
    let spawn = fixture.fixture_spawn()?;
    let rights = schema::Rights::requested(spawn.storage(), &["read".into()])?;
    let declared = publish_with_rights(&spawn, "fixture-narrow", PlaceWish::Here, Some(rights))?;
    let result = spawn.realise(&RealiseRequest {
        name: declared.name.clone(),
        workdir: Some(dir.path().into()),
        effort: None,
        provider: Some(Provider::Local),
        cover: CoverWish::default(),
        resident: false,
        spawner: None,
        declaration: Some(declared.declaring.declaration),
        first_only: true,
        occurrence: None,
        workdir_root: None,
    });
    let error = result.err().context("local command accepted narrowed access")?;
    assert!(format!("{error:#}").contains("full primary rights"), "{error:#}");
    assert!(fixture.launcher.starts.lock().unwrap().is_empty());
    assert!(spawn.show(&declared.name)?.runs.is_empty());
    spawn.storage().close()?;
    Ok(())
}

#[test]
fn exact_workspace_with_read_only_archive_starts_nothing() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (layout, signer) = scratch_identity(&directory.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let mut fixture = Scratch::configure_switched(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;
    let mut node = fixture.node()?;
    let root = node.pile.collection(
        "read-only archive",
        CollectionPolicy::new(
            AdmissionPolicy::Open,
            AdmissionPolicy::direct(SigningKey::from_bytes(&[24; 32]).verifying_key()),
        ),
    )?;
    let config = node.config()?;
    let mut workspace = config.workspace(fixture.provision.workspace)?.unwrap();
    workspace
        .routes
        .insert(blockdag::DEFAULT_SCOPE_ID, root.handle());
    fixture.provision.workspace = node.put_workspace(&config, &workspace)?;
    node.close()?;

    let publisher = fixture.fixture_spawn()?;
    let rights = schema::Rights::requested(publisher.storage(), &["read".into()])?;
    let intent = publish_with_rights(&publisher, "fixture-read-only", PlaceWish::Here, Some(rights))?;
    let mut runtime = fixture.start()?;
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let status = runtime.status();
        if status
            .zooid_placement_problem
            .as_deref()
            .is_some_and(|error| error.contains("Archive WRITE"))
        {
            assert!(status.last_zooid_start.is_none());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "placement did not report missing WRITE: {status:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
    assert!(publisher.show(&intent.name)?.runs.is_empty());
    assert!(fixture.launcher.starts.lock().unwrap().is_empty());
    runtime.finish()?;
    publisher.storage().close()?;
    Ok(())
}

fn archived_tail(name: &str) -> Result<(Fragment, Id)> {
    let context = genid();
    let mut facts =
        faculties::archive_v3::node(None, faculties::archive_v3::sense("Earlier fixture input"))?;
    let tail = facts.root().unwrap();
    let witness = faculties::archive_v3::witness(genid().id, tail)?;
    let occurrence =
        faculties::archive_v3::occurrence(witness.root().unwrap(), Default::default())?;
    let occurrence_id = occurrence.root().unwrap();
    facts += witness;
    facts += occurrence;
    facts += entity! { &context @ archive_v3::context::zooid: name.to_owned() };
    facts += entity! { ExclusiveId::force_ref(&occurrence_id) @ archive_v3::context::in_context: context.id };
    Ok((facts, tail))
}

fn scratch_identity(root: &Path) -> Result<(Layout, SigningKey)> {
    let (layout, signer) = unswitched_identity(root)?;
    crate::node_keys::switched_fixture(&layout.default_key());
    Ok((layout, signer))
}

/// A node before the /38 key switch: its legacy key signs everything.
fn unswitched_identity(root: &Path) -> Result<(Layout, SigningKey)> {
    std::fs::create_dir(root)?;
    let layout = Layout::new(root);
    let signer = init::prepare(&layout.bootstrap()).map_err(anyhow::Error::msg)?;
    Ok((layout, signer))
}

#[test]
fn local_default_and_explicit_key_use_one_declaration_and_one_initial_context() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (layout, signer) = scratch_identity(&directory.path().join("node"))?;
    let host = signer.verifying_key().to_inline();
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let fixture = Scratch::configure_switched(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;
    let publisher = fixture.fixture_spawn()?;
    let here = publish(&publisher, "fixture-here", PlaceWish::Here)?;
    let explicit = publish(&publisher, "fixture-here", PlaceWish::At(Place::Host(host)))?;
    assert_eq!(here.declaring.declaration, explicit.declaring.declaration);
    assert_eq!(here.declaring.place, Place::Host(host));
    assert!(publisher.show(&here.name)?.runs.is_empty());
    let rested = publish(&publisher, "fixture-rested-here", PlaceWish::Here)?;
    publisher.despawn(&DespawnRequest {
        name: rested.name.clone(),
        persona: PUBLISHER.into(),
        report: None,
        reason: None,
    })?;
    assert!(fixture.launcher.starts.lock().unwrap().is_empty());
    publisher.storage().close()?;
    let mut runtime = fixture.start()?;
    let start = wait_for_start(&runtime);
    assert_eq!(
        start.declaration,
        Some(format!("{:x}", here.declaring.declaration))
    );
    runtime.finish()?;

    // A restart forgets all node-process state. The signed run observation
    // still prevents launching the same initial context again.
    let mut runtime = fixture.start()?;
    thread::sleep(Duration::from_millis(2200));
    assert!(runtime.status().zooid_placement_problem.is_none());
    assert_eq!(fixture.launcher.starts.lock().unwrap().len(), 1);
    runtime.finish()?;
    let publisher = fixture.fixture_spawn()?;
    let rested = publisher.show(&rested.name)?;
    assert!(rested.runs.is_empty());
    assert_eq!(rested.declared.heads[0].single_place()?, Place::Rest);
    publisher.storage().close()?;
    Ok(())
}

#[test]
fn synced_declaration_starts_once_on_the_receiving_node() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (a_layout, a_key) = scratch_identity(&directory.path().join("publisher"))?;
    let (b_layout, b_key) = scratch_identity(&directory.path().join("receiver"))?;
    let other_key = SigningKey::from_bytes(&[23; 32]);
    let roots = AdmissionPolicy::quorum([a_key.verifying_key(), b_key.verifying_key()], 1, None)?;
    let policy = CollectionPolicy::new(roots.clone(), roots);
    let keys = [typed_key(&a_layout)?, typed_key(&b_layout)?];
    let person = genid().id;
    let name = "fixture-remote";
    let (history, tail) = archived_tail(name)?;
    let a = Scratch::configure_with(
        a_layout,
        a_key,
        policy.clone(),
        Some(&keys),
        person,
        &history,
        true,
    )?;
    let b = Scratch::configure_with(
        b_layout,
        b_key,
        policy,
        Some(&keys),
        person,
        &history,
        true,
    )?;
    let publisher = a.fixture_spawn()?;
    let b_host = b.signer.verifying_key().to_inline();
    let expected = publish(&publisher, name, PlaceWish::At(Place::Host(b_host)))?;
    let elsewhere = PlaceWish::At(Place::Host(other_key.verifying_key().to_inline()));
    let wrong = publish(&publisher, "fixture-wrong-host", elsewhere)?;
    let rest = publish(&publisher, "fixture-at-rest", elsewhere)?;
    publisher.despawn(&DespawnRequest {
        name: rest.name.clone(),
        persona: PUBLISHER.into(),
        report: None,
        reason: None,
    })?;
    for row in [&expected, &wrong, &rest] {
        assert!(publisher.show(&row.name)?.runs.is_empty());
    }
    assert!(a.launcher.starts.lock().unwrap().is_empty());
    let receiver = b.fixture_spawn()?;
    assert!(
        receiver.placed(b_host)?.zooids.is_empty(),
        "nothing is preseeded in Spawn"
    );
    receiver.storage().close()?;

    let mut source = a.start()?;
    let mut target = b.start()?;
    let start = wait_for_start(&target);
    eprintln!(
        "scratch sync sockets: publisher {:?}, receiver {:?}",
        source.status().node.bound_sockets,
        target.status().node.bound_sockets,
    );
    assert_eq!(
        start.declaration,
        Some(format!("{:x}", expected.declaring.declaration))
    );
    assert_eq!(start.resumes, Some(format!("{tail:x}")));
    assert_eq!(
        b.launcher.starts.lock().unwrap()[0].1.trim(),
        format!("fixture resume={tail:x}")
    );

    // Realization replicates back, and the sender still starts nothing.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match publisher.show(name) {
            Ok(view) => {
                if let [run] = view.runs.as_slice() {
                    assert_eq!(format!("{:x}", run.id), start.run);
                    assert_eq!(run.realises, [expected.declaring.declaration]);
                    assert_eq!(run.resumes, [tail]);
                    break;
                }
            }
            // A received record can precede its body or this host's MAP.
            // Keep the existing replication wait, not a fixture-side upkeep
            // or an assumption that incomplete history means no run exists.
            Err(error) if error.downcast_ref::<faculties::storage::IncompleteAttachedRead>().is_some() => {
                assert!(Instant::now() < deadline,
                    "realization synced but its stored view remained pending: {error:#}");
            }
            Err(error) => return Err(error),
        }
        assert!(Instant::now() < deadline, "realization did not sync back");
        thread::sleep(Duration::from_millis(100));
    }
    let run = Id::from_hex(&start.run).unwrap();
    assert_run_signer(&publisher, run, &b.typed_key()?)?;
    publisher.storage().close()?;

    let receiver = b.fixture_spawn()?;
    assert!(receiver.show(&wrong.name)?.runs.is_empty());
    let rested = receiver.show(&rest.name)?;
    assert!(rested.runs.is_empty());
    assert_eq!(rested.declared.heads[0].single_place()?, Place::Rest);
    receiver.storage().close()?;
    thread::sleep(Duration::from_millis(2200));
    assert!(a.launcher.starts.lock().unwrap().is_empty());
    assert_eq!(b.launcher.starts.lock().unwrap().len(), 1);
    assert!(target.status().zooid_placement_problem.is_none());
    target.finish()?;
    source.finish()?;
    Ok(())
}

/// A placement declared before its host switched names that host by its
/// Ed25519 key, which after the switch is the host's placement name only. It
/// still reaches only that host, and the host signs the new run with its
/// typed key; the publisher starts nothing.
#[test]
fn a_pre_switch_placement_reaches_only_its_host_which_signs_the_run_as_its_typed_key()
-> Result<()> {
    use triblespace::core::signing::SCHEME_ML_DSA_44;
    use triblespace::core::signing_key_file::{self, switch};
    let directory = tempfile::tempdir()?;
    let (a_layout, a_key) = scratch_identity(&directory.path().join("publisher"))?;
    // B before its switch: the legacy key active, the typed key prepared.
    let (b_layout, b_key) = unswitched_identity(&directory.path().join("receiver"))?;
    let b_next = b_layout.default_key().with_file_name(switch::NEXT_NAME);
    let b_typed = signing_key_file::init_typed(&b_next, SCHEME_ML_DSA_44)?.public_key();
    let roots = AdmissionPolicy::quorum([a_key.verifying_key(), b_key.verifying_key()], 1, None)?;
    let policy = CollectionPolicy::new(roots.clone(), roots);
    let keys = [typed_key(&a_layout)?, b_typed.clone()];
    let person = genid().id;
    let name = "fixture-pre-switch";
    let (history, tail) = archived_tail(name)?;
    let a = Scratch::configure_with(
        a_layout,
        a_key,
        policy.clone(),
        Some(&keys),
        person,
        &history,
        true,
    )?;
    let publisher = a.fixture_spawn()?;
    let b_place = b_key.verifying_key().to_inline();
    let declared = publish(&publisher, name, PlaceWish::At(Place::Host(b_place)))?;
    assert!(publisher.show(name)?.runs.is_empty());

    // B switches: its legacy key retained beside it, its typed key active.
    std::fs::rename(
        b_layout.default_key(),
        b_layout.default_key().with_file_name(switch::RETIRED_NAME),
    )?;
    std::fs::rename(&b_next, b_layout.default_key())?;
    let b = Scratch::configure_with(
        b_layout,
        b_key,
        policy,
        Some(&keys),
        person,
        &history,
        true,
    )?;
    assert_eq!(b.typed_key()?, b_typed);
    let mut source = a.start()?;
    let mut target = b.start()?;
    let start = wait_for_start(&target);
    assert_eq!(
        start.declaration,
        Some(format!("{:x}", declared.declaring.declaration))
    );
    assert_eq!(start.resumes, Some(format!("{tail:x}")));
    let run = Id::from_hex(&start.run).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match publisher.show(name) {
            Ok(view) if view.runs.iter().any(|observed| observed.id == run) => break,
            Ok(_) => {}
            Err(error)
                if error
                    .downcast_ref::<faculties::storage::IncompleteAttachedRead>()
                    .is_some() => {}
            Err(error) => return Err(error),
        }
        assert!(Instant::now() < deadline, "the run did not reach the publisher");
        thread::sleep(Duration::from_millis(100));
    }
    assert_run_signer(&publisher, run, &b_typed)?;
    publisher.storage().close()?;
    thread::sleep(Duration::from_millis(2200));
    assert!(a.launcher.starts.lock().unwrap().is_empty());
    assert_eq!(b.launcher.starts.lock().unwrap().len(), 1);
    target.finish()?;
    source.finish()?;
    Ok(())
}

/// The run's realisation, as the Spawn successor holds it: exactly one
/// keyed COMMIT whose facts say `run` realises a declaration, verified,
/// admitted to WRITE on that exact successor, and authored by `signer`'s
/// handle. Any legacy COMMIT of that realisation fails, as does a second
/// author occurrence.
fn assert_run_signer(
    spawn: &Spawn,
    run: Id,
    signer: &triblespace::core::blob::Blob<SigningPublicKey>,
) -> Result<()> {
    use faculties::schemas::spawn::spawn as attrs;
    use triblespace::core::capability::{CapabilityResource, QuorumOutcome};
    use triblespace::core::collection::successor::decide_write;
    use triblespace::core::repo::{KeyedCommitRead, KeyedProofRead};
    use triblespace::prelude::blobencodings::SimpleArchive;

    let root = spawn.storage().collection_routes().unwrap()[&schema::DEFAULT_SCOPE_ID];
    // A fresh read-only observation of the pile: every claim stored for the
    // successor, admitted or not, so this check decides admission itself.
    let snapshot = crate::node_store::read_only_snapshot(
        spawn.storage().path(),
        SigningKey::from_bytes(&[0; 32]).verifying_key(),
    )?;
    let realises = |data| -> Result<bool> {
        let facts: TribleSet = BlobStoreGet::get(
            &snapshot,
            inlineencodings::Handle::<SimpleArchive>::from_hash(data),
        )?;
        Ok(exists!(pattern!(&facts, [{ run @ attrs::realises: _?declaration }])))
    };
    let selection = [CollectionRecordSelector::Collection(root)]
        .into_iter()
        .collect();
    let mut legacy = Vec::new();
    for record in snapshot.select_records(&selection)? {
        if let CollectionRecord::Commit(commit) = record {
            if realises(commit.data())? {
                legacy.push(commit.public_key());
            }
        }
    }
    assert!(
        legacy.is_empty(),
        "run {run:x} has a legacy copy signed by {legacy:?}"
    );
    let proofs = snapshot.keyed_proofs(CapabilityResource::from(root))?;
    let mut authors = Vec::new();
    for commit in snapshot.keyed_commits(root)? {
        if !realises(commit.data())? {
            continue;
        }
        commit.verify(&snapshot)?;
        assert_eq!(
            decide_write(&snapshot, root, &commit, &proofs),
            QuorumOutcome::Met,
            "the realisation's keyed COMMIT is not admitted to WRITE the Spawn successor"
        );
        authors.push(commit.public_key());
    }
    assert_eq!(authors, [signer.get_handle()]);
    Ok(())
}

#[test]
fn rest_admits_no_successor_and_leaves_the_active_child_to_finish() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (layout, signer) = scratch_identity(&directory.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let mut fixture = Scratch::configure_switched(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;
    let release = fixture.layout.dir.join("release");
    fixture.provision.launch.local = Some(vec![
        "/bin/bash".into(),
        "-c".into(),
        "until test -e \"$1\"; do sleep 0.02; done".into(),
        "fixture".into(),
        release.to_str().unwrap().into(),
    ]);

    let publisher = fixture.fixture_spawn()?;
    let declaration = publish(&publisher, "fixture-active", PlaceWish::Here)?;
    let mut runtime = fixture.start()?;
    let start = wait_for_start(&runtime);
    assert_eq!(
        start.declaration,
        Some(format!("{:x}", declaration.declaring.declaration))
    );
    assert_eq!(fixture.launcher.state(&start.unit)?, "active");

    let rested = publisher.despawn(&DespawnRequest {
        name: declaration.name.clone(),
        persona: PUBLISHER.into(),
        report: None,
        reason: None,
    })?;
    thread::sleep(Duration::from_millis(1200));
    assert_eq!(fixture.launcher.state(&start.unit)?, "active");
    std::fs::write(&release, [])?;
    let (_, mut child) = fixture.launcher.child.lock().unwrap().take().unwrap();
    assert!(child.wait()?.success());
    let run = Id::from_hex(&start.run).unwrap();
    publisher.settle(&SettleRequest {
        name: declaration.name.clone(),
        run,
        exit: Exit::from_systemd("exited", "0", "success"),
        report: None,
        usage: None,
    })?;

    thread::sleep(Duration::from_millis(1200));
    let observed = publisher.show(&declaration.name)?;
    assert_eq!(observed.declared.heads[0].id, rested.declaration);
    assert_eq!(observed.runs.len(), 1);
    assert!(observed.runs[0].ended());
    assert_eq!(fixture.launcher.starts.lock().unwrap().len(), 1);
    assert!(runtime.status().zooid_placement_problem.is_none());
    publisher.storage().close()?;
    runtime.finish()?;
    Ok(())
}

/// Drive the ordinary placement and maintenance workers without calling the
/// observer, publishing a synthetic tick, or starting a model.
#[cfg(unix)]
#[test]
fn idle_rule_places_one_turn_after_the_initial_run_without_more_goal_edits() -> Result<()> {
    use faculties::goals::{AddOptions, Goals, NoteOptions};

    let directory = tempfile::tempdir()?;
    let (layout, key) = scratch_identity(&directory.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(key.verifying_key());
    let mut fixture =
        Scratch::configure_switched(layout, key, policy, genid().id, &Fragment::empty(), true)?;
    let mut node = NodeStore::open_node(
        &fixture.layout.default_pile(),
        &fixture.layout.default_key(),
    )?;
    for role in ["compass", "rules"] {
        let view = node.config()?;
        let mut ws = view.workspace(fixture.provision.workspace)?.unwrap();
        ws.label = "Sky CC".into();
        let staging = node.add_private_role(&mut ws, role)?;
        fixture.provision.workspace = node.publish_workspace(&view, &ws, staging)?;
    }
    node.close()?;
    let spawn = fixture.fixture_spawn()?;
    let name = "fixture-observer";
    let installed = publish(&spawn, name, PlaceWish::Here)?;
    let control = StartupControl::new(false).with_placement_executor(
        fixture.provision.clone().bind("Sky CC".to_owned()));
    let mut runtime = Runtime::start_controlled_with_guard(&fixture.layout, &control, Arc::new(|| Ok(())))?;
    assert_eq!(runtime.services.provisioned_zooid_workspace(), Some(fixture.provision.workspace));
    let initial = wait_for_start(&runtime);
    let finish = |start: &crate::status::ZooidStart| -> Result<()> {
        spawn.settle(&SettleRequest {
            name: name.into(),
            run: Id::from_hex(&start.run).unwrap(),
            exit: Exit::from_systemd("exited", "0", "success"),
            report: None,
            usage: None,
        })?;
        Ok(())
    };
    finish(&initial)?;
    let goals = Goals::with_storage(spawn.storage().clone());
    let goal = goals.add("quiet fixture", AddOptions {
        status: "committed",
        persona: Some(PUBLISHER),
        ..Default::default()
    })?;
    // Use the ordinary authenticated owner path for both lookup and activation.
    use serde_json::json;
    let (addr, token, sid) = workspace_drain::mcp_endpoint(&runtime, &fixture.layout);
    let lookup = workspace_drain::call_mcp_ok(&addr, &token, &sid, 2,
        "list_workspaces", json!({"selector":"Sky CC"}));
    let ws = &lookup["selected_workspace"];
    assert_eq!(ws, &json!(format!("{:X}", fixture.provision.workspace)));
    let call = |id, tool, args| {
        let reply = workspace_drain::call_mcp_raw(&addr, &token, &sid, id, tool, args);
        assert!(reply.get("error").is_none(), "{reply}");
        assert_ne!(reply["result"]["isError"], true, "{reply}");
        reply["result"]["content"][0]["text"].as_str().unwrap().to_owned()
    };
    let active = call(3, "rules_idle_install", json!({
        "workspace":ws, "zooid":format!("{:x}", installed.zooid),
        "declaration":format!("{:x}", installed.declaring.declaration),
        "host":hex::encode(fixture.signer.verifying_key().as_bytes()), "seconds":3
    }));
    assert!(active.contains("Idle rule active"), "{active}");
    let listing = || json!({"workspace":ws});
    assert_eq!(call(4, "rules_idle_list", listing()).trim(), "No current quiet goals.");
    // No further input until the scheduled wake.
    let deadline = Instant::now() + Duration::from_secs(45);
    let next = loop {
        let status = runtime.status();
        if let Some(next) = &status.last_zooid_start {
            if next.run != initial.run {
                break next.clone();
            }
        }
        ensure!(Instant::now() < deadline, "quiet goal did not wake: {status:?}");
        thread::sleep(Duration::from_millis(100));
    };
    let goal_hex = format!("{:x}", goal.goal);
    assert_eq!(call(5, "rules_idle_list", listing()).trim(), goal_hex);
    finish(&next)?;
    // Time alone brings no second turn for the same last event.
    thread::sleep(Duration::from_secs(4));
    let occurrences = spawn.occurrences(installed.zooid)?;
    assert_eq!(occurrences.len(), 1);
    assert_eq!(fixture.launcher.starts.lock().unwrap().len(), 2);

    // A standing blocker holds the commitment out of the rule.
    let blocker = goals
        .note(
            &goal_hex,
            "waits on review",
            NoteOptions {
                tags: &["blocked".to_owned()],
                persona: Some(PUBLISHER),
                ..Default::default()
            },
        )?
        .note;
    thread::sleep(Duration::from_secs(5));
    assert_eq!(call(6, "rules_idle_list", listing()).trim(), "No current quiet goals.");
    assert_eq!(spawn.occurrences(installed.zooid)?.len(), 1);
    assert_eq!(fixture.launcher.starts.lock().unwrap().len(), 2);

    // Releasing the last blocker is a new event: after another quiet
    // interval the rule asks once more, and only once.
    let released = format!("{blocker:x}");
    goals.note(
        &goal_hex,
        "review done",
        NoteOptions {
            supersedes: std::slice::from_ref(&released),
            persona: Some(PUBLISHER),
            ..Default::default()
        },
    )?;
    let deadline = Instant::now() + Duration::from_secs(45);
    let third = loop {
        let status = runtime.status();
        if let Some(third) = &status.last_zooid_start {
            if third.run != initial.run && third.run != next.run {
                break third.clone();
            }
        }
        ensure!(Instant::now() < deadline, "released goal did not wake: {status:?}");
        thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(call(7, "rules_idle_list", listing()).trim(), goal_hex);
    finish(&third)?;
    thread::sleep(Duration::from_secs(4));
    assert_eq!(spawn.occurrences(installed.zooid)?.len(), 2);
    assert_eq!(fixture.launcher.starts.lock().unwrap().len(), 3);
    spawn.storage().close()?;
    runtime.finish()?;
    Ok(())
}

#[test]
fn from_local_account_uses_embedded_erlkonig_zooid() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let executor = PlacementExecutor::from_local_account("private", temp.path().into(), "agy")?;
    let current = std::env::current_exe()?.canonicalize()?;
    assert_eq!(Path::new(&executor.launch.spawn), current);
    assert_eq!(executor.launch.spawn_args, vec!["zooid".to_owned()]);
    #[cfg(unix)]
    {
        let mut isolated = executor.clone();
        isolated.launch.path.clear();
        let hosted = isolated.hosted_launch(None)?;
        assert_eq!(Path::new(&hosted.spawn), current);
        assert_eq!(hosted.spawn_args, vec!["zooid".to_owned()]);
    }
    Ok(())
}

#[test]
fn require_placement_write_observed_ignores_unrelated_message_and_archive_commits() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (layout, signer) = scratch_identity(&directory.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let fixture = Scratch::configure_switched(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;
    let spawn = fixture.fixture_spawn()?;
    let deps = require_placement_write_observed(&spawn)?;
    assert!(
        deps.records.is_empty(),
        "write preflight depends on descriptors and capability proofs, not collection commits"
    );
    assert!(
        !deps.blobs.is_empty(),
        "write preflight must record the workspace route descriptor blobs"
    );
    let mut watch = faculties::storage::ScopeWatch::default();
    let (snap1, host_id) = spawn.storage().with_authored(|authored, _| {
        Ok((authored.store().snapshot()?, authored.key().id().host()))
    })?;
    watch.record_dependencies(snap1, host_id, deps);

    // Committing to Message must NOT invalidate the write-authority watch.
    let workspace = spawn
        .storage()
        .selected_workspace()
        .context("missing workspace")?;
    let message_root = workspace.routes[&faculties::schemas::message::DEFAULT_SCOPE_ID];
    spawn.storage().with_authored(|writer, _| {
        let snap = writer.store().snapshot()?;
        let col = faculties::collection_names::open_workspace_in(&snap, message_root)?;
        writer.commit(col, entity! { triblespace::core::metadata::tag: &*genid() })?;
        Ok(())
    })?;
    let snap2 = spawn
        .storage()
        .with_authored(|authored, _| Ok(authored.store().snapshot()?))?;
    assert!(
        watch.is_unchanged(&snap2, host_id),
        "Message commit should not invalidate placement write-authority watch"
    );
    spawn.storage().close()?;
    Ok(())
}

#[test]
fn unmounted_model_spec_local_declaration_arms_placement_watch_and_reuses_refusal() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (layout, signer) = scratch_identity(&directory.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let fixture = Scratch::configure_switched(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;
    let spawn = fixture.fixture_spawn()?;
    let host = spawn.local_host()?;
    let model_spec = genid().id;
    let name = "local-model-absent";
    seed_named_zooid(&spawn, name, "Needs a model not mounted on this node.")?;
    let declared = spawn.spawn(&faculties::spawn::SpawnRequest {
        name: Some(name.to_owned()),
        brief: None,
        place: PlaceWish::At(Place::Host(host)),
        spawner: PUBLISHER.to_owned(),
        occurrence: None,
        declare: faculties::spawn::DeclareWish {
            model_spec: Some(model_spec),
            model_label: Some("nano".to_owned()),
            launch: faculties::spawn::LaunchWish {
                provider: Some(Provider::Local),
                ..Default::default()
            },
            ..Default::default()
        },
    })?;

    let (_stop_tx, stop_rx) = watch::channel(false);
    let state = Arc::new(Mutex::new(Status::default()));
    let mut lost_runs = None;
    let mut placement_watch = PlacementWatch::default();
    #[cfg(unix)]
    let mut children = hosted::Children::with_services(None, None);
    #[cfg(feature = "embedded-drive")]
    let mut residents = embedded::Residents::new(
        embedded::Stops::default(),
        Arc::new(crate::loaded_faculty::MigratedGoalsListRuntime::new()),
    );
    #[cfg(feature = "embedded-drive")]
    let session = || spawn.storage().clone();

    let first = observe(
        &spawn,
        &fixture.provision,
        host,
        false,
        &stop_rx,
        &state,
        &mut lost_runs,
        &mut placement_watch,
        #[cfg(unix)]
        (&spawn, &mut children),
        #[cfg(feature = "embedded-drive")]
        (&mut residents, &session),
    )
    .expect_err("unmounted model_spec must report a standing refusal");
    let first_msg = format!("{first:#}");
    assert!(
        first_msg.contains(&format!(
            "declaration {:x} binds model {model_spec:x}",
            declared.declaration()
        )),
        "unexpected refusal: {first_msg}"
    );
    assert!(
        placement_watch.settled.is_some(),
        "standing unmounted model_spec refusal must arm PlacementWatch instead of polling every 1 s"
    );
    assert!(
        placement_watch.retry_at.is_none(),
        "standing refusal with all blobs resident must not arm a missing-blob retry timer"
    );

    // Second tick on the unchanged store must hit PlacementWatch and preserve
    // the exact standing refusal without rescanning Spawn/Archive.
    let second = observe(
        &spawn,
        &fixture.provision,
        host,
        false,
        &stop_rx,
        &state,
        &mut lost_runs,
        &mut placement_watch,
        #[cfg(unix)]
        (&spawn, &mut children),
        #[cfg(feature = "embedded-drive")]
        (&mut residents, &session),
    )
    .expect_err("cached tick must preserve the standing refusal");
    assert_eq!(format!("{second:#}"), first_msg);

    // Positive control: resting the declaration invalidates PlacementWatch and
    // clears the standing refusal cleanly.
    spawn.declare(&faculties::spawn::DeclareRequest {
        name: name.to_owned(),
        place: PlaceWish::At(Place::Rest),
        persona: PUBLISHER.to_owned(),
        model_spec: None,
        model_label: None,
        reason: None,
    })?;
    observe(
        &spawn,
        &fixture.provision,
        host,
        false,
        &stop_rx,
        &state,
        &mut lost_runs,
        &mut placement_watch,
        #[cfg(unix)]
        (&spawn, &mut children),
        #[cfg(feature = "embedded-drive")]
        (&mut residents, &session),
    )?;
    assert_eq!(placement_watch.settled, Some((0, None)));
    spawn.storage().close()?;
    Ok(())
}

#[test]
fn missing_name_blob_arms_bounded_retry_and_wakes_immediately_when_blob_arrives() -> Result<()> {
    use std::time::{Duration, Instant};
    use triblespace::core::repo::BlobStorePut;

    let directory = tempfile::tempdir()?;
    let (layout, signer) = scratch_identity(&directory.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let fixture = Scratch::configure_switched(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;
    let spawn = fixture.fixture_spawn()?;
    let host = spawn.local_host()?;
    let model_spec = genid().id;
    let name = "late-name-zooid";
    let name_blob = name.to_blob();
    let name_handle = name_blob.get_handle();
    let (mut seeded, zooid, _) = faculties::spawn::spawn_core("Needs a late-arriving name blob.")?;
    // Commit ONLY the name handle fact without putting `name_blob` into the
    // pile, matching a cross-host `zooid_spawn` whose commit arrived ahead of
    // its name text blob.
    seeded += entity! { ExclusiveId::force_ref(&zooid) @ schema::spawn::name: &name_handle };
    let provider_blob = "local".to_blob();
    let provider_handle = provider_blob.get_handle();
    let decl_id = genid();
    seeded += entity! { &decl_id @
        triblespace::core::metadata::tag: schema::KIND_DECLARATION,
        schema::spawn::zooid: zooid,
        schema::spawn::host: host,
        schema::spawn::model_spec: model_spec,
        schema::spawn::provider: &provider_handle,
    };
    spawn.storage().with_authored(|authored, runtime| {
        let node = authored.key().id();
        let collection = spawn.storage().open_collection_write_as(
            authored.store(),
            schema::DEFAULT_SCOPE_ID,
            &node,
            runtime,
        )?;
        authored.store().put::<triblespace::prelude::blobencodings::UTF8String, _>(provider_blob)?;
        authored.commit(collection, seeded)?;
        authored.ensure_downstream(collection)?;
        Ok(())
    })?;

    let (_stop_tx, stop_rx) = watch::channel(false);
    let state = Arc::new(Mutex::new(Status::default()));
    let mut lost_runs = None;
    let mut placement_watch = PlacementWatch::default();
    #[cfg(unix)]
    let mut children = hosted::Children::with_services(None, None);
    #[cfg(feature = "embedded-drive")]
    let mut residents = embedded::Residents::new(
        embedded::Stops::default(),
        Arc::new(crate::loaded_faculty::MigratedGoalsListRuntime::new()),
    );
    #[cfg(feature = "embedded-drive")]
    let session = || spawn.storage().clone();

    let t0 = Instant::now();
    let first = observe_at(
        &spawn,
        &fixture.provision,
        host,
        false,
        &stop_rx,
        &state,
        &mut lost_runs,
        &mut placement_watch,
        t0,
        #[cfg(unix)]
        (&spawn, &mut children),
        #[cfg(feature = "embedded-drive")]
        (&mut residents, &session),
    )
    .expect_err("missing name blob must report a placement problem");
    let first_msg = format!("{first:#}");
    assert!(
        first_msg.contains("its name is not here yet"),
        "expected missing-name problem, got: {first_msg}"
    );
    assert_eq!(placement_watch.cache_hits, 0);

    // 1 s later (before the 2 s backoff): unchanged store must hit cache.
    let before_retry = observe_at(
        &spawn,
        &fixture.provision,
        host,
        false,
        &stop_rx,
        &state,
        &mut lost_runs,
        &mut placement_watch,
        t0 + Duration::from_secs(1),
        #[cfg(unix)]
        (&spawn, &mut children),
        #[cfg(feature = "embedded-drive")]
        (&mut residents, &session),
    )
    .expect_err("cached tick before backoff must preserve missing-name problem");
    assert_eq!(format!("{before_retry:#}"), first_msg);
    assert_eq!(placement_watch.cache_hits, 1);

    // At t0 + 2 s: retry deadline must wake PlacementWatch to re-probe
    // AcquiringReader instead of staying permanently asleep.
    let at_retry = observe_at(
        &spawn,
        &fixture.provision,
        host,
        false,
        &stop_rx,
        &state,
        &mut lost_runs,
        &mut placement_watch,
        t0 + Duration::from_secs(2),
        #[cfg(unix)]
        (&spawn, &mut children),
        #[cfg(feature = "embedded-drive")]
        (&mut residents, &session),
    )
    .expect_err("blob is still missing on retry");
    assert_eq!(format!("{at_retry:#}"), first_msg);
    assert_eq!(
        placement_watch.cache_hits, 1,
        "retry deadline must bypass PlacementWatch cache and re-probe acquisition"
    );

    // Second backoff is 4 s (t0 + 6 s), so t0 + 5 s must stay cached.
    let before_second_retry = observe_at(
        &spawn,
        &fixture.provision,
        host,
        false,
        &stop_rx,
        &state,
        &mut lost_runs,
        &mut placement_watch,
        t0 + Duration::from_secs(5),
        #[cfg(unix)]
        (&spawn, &mut children),
        #[cfg(feature = "embedded-drive")]
        (&mut residents, &session),
    )
    .expect_err("cached tick during 4 s backoff");
    assert_eq!(format!("{before_second_retry:#}"), first_msg);
    assert_eq!(placement_watch.cache_hits, 2);

    // Now land ONLY the missing name blob (zero new Spawn commits).
    spawn.storage().with_authored(|authored, _| {
        authored.store().put::<triblespace::prelude::blobencodings::UTF8String, _>(name_blob)?;
        Ok(())
    })?;

    // Even BEFORE the t0 + 6 s retry deadline (at t0 + 5.5 s), ScopeWatch must
    // wake immediately on the blob arrival, resolve the name, and transition to
    // the deterministic unmounted-model refusal with no further retry timer.
    let after_blob = observe_at(
        &spawn,
        &fixture.provision,
        host,
        false,
        &stop_rx,
        &state,
        &mut lost_runs,
        &mut placement_watch,
        t0 + Duration::from_millis(5500),
        #[cfg(unix)]
        (&spawn, &mut children),
        #[cfg(feature = "embedded-drive")]
        (&mut residents, &session),
    )
    .expect_err("unmounted model_spec refusal after name blob arrives");
    let after_msg = format!("{after_blob:#}");
    assert!(
        after_msg.contains(&format!("binds model {model_spec:x}")),
        "expected model_spec refusal once name arrived, got: {after_msg}"
    );
    assert_eq!(
        placement_watch.cache_hits, 2,
        "blob arrival must invalidate ScopeWatch immediately before retry deadline"
    );

    // Long afterwards on the unchanged store, the permanent model_spec refusal
    // must stay cached (no spurious retry timer once all watched blobs exist).
    let long_after = observe_at(
        &spawn,
        &fixture.provision,
        host,
        false,
        &stop_rx,
        &state,
        &mut lost_runs,
        &mut placement_watch,
        t0 + Duration::from_secs(120),
        #[cfg(unix)]
        (&spawn, &mut children),
        #[cfg(feature = "embedded-drive")]
        (&mut residents, &session),
    )
    .expect_err("permanent refusal must stay cached");
    assert_eq!(format!("{long_after:#}"), after_msg);
    assert_eq!(
        placement_watch.cache_hits, 3,
        "permanent refusal with all blobs resident must stay cached indefinitely"
    );

    spawn.storage().close()?;
    Ok(())
}

#[test]
fn mcp_server_name_sanitizes_and_rejects_reserved_or_empty() {
    assert_eq!(mcp_server_name_for_workspace("work").unwrap(), "work");
    assert_eq!(
        mcp_server_name_for_workspace("work/management").unwrap(),
        "work-management"
    );
    assert_eq!(
        mcp_server_name_for_workspace("Research 2026!").unwrap(),
        "Research-2026"
    );
    assert_eq!(
        mcp_server_name_for_workspace("  team_alpha / ops  ").unwrap(),
        "team_alpha-ops"
    );
    for bad in ["", "///", "---", "faculties", "FACULTIES", "  faculties  "] {
        assert!(
            mcp_server_name_for_workspace(bad).is_err(),
            "expected {bad:?} to be rejected"
        );
    }
}

#[cfg(unix)]
#[test]
fn hosted_placement_mounts_extra_project_workspace_and_isolates_tools_live() -> Result<()> {
    use serde_json::{Value, json};
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir()?;
    let (layout, signer) = scratch_identity(&directory.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let mut fixture = Scratch::configure_switched(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;

    // Add Goals and Memory routes to the primary workspace and create a second
    // single-collection project workspace ("work/management") so we exercise
    // both single-collection tool isolation and label sanitization end to end.
    let project_id = {
        let mut node = fixture.node()?;
        let keys = [fixture.typed_key()?];
        let goals = node
            .pile
            .register_collection::<blobencodings::SimpleArchive>(successor_descriptor(
                "private-goals",
                &keys,
            )?)?;
        let memory = node
            .pile
            .register_collection::<blobencodings::SimpleArchive>(successor_descriptor(
                "private-memory",
                &keys,
            )?)?;
        let view = node.config()?;
        let mut primary = view
            .workspace(fixture.provision.workspace)?
            .context("missing primary workspace")?;
        primary
            .routes
            .insert(faculties::schemas::compass::DEFAULT_SCOPE_ID, goals.handle());
        primary
            .routes
            .insert(faculties::schemas::memory::DEFAULT_SCOPE_ID, memory.handle());
        let new_primary_id = node.put_workspace(&view, &primary)?;
        fixture.provision.workspace = new_primary_id;
        let view = node.config()?;
        let id = node.create_project(&view, "work/management", None)?;
        node.close()?;
        id
    };

    // Fake claude and zooid executables; fake_claude stays alive until `release_file` appears
    // or it receives SIGTERM/SIGINT on test unwind.
    let release_file = directory.path().join("release-zooid");
    struct ReleaseOnDrop(PathBuf);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, "drop\n");
        }
    }
    let _release_guard = ReleaseOnDrop(release_file.clone());
    let fake_claude = directory.path().join("fake-claude");
    std::fs::write(
        &fake_claude,
        format!(
            "#!/bin/sh\ntrap 'exit 0' TERM INT\nwhile [ ! -f '{}' ]; do sleep 0.05; done\nprintf '{{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"done\"}}\\n'\n",
            release_file.display()
        ),
    )?;
    std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755))?;
    let fake_zooid = directory.path().join("fake-zooid");
    std::fs::write(&fake_zooid, "#!/bin/sh\nexit 0\n")?;
    std::fs::set_permissions(&fake_zooid, std::fs::Permissions::from_mode(0o755))?;
    fixture.provision.provider = Provider::Claude;
    fixture.provision.launch.claude = fake_claude;
    fixture.provision.launch.spawn = fake_zooid.display().to_string();
    fixture.provision.launch.claude_projects = Some(directory.path().join("claude-projects"));
    fixture.provision.extra_mcp_workspaces = vec![project_id];

    // Publish one non-standing hosted zooid onto this host before starting Runtime.
    let name = "multi-ws-isolation";
    {
        let spawn = fixture.fixture_spawn()?;
        publish_with_project(&fixture, &spawn, name, project_id)?;
        spawn.storage().close()?;
    }

    let mut runtime = fixture.start()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let mcp_url = loop {
        let status = runtime.status();
        if let Some(url) = status.mcp_url {
            break url;
        }
        assert!(Instant::now() < deadline, "runtime MCP URL timed out: {status:?}");
        std::thread::sleep(Duration::from_millis(50));
    };

    let started = wait_for_start(&runtime);
    assert_eq!(started.name, name);
    let run = Id::from_hex(&started.run).context("parse run id")?;

    // 1. Verify generated Claude MCP config mounts both "faculties" and "work-management".
    let mcp_json_path = fixture.provision.launch.state_dir.join(format!("{name}.mcp.json"));
    let script_path = fixture.provision.launch.state_dir.join(format!("{name}.sh"));
    let mcp_json: Value = serde_json::from_str(&std::fs::read_to_string(&mcp_json_path)?)?;
    assert_eq!(
        mcp_json["mcpServers"]["faculties"]["args"],
        json!([script_path.display().to_string(), "mcp"])
    );
    assert_eq!(
        mcp_json["mcpServers"]["work-management"]["args"],
        json!([script_path.display().to_string(), "mcp", "work-management"])
    );

    // 2. Verify generated unit script dispatches both credentials statically.
    let script = std::fs::read_to_string(&script_path)?;
    let cred_dir = fixture.layout.dir.join("hosted-mcp");
    let primary_cred = cred_dir.join(format!("{name}-{run:x}.mcp-token"));
    let work_cred = cred_dir.join(format!("{name}-{run:x}-work-management.mcp-token"));
    assert!(script.contains("case \"${2:-}\" in"), "{script}");
    assert!(script.contains(&primary_cred.display().to_string()), "{script}");
    assert!(script.contains(&work_cred.display().to_string()), "{script}");
    assert!(primary_cred.exists(), "primary credential must exist while running");
    assert!(work_cred.exists(), "extra workspace credential must exist while running");

    // 3. Exercise BOTH live HTTP MCP grants against the running owner.
    let tok_priv = std::fs::read_to_string(&primary_cred)?;
    let tok_work = std::fs::read_to_string(&work_cred)?;
    let client = reqwest::blocking::Client::new();
    let init = |tok: &str| -> (u16, Option<String>) {
        let resp = client
            .post(&mcp_url)
            .bearer_auth(tok)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "placement-test", "version": "0.1"}
                }
            }))
            .send()
            .unwrap();
        let status = resp.status().as_u16();
        let sess = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let _ = resp.text();
        if let Some(ref sess_id) = sess {
            let notif = client
                .post(&mcp_url)
                .bearer_auth(tok)
                .header("Accept", "application/json, text/event-stream")
                .header("Content-Type", "application/json")
                .header("mcp-session-id", sess_id)
                .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                .send()
                .unwrap();
            assert_eq!(notif.status().as_u16(), 202);
        }
        (status, sess)
    };
    let post = |tok: &str, sess: &str, body: Value| -> (u16, String) {
        let resp = client
            .post(&mcp_url)
            .bearer_auth(tok)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .header("mcp-session-id", sess)
            .json(&body)
            .send()
            .unwrap();
        let status = resp.status().as_u16();
        (status, resp.text().unwrap())
    };

    let (s_priv, sess_priv) = init(&tok_priv);
    let (s_work, sess_work) = init(&tok_work);
    assert_eq!((s_priv, s_work), (200, 200));
    let sess_priv = sess_priv.unwrap();
    let sess_work = sess_work.unwrap();

    // Primary ("faculties") advertises memory_create; extra ("work-management") hides & refuses it.
    let (_, list_priv) = post(
        &tok_priv,
        &sess_priv,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    );
    let (_, list_work) = post(
        &tok_work,
        &sess_work,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
    );
    assert!(list_priv.contains("\"memory_create\""), "{list_priv}");
    assert!(!list_work.contains("\"memory_create\""), "{list_work}");
    assert!(!list_work.contains("\"orient_show\""), "{list_work}");
    assert!(list_work.contains("\"goals_add\""), "{list_work}");

    let (s_refuse, refuse_body) = post(
        &tok_work,
        &sess_work,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"memory_create","arguments":{"summary":"nope"}}}),
    );
    assert_eq!(s_refuse, 200);
    let refuse_json: Value = serde_json::from_str(&refuse_body)?;
    assert_eq!(refuse_json["error"]["code"], -32602, "{refuse_body}");

    // Writing a goal on "work-management" stays strictly inside that workspace.
    let (s_add, add_body) = post(
        &tok_work,
        &sess_work,
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"goals_add","arguments":{"title":"Work-only goal"}}}),
    );
    assert_eq!(s_add, 200, "{add_body}");
    let (_, goals_work) = post(
        &tok_work,
        &sess_work,
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"goals_list","arguments":{}}}),
    );
    let (_, goals_priv) = post(
        &tok_priv,
        &sess_priv,
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"goals_list","arguments":{}}}),
    );
    assert!(goals_work.contains("Work-only goal"), "{goals_work}");
    assert!(!goals_priv.contains("Work-only goal"), "{goals_priv}");

    // 4. Release the zooid; once it exits, BOTH credentials unlink and return 401.
    std::fs::write(&release_file, "go\n")?;
    let exit_deadline = Instant::now() + Duration::from_secs(30);
    while primary_cred.exists() || work_cred.exists() {
        assert!(
            Instant::now() < exit_deadline,
            "credentials still present after zooid exit"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        post(
            &tok_priv,
            &sess_priv,
            json!({"jsonrpc":"2.0","id":6,"method":"tools/list","params":{}}),
        )
        .0,
        401
    );
    assert_eq!(
        post(
            &tok_work,
            &sess_work,
            json!({"jsonrpc":"2.0","id":6,"method":"tools/list","params":{}}),
        )
        .0,
        401
    );

    runtime.finish()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn hosted_placement_hotswaps_rust_goals_guest_live_on_shared_project_grant_with_persona_binding()
-> Result<()> {
    use crate::loaded_faculty::{FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID};
    use crate::rust_faculty::{RustDepKit, RustToolchain};
    use serde_json::{Value, json};
    use std::os::unix::fs::PermissionsExt;

    let _tc = RustToolchain::discover()
        .context("Rust toolchain must be installed for live Rust guest hot-swap test")?;

    let directory = tempfile::tempdir()?;
    let (layout, signer) = scratch_identity(&directory.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let mut fixture = Scratch::configure_switched(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;

    // Configure primary ("private") with dedicated collections (distinct from the
    // single-collection project workspace) and create "work/management" as a single-
    // collection project workspace routing compass, relations, faculty, and
    // faculty-selection to the exact same shared root.
    let (project_id, shared_root) = {
        let mut node = fixture.node()?;
        let keys = [fixture.typed_key()?];
        let goals = node
            .pile
            .register_collection::<blobencodings::SimpleArchive>(successor_descriptor(
                "private-goals",
                &keys,
            )?)?;
        let memory = node
            .pile
            .register_collection::<blobencodings::SimpleArchive>(successor_descriptor(
                "private-memory",
                &keys,
            )?)?;
        let fac = node
            .pile
            .register_collection::<blobencodings::SimpleArchive>(successor_descriptor(
                "private-faculty",
                &keys,
            )?)?;
        let fac_sel = node
            .pile
            .register_collection::<blobencodings::SimpleArchive>(successor_descriptor(
                "private-faculty-selection",
                &keys,
            )?)?;
        let view = node.config()?;
        let mut primary = view
            .workspace(fixture.provision.workspace)?
            .context("missing primary workspace")?;
        primary
            .routes
            .insert(faculties::schemas::compass::DEFAULT_SCOPE_ID, goals.handle());
        primary
            .routes
            .insert(faculties::schemas::memory::DEFAULT_SCOPE_ID, memory.handle());
        primary.routes.insert(FACULTY_SCOPE_ID, fac.handle());
        primary
            .routes
            .insert(FACULTY_SELECTION_SCOPE_ID, fac_sel.handle());
        let new_primary_id = node.put_workspace(&view, &primary)?;
        fixture.provision.workspace = new_primary_id;

        let view = node.config()?;
        let proj_id0 = node.create_project(&view, "work/management", None)?;
        let view = node.config()?;
        let mut proj = view.workspace(proj_id0)?.context("missing project workspace")?;
        let goals_root = *proj
            .routes
            .get(&faculties::schemas::compass::DEFAULT_SCOPE_ID)
            .context("project missing compass route")?;
        // Explicitly route `faculty` (67F69E3D) and `faculty-selection` (7E9DF8B8)
        // to the exact same single shared root as Goals and Relations (non-vacuous
        // shared-root wire check).
        proj.routes.insert(FACULTY_SCOPE_ID, goals_root);
        proj.routes.insert(FACULTY_SELECTION_SCOPE_ID, goals_root);
        let proj_id = node.put_workspace(&view, &proj)?;
        let view = node.config()?;
        let proj = view.workspace(proj_id)?.context("missing updated project workspace")?;
        let rel_root = *proj
            .routes
            .get(&relations::DEFAULT_SCOPE_ID)
            .context("project missing relations route")?;
        let fac_root = *proj
            .routes
            .get(&FACULTY_SCOPE_ID)
            .context("project missing faculty route 67F69E3D")?;
        let sel_root = *proj
            .routes
            .get(&FACULTY_SELECTION_SCOPE_ID)
            .context("project missing faculty-selection route 7E9DF8B8")?;
        assert_eq!(goals_root, rel_root, "single-collection project must share goals+relations");
        assert_eq!(goals_root, fac_root, "single-collection project must share goals+faculty");
        assert_eq!(
            goals_root, sel_root,
            "single-collection project must share goals+faculty-selection"
        );
        assert_ne!(goals.handle(), goals_root, "primary and project must use distinct roots");
        node.close()?;
        (proj_id, goals_root)
    };

    let release_file = directory.path().join("release-zooid");
    struct ReleaseOnDrop(PathBuf);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::write(&self.0, "drop\n");
        }
    }
    let fake_claude = directory.path().join("fake-claude");
    std::fs::write(
        &fake_claude,
        format!(
            "#!/bin/sh\ntrap 'exit 0' TERM INT\nwhile [ ! -f '{}' ]; do sleep 0.05; done\nprintf '{{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"done\"}}\\n'\n",
            release_file.display()
        ),
    )?;
    std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755))?;
    let fake_zooid = directory.path().join("fake-zooid");
    std::fs::write(&fake_zooid, "#!/bin/sh\nexit 0\n")?;
    std::fs::set_permissions(&fake_zooid, std::fs::Permissions::from_mode(0o755))?;
    fixture.provision.provider = Provider::Claude;
    fixture.provision.launch.claude = fake_claude;
    fixture.provision.launch.spawn = fake_zooid.display().to_string();
    fixture.provision.launch.claude_projects = Some(directory.path().join("claude-projects"));
    fixture.provision.extra_mcp_workspaces = vec![project_id];

    let name = "multi-ws-zooid";
    {
        let spawn = fixture.fixture_spawn()?;
        publish_with_project(&fixture, &spawn, name, project_id)?;
        spawn.storage().close()?;
    }
    let other_id = *genid();
    let other_hex = format!("{other_id:x}");

    let mut runtime = fixture.start()?;
    // Declared AFTER `runtime` so on panic unwind it releases `fake-claude` BEFORE `runtime` drops.
    let _release_guard = ReleaseOnDrop(release_file.clone());

    // Register the host-owned RustDepKit for `guests/goals`.
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir.join("../../guests");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests_dir.join("target"), PathBuf::from);
    let kit = RustDepKit::from_cargo_build(
        &guests_dir,
        "erlkonig-goals-guest",
        &["anybytes", "anyhow", "erlkonig_guest", "triblespace"],
        &kit_target,
    )
    .context("build pinned erlkonig-guest RustDepKit")?;
    runtime.register_rust_dep_kit("erlkonig-guest", kit)?;

    let deadline = Instant::now() + Duration::from_secs(30);
    let mcp_url = loop {
        let status = runtime.status();
        if let Some(url) = status.mcp_url {
            break url;
        }
        assert!(Instant::now() < deadline, "runtime MCP URL timed out: {status:?}");
        std::thread::sleep(Duration::from_millis(50));
    };

    let started = wait_for_start(&runtime);
    assert_eq!(started.name, name);
    let run = Id::from_hex(&started.run).context("parse run id")?;
    let primary_hex = format!("{:X}", fixture.provision.workspace);

    let cred_dir = fixture.layout.dir.join("hosted-mcp");
    let primary_cred = cred_dir.join(format!("{name}-{run:x}.mcp-token"));
    let work_cred = cred_dir.join(format!("{name}-{run:x}-work-management.mcp-token"));
    assert!(primary_cred.exists());
    assert!(work_cred.exists());

    // Prepare operator HTTP session (unbound node bearer) to trust `shared_root`,
    // seed active Relations persons in `work/management`, and hot-swap guests.
    let node_token = std::fs::read_to_string(fixture.layout.dir.join("mcp.token"))?;
    let op_client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(120))
        .build()?;
    let op_init = op_client
        .post(&mcp_url)
        .bearer_auth(&node_token)
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .json(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "op-client", "version": "0.1"}
            }
        }))
        .send()?;
    assert_eq!(op_init.status().as_u16(), 200);
    let op_sess = op_init
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .context("missing op mcp-session-id")?
        .to_owned();
    let _ = op_init.text()?;
    let op_inited = op_client
        .post(&mcp_url)
        .bearer_auth(&node_token)
        .header("Accept", "application/json, text/event-stream")
        .header("Content-Type", "application/json")
        .header("mcp-session-id", &op_sess)
        .header("MCP-Protocol-Version", "2025-06-18")
        .json(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
        .send()?;
    assert_eq!(op_inited.status().as_u16(), 202);

    let op_call = |id: u64, tool: &str, args: Value| -> Result<Value> {
        let resp = op_client
            .post(&mcp_url)
            .bearer_auth(&node_token)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .header("mcp-session-id", &op_sess)
            .header("MCP-Protocol-Version", "2025-06-18")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "tools/call",
                "params": {"name": tool, "arguments": args}
            }))
            .send()?;
        let status = resp.status().as_u16();
        let body = resp.text()?;
        ensure!(status == 200, "op {tool} HTTP {status}: {body}");
        let parsed: Value = serde_json::from_str(&body)?;
        ensure!(
            parsed["result"]["isError"] == Value::Bool(false),
            "op {tool} returned error: {parsed}"
        );
        Ok(parsed)
    };
    let op_text = |v: &Value| -> String {
        v["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };

    let proj_hex = format!("{project_id:X}");
    let shared_root_str = format!("blake3:{}", hex::encode(shared_root.raw));
    let inspect0: Value = serde_json::from_str(&op_text(&op_call(2, "config_inspect", json!({}))?))?;
    op_call(
        3,
        "config_set_trusted_faculty_collection",
        json!({
            "observation": inspect0["observation"],
            "root": shared_root_str,
            "trusted": true
        }),
    )?;

    // Read the exact launched persona ID from the live started run on `primary`.
    let zooid_text = op_text(&op_call(
        4,
        "zooid_show",
        json!({"workspace": primary_hex, "name": name}),
    )?);
    let bound_hex = zooid_text
        .lines()
        .find_map(|line| line.trim().strip_prefix("persona: "))
        .context(format!("missing persona line in zooid_show: {zooid_text}"))?
        .trim()
        .to_lowercase();
    assert_eq!(bound_hex.len(), 32, "expected 32-hex persona id: {bound_hex}");

    // Seed bound persona (`multi-ws-zooid` with alias `mws`) and another persona (`other-zooid`)
    // in `work/management`'s shared collection so caller persona binding exercises Relations resolution.
    op_call(
        5,
        "relations_add",
        json!({
            "workspace": proj_hex,
            "id": bound_hex,
            "label": name,
            "profile": { "aliases": ["mws"] }
        }),
    )?;
    op_call(
        6,
        "relations_add",
        json!({
            "workspace": proj_hex,
            "id": other_hex,
            "label": "other-zooid"
        }),
    )?;

    // Prepare Rust `guests/goals` v1 (observable markers on BOTH `goals_list` and `goals_add`)
    // and v2 (`[rust-work-v2]` marker on `goals_list`).
    let raw_lib = std::fs::read_to_string(guests_dir.join("goals/src/lib.rs"))?;
    let base_lib = raw_lib
        .replace(
            "#[path = \"../../../../faculties/src/schemas/compass.rs\"]\n",
            "",
        )
        .replace(
            "#[path = \"../../../../faculties/src/goals/read.rs\"]\n",
            "",
        );
    assert_ne!(base_lib, raw_lib);
    let compass_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/compass.rs"))?;
    let read_src =
        std::fs::read_to_string(manifest_dir.join("../../../faculties/src/goals/read.rs"))?;

    let lib_v1 = base_lib
        .replace(
            "Ok(board.text)",
            "Ok(format!(\"[rust-work-v1]\\n{}\", board.text))",
        )
        .replace(
            "writeln!(out, \"Added goal {goal_id:x}\")",
            "writeln!(out, \"[rust-add-v1] Added goal {goal_id:x}\")",
        );
    assert_ne!(lib_v1, base_lib);
    let lib_v2 = lib_v1.replace("[rust-work-v1]", "[rust-work-v2]");
    assert_ne!(lib_v2, lib_v1);

    let goals_list_schema = r#"{"type":"object","properties":{"all":{"type":"boolean","default":false},"statuses":{"type":"array","items":{"type":"string"},"default":[]},"tags":{"type":"array","items":{"type":"string"},"default":[]}},"additionalProperties":false}"#;
    let goals_add_schema = r#"{"type":"object","properties":{"title":{"type":"string","minLength":1},"status":{"type":"string","default":"curious"},"parent":{"type":"string"},"tags":{"type":"array","items":{"type":"string"},"default":[]},"note":{"type":"string"},"persona":{"type":"string"}},"required":["title"],"additionalProperties":false}"#;

    // Open BOTH live stdio bridges simultaneously for the SAME run (`bridge_priv` + `bridge_work`).
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let (mut priv_in, b_priv_in) = tokio::io::duplex(64 * 1024);
        let (b_priv_out, priv_out) = tokio::io::duplex(64 * 1024);
        let (mut work_in, b_work_in) = tokio::io::duplex(64 * 1024);
        let (b_work_out, work_out) = tokio::io::duplex(64 * 1024);

        let url_p = mcp_url.clone();
        let cred_p = primary_cred.clone();
        let bridge_priv = tokio::spawn(async move {
            crate::transport::forward_with_credential(&cred_p, &url_p, b_priv_in, b_priv_out).await
        });
        let url_w = mcp_url.clone();
        let cred_w = work_cred.clone();
        let bridge_work = tokio::spawn(async move {
            crate::transport::forward_with_credential(&cred_w, &url_w, b_work_in, b_work_out).await
        });

        let mut lines_priv = BufReader::new(priv_out).lines();
        let mut lines_work = BufReader::new(work_out).lines();

        let init_frames = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"live-hotswap-bridge","version":"1"}}}
{"jsonrpc":"2.0","method":"notifications/initialized"}
"#;
        priv_in.write_all(init_frames).await.unwrap();
        work_in.write_all(init_frames).await.unwrap();

        for (label, reader) in [
            ("bridge_priv", &mut lines_priv),
            ("bridge_work", &mut lines_work),
        ] {
            let line = tokio::time::timeout(Duration::from_secs(5), reader.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(
                v["result"]["capabilities"]["tools"]["listChanged"],
                Value::Bool(true),
                "{label} must advertise tools.listChanged=true: {v}"
            );
        }

        // Give both companion GET SSE notification streams a moment to register.
        tokio::time::sleep(Duration::from_millis(400)).await;

        // Baseline: both open connections run built-in hosted `goals_list`.
        let req_list = |id: u64| {
            format!(
                "{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"tools/call\",\"params\":{{\"name\":\"goals_list\",\"arguments\":{{}}}}}}\n"
            )
        };
        priv_in.write_all(req_list(2).as_bytes()).await.unwrap();
        work_in.write_all(req_list(2).as_bytes()).await.unwrap();
        let priv_base = tokio::time::timeout(Duration::from_secs(5), lines_priv.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let work_base = tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!priv_base.contains("[rust-work-v1]"), "{priv_base}");
        assert!(!work_base.contains("[rust-work-v1]"), "{work_base}");

        let op_call_async = {
            let url = mcp_url.clone();
            let tok = node_token.clone();
            let sess = op_sess.clone();
            move |id: u64, tool: &'static str, args: Value| {
                let url = url.clone();
                let tok = tok.clone();
                let sess = sess.clone();
                tokio::task::spawn_blocking(move || {
                    let c = reqwest::blocking::Client::builder()
                        .timeout(Duration::from_secs(120))
                        .build()
                        .unwrap();
                    let resp = c
                        .post(&url)
                        .bearer_auth(&tok)
                        .header("Accept", "application/json, text/event-stream")
                        .header("Content-Type", "application/json")
                        .header("mcp-session-id", &sess)
                        .header("MCP-Protocol-Version", "2025-06-18")
                        .json(&json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "method": "tools/call",
                            "params": {"name": tool, "arguments": args}
                        }))
                        .send()
                        .unwrap();
                    let st = resp.status().as_u16();
                    let body = resp.text().unwrap();
                    assert_eq!(st, 200, "op {tool} HTTP {st}: {body}");
                    let parsed: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(
                        parsed["result"]["isError"],
                        Value::Bool(false),
                        "op {tool} error: {parsed}"
                    );
                    serde_json::from_str::<Value>(
                        parsed["result"]["content"][0]["text"].as_str().unwrap(),
                    )
                    .unwrap()
                })
            }
        };

        // 1. Compile & publish Rust `goals_list` + `goals_add` v1 onto `work/management` ONLY,
        //    then pin `goals_add` with explicit write consent (`allowed_write_roles: ["compass"]`).
        let pub_v1 = op_call_async(
            10,
            "faculty_compile_publish",
            json!({
                "workspace": proj_hex,
                "language": "rust",
                "kit": "erlkonig-guest",
                "crate_root": "lib.rs",
                "files": [
                    {"path": "lib.rs", "source": lib_v1},
                    {"path": "compass.rs", "source": compass_src},
                    {"path": "read.rs", "source": read_src}
                ],
                "activate": true,
                "tools": [
                    {
                        "name": "goals_list",
                        "description": "Rust goals_list v1",
                        "input_schema": goals_list_schema,
                        "entry_symbol": "erlkonig_goals_list",
                        "required_roles": ["compass"]
                    },
                    {
                        "name": "goals_add",
                        "description": "Rust goals_add v1",
                        "input_schema": goals_add_schema,
                        "entry_symbol": "erlkonig_goals_add",
                        "required_roles": ["compass"],
                        "optional_roles": ["relations"],
                        "write_roles": ["compass"]
                    }
                ]
            }),
        )
        .await
        .unwrap();
        let rev_list_v1 = pub_v1["published"][0]["revision"].as_str().unwrap().to_owned();
        let rev_add_v1 = pub_v1["published"][1]["revision"].as_str().unwrap().to_owned();

        op_call_async(
            11,
            "faculty_select",
            json!({
                "workspace": proj_hex,
                "tool": "goals_add",
                "active": true,
                "revision": rev_add_v1,
                "allowed_optional_roles": ["relations"],
                "allowed_write_roles": ["compass"]
            }),
        )
        .await
        .unwrap();

        // Bridge work MUST receive a live `notifications/tools/list_changed` on its open stream.
        let notif_w1 = tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
            .await
            .expect("work bridge must receive list_changed on v1 activation")
            .unwrap()
            .unwrap();
        let notif_w1_json: Value = serde_json::from_str(&notif_w1).unwrap();
        assert_eq!(
            notif_w1_json["method"], "notifications/tools/list_changed",
            "{notif_w1}"
        );

        // Drain any coalesced follow-up notification from the 200ms controller tick
        // before running the unrelated-write control.
        while let Ok(Ok(Some(extra))) =
            tokio::time::timeout(Duration::from_millis(350), lines_work.next_line()).await
        {
            let v: Value = serde_json::from_str(&extra).unwrap();
            assert_eq!(v["method"], "notifications/tools/list_changed", "{extra}");
        }

        // Primary bridge MUST stay completely silent and STILL run built-in hosted `goals_list`.
        assert!(
            tokio::time::timeout(Duration::from_millis(250), lines_priv.next_line())
                .await
                .is_err(),
            "primary bridge must NOT receive work/management list_changed notifications"
        );
        priv_in.write_all(req_list(3).as_bytes()).await.unwrap();
        let priv_after_v1 = tokio::time::timeout(Duration::from_secs(5), lines_priv.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            !priv_after_v1.contains("[rust-work-v1]"),
            "primary grant must remain on built-in hosted goals_list: {priv_after_v1}"
        );

        // Same open `work` bridge calls `goals_list` (no reconnect!) and runs Rust v1!
        work_in.write_all(req_list(3).as_bytes()).await.unwrap();
        let work_v1 = tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            work_v1.contains("[rust-work-v1]"),
            "same open work grant must serve hot-swapped Rust goals_list v1: {work_v1}"
        );

        // 2. Launched persona binding MUST hold on writes through the loaded Rust `goals_add` guest!
        let spoof_label = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "goals_add",
                "arguments": {"title": "Spoofed by label", "persona": "other-zooid"}
            }
        });
        work_in
            .write_all(format!("{spoof_label}\n").as_bytes())
            .await
            .unwrap();
        let spoof_label_resp = tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            spoof_label_resp.contains("-32602") && spoof_label_resp.contains("refusing cross-persona"),
            "loaded Rust goals_add must refuse cross-persona label write: {spoof_label_resp}"
        );

        let spoof_hex = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "goals_add",
                "arguments": {"title": "Spoofed by hex", "persona": other_hex}
            }
        });
        work_in
            .write_all(format!("{spoof_hex}\n").as_bytes())
            .await
            .unwrap();
        let spoof_hex_resp = tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            spoof_hex_resp.contains("-32602") && spoof_hex_resp.contains("cannot act as"),
            "loaded Rust goals_add must refuse cross-persona hex write: {spoof_hex_resp}"
        );

        // Writing via own alias ("mws") succeeds through the loaded Rust `goals_add` guest
        // and records attribution for `spawned_persona` + resolves `@other-zooid` in the shared root.
        let own_add = json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "goals_add",
                "arguments": {
                    "title": "Bound guest goal for @other-zooid",
                    "persona": "mws"
                }
            }
        });
        work_in
            .write_all(format!("{own_add}\n").as_bytes())
            .await
            .unwrap();
        let own_add_resp = tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            own_add_resp.contains("[rust-add-v1] Added goal "),
            "own persona alias write must run through loaded Rust goals_add guest: {own_add_resp}"
        );
        let added_text: Value = serde_json::from_str(&own_add_resp).unwrap();
        let added_goal_id = added_text["result"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| item["text"].as_str())
            .flat_map(|text| text.lines())
            .find_map(|line| line.trim().strip_prefix("[rust-add-v1] Added goal "))
            .unwrap_or_else(|| panic!("expected added goal id prefix in: {own_add_resp}"))
            .trim()
            .to_owned();

        // 3. WIRE CHECK (`runtime.rs:1283-1360`): after draining v1's real notification,
        //    does an ordinary same-root `goals_add` write on a configured shared root emit
        //    a spurious `notifications/tools/list_changed` on the wire across >3 controller ticks?
        let spurious_check =
            tokio::time::timeout(Duration::from_millis(700), lines_work.next_line()).await;
        assert!(
            spurious_check.is_err(),
            "SPURIOUS WIRE NOTIFICATION OBSERVED after ordinary same-root goals_add write: {:?}",
            spurious_check
        );

        // Verify the goal exists ONLY in work/management (not private) and carries bound_hex attribution.
        let show_req = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {"name": "goals_show", "arguments": {"id": added_goal_id}}
        });
        work_in
            .write_all(format!("{show_req}\n").as_bytes())
            .await
            .unwrap();
        let show_resp = tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            show_resp.contains(&bound_hex) && show_resp.contains("Bound guest goal for @other-zooid"),
            "guest-added goal must persist bound persona attribution {bound_hex}: {show_resp}"
        );

        work_in.write_all(req_list(8).as_bytes()).await.unwrap();
        let work_list_after_add =
            tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        assert!(
            work_list_after_add.contains("[rust-work-v1]")
                && work_list_after_add.contains("Bound guest goal for @other-zooid")
                && !work_list_after_add.contains("Spoofed by"),
            "{work_list_after_add}"
        );

        priv_in.write_all(req_list(4).as_bytes()).await.unwrap();
        let priv_list_after_add =
            tokio::time::timeout(Duration::from_secs(5), lines_priv.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        assert!(
            !priv_list_after_add.contains("Bound guest goal"),
            "project guest write must not leak into private workspace: {priv_list_after_add}"
        );

        // 4. Hot-swap `goals_list` to v2 on the SAME open `bridge_work`, verify notification + v2 output,
        //    then roll back to v1 via `faculty_select` without reconnecting.
        op_call_async(
            12,
            "faculty_compile_publish",
            json!({
                "workspace": proj_hex,
                "language": "rust",
                "kit": "erlkonig-guest",
                "crate_root": "lib.rs",
                "files": [
                    {"path": "lib.rs", "source": lib_v2},
                    {"path": "compass.rs", "source": compass_src},
                    {"path": "read.rs", "source": read_src}
                ],
                "activate": true,
                "tools": [{
                    "name": "goals_list",
                    "description": "Rust goals_list v2",
                    "input_schema": goals_list_schema,
                    "entry_symbol": "erlkonig_goals_list",
                    "required_roles": ["compass"]
                }]
            }),
        )
        .await
        .unwrap();

        let notif_w2 = tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
            .await
            .expect("work bridge must receive list_changed on v2 hot-swap")
            .unwrap()
            .unwrap();
        assert!(
            notif_w2.contains("notifications/tools/list_changed"),
            "{notif_w2}"
        );
        while tokio::time::timeout(Duration::from_millis(350), lines_work.next_line())
            .await
            .is_ok()
        {}

        work_in.write_all(req_list(9).as_bytes()).await.unwrap();
        let work_v2 = tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            work_v2.contains("[rust-work-v2]")
                && work_v2.contains("Bound guest goal for @other-zooid"),
            "same open work grant must serve v2 immediately: {work_v2}"
        );

        // Roll back to v1 via faculty_select.
        op_call_async(
            13,
            "faculty_select",
            json!({
                "workspace": proj_hex,
                "tool": "goals_list",
                "active": true,
                "revision": rev_list_v1
            }),
        )
        .await
        .unwrap();

        let notif_w3 = tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
            .await
            .expect("work bridge must receive list_changed on rollback to v1")
            .unwrap()
            .unwrap();
        assert!(
            notif_w3.contains("notifications/tools/list_changed"),
            "{notif_w3}"
        );
        while tokio::time::timeout(Duration::from_millis(350), lines_work.next_line())
            .await
            .is_ok()
        {}

        work_in.write_all(req_list(10).as_bytes()).await.unwrap();
        let work_rb = tokio::time::timeout(Duration::from_secs(5), lines_work.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            work_rb.contains("[rust-work-v1]")
                && work_rb.contains("Bound guest goal for @other-zooid"),
            "same open work grant must roll back to v1 cleanly: {work_rb}"
        );

        // Primary bridge stayed completely silent and unchanged throughout v1, v2, and rollback!
        assert!(
            tokio::time::timeout(Duration::from_millis(200), lines_priv.next_line())
                .await
                .is_err(),
            "primary bridge must stay completely isolated across all work guest changes"
        );

        drop(priv_in);
        drop(work_in);
        let _ = tokio::time::timeout(Duration::from_secs(5), bridge_priv).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), bridge_work).await;
    });

    // Release the zooid; once it exits, BOTH credentials unlink cleanly.
    std::fs::write(&release_file, "go\n")?;
    let exit_deadline = Instant::now() + Duration::from_secs(30);
    while primary_cred.exists() || work_cred.exists() {
        assert!(
            Instant::now() < exit_deadline,
            "credentials still present after zooid exit"
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    runtime.finish()?;
    Ok(())
}
