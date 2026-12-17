//! Maintenance and routed Avalanche rule evaluation belong to the session,
//! but cannot occupy its network thread. Both sides share one opened
//! [`SharedPile`]; no mutex spans CPU index builds, rule polls, or `.await`.
use super::shared_pile::SharedPile;
use super::worker_stop::WorkerStop;
use super::*;
use tokio::sync::oneshot;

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

/// One keyed upkeep pass's outcome on a switched node.
#[derive(Default)]
pub(super) struct KeyedPass {
    pub(super) attached: usize,
    /// Targets left without upkeep, each with its reason.
    pub(super) not_maintained: Vec<String>,
    pub(super) failures: Vec<String>,
}

/// A switched node's maintenance of `targets`: carries each SimpleArchive root
/// with local keyed MERGE records and maintains each Succinct, Rank9, or
/// LWW-register attached index over the merged frontier with keyed ATTACHes.
/// Derived collections wait on keyed DERIVE wiring here; any other attachment
/// kind is listed as not maintained, and nothing is signed with the retained
/// Ed25519 key.
///
/// Each keyed root carry or attachment pass is one hop to `observer`, as the
/// Driver reports its hops: activity, samples and failures follow the same
/// path.
pub(super) async fn keyed_pass(
    store: &mut SharedPile,
    signer: &triblespace::core::signing::Signer,
    targets: &[CollectionHandle],
    observer: &mut (dyn FnMut(Event) + Send),
) -> Result<KeyedPass> {
    use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
    use triblespace::core::blob::encodings::succinctarchive::{
        Rank9AcceleratedSuccinctArchiveBlob, SuccinctArchiveBlob,
    };
    use triblespace::core::collection::lww_register::LwwRegisterBlob;
    use triblespace::core::collection::{Collection, CollectionStoreExt, descriptor};
    use triblespace::core::metadata::MetaDescribe;
    use triblespace::core::repo::BlobStoreGet;
    use triblespace::core::trible::TribleSet;
    let mut pass = KeyedPass::default();
    for &target in targets {
        let name = format!("blake3:{}", hex::encode(target.raw));
        let snapshot = store.snapshot()?;
        let facts: TribleSet = match snapshot.get(target) {
            Ok(facts) => facts,
            Err(error) => {
                pass.failures.push(format!("{name}: descriptor unavailable: {error:?}"));
                continue;
            }
        };
        if descriptor::parents(&facts)?.is_empty() {
            if descriptor::source(&facts)?.is_some() {
                pass.not_maintained
                    .push(format!("{name} (derived: DERIVE has no keyed upkeep here)"));
                continue;
            }
            observer(Event::HopStarted { collection: target });
            let started = Instant::now();
            let result = match Collection::<SimpleArchive>::open(&snapshot, target) {
                Ok(root) => {
                    drop(snapshot);
                    store
                        .maintain_keyed(root, signer)
                        .await
                        .map(drop)
                        .map_err(|error| anyhow::anyhow!("maintain keyed root: {error}"))
                }
                Err(error) => Err(anyhow::anyhow!("open the root collection: {error}")),
            };
            let error = result.as_ref().err().map(|error| format!("{error:#}"));
            observer(Event::HopFinished {
                collection: target,
                elapsed: started.elapsed(),
                census: None,
                publications: trible::maintenance::Publications::default(),
                error: error.clone(),
            });
            match error {
                None => pass.attached += 1,
                Some(error) => pass.failures.push(format!("{name}: {error}")),
            }
            continue;
        }
        let representation = descriptor::representation(&facts)?;
        let supported = representation == <SuccinctArchiveBlob as MetaDescribe>::id()
            || representation == <Rank9AcceleratedSuccinctArchiveBlob as MetaDescribe>::id()
            || representation == <LwwRegisterBlob as MetaDescribe>::id();
        if !supported {
            pass.not_maintained
                .push(format!("{name} (attachment kind {representation:X} has no keyed upkeep here)"));
            continue;
        }
        observer(Event::HopStarted { collection: target });
        let started = Instant::now();
        let result = if representation == <SuccinctArchiveBlob as MetaDescribe>::id() {
            match Collection::<SuccinctArchiveBlob>::open(&snapshot, target) {
                Ok(attached) => {
                    drop(snapshot);
                    faculties::storage::maintain_attached_keyed(store, attached, signer).await
                }
                Err(error) => Err(anyhow::anyhow!("open the attached collection: {error}")),
            }
        } else if representation == <Rank9AcceleratedSuccinctArchiveBlob as MetaDescribe>::id() {
            match Collection::<Rank9AcceleratedSuccinctArchiveBlob>::open(&snapshot, target) {
                Ok(attached) => {
                    drop(snapshot);
                    faculties::storage::maintain_attached_keyed(store, attached, signer).await
                }
                Err(error) => Err(anyhow::anyhow!("open the attached collection: {error}")),
            }
        } else if representation == <LwwRegisterBlob as MetaDescribe>::id() {
            match Collection::<LwwRegisterBlob>::open(&snapshot, target) {
                Ok(attached) => {
                    drop(snapshot);
                    faculties::storage::maintain_attached_keyed(store, attached, signer).await
                }
                Err(error) => Err(anyhow::anyhow!("open the attached collection: {error}")),
            }
        } else {
            unreachable!("only supported attachments reach here")
        };
        let error = result.as_ref().err().map(|error| format!("{error:#}"));
        observer(Event::HopFinished {
            collection: target,
            elapsed: started.elapsed(),
            census: None,
            publications: trible::maintenance::Publications {
                attaches: u64::from(error.is_none()).into(),
                ..Default::default()
            },
            error: error.clone(),
        });
        match error {
            None => pass.attached += 1,
            Some(error) => pass.failures.push(format!("{name}: {error}")),
        }
    }
    Ok(pass)
}

