//! Refresh provisioned delivery profiles under the existing node owner.
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Result, bail};
use faculties::{
    mcp::delivery::{Binding, Delivery},
    orient::delivery::OwnerCancel,
};
use tokio::sync::watch;
use triblespace::core::id::Id;

use super::{
    codex_delivery,
    delivery_authority::NodeDeliveryAuthority,
    delivery_policy::{Provider, Provisioned},
};
use crate::status::Status;

const REFRESH: Duration = Duration::from_millis(250);

struct Worker {
    policy: Arc<Provisioned>,
    binding: Binding,
    cancel: OwnerCancel,
    retiring: bool,
    thread: Option<JoinHandle<Result<()>>>,
    failure: Option<String>,
    awaiting_reads: Arc<Mutex<Option<Id>>>,
}

impl Worker {
    fn start(
        authority: Arc<NodeDeliveryAuthority>,
        policy: Arc<Provisioned>,
        binding: Binding,
    ) -> Self {
        let cancel = OwnerCancel::new();
        let awaiting_reads = Arc::new(Mutex::new(None));
        let thread = thread::Builder::new()
            .name("erlkonig-codex-delivery".into())
            .spawn({
                let policy = policy.clone();
                let binding = binding.clone();
                let cancel = cancel.clone();
                let waiting = awaiting_reads.clone();
                move || {
                    codex_delivery::run_binding(&authority, &policy, &binding, cancel, |id| {
                        *waiting.lock().unwrap_or_else(|e| e.into_inner()) = id;
                    })
                }
            });
        let (thread, failure) = match thread {
            Ok(thread) => (Some(thread), None),
            Err(error) => (None, Some(format!("start Codex delivery worker: {error}"))),
        };
        Self {
            policy,
            binding,
            cancel,
            retiring: false,
            thread,
            failure,
            awaiting_reads,
        }
    }

    fn retire(&mut self) {
        self.retiring = true;
        self.cancel.cancel();
    }

    fn join(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.failure = match thread.join() {
                Ok(Ok(())) => None,
                Ok(Err(_)) if self.retiring => None,
                Ok(Err(error)) => Some(format!("{error:#}")),
                Err(_) => Some("Codex delivery worker panicked".into()),
            };
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.retire();
        self.join();
    }
}

pub(super) fn run(
    authority: Arc<NodeDeliveryAuthority>,
    channel: Delivery,
    profile_dir: Option<PathBuf>,
    signer: [u8; 32],
    stop: watch::Receiver<bool>,
    status: Arc<Mutex<Status>>,
) -> Result<()> {
    let mut workers = BTreeMap::<Id, Worker>::new();
    while !*stop.borrow() {
        let mut problems = Vec::new();
        if let Some(dir) = &profile_dir {
            let (profiles, discovered_problems) = Provisioned::discover(dir, signer);
            problems = discovered_problems;
            let profiles: Vec<_> = profiles.into_iter().map(Arc::new).collect();
            let mut desired = BTreeMap::new();
            for policy in &profiles {
                match authority.selected(policy) {
                    Ok(Some(identity)) if policy.adapter.is_some() => {
                        desired.insert(policy.persona, (policy.clone(), Binding::from(identity)));
                    }
                    Ok(_) => {}
                    Err(error) => problems.push(format!("Delivery grant refresh: {error:#}")),
                }
            }
            authority.refresh_profiles(profiles);
            workers.retain(|persona, worker| {
                // Dispatch can cancel its own token while ending. Only a
                // supervisor retirement can release this binding's slot.
                let still_granted = !worker.retiring
                    && desired.get(persona).is_some_and(|(policy, binding)| {
                        **policy == *worker.policy && *binding == worker.binding
                    });
                // Inspect a settled result before cancellation can erase its error.
                if worker.thread.as_ref().is_some_and(JoinHandle::is_finished) {
                    worker.join();
                }
                if !still_granted {
                    worker.retire();
                }
                // A successor waits for the old worker and its child to leave.
                still_granted || worker.thread.is_some()
            });
            for (persona, (policy, binding)) in desired {
                workers
                    .entry(persona)
                    .or_insert_with(|| Worker::start(authority.clone(), policy, binding));
            }
        }
        problems.extend(workers.values().filter_map(|worker| {
            if worker.thread.is_some()
                && let Some(id) = *worker
                    .awaiting_reads
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
            {
                return Some(format!(
                    "Spawn delivery for {:x} held on {id:x} pending Message acknowledgements",
                    worker.binding.persona
                ));
            }
            let failure = worker.failure.as_ref()?;
            let provider = match worker.policy.provider {
                Provider::Spawn => "Spawn",
                _ => "Codex",
            };
            Some(format!(
                "{provider} delivery stopped for {:x}: {failure}",
                worker.binding.persona
            ))
        }));
        if let Err(error) = channel.revalidate(Duration::from_secs(2)) {
            problems.push(format!("Delivery grant refresh: {error:#}"));
        }
        super::update(&status, |s| s.codex_delivery_problems = problems);
        thread::sleep(REFRESH);
    }
    for worker in workers.values_mut() {
        if worker.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            worker.join();
        }
        worker.retire();
    }
    for worker in workers.values_mut() {
        worker.join();
    }
    let failures: Vec<_> = workers
        .values()
        .filter_map(|worker| worker.failure.as_deref())
        .collect();
    if !failures.is_empty() {
        bail!("{}", failures.join("; "));
    }
    Ok(())
}
