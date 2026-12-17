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
use triblespace::prelude::*;

const PUBLISHER: &str = "Fixture publisher";

#[cfg(feature = "embedded-drive")]
mod embedded_residents;
#[cfg(unix)]
mod incomplete_read;
mod recurring;
#[cfg(unix)]
mod workspace_drain;

#[test]
fn provisioned_tools_pin_canonical_executables_without_using_active_aliases() -> Result<()> {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let temp = tempfile::tempdir()?;
    let generation = temp.path().join("generation");
    std::fs::create_dir(&generation)?;
    for name in ["zooid", "faculties", "secrets"] {
        let path = generation.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    let alias = temp.path().join("current");
    symlink(&generation, &alias)?;
    let provision = PlacementExecutor::new(
        *genid(),
        temp.path().into(),
        Provider::Local,
        LaunchConfig::under_home(temp.path()),
    )?
    .with_tools(&alias)?;
    std::fs::remove_file(&alias)?;
    symlink(temp.path().join("different-generation"), &alias)?;
    let canonical_generation = generation.canonicalize()?;
    assert_eq!(
        Path::new(&provision.launch.spawn),
        canonical_generation.join("zooid")
    );
    #[cfg(unix)]
    assert_eq!(provision.hosted_launch(None)?.spawn, provision.launch.spawn);
    assert_eq!(
        provision.launch.faculties,
        canonical_generation.join("faculties")
    );
    assert_eq!(
        Path::new(&provision.launch.secrets),
        canonical_generation.join("secrets")
    );
    assert_eq!(
        provision.launch.path.split(':').next(),
        canonical_generation.to_str()
    );
    Ok(())
}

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

#[test]
fn provisioned_tools_refuse_missing_nonexecutable_or_relative_paths() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir()?;
    let provision = PlacementExecutor::new(
        *genid(),
        temp.path().into(),
        Provider::Local,
        LaunchConfig::under_home(temp.path()),
    )?;
    assert!(provision.clone().with_tools(Path::new("relative")).is_err());
    assert!(provision.clone().with_tools(temp.path()).is_err());
    for name in ["zooid", "faculties", "secrets"] {
        let path = temp.path().join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    std::fs::set_permissions(
        temp.path().join("secrets"),
        std::fs::Permissions::from_mode(0o600),
    )?;
    assert!(
        provision
            .with_tools(temp.path())
            .err()
            .unwrap()
            .to_string()
            .contains("not an executable")
    );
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
}

impl Scratch {
    fn configure(
        layout: Layout,
        signer: SigningKey,
        policy: CollectionPolicy,
        person: Id,
        history: &Fragment,
        sync_enabled: bool,
    ) -> Result<Self> {
        let mut node = NodeStore::open(&layout.default_pile(), signer.clone())?;
        let view = node.config()?;
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                sync_enabled,
                maintenance_enabled: sync_enabled,
            },
        )?;
        let mut workspace = crate::workspace::Workspace::new("Placement fixture");
        let spawn = node.pile.collection("spawn", policy.clone())?;
        let archive = node.pile.collection("archive", policy.clone())?;
        let relations = node.pile.collection("relations", policy.clone())?;
        let messages = node.pile.collection("message", policy)?;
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
        node.pile.commit(archive, &signer, history.clone())?;
        let (profile, _, _) = person_fragment(
            person,
            ProfileInput {
                label: PUBLISHER.into(),
                ..Default::default()
            },
        )?;
        node.pile.commit(relations, &signer, profile)?;
        // These are direct fixture writes. Ordinary publishers keep their
        // own attachments usable as part of the Faculty write.
        let upkeep = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        for root in [archive, relations] {
            upkeep.block_on(faculties::storage::ensure_downstream(
                &mut node.pile,
                root,
                &signer,
            ))?;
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
        })
    }

    fn fixture_spawn(&self) -> Result<Spawn> {
        let mut node = NodeStore::open(&self.layout.default_pile(), self.signer.clone())?;
        let workspace = node
            .config()?
            .workspace(self.provision.workspace)?
            .with_context(|| {
                format!(
                    "zooid workspace {:X} is unavailable",
                    self.provision.workspace
                )
            })?;
        node.close()?;
        let storage = Storage::shared_local(
            self.layout.default_pile(),
            Some(self.layout.default_key()),
        )
        .with_workspace(
            faculties::workspace::Workspace {
                id: workspace.id,
                anchor: workspace.anchor,
                label: workspace.label,
                routes: workspace.routes,
            },
            self.signer.verifying_key(),
        );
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
    storage.with_store(|store, signer, runtime| {
        let collection = storage.open_collection_write(
            store,
            schema::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
            runtime,
        )?;
        store.commit(collection, signer, seeded)?;
        runtime.block_on(faculties::storage::ensure_downstream(
            store,
            collection,
            signer,
        ))?;
        Ok(())
    })
}

