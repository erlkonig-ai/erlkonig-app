//! Maintenance belongs to the session, but cannot occupy its network thread.
//! Each side has its own Pile handle. No store or node mutex spans a tick.
use super::*;
use tokio::sync::oneshot;

/// The session stops and joins this worker on success, error and unwind. Its
/// completion wakes the foreground so a failed worker cannot leave sync running
/// with maintenance silently dead. Selection is a latest-value watch, not a queue.
pub(super) fn alongside<W, F>(maintenance: Option<W>, foreground: F) -> Result<()>
where
    W: FnOnce(watch::Receiver<bool>) -> Result<()> + Send,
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
                let result = maintenance(cancelled);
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
    binding: &NodeBinding,
    signer: &ed25519_dalek::SigningKey,
    mut targets: watch::Receiver<Vec<CollectionHandle>>,
    wake: Arc<tokio::sync::Notify>,
    mut stop: watch::Receiver<bool>,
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
    let mut store =
        Pile::open_as(&binding.pile, signer.verifying_key()).context("open maintenance pile")?;
    let result = pool.install(|| runtime.block_on(async {
        let mut driver = maintenance_driver([])?;
        let mut observer = maintenance_observer(signer.verifying_key(), session,
            status, activity, metrics, diagnostics);
        loop {
            if *stop.borrow() { break; }
            tokio::select! {
                biased;
                _ = stop.changed() => break,
                result = async {
                    driver.retarget(targets.borrow_and_update().iter().copied().map(Target::Handle));
                    store.refresh()?;
                    let snapshot = store.snapshot()?;
                    let family = metrics_maintenance_targets(&snapshot, metrics_root)?;
                    drop(snapshot);
                    driver.tick(&mut store, signer, &mut |event| observer(event, &family)).await?;
                    // A changed target set or incoming sync bytes wake an idle worker immediately.
                    tokio::select! {
                        _ = targets.changed() => {},
                        _ = wake.notified() => {},
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                    }
                    Ok::<(), anyhow::Error>(())
                } => result?,
            }
        }
        Ok(())
    }));
    // Driver snapshots and an in-flight future are gone before closing. A tick
    // failure never skips close, and a close failure never erases the tick error.
    let closed = store.close().context("close maintenance pile");
    match (result, closed) {
        (Ok(()), result) | (result, Ok(())) => result,
        (Err(error), Err(close)) => Err(crate::node_store::with_close_error(error, Err(close))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn worker_error_wakes_foreground_and_is_returned_after_join() {
        let ended = AtomicBool::new(false);
        let result = alongside(
            Some(|_: watch::Receiver<bool>| {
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
        let ended = AtomicBool::new(false);
        let result = alongside(
            Some(|stop: watch::Receiver<bool>| {
                while !*stop.borrow() {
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
        let ended = AtomicBool::new(false);
        let result = std::panic::catch_unwind(|| {
            let _ = alongside(
                Some(|stop: watch::Receiver<bool>| {
                    while !*stop.borrow() {
                        thread::sleep(Duration::from_millis(1));
                    }
                    ended.store(true, Ordering::SeqCst);
                    Ok(())
                }),
                |_| -> Result<()> { panic!("foreground unwind witness") },
            );
        });
        assert!(result.is_err());
        assert!(ended.load(Ordering::SeqCst));
    }
}
