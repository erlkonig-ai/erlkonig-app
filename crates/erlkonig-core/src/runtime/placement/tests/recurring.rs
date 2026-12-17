//! Actual scratch receiver lifecycle, not just declaration-property assertions.
use super::*;
use faculties::spawn::occurrence::Disposition;
use faculties::spawn::{LaunchWish, OccurrenceWish, SpawnView, Spawned};

const NAME: &str = "fixture-recurring";

fn pair() -> Result<(tempfile::TempDir, Scratch, Scratch)> {
    let directory = tempfile::tempdir()?;
    let (a_layout, a_key) = scratch_identity(&directory.path().join("publisher"))?;
    let (b_layout, b_key) = scratch_identity(&directory.path().join("receiver"))?;
    let keys = AdmissionPolicy::quorum([a_key.verifying_key(), b_key.verifying_key()], 1, None)?;
    let policy = CollectionPolicy::new(keys.clone(), keys);
    let keys = [typed_key(&a_layout)?, typed_key(&b_layout)?];
    let person = genid().id;
    let (history, _) = archived_tail(NAME)?;
    let mut a = Scratch::configure_with(
        a_layout,
        a_key,
        policy.clone(),
        Some(&keys),
        person,
        &history,
        true,
    )?;
    let mut b = Scratch::configure_with(
        b_layout,
        b_key,
        policy,
        Some(&keys),
        person,
        &history,
        true,
    )?;
    for node in [&mut a, &mut b] {
        // A wrong provider fallback must actually fail instead of merely
        // producing a mismatched property in an otherwise successful fake.
        node.provision.provider = Provider::Claude;
        node.provision.launch.claude = if cfg!(target_os = "macos") {
            "/usr/bin/false"
        } else {
            "/bin/false"
        }
        .into();
        let script = node.layout.dir.join("actual-local-child.sh");
        std::fs::write(
            &script,
            r#"set -eu
exe=$(readlink /proc/$$/exe 2>/dev/null || printf '%s' "${BASH:-/bin/bash}")
printf '%s|%s\n' "$PWD" "$exe" >> "$1"
n=$(wc -l < "$1" | tr -d '[:space:]')
for i in $(seq 1 6000); do
    test ! -e "$2/release$n" || exit 0
    sleep 0.02
done
exit 9
"#,
        )?;
        node.provision.launch.local = Some(vec![
            "/bin/bash".into(),
            script.display().to_string(),
            node.layout.dir.join("actual-starts").display().to_string(),
            node.layout.dir.display().to_string(),
        ]);
    }
    Ok((directory, a, b))
}

fn submit(
    spawn: &Spawn,
    host: VerifyingKey,
    slot: &str,
    local: Option<PathBuf>,
) -> Result<Spawned> {
    let brief = "Non-model recurring receiver fixture";
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let seeded = seed_named_zooid(spawn, NAME, brief);
        if let Err(error) = seeded {
            if Instant::now() < deadline
                && format!("{error:#}").contains("cannot read")
            {
                thread::sleep(Duration::from_millis(200));
                continue;
            }
            return Err(error);
        }
        match spawn.spawn(&SpawnRequest {
            name: Some(NAME.into()),
            brief: Some(brief.into()),
            spawner: PUBLISHER.into(),
            place: PlaceWish::At(Place::Host(host.to_inline())),
            declare: DeclareWish {
                launch: LaunchWish {
                    provider: Some(Provider::Local),
                    effort: Some("medium".into()),
                    relative_workdir: Some("portable/lane".into()),
                    ..Default::default()
                },
                ..Default::default()
            },
            occurrence: Some(OccurrenceWish {
                slot: slot.into(),
                workdir: local.clone(),
                reason: None,
            }),
        }) {
            Ok(spawned) => return Ok(spawned),
            Err(error)
                if Instant::now() < deadline
                    && format!("{error:#}").contains("pending before this call wrote anything") =>
            {
                thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(error),
        }
    }
}