fn publish(spawn: &Spawn, name: &str, place: PlaceWish) -> Result<faculties::spawn::Spawned> {
    let brief = format!("Non-model fixture {name}");
    seed_named_zooid(spawn, name, &brief)?;
    spawn.spawn(&SpawnRequest {
        name: Some(name.into()),
        brief: Some(brief),
        spawner: PUBLISHER.into(),
        place,
        declare: DeclareWish::default(),
        occurrence: None,
    })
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
fn exact_workspace_with_read_only_archive_starts_nothing() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (layout, signer) = scratch_identity(&directory.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let mut fixture = Scratch::configure(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;
    let mut node = NodeStore::open(&fixture.layout.default_pile(), fixture.signer.clone())?;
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
    let intent = publish(&publisher, "fixture-read-only", PlaceWish::Here)?;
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
    let fixture = Scratch::configure(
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
    let person = genid().id;
    let name = "fixture-remote";
    let (history, tail) = archived_tail(name)?;
    let a = Scratch::configure(a_layout, a_key, policy.clone(), person, &history, true)?;
    let b = Scratch::configure(b_layout, b_key, policy, person, &history, true)?;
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
    assert_run_signer(&publisher, run, b.signer.verifying_key())?;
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

fn assert_run_signer(spawn: &Spawn, run: Id, signer: VerifyingKey) -> Result<()> {
    use faculties::schemas::spawn::spawn as attrs;
    use triblespace::prelude::blobencodings::SimpleArchive;

    spawn.storage().with_store(|store, _, _| {
        let root = spawn.storage().collection_routes().unwrap()[&schema::DEFAULT_SCOPE_ID];
        let selection = [CollectionRecordSelector::Collection(root)]
            .into_iter()
            .collect();
        let snapshot = store.snapshot()?;
        let mut signers = Vec::new();
        for record in snapshot.select_records(&selection)? {
            let CollectionRecord::Commit(commit) = record else {
                continue;
            };
            let facts: TribleSet = BlobStoreGet::get(
                &snapshot,
                inlineencodings::Handle::<SimpleArchive>::from_hash(commit.data()),
            )?;
            if exists!(pattern!(&facts, [{ run @ attrs::realises: _?declaration }])) {
                commit.verify_strict()?;
                signers.push(commit.public_key());
            }
        }
        assert_eq!(signers, [signer.to_inline()]);
        Ok(())
    })
}

#[test]
fn rest_admits_no_successor_and_leaves_the_active_child_to_finish() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let (layout, signer) = scratch_identity(&directory.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let mut fixture = Scratch::configure(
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
    use faculties::goals::{AddOptions, Goals};

    let directory = tempfile::tempdir()?;
    let (layout, key) = scratch_identity(&directory.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(key.verifying_key());
    let mut fixture = Scratch::configure(layout, key, policy, genid().id, &Fragment::empty(), true)?;
    let mut node = NodeStore::open(&fixture.layout.default_pile(), fixture.signer.clone())?;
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
        status: "doing",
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
    assert_eq!(call(5, "rules_idle_list", listing()).trim(), format!("{:x}", goal.goal));
    finish(&next)?;
    thread::sleep(Duration::from_secs(3));
    let occurrences = spawn.occurrences(installed.zooid)?;
    assert_eq!(occurrences.len(), 1);
    assert_eq!(fixture.launcher.starts.lock().unwrap().len(), 2);
    spawn.storage().close()?;
    runtime.finish()?;
    Ok(())
}

#[test]
fn from_local_account_uses_embedded_erlkonig_zooid_and_with_tools_overrides() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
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
    let tools = temp.path().join("tools");
    std::fs::create_dir(&tools)?;
    for name in ["zooid", "faculties", "secrets"] {
        let bin = tools.join(name);
        std::fs::write(&bin, "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(bin, std::fs::Permissions::from_mode(0o700))?;
    }
    let overridden = executor.with_tools(&tools)?;
    assert_eq!(
        Path::new(&overridden.launch.spawn),
        tools.canonicalize()?.join("zooid")
    );
    assert!(overridden.launch.spawn_args.is_empty());
    Ok(())
}
