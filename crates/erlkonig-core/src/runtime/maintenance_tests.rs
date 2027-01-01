//! Real session regression with a slow synchronous maintenance hop. Only the
//! clock cadence and first-hop release are injected; publication and upkeep
//! are real. The session runs on a switched node, whose maintenance is the
//! keyed ATTACH of its routed roots' fact indexes (no MERGE has a keyed form).
use super::*;
use std::sync::{
    OnceLock,
    atomic::{AtomicUsize, Ordering},
};
use triblespace::core::collection::{
    CollectionRead, CollectionRecordSelector, CollectionSnapshotExt, CollectionStoreExt,
    records::CollectionRecord,
};
use triblespace::core::metadata;
use triblespace::prelude::*;

type Hook = Arc<dyn Fn(&Event) + Send + Sync>;
fn hooks() -> &'static Mutex<HashMap<[u8; 32], Hook>> {
    static HOOKS: OnceLock<Mutex<HashMap<[u8; 32], Hook>>> = OnceLock::new();
    HOOKS.get_or_init(Mutex::default)
}
type DiscoveryHook = Arc<dyn Fn() + Send + Sync>;
fn discovery_hooks() -> &'static Mutex<HashMap<[u8; 32], DiscoveryHook>> {
    static HOOKS: OnceLock<Mutex<HashMap<[u8; 32], DiscoveryHook>>> = OnceLock::new();
    HOOKS.get_or_init(Mutex::default)
}
pub(super) fn on_discovery(key: ed25519_dalek::VerifyingKey) {
    let hook = discovery_hooks()
        .lock()
        .unwrap()
        .get(&key.to_bytes())
        .cloned();
    if let Some(hook) = hook {
        hook();
    }
}
pub(super) fn on_event(key: ed25519_dalek::VerifyingKey, event: &Event) {
    let hook = hooks().lock().unwrap().get(&key.to_bytes()).cloned();
    if let Some(hook) = hook {
        hook(event);
    }
}
pub(super) fn timing(
    key: ed25519_dalek::VerifyingKey,
    report: Duration,
    delay: Duration,
) -> (Duration, Duration) {
    if hooks().lock().unwrap().contains_key(&key.to_bytes()) {
        (Duration::from_millis(40), Duration::from_millis(5))
    } else {
        (report, delay)
    }
}
fn commits(node: &SharedNode, root: CollectionHandle) -> usize {
    with_node(node, |node| {
        let snapshot = node.pile.snapshot()?;
        let records = snapshot.select_records(&std::collections::BTreeSet::from([
            CollectionRecordSelector::Collection(root),
        ]))?;
        // A switched node's own writes are keyed COMMITs.
        use triblespace::core::repo::KeyedCommitRead;
        Ok(records
            .into_iter()
            .filter(|r| matches!(r, CollectionRecord::Commit(_)))
            .count()
            + snapshot.keyed_commits(root)?.len())
    })
    .unwrap()
}

#[test]
fn slow_maintenance_keeps_health_telemetry_and_sync_live_and_completes() {
    slow_session(false, false);
}

#[test]
fn stop_during_slow_maintenance_joins_and_releases_the_pile() {
    slow_session(true, false);
}

#[test]
fn slow_discovery_keeps_publishing_health_before_it_completes() {
    slow_session(true, true);
}