fn view_when(spawn: &Spawn, accept: impl Fn(&SpawnView) -> bool) -> Result<SpawnView> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let observed = spawn.show(NAME);
        if let Ok(view) = &observed {
            if accept(view) {
                return observed;
            }
        }
        ensure!(
            Instant::now() < deadline,
            "receiver observation deadline: {observed:?}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn started(
    node: &Scratch,
    runtime: &Runtime,
    count: usize,
    previous: Option<Id>,
) -> Result<crate::status::ZooidStart> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if node.launcher.starts.lock().unwrap().len() == count {
            if let Some(start) = runtime.status().last_zooid_start {
                if Id::from_hex(&start.run) != previous {
                    return Ok(start);
                }
            }
        }
        ensure!(
            Instant::now() < deadline,
            "launch deadline: {:?}",
            runtime.status()
        );
        thread::sleep(Duration::from_millis(100));
    }
}

fn finish_child(node: &Scratch, spawn: &Spawn, run: Id, ordinal: usize) -> Result<()> {
    std::fs::write(node.layout.dir.join(format!("release{ordinal}")), [])?;
    let (_, mut child) = node
        .launcher
        .child
        .lock()
        .unwrap()
        .take()
        .context("missing owned child")?;
    ensure!(child.wait()?.success(), "actual scratch child failed");
    spawn.settle(&SettleRequest {
        name: NAME.into(),
        run,
        exit: Exit::from_systemd("exited", "0", "success"),
        report: None,
        usage: None,
    })?;
    Ok(())
}

