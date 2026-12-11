//! Real session regression with a slow synchronous maintenance hop. Only the
//! clock cadence and hop latency are injected; publication and Driver are real.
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
        Ok(records
            .into_iter()
            .filter(|r| matches!(r, CollectionRecord::Commit(_)))
            .count())
    })
    .unwrap()
}

#[test]
fn slow_maintenance_keeps_health_telemetry_and_sync_live_and_completes() {
    slow_session(false);
}

#[test]
fn stop_during_slow_maintenance_joins_and_releases_the_pile() {
    slow_session(true);
}

fn slow_session(stop_early: bool) {
    let dir = tempfile::tempdir().unwrap();
    let bootstrap = crate::config::Bootstrap::new(dir.path());
    let signer = init::prepare(&bootstrap).unwrap();
    let binding = NodeBinding {
        pile: bootstrap.pile.clone(),
        key: bootstrap.key.clone(),
        signer: signer.verifying_key().to_bytes(),
    };
    let mut store = NodeStore::open(&bootstrap.pile, signer.clone()).unwrap();
    let policy = faculties::collection_names::private_policy(signer.verifying_key());
    let health = store
        .pile
        .collection("health fixture", policy.clone())
        .unwrap();
    let view = store.config().unwrap();
    store
        .set_health_destination(&view, Some(health.handle()))
        .unwrap();
    let telemetry = store
        .pile
        .collection("telemetry fixture", policy.clone())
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
    for i in 0..3 {
        let root = store
            .pile
            .collection(&format!("slow fixture {i}"), policy.clone())
            .unwrap();
        for j in 0..16 {
            store
                .pile
                .commit(
                    root,
                    &signer,
                    entity! { metadata::name: format!("{i}:{j}") },
                )
                .unwrap();
        }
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
    hooks().lock().unwrap().insert(
        signer.verifying_key().to_bytes(),
        Arc::new(move |event| match event {
            Event::HopStarted { collection } if roots.contains(collection) => {
                a.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(400));
            }
            Event::HopFinished {
                collection,
                publications,
                error,
                ..
            } if roots.contains(collection) => {
                assert!(error.is_none(), "{error:?}");
                b.fetch_add(1, Ordering::SeqCst);
                c.fetch_add(publications.merges as usize, Ordering::SeqCst);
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
    let key = signer.clone();
    let identity = dir.path().join("endpoint.lock");
    let worker = thread::spawn(move || {
        node_session(
            &binding,
            &key,
            &NodeSettings {
                mcp_port: 0,
                sync_enabled: true,
                maintenance_enabled: true,
            },
            &identity,
            observed,
            cancelled,
            &state2,
            &work,
            &metrics,
            None,
            Attempt::new(key.verifying_key()),
            &mut false,
        )
    });
    let limit = Instant::now() + Duration::from_secs(20);
    while started.load(Ordering::SeqCst) == 0 && !worker.is_finished() && Instant::now() < limit {
        thread::sleep(Duration::from_millis(5));
    }
    let before_health = commits(&node, health.handle());
    let before_telemetry = commits(&node, telemetry.handle());
    // One unoptimized debug foreground iteration takes ~180-200 ms while 3 slow
    // hops take 1,200 ms; 350 ms stays inside the slow-hop window (complete < 3)
    // and guarantees at least one full reporting cycle after before_telemetry.
    thread::sleep(Duration::from_millis(350));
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
    while !stop_early
        && completed.load(Ordering::SeqCst) < 3
        && !worker.is_finished()
        && Instant::now() < limit
    {
        thread::sleep(Duration::from_millis(5));
    }
    stop.send(Some(StopCause::new(
        "fixture done",
        ServiceCode::ApplicationShutdown,
    )))
    .unwrap();
    let result = worker.join().unwrap();
    hooks()
        .lock()
        .unwrap()
        .remove(&signer.verifying_key().to_bytes());
    node.lock().unwrap().take().unwrap().close().unwrap();
    // Reopen after both handles closed; the persisted merge records remain usable.
    NodeStore::open(&bootstrap.pile, signer.clone())
        .unwrap()
        .close()
        .unwrap();
    result.unwrap();
    assert!(started.load(Ordering::SeqCst) >= 1);
    assert!(
        during_complete < 3,
        "sample must precede backlog completion"
    );
    assert!(
        during_health > before_health,
        "health starved during maintenance: {before_health} -> {during_health}"
    );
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
    if !stop_early {
        assert!(completed.load(Ordering::SeqCst) >= 3);
        assert!(
            publications.load(Ordering::SeqCst) >= 3,
            "real Driver merges must complete"
        );
    }
    assert_eq!(activity.count(), 0, "all activity guards released on join");
}