fn slow_session(stop_early: bool, slow_discovery: bool) {
    let dir = tempfile::tempdir().unwrap();
    let bootstrap = crate::config::Bootstrap::new(dir.path());
    let signer = init::prepare(&bootstrap).unwrap();
    // Maintenance runs inside the /38 sync session, which starts only on a
    // switched key layout; the node then writes as its typed key.
    crate::node_keys::switched_fixture(&bootstrap.key);
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key.clone(),
        signer: signer.verifying_key().to_bytes(),
    };
    let mut store = NodeStore::open_node(&bootstrap.pile, &bootstrap.key).unwrap();
    let writer = store.writer.clone();
    let health = writer
        .private_collection(&mut store.pile, "health fixture")
        .unwrap();
    let view = store.config().unwrap();
    store
        .set_health_destination(&view, Some(health.handle()))
        .unwrap();
    let telemetry = writer
        .private_collection(&mut store.pile, "telemetry fixture")
        .unwrap();
    let view = store.config().unwrap();
    store
        .set_sync_telemetry(
            &view,
            Some(&crate::sync_telemetry::Destination {
                root: telemetry.handle(),
                worker: "slow-maintenance-fixture".into(),
            }),
        )
        .unwrap();
    let mut roots = Vec::new();
    // The hops a switched node runs: each root's Succinct and Rank9 index.
    let mut indexes = Vec::new();
    for i in 0..3 {
        let root = writer
            .private_collection(&mut store.pile, &format!("slow fixture {i}"))
            .unwrap();
        for j in 0..16 {
            writer
                .commit(
                    &mut store.pile,
                    root,
                    entity! { metadata::name: format!("{i}:{j}") },
                )
                .unwrap();
        }
        let succinct = store
            .pile
            .attach(root, triblespace::core::collection::succinctarchive_union::simple_to_succinct())
            .unwrap();
        let rank9 = store
            .pile
            .attach(root, triblespace::core::collection::succinctarchive_union::raw_to_rank9(succinct))
            .unwrap();
        indexes.extend([succinct.handle(), rank9.handle()]);
        roots.push(root.handle());
    }
    // These are actual used routes, so the fixture also survives narrowing
    // discovery from all accessible roots to declared workspace targets.
    let mut workspace = crate::workspace::Workspace::new("slow fixture");
    for (role, root) in [
        faculties::schemas::message::DEFAULT_SCOPE_ID,
        faculties::schemas::files::DEFAULT_SCOPE_ID,
        faculties::schemas::compass::DEFAULT_SCOPE_ID,
    ]
    .into_iter()
    .zip(&roots)
    {
        workspace.routes.insert(role, *root);
    }
    let view = store.config().unwrap();
    store.put_workspace(&view, &workspace).unwrap();
    let started = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let publications = Arc::new(AtomicUsize::new(0));
    let (a, b, c) = (started.clone(), completed.clone(), publications.clone());
    let (release, held) = mpsc::channel::<()>();
    let held = Arc::new(Mutex::new(held));
    // Dropping the sender also releases the hop, including after a failed read.
    let mut release = Some(release);
    if slow_discovery {
        let held = held.clone();
        let started = started.clone();
        discovery_hooks().lock().unwrap().insert(
            signer.verifying_key().to_bytes(),
            Arc::new(move || {
                if started.fetch_add(1, Ordering::SeqCst) == 0 {
                    assert!(
                        !matches!(
                            held.lock().unwrap().recv_timeout(Duration::from_secs(30)),
                            Err(mpsc::RecvTimeoutError::Timeout)
                        ),
                        "test did not release discovery"
                    );
                }
            }),
        );
    }
    hooks().lock().unwrap().insert(
        signer.verifying_key().to_bytes(),
        Arc::new(move |event| match event {
            Event::HopStarted { collection } if indexes.contains(collection) => {
                if !slow_discovery && a.fetch_add(1, Ordering::SeqCst) == 0 {
                    assert!(
                        !matches!(
                            held.lock().unwrap().recv_timeout(Duration::from_secs(30)),
                            Err(mpsc::RecvTimeoutError::Timeout)
                        ),
                        "test did not release the first maintenance hop"
                    );
                }
            }
            Event::HopFinished {
                collection,
                publications,
                error,
                ..
            } if indexes.contains(collection) => {
                assert!(error.is_none(), "{error:?}");
                b.fetch_add(1, Ordering::SeqCst);
                c.fetch_add(publications.attaches as usize, Ordering::SeqCst);
            }
            _ => {}
        }),
    );
    let node = Arc::new(Mutex::new(Some(store)));
    let state = Arc::new(Mutex::new(Status::default()));
    let activity = ActiveWork::default();
    let (metrics, _reports) = mpsc::channel();
    let (stop, cancelled) = watch::channel(None);
    let observed = node.clone();
    let state2 = state.clone();
    let work = activity.clone();
    let key = writer.clone();
    let identity = dir.path().join("endpoint.lock");
    let worker = thread::spawn(move || {
        node_session(
            &binding,
            &key,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: true,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
            &identity,
            observed,
            cancelled,
            &state2,
            &work,
            &metrics,
            None,
            Attempt::new(key.author()),
            &mut false,
            None,
        )
    });
    // Keep cleanup outside the observation closure so a failed read or assertion
    // still stops the session, releases the synchronous hop, and joins its worker.
    let observation = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let limit = Instant::now() + Duration::from_secs(20);
        while started.load(Ordering::SeqCst) == 0 && !worker.is_finished() && Instant::now() < limit
        {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(
            started.load(Ordering::SeqCst) >= 1,
            "maintenance did not start"
        );
        let before_health = commits(&node, health.handle());
        let before_telemetry = commits(&node, telemetry.handle());
        // Observe actual foreground progress while the first hop remains held.
        // No machine-speed assumption decides whether the sample is early enough.
        let sample = loop {
            let during_health = commits(&node, health.handle());
            let during_telemetry = commits(&node, telemetry.handle());
            let during_complete = completed.load(Ordering::SeqCst);
            let reconcile_reports = with_node(&node, |node| {
                let snapshot = node.pile.snapshot()?;
                let facts: TribleSet = snapshot.collection(telemetry)?.view()?;
                Ok(triblespace_net::telemetry::observe(
                    &facts,
                    &snapshot,
                    crate::node_metrics::now_tai_ns()?,
                    Duration::from_secs(60),
                ))
            })
            .unwrap();
            let reconciled = reconcile_reports.iter().any(|r| {
                r.role == "hydration"
                    && r.previous_created_ns.is_some()
                    && r.metrics.iter().any(|m| {
                        m.metric == triblespace_net::telemetry::Metric::WorkNs
                            && matches!(m.value, triblespace_net::dashboard::CountMetric::Value(ns) if ns > 0)
                    })
            });
            if (during_health > before_health
                && (slow_discovery || (during_telemetry > before_telemetry && reconciled)))
                || worker.is_finished()
                || Instant::now() >= limit
            {
                break (
                    during_health,
                    during_telemetry,
                    during_complete,
                    reconcile_reports,
                );
            }
            thread::sleep(Duration::from_millis(5));
        };
        if !stop_early {
            drop(release.take());
            let limit = Instant::now() + Duration::from_secs(20);
            while completed.load(Ordering::SeqCst) < 3
                && !worker.is_finished()
                && Instant::now() < limit
            {
                thread::sleep(Duration::from_millis(5));
            }
        }
        (before_health, before_telemetry, sample)
    }));
    let stopped = stop.send(Some(StopCause::new(
        "fixture done",
        ServiceCode::ApplicationShutdown,
    )));
    // In the stop-early case cancellation precedes release: shutdown must join
    // the in-flight synchronous hop before it can release the shared pile.
    drop(release.take());
    let result = worker.join();
    hooks()
        .lock()
        .unwrap()
        .remove(&signer.verifying_key().to_bytes());
    discovery_hooks()
        .lock()
        .unwrap()
        .remove(&signer.verifying_key().to_bytes());
    node.lock().unwrap().take().unwrap().close().unwrap();
    // Reopen after both handles closed; the persisted keyed records remain usable.
    NodeStore::open_node(&bootstrap.pile, &bootstrap.key)
        .unwrap()
        .close()
        .unwrap();
    let (before_health, before_telemetry, sample) = match observation {
        Ok(sample) => sample,
        Err(panic) => std::panic::resume_unwind(panic),
    };
    stopped.unwrap();
    result.unwrap().unwrap();
    let (during_health, during_telemetry, during_complete, reconcile_reports) = sample;
    assert_eq!(during_complete, 0, "first maintenance hop must remain held");
    assert!(started.load(Ordering::SeqCst) >= 1);
    assert!(
        during_complete < 3,
        "sample must precede backlog completion"
    );
    assert!(
        during_health > before_health,
        "health starved during maintenance: {before_health} -> {during_health}"
    );
    if !slow_discovery {
        assert!(
            during_telemetry > before_telemetry,
            "telemetry starved during maintenance"
        );
        let hydration = reconcile_reports
            .iter()
            .find(|r| r.role == "hydration")
            .unwrap();
        assert!(
            hydration.previous_created_ns.is_some(),
            "reconcile must be measured between reports"
        );
        assert!(
        hydration
            .metrics
            .iter()
            .any(|m| m.metric == triblespace_net::telemetry::Metric::WorkNs
                && matches!(m.value, triblespace_net::dashboard::CountMetric::Value(ns) if ns > 0)),
        "real peer reconciliation must complete while maintenance is slow"
    );
    }
    if !stop_early {
        assert!(completed.load(Ordering::SeqCst) >= 3);
        assert!(
            publications.load(Ordering::SeqCst) >= 3,
            "real keyed ATTACHes must complete"
        );
    }
    assert_eq!(activity.count(), 0, "all activity guards released on join");
}
