//! Maintenance and routed Avalanche rule evaluation belong to the session,
//! but cannot occupy its network thread. Both sides share one opened
//! [`SharedPile`]; no mutex spans CPU index builds, rule polls, or `.await`.
use super::shared_pile::SharedPile;
use super::worker_stop::WorkerStop;
use super::*;
use tokio::sync::oneshot;
use triblespace::core::collection::CollectionRead as _;
use triblespace::core::debug::thread_usage::{
    ThreadUsageDelta, ThreadUsageSample, ThreadUsageTotals,
};

fn log_maintenance_phase(phase: &str, detail: &str, usage: &ThreadUsageDelta) {
    if !usage.is_heavy() {
        return;
    }
    eprintln!(
        "phase-io: {phase} {detail} tid={:?} elapsed_ms={} majflt={:?} read_bytes={:?} user_ms={:?} sys_ms={:?}",
        usage.tid,
        usage.elapsed.as_millis() as u64,
        usage.majflt,
        usage.read_bytes(),
        usage.user_ns.map(|ns| ns / 1_000_000),
        usage.sys_ns.map(|ns| ns / 1_000_000),
    );
}

/// Latest-value selection handed from `node_session` to the worker thread.
#[derive(Clone)]
pub(super) struct WorkerDemand {
    pub(super) maintenance: Vec<CollectionHandle>,
    pub(super) rule_roots: Result<Vec<CollectionHandle>, String>,
}

impl Default for WorkerDemand {
    fn default() -> Self {
        Self {
            maintenance: Vec::new(),
            rule_roots: Ok(Vec::new()),
        }
    }
}

/// The session stops and joins this worker on success, error and unwind. Its
/// completion wakes the foreground so a failed worker cannot leave sync running
/// with maintenance silently dead. Selection is a latest-value watch, not a queue.
pub(super) fn alongside<W, F>(
    session: watch::Receiver<Option<StopCause>>,
    maintenance: Option<W>,
    foreground: F,
) -> Result<()>
where
    W: FnOnce(WorkerStop) -> Result<()> + Send,
    F: FnOnce(Option<oneshot::Receiver<()>>) -> Result<()>,
{
    let Some(maintenance) = maintenance else {
        return foreground(None);
    };
    struct Cancel(watch::Sender<bool>);
    impl Drop for Cancel {
        fn drop(&mut self) {
            self.0.send_replace(true);
        }
    }
    thread::scope(|scope| {
        let (stop, cancelled) = watch::channel(false);
        let (done, completion) = oneshot::channel();
        let worker = thread::Builder::new()
            .name("erlkonig-maintenance".into())
            .spawn_scoped(scope, move || {
                crate::resource_guard::background();
                let result = maintenance(WorkerStop {
                    session,
                    foreground: cancelled,
                });
                let _ = done.send(());
                result
            })
            .context("start session maintenance worker")?;
        let cancel = Cancel(stop);
        let result = foreground(Some(completion));
        drop(cancel);
        let joined = worker
            .join()
            .map_err(|_| anyhow::anyhow!("session maintenance worker panicked"))
            .and_then(|result| result);
        match (result, joined) {
            (Ok(()), result) | (result, Ok(())) => result,
            (Err(error), Err(worker)) => {
                Err(error.context(format!("maintenance also failed: {worker:#}")))
            }
        }
    })
}