/// Publish a keyed pass in status. Not maintained is not a failure; it is
/// shown, so missing index coverage is explicit.
/// Publication counts and hop failures reach status through the observer.
pub(super) fn report_keyed_pass(pass: &KeyedPass, status: &Arc<Mutex<Status>>) {
    update(status, |s| {
        s.not_maintained = pass.not_maintained.clone();
        if !pass.failures.is_empty() {
            s.node.problem = Some(format!("Maintenance: {}", pass.failures.join("; ")));
        }
    });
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

            let stop_check = stop.clone();
            loop {
                if stop_check.is_stopping() {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => break,
                    result = async {
                        let demand = targets.borrow_and_update().clone();
                        store.refresh()?;
                        let snapshot = store.snapshot()?;
                        let family = metrics_maintenance_targets(&snapshot, metrics_root)?;
                        apply_rule_roots(&mut rules, &snapshot, demand.rule_roots, status);
                        drop(snapshot);
                        match writer {
                            crate::node_keys::NodeWriter::Legacy(signer) => {
                                driver.retarget(demand.maintenance.iter().copied().map(Target::Handle));
                                driver.tick(&mut store, signer, &mut |event| observer(event, &family)).await?;
                            }
                            crate::node_keys::NodeWriter::Keyed(keyed) => {
                                let pass = keyed_pass(
                                    &mut store,
                                    keyed.signer(),
                                    &demand.maintenance,
                                    &mut |event| observer(event, &family),
                                ).await?;
                                report_keyed_pass(&pass, status);
                            }
                        }
                        // Sample once across all roots. Count evaluation time
                        // against the wait without reading wall time a second time.
                        let started = tokio::time::Instant::now();
                        let now = crate::node_metrics::now_tai_ns()?;
                        if !stop_check.is_stopping() {
                            let round = rules.poll_at(&mut store, now);
                            report_rules(&rules, round, status);
                        }
                        // A changed target set or incoming sync bytes wake an idle worker immediately.
                        tokio::select! {
                            _ = targets.changed() => {},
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