fn assert_child(node: &Scratch, ordinal: usize, cwd: &Path) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(text) = std::fs::read_to_string(node.layout.dir.join("actual-starts")) {
            if let Some(line) = text.lines().nth(ordinal - 1) {
                let expected = format!(
                    "{}|{}",
                    cwd.canonicalize()?.display(),
                    Path::new("/bin/bash").canonicalize()?.display()
                );
                assert_eq!(
                    line, expected,
                    "actual executable and cwd, not only UnitSpec"
                );
                return Ok(());
            }
        }
        ensure!(
            Instant::now() < deadline,
            "child did not publish its executable/cwd witness"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn recurring_slots_cross_nodes_and_settlement_wakes_latest_without_resubmission() -> Result<()> {
    let (_directory, a, b) = pair()?;
    let publisher = a.fixture_spawn()?;
    let first = submit(
        &publisher,
        b.signer.verifying_key(),
        "daily/2026-12-01",
        None,
    )?;
    let one = first.submitted.as_ref().unwrap().occurrence;
    let retry = submit(
        &publisher,
        b.signer.verifying_key(),
        "daily/2026-12-01",
        None,
    )?;
    assert!(retry.declaring.already && retry.submitted.as_ref().unwrap().already);
    assert_eq!(retry.submitted.unwrap().occurrence, one);
    let mut source = a.start()?;
    let mut target = b.start()?;
    let first_run = Id::from_hex(&started(&b, &target, 1, None)?.run).unwrap();
    assert_child(&b, 1, &b.layout.dir.join("portable/lane"))?;
    let receiver = b.fixture_spawn()?;
    // The next two slots are submitted on the publisher. The receiver can
    // already see its own run while the publisher still lacks its index.
    let first_view = view_when(&publisher, |view| {
        view.runs.iter().any(|r| r.id == first_run)
    })?;
    let run = first_view.runs.iter().find(|r| r.id == first_run).unwrap();
    assert_eq!(run.occurrence, [one]);
    assert_eq!(run.provider, ["local"]);
    assert_eq!(run.effort, ["medium"]);
    assert_run_signer(&receiver, first_run, &b.typed_key()?)?;

    let second = submit(
        &publisher,
        b.signer.verifying_key(),
        "daily/2026-12-02",
        None,
    )?;
    let two = second.submitted.unwrap().occurrence;
    let third = submit(
        &publisher,
        b.signer.verifying_key(),
        "daily/2026-12-03",
        None,
    )?;
    let three = third.submitted.unwrap().occurrence;
    assert!(second.declaring.already && third.declaring.already);
    assert_eq!(third.declaring.declaration, first.declaring.declaration);
    let pending = view_when(&receiver, |v| v.occurrences.iter().any(|o| o.id == three))?;
    assert_eq!(
        pending
            .occurrences
            .iter()
            .find(|o| o.id == two)
            .unwrap()
            .disposition,
        Disposition::Superseded { by: three }
    );
    assert_eq!(
        b.launcher.starts.lock().unwrap().len(),
        1,
        "one active child"
    );
    finish_child(&b, &receiver, first_run, 1)?;
    // Nothing is resubmitted. The existing app polling loop notices settlement.
    let second_run = Id::from_hex(&started(&b, &target, 2, Some(first_run))?.run).unwrap();
    assert_child(&b, 2, &b.layout.dir.join("portable/lane"))?;
    let view = view_when(&receiver, |v| v.runs.len() == 2)?;
    assert_eq!(
        view.runs
            .iter()
            .find(|r| r.id == second_run)
            .unwrap()
            .occurrence,
        [three]
    );
    assert!(
        view.runs
            .iter()
            .all(|r| r.realises == [first.declaring.declaration])
    );
    assert!(
        view.runs.iter().all(|r| !r.occurrence.is_empty()),
        "no unlinked run"
    );
    assert_run_signer(&receiver, second_run, &b.typed_key()?)?;
    finish_child(&b, &receiver, second_run, 2)?;
    receiver.storage().close()?;
    target.finish()?;
    target = b.start()?;
    thread::sleep(Duration::from_millis(2200));
    assert_eq!(
        b.launcher.starts.lock().unwrap().len(),
        2,
        "restart consumes neither slot again"
    );
    assert!(a.launcher.starts.lock().unwrap().is_empty());
    publisher.storage().close()?;
    target.finish()?;
    source.finish()?;
    Ok(())
}

#[test]
fn unplaced_zooid_gets_its_first_context_when_first_placed() -> Result<()> {
    let (_directory, _a, b) = pair()?;
    let publisher = b.fixture_spawn()?;
    let brief = "Non-model recurring receiver fixture";
    seed_named_zooid(&publisher, NAME, brief)?;
    let mut request = SpawnRequest {
        name: Some(NAME.into()),
        brief: Some(brief.into()),
        spawner: PUBLISHER.into(),
        place: PlaceWish::At(Place::AnyHost),
        declare: DeclareWish {
            launch: LaunchWish {
                provider: Some(Provider::Local),
                effort: Some("medium".into()),
                relative_workdir: Some("portable/lane".into()),
                ..Default::default()
            },
            ..Default::default()
        },
        occurrence: None,
    };
    let unplaced = publisher.spawn(&request)?;
    let mut runtime = b.start()?;
    thread::sleep(Duration::from_millis(2200));
    assert!(b.launcher.starts.lock().unwrap().is_empty());
    assert!(publisher.show(NAME)?.runs.is_empty());
    request.place = PlaceWish::At(Place::Host(b.signer.verifying_key().to_inline()));
    let placed = publisher.spawn(&request)?;
    assert_eq!(placed.zooid, unplaced.zooid);
    let run = Id::from_hex(&started(&b, &runtime, 1, None)?.run).unwrap();
    assert_child(&b, 1, &b.layout.dir.join("portable/lane"))?;
    let view = view_when(&publisher, |v| v.runs.len() == 1)?;
    assert!(view.occurrences.is_empty());
    assert_eq!(view.runs[0].id, run);
    assert_eq!(view.runs[0].realises, [placed.declaring.declaration]);
    assert!(
        view.runs[0].occurrence.is_empty(),
        "a genuinely initial context needs no due slot"
    );
    assert_run_signer(&publisher, run, &b.typed_key()?)?;
    finish_child(&b, &publisher, run, 1)?;
    runtime.finish()?;
    runtime = b.start()?;
    thread::sleep(Duration::from_millis(2200));
    assert_eq!(b.launcher.starts.lock().unwrap().len(), 1);
    publisher.despawn(&DespawnRequest {
        name: NAME.into(),
        persona: PUBLISHER.into(),
        report: None,
        reason: None,
    })?;
    let replaced = publisher.spawn(&request)?;
    assert_eq!(replaced.zooid, placed.zooid);
    assert_ne!(replaced.declaring.declaration, placed.declaring.declaration);
    let next = Id::from_hex(&started(&b, &runtime, 2, Some(run))?.run).unwrap();
    assert_child(&b, 2, &b.layout.dir.join("portable/lane"))?;
    let after_rest = view_when(&publisher, |v| v.runs.len() == 2)?;
    assert!(after_rest.occurrences.is_empty());
    let fresh = after_rest.runs.iter().find(|r| r.id == next).unwrap();
    assert_eq!(fresh.realises, [replaced.declaring.declaration]);
    assert!(
        fresh.occurrence.is_empty(),
        "placement after rest is a fresh initial context"
    );
    assert_run_signer(&publisher, next, &b.typed_key()?)?;
    finish_child(&b, &publisher, next, 2)?;
    runtime.finish()?;
    runtime = b.start()?;
    thread::sleep(Duration::from_millis(2200));
    assert_eq!(b.launcher.starts.lock().unwrap().len(), 2);
    publisher.storage().close()?;
    runtime.finish()?;
    Ok(())
}

#[test]
fn host_local_occurrence_directory_reaches_the_actual_child() -> Result<()> {
    let (_directory, _a, b) = pair()?;
    let publisher = b.fixture_spawn()?;
    let cwd = b.layout.dir.join("explicit-host-only");
    let request = submit(
        &publisher,
        b.signer.verifying_key(),
        "local/2026-12-01",
        Some(cwd.clone()),
    )?;
    let occurrence = request.submitted.unwrap().occurrence;
    let mut runtime = b.start()?;
    let run = Id::from_hex(&started(&b, &runtime, 1, None)?.run).unwrap();
    assert_child(&b, 1, &cwd)?;
    let view = view_when(&publisher, |v| v.runs.iter().any(|r| r.id == run))?;
    let observed = view.runs.iter().find(|r| r.id == run).unwrap();
    assert_eq!(observed.occurrence, [occurrence]);
    assert_eq!(observed.provider, ["local"]);
    assert_run_signer(&publisher, run, &b.typed_key()?)?;
    finish_child(&b, &publisher, run, 1)?;
    publisher.storage().close()?;
    runtime.finish()?;
    Ok(())
}

#[test]
fn moved_unstarted_portable_slot_does_not_become_an_unlinked_run() -> Result<()> {
    moved_slot(false, false)
}

#[test]
fn moved_started_slot_stays_consumed_without_an_unlinked_run() -> Result<()> {
    moved_slot(true, false)
}

#[test]
fn moved_host_local_slot_does_not_become_an_unlinked_run() -> Result<()> {
    moved_slot(false, true)
}

fn moved_slot(start_before_move: bool, host_local: bool) -> Result<()> {
    let (_directory, a, b) = pair()?;
    let publisher = a.fixture_spawn()?;
    let local = host_local.then(|| a.layout.dir.join("host-only"));
    let first = submit(
        &publisher,
        a.signer.verifying_key(),
        "move/2026-12-01",
        local,
    )?;
    let occurrence = first.submitted.unwrap().occurrence;
    let sync_only = StartupControl::new(false);
    let mut source = if start_before_move {
        a.start()?
    } else {
        Runtime::start_controlled(&a.layout, &sync_only)?
    };
    let mut target = Runtime::start_controlled(&b.layout, &sync_only)?;
    let receiver = b.fixture_spawn()?;
    view_when(&receiver, |v| {
        v.occurrences.iter().any(|o| o.id == occurrence)
    })?;
    if start_before_move {
        let run = Id::from_hex(&started(&a, &source, 1, None)?.run).unwrap();
        assert_child(&a, 1, &a.layout.dir.join("portable/lane"))?;
        finish_child(&a, &publisher, run, 1)?;
        view_when(&receiver, |v| {
            v.runs.iter().any(|r| r.id == run && r.ended())
        })?;
    }
    let moved = publisher.spawn(&SpawnRequest {
        name: Some(NAME.into()),
        brief: Some("Non-model recurring receiver fixture".into()),
        spawner: PUBLISHER.into(),
        place: PlaceWish::At(Place::Host(b.signer.verifying_key().to_inline())),
        declare: DeclareWish {
            launch: LaunchWish {
                provider: Some(Provider::Local),
                effort: Some("medium".into()),
                relative_workdir: Some("portable/lane".into()),
                ..Default::default()
            },
            ..Default::default()
        },
        occurrence: None,
    })?;
    assert_ne!(moved.declaring.declaration, first.declaring.declaration);
    let before = view_when(&receiver, |v| {
        v.declared.heads.len() == 1 && v.declared.heads[0].id == moved.declaring.declaration
    })?;
    assert_eq!(before.occurrences.len(), 1);
    assert_eq!(before.runs.len(), usize::from(start_before_move));
    let retried = submit(
        &publisher,
        b.signer.verifying_key(),
        "move/2026-12-01",
        None,
    )?;
    assert!(retried.declaring.already && retried.submitted.as_ref().unwrap().already);
    assert_eq!(retried.submitted.unwrap().occurrence, occurrence);
    receiver.storage().close()?;
    // Both peers observed the move before either new receiver tick. This is
    // a converged witness, not a partition-safe exactly-once claim.
    source.finish()?;
    target.finish()?;
    source = a.start()?;
    target = b.start()?;
    if !start_before_move && !host_local {
        started(&b, &target, 1, None)?;
    }
    thread::sleep(Duration::from_millis(2200));
    // The operator-visible refusal belongs to the running receiver. A stop
    // observed during a placement pass can clear that transient status.
    let deadline = Instant::now() + Duration::from_secs(30);
    let live_problem = loop {
        let problem = target.status().zooid_placement_problem;
        if !host_local
            || problem
                .as_deref()
                .is_some_and(|why| why.contains("belongs to host"))
        {
            break problem;
        }
        ensure!(
            Instant::now() < deadline,
            "foreign host-local directory has no live refusal: {:?}",
            target.status()
        );
        thread::sleep(Duration::from_millis(100));
    };
    target.finish()?;
    source.finish()?;
    let receiver = b.fixture_spawn()?;
    let after = view_when(&receiver, |v| {
        v.declared.heads.len() == 1 && v.declared.heads[0].id == moved.declaring.declaration
    })?;
    eprintln!(
        "move witness: occurrence={occurrence:x} old={:x} new={:x} under={:?} disposition={:?} runs={:?} starts_a={} starts_b={} problem={:?}",
        first.declaring.declaration,
        moved.declaring.declaration,
        after.occurrences[0].under,
        after.occurrences[0].disposition,
        after
            .runs
            .iter()
            .map(|r| (r.id, &r.occurrence, &r.workdir, &r.provider))
            .collect::<Vec<_>>(),
        a.launcher.starts.lock().unwrap().len(),
        b.launcher.starts.lock().unwrap().len(),
        live_problem
    );
    let starts_b = b.launcher.starts.lock().unwrap().len();
    if start_before_move || host_local {
        assert_eq!(
            starts_b, 0,
            "consumed or foreign-local slot must not become a slotless child"
        );
    } else {
        assert_eq!(
            starts_b, 1,
            "the still-due portable slot must be adopted once"
        );
    }
    if host_local {
        assert!(
            live_problem
                .as_deref()
                .is_some_and(|why| why.contains("belongs to host")),
            "foreign host-local directory has a visible refusal"
        );
        assert_eq!(after.occurrences[0].disposition, Disposition::Pending);
    }
    assert_eq!(
        a.launcher.starts.lock().unwrap().len(),
        usize::from(start_before_move)
    );
    assert_eq!(
        after.runs.len(),
        usize::from(start_before_move) + starts_b,
        "count every run, not only linked ones"
    );
    assert!(
        after.runs.iter().all(|run| run.occurrence == [occurrence]),
        "no unrelated slotless run"
    );
    if starts_b == 1 {
        let run = after
            .runs
            .iter()
            .find(|r| r.realises == [moved.declaring.declaration])
            .unwrap();
        assert_child(&b, 1, &b.layout.dir.join("portable/lane"))?;
        assert_run_signer(&receiver, run.id, &b.typed_key()?)?;
        finish_child(&b, &receiver, run.id, 1)?;
    }
    receiver.storage().close()?;
    publisher.storage().close()?;
    Ok(())
}