pub(super) fn run(
    mut store: SharedPile,
    writer: &crate::node_keys::NodeWriter,
    mut targets: watch::Receiver<WorkerDemand>,
    wake: Arc<tokio::sync::Notify>,
    mut stop: WorkerStop,
    metrics_root: CollectionHandle,
    session: Id,
    status: &Arc<Mutex<Status>>,
    activity: &ActiveWork,
    metrics: &mpsc::Sender<Sample>,
    diagnostics: Option<&Diagnostics>,
) -> Result<()> {
    // The owning session runs inside a bounded Rayon pool. A new OS thread
    // must not silently fall back to Rayon's unrestricted global pool.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .start_handler(|_| crate::resource_guard::background())
        .build()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    pool.install(|| {
        runtime.block_on(async {
            let mut driver = maintenance_driver([])?;
            let mut rules = crate::rule_evaluation::Evaluators::new(writer.faculty_key()?);
            let mut observer = maintenance_observer(
                writer.place(),
                session,
                status,
                activity,
                metrics,
                diagnostics,
            );
            let mut demand_dirty = true;
            let mut current_rule_roots: Option<Result<Vec<CollectionHandle>, String>> = None;
            let mut metrics_family_cache: Option<(
                PileSnapshot,
                Vec<CollectionHandle>,
                triblespace::core::repo::StoreDependencies,
                PATCH<32, IdentitySchema>,
            )> = None;
            let mut rule_roots_watch: Option<(
                PileSnapshot,
                triblespace::core::repo::StoreDependencies,
            )> = None;

            let stop_check = stop.clone();
            loop {
                if stop_check.is_stopping() {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    result = async {
                        let iter_start = ThreadUsageSample::now();
                        let mut accounted = ThreadUsageTotals::default();
                        let mut hop_start: Option<ThreadUsageSample> = None;
                        if demand_dirty || targets.has_changed().unwrap_or(true) {
                            let demand = targets.borrow_and_update().clone();
                            driver.retarget(demand.maintenance.iter().copied().map(Target::Handle));
                            current_rule_roots = Some(demand.rule_roots);
                            rule_roots_watch = None;
                            demand_dirty = false;
                        }
                        store.refresh()?;
                        let snapshot = store.snapshot()?;
                        let collections = snapshot.collections()?;
                        let family_fresh = metrics_family_cache.as_mut().is_some_and(
                            |(prev, prev_cols, deps, _)| {
                                if *prev_cols == collections
                                    && snapshot.changes_for(prev, deps) == StoreChanges::NONE
                                {
                                    *prev = snapshot.clone();
                                    true
                                } else {
                                    false
                                }
                            },
                        );
                        if !family_fresh {
                            let observed =
                                triblespace::core::collection::observed_store::ObservedStore::new(
                                    snapshot.clone(),
                                );
                            let family = metrics_maintenance_targets(&observed, metrics_root)?;
                            let mut deps = observed.dependencies();
                            // Collection handles are checked directly via `collections` above;
                            // data commits do not change descriptor relationships.
                            deps.all_records = false;
                            deps.records = Default::default();
                            metrics_family_cache =
                                Some((snapshot.clone(), collections, deps, family));
                        }
                        let family = &metrics_family_cache
                            .as_ref()
                            .expect("metrics family populated")
                            .3;
                        let rules_fresh = rule_roots_watch.as_mut().is_some_and(|(prev, deps)| {
                            if snapshot.changes_for(prev, deps) == StoreChanges::NONE {
                                *prev = snapshot.clone();
                                true
                            } else {
                                false
                            }
                        });
                        if !rules_fresh {
                            let observed =
                                triblespace::core::collection::observed_store::ObservedStore::new(
                                    snapshot.clone(),
                                );
                            let routed = current_rule_roots
                                .as_ref()
                                .expect("rule roots populated")
                                .clone();
                            apply_rule_roots(&mut rules, &observed, routed, status);
                            rule_roots_watch = Some((snapshot.clone(), observed.dependencies()));
                        }
                        drop(snapshot);
                        let mut on_event = |event: Event| {
                            match &event {
                                Event::PendingChecked {
                                    collection,
                                    algorithm,
                                    pending,
                                    usage,
                                } => {
                                    accounted.add(usage);
                                    if usage.is_heavy() {
                                        let detail = format!(
                                            "collection={} alg={algorithm:X} pending={pending:?}",
                                            hex::encode(&collection.raw[..8]),
                                        );
                                        log_maintenance_phase("maintenance_pending", &detail, usage);
                                    }
                                }
                                Event::HopStarted { .. } => {
                                    hop_start = Some(ThreadUsageSample::now());
                                }
                                Event::HopFinished {
                                    collection,
                                    publications,
                                    error,
                                    ..
                                } => {
                                    if let Some(start) = hop_start.take() {
                                        let usage = start.elapsed();
                                        accounted.add(&usage);
                                        if usage.is_heavy() {
                                            let detail = format!(
                                                "collection={} ok={} merges={} derives={} attaches={}",
                                                hex::encode(&collection.raw[..8]),
                                                error.is_none(),
                                                publications.merges,
                                                publications.derives,
                                                publications.attaches,
                                            );
                                            log_maintenance_phase("maintenance_hop", &detail, &usage);
                                        }
                                    }
                                }
                                Event::HopCancelled { collection, .. } => {
                                    if let Some(start) = hop_start.take() {
                                        let usage = start.elapsed();
                                        accounted.add(&usage);
                                        if usage.is_heavy() {
                                            let detail = format!(
                                                "collection={}",
                                                hex::encode(&collection.raw[..8]),
                                            );
                                            log_maintenance_phase(
                                                "maintenance_hop_cancelled",
                                                &detail,
                                                &usage,
                                            );
                                        }
                                    }
                                }
                                Event::Failure { .. } | Event::PassFinished { .. } => {}
                            }
                            observer(event, family);
                        };
                        match writer {
                            crate::node_keys::NodeWriter::Legacy(signer) => {
                                driver
                                    .tick(&mut store, signer, &mut on_event)
                                    .await?;
                            }
                            crate::node_keys::NodeWriter::Keyed(keyed) => {
                                driver
                                    .tick_keyed(
                                        &mut store,
                                        keyed.signer(),
                                        &mut on_event,
                                    )
                                    .await?;
                            }
                        }
                        // Sample once across all roots. Count evaluation time
                        // against the wait without reading wall time a second time.
                        let started = tokio::time::Instant::now();
                        let now = crate::node_metrics::now_tai_ns()?;
                        if !stop_check.is_stopping() {
                            let rules_start = ThreadUsageSample::now();
                            let round = rules.poll_at(&mut store, now);
                            // Rule evaluation commits onto routed RULES roots (which on a
                            // single-collection direct workspace are shared with Relations,
                            // Quota, and Spawn). Ensure their downstream fact views
                            // immediately so strict readers do not see an unindexed commit.
                            if !round.published.is_empty() {
                                for &collection in &round.published {
                                    match writer {
                                        crate::node_keys::NodeWriter::Legacy(signer) => {
                                            faculties::storage::ensure_downstream(
                                                &mut store,
                                                collection,
                                                signer,
                                            )
                                            .await?;
                                        }
                                        crate::node_keys::NodeWriter::Keyed(keyed) => {
                                            faculties::storage::ensure_downstream_keyed(
                                                &mut store,
                                                collection,
                                                &[],
                                                keyed.signer(),
                                            )
                                            .await?;
                                        }
                                    }
                                }
                                store.flush()?;
                            }
                            let rules_usage = rules_start.elapsed();
                            accounted.add(&rules_usage);
                            if rules_usage.is_heavy() {
                                let detail = format!(
                                    "firings={} publications={}",
                                    round.firings, round.publications,
                                );
                                log_maintenance_phase("maintenance_rules", &detail, &rules_usage);
                            }
                            report_rules(&rules, round, status);
                        }
                        let iter_usage = iter_start.elapsed();
                        let remainder = accounted.remainder_of(&iter_usage);
                        if remainder.is_heavy() {
                            log_maintenance_phase("maintenance_remainder", "outside_hops_and_rules", &remainder);
                        }
                        // A changed target set or incoming sync bytes wake an idle worker immediately.
                        tokio::select! {
                            _ = targets.changed() => {
                                demand_dirty = true;
                            },
                            _ = wake.notified() => {},
                            _ = tokio::time::sleep(rules.wait_after(now, started.elapsed())) => {},
                        }
                        Ok::<(), anyhow::Error>(())
                    } => result?,
                }
            }
            drop(rules);
            drop(driver);
            Ok(())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn worker_error_wakes_foreground_and_is_returned_after_join() {
        let (_session, stopped) = watch::channel(None);
        let ended = AtomicBool::new(false);
        let result = alongside(
            stopped,
            Some(|_: WorkerStop| {
                ended.store(true, Ordering::SeqCst);
                bail!("maintenance failure witness")
            }),
            |done| {
                done.unwrap().blocking_recv().unwrap();
                Ok(())
            },
        );
        assert!(ended.load(Ordering::SeqCst));
        assert!(format!("{:#}", result.unwrap_err()).contains("maintenance failure witness"));
    }

    #[test]
    fn foreground_error_cancels_and_joins_worker() {
        let (_session, stopped) = watch::channel(None);
        let ended = AtomicBool::new(false);
        let result = alongside(
            stopped,
            Some(|stop: WorkerStop| {
                while !stop.is_stopping() {
                    thread::sleep(Duration::from_millis(1));
                }
                ended.store(true, Ordering::SeqCst);
                Ok(())
            }),
            |_| -> Result<()> { bail!("foreground failure witness") },
        );
        assert!(ended.load(Ordering::SeqCst));
        assert!(format!("{:#}", result.unwrap_err()).contains("foreground failure witness"));
    }

    #[test]
    fn foreground_unwind_cancels_and_joins_worker() {
        let (_session, stopped) = watch::channel(None);
        let ended = AtomicBool::new(false);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = alongside(
                stopped,
                Some(|stop: WorkerStop| {
                    while !stop.is_stopping() {
                        thread::sleep(Duration::from_millis(1));
                    }
                    ended.store(true, Ordering::SeqCst);
                    Ok(())
                }),
                |_| -> Result<()> { panic!("foreground unwind witness") },
            );
        }));
        assert!(result.is_err());
        assert!(ended.load(Ordering::SeqCst));
    }
    #[test]
    fn session_stop_completes_worker_future() {
        let (session, stopped) = watch::channel(None);
        let (ready, waiting) = mpsc::channel();
        let (finished, wait) = mpsc::channel();
        alongside(
            stopped,
            Some(|mut stop: WorkerStop| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?;
                runtime.block_on(async {
                    ready.send(()).unwrap();
                    stop.cancelled().await;
                });
                finished.send(()).unwrap();
                Ok(())
            }),
            |_| {
                waiting.recv_timeout(Duration::from_secs(2))?;
                session.send_replace(Some(StopCause::new(
                    "test reconfiguration",
                    ServiceCode::ApplicationShutdown,
                )));
                anyhow::ensure!(
                    wait.recv_timeout(Duration::from_secs(2)).is_ok(),
                    "session stop did not complete the worker future"
                );
                Ok(())
            },
        )
        .unwrap();
    }

    #[test]
    fn session_stop_reaches_worker_before_foreground_returns() {
        let (session, stopped) = watch::channel(None);
        let (finished, wait) = mpsc::channel();
        let result = alongside(
            stopped,
            Some(|stop: WorkerStop| {
                while !stop.is_stopping() {
                    thread::sleep(Duration::from_millis(1));
                }
                finished.send(()).unwrap();
                Ok(())
            }),
            |_| {
                session.send_replace(Some(StopCause::new(
                    "test reconfiguration",
                    ServiceCode::ApplicationShutdown,
                )));
                // Foreground deliberately cannot finish until cancellation arrives.
                let observed = wait.recv_timeout(Duration::from_secs(2)).is_ok();
                anyhow::ensure!(
                    observed,
                    "worker was not cancelled while foreground was blocked"
                );
                Ok(())
            },
        );
        result.unwrap();
    }
}
