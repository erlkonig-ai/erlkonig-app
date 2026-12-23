//! The one locally provisioned Mistral 5 Nano behind the node's placement executor.

use super::embedded::{ResidentModel, ResidentSessions, ResidentStop};
use super::local_mind::{
    bind_preflight_and_reclaim, check_initial_token_price, spawn_resource_observer,
};
use super::resource;
use anyhow::{Context, Result, ensure};
use drive::{
    context::ModelBudget,
    mind::Mind,
    nano::{
        SessionLease,
        startup::{
            self, CONTEXT, CudaOwnership, ModelOptions, NanoHost, ProcessCudaGuard, SamplingConfig,
            ServeExit,
        },
    },
    shell::PreparedShell,
};
use serde::Deserialize;
use std::{
    num::{NonZeroU64, NonZeroUsize},
    path::PathBuf,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use triblespace::prelude::Id;

fn default_reasoning_effort() -> String {
    "high".to_owned()
}

fn default_temperature() -> f32 {
    0.6
}

fn default_top_p() -> f32 {
    0.95
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Provision {
    kind: String,
    workspace: String,
    model_spec: String,
    model_pile: PathBuf,
    model_collection: String,
    model_root: String,
    system_prompt: String,
    context_window_tokens: NonZeroU64,
    memory_chars: usize,
    initial_token_price_limit: NonZeroUsize,
    required_available_bytes: NonZeroU64,
    resource_policy: resource::ResourcePolicy,
    max_sessions: NonZeroUsize,
    tensor_pool_bytes: NonZeroU64,
    /// Optional retained upload-copy bound, independent of the device pool.
    /// Absence keeps Nano's default 2 GiB bounded staging; zero is invalid.
    #[serde(default)]
    host_upload_bytes: Option<NonZeroUsize>,
    /// Optional bounded file-only cgroup reclaim (`<bytes> swappiness=0`) requested
    /// on the owner's own cgroup right before CUDA pool install. Zero is invalid.
    #[serde(default)]
    bind_file_reclaim_bytes: Option<NonZeroU64>,
    /// Optional idle grace period in seconds before unloading `NanoHost` and
    /// releasing unused CUDA pool pages when zero resident sessions are active.
    /// Absent keeps weights resident until owner shutdown; zero is invalid.
    #[serde(default)]
    idle_unload_secs: Option<NonZeroU64>,
    #[serde(default = "default_reasoning_effort")]
    reasoning_effort: String,
    #[serde(default = "default_temperature")]
    temperature: f32,
    #[serde(default = "default_top_p")]
    top_p: f32,
    #[serde(default)]
    top_k: usize,
    #[serde(default)]
    min_p: f32,
}

#[derive(Clone)]
struct Nano {
    spec: Id,
    options: ModelOptions,
    provision: Arc<Provision>,
    process_cuda_drain: Option<Arc<AtomicBool>>,
}

fn parse_provision(bytes: &[u8]) -> Result<(Provision, ModelOptions, Id)> {
    let p: Provision =
        serde_json::from_slice(bytes).context("read shared Nano provision")?;
    ensure!(p.kind == "nano", "expected local mind kind \"nano\"");
    ensure!(
        p.model_pile.is_absolute() && !p.system_prompt.trim().is_empty(),
        "local mind needs an absolute model pile and system prompt"
    );
    crate::config::parse_handle(&p.model_collection)?;
    p.resource_policy.validate()?;
    ensure!(
        p.max_sessions.get() <= 16,
        "Nano supports at most 16 resident sessions"
    );
    let window = usize::try_from(p.context_window_tokens.get())?;
    ensure!(
        window <= CONTEXT,
        "Nano context window {window} exceeds model limit {CONTEXT}"
    );
    let reasoning_effort = startup::parse_reasoning_effort(&p.reasoning_effort)?;
    let sampling = SamplingConfig {
        temperature: p.temperature,
        top_k: p.top_k,
        top_p: p.top_p,
        min_p: p.min_p,
    };
    sampling.validate()?;
    let spec = Id::from_hex(&p.model_spec).context("invalid model specification ID")?;
    let root = Id::from_hex(&p.model_root).context("invalid model root")?;
    let options = ModelOptions {
        path: p.model_pile.clone(),
        root,
        collection: p.model_collection.clone(),
        reasoning_effort,
        sampling,
    };
    Ok((p, options, spec))
}

/// Validate the single-read Nano provision and enforce host/cgroup resource
/// admission BEFORE retaining device zero's CUDA primary context and installing
/// the process-wide bounded device pool + host-upload limit.
pub(super) fn install_owner_cuda_guard(
    bytes: &[u8],
) -> Result<(ProcessCudaGuard, Arc<AtomicBool>)> {
    let (p, _, _) = parse_provision(bytes)?;
    let stop = ResidentStop::default();
    bind_preflight_and_reclaim(
        "Nano (owner startup)",
        p.required_available_bytes,
        &p.resource_policy,
        p.bind_file_reclaim_bytes,
        &stop,
    )?;
    let guard = ProcessCudaGuard::install(p.tensor_pool_bytes, p.host_upload_bytes)?;
    let drain = guard.drain_bounded_uploads_token();
    Ok((guard, drain))
}

pub(super) fn from_provision_bytes(
    executor: super::PlacementExecutor,
    bytes: &[u8],
    process_cuda_drain: Option<Arc<AtomicBool>>,
) -> Result<super::PlacementExecutor> {
    let (p, options, spec) = parse_provision(bytes)?;
    ensure!(
        Id::from_hex(&p.workspace) == Some(executor.workspace()),
        "local mind belongs to another workspace"
    );
    let nano = Nano {
        spec,
        options,
        provision: Arc::new(p),
        process_cuda_drain,
    };
    executor.with_model(Arc::new(nano))
}

impl ResidentModel for Nano {
    fn spec(&self) -> Id {
        self.spec
    }
    fn slots(&self) -> usize {
        self.provision.max_sessions.get()
    }
    fn system(&self, _: &str) -> String {
        self.provision.system_prompt.clone()
    }
    fn memory_budget(&self) -> Option<(ModelBudget, usize)> {
        Some((
            ModelBudget::for_window(self.provision.context_window_tokens.get()),
            self.provision.memory_chars,
        ))
    }
    fn folds(&self) -> bool {
        false
    }
    fn tool_presentation(&self) -> drive::tool_index::ToolPresentation {
        drive::tool_index::ToolPresentation::Full
    }
    fn bind(&self, stop: ResidentStop) -> Result<Arc<dyn ResidentSessions>> {
        let monitor = spawn_resource_observer(
            "Nano",
            "nano-resource-observer",
            self.provision.resource_policy.clone(),
            stop.clone(),
        )?;
        Ok(Arc::new(Sessions {
            nano: self.clone(),
            coordinator: HostCoordinator::new(stop),
            monitor: Mutex::new(Some(monitor)),
        }))
    }
}

trait LeasedHost: Send + Sync + 'static {
    fn try_acquire_lease(&self) -> Option<SessionLease>;
}

impl LeasedHost for NanoHost {
    fn try_acquire_lease(&self) -> Option<SessionLease> {
        NanoHost::try_acquire_lease(self)
    }
}

/// Holds a strong host handle alongside its active [`SessionLease`].
/// Field order guarantees `host` drops BEFORE `lease` on every early return.
struct LeasedHostGuard<H> {
    host: Arc<H>,
    lease: SessionLease,
}

impl<H> LeasedHostGuard<H> {
    fn into_parts(self) -> (Arc<H>, SessionLease) {
        (self.host, self.lease)
    }
}

enum HostSlot<H> {
    Idle,
    Binding,
    Ready(Arc<H>),
    Unloading,
    Failed(String),
}

struct HostCoordinator<H: LeasedHost> {
    stop: ResidentStop,
    state: Arc<(Mutex<HostSlot<H>>, Condvar)>,
    worker: Mutex<Option<thread::JoinHandle<Result<()>>>>,
}

impl<H: LeasedHost> HostCoordinator<H> {
    fn new(stop: ResidentStop) -> Self {
        Self {
            stop,
            state: Arc::new((Mutex::new(HostSlot::Idle), Condvar::new())),
            worker: Mutex::new(None),
        }
    }

    /// Acquire `(Arc<H>, SessionLease)` atomically while holding the `Ready`
    /// slot lock so NO unleased strong `Arc<H>` can ever escape `HostSlot`
    /// and pin weights across an idle unload + rebind.
    fn acquire_leased<F, S>(
        &self,
        session: &ResidentStop,
        mut spawn_owner: S,
        serve: F,
    ) -> Result<LeasedHostGuard<H>>
    where
        F: Fn(
                ResidentStop,
                Box<dyn FnOnce(Arc<H>) -> Result<()> + Send>,
                Box<dyn FnOnce(&Arc<H>) + Send>,
            ) -> Result<ServeExit>
            + Send
            + Clone
            + 'static,
        S: FnMut(Box<dyn FnOnce() -> Result<()> + Send + 'static>) -> Result<thread::JoinHandle<Result<()>>>,
    {
        loop {
            self.stop.reads().check()?;
            session.reads().check()?;
            {
                let slot = self.state.0.lock().unwrap_or_else(|p| p.into_inner());
                match &*slot {
                    HostSlot::Ready(host) => {
                        if let Some(lease) = host.try_acquire_lease() {
                            return Ok(LeasedHostGuard {
                                host: Arc::clone(host),
                                lease,
                            });
                        }
                        // Host already flipped to Unloaded; do NOT clone its Arc.
                    }
                    HostSlot::Failed(reason) => return Err(anyhow::Error::msg(reason.clone())),
                    HostSlot::Idle | HostSlot::Binding | HostSlot::Unloading => {}
                }
            }

            let mut worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
            self.stop.reads().check()?;
            session.reads().check()?;

            let mut needs_spawn = false;
            {
                let mut slot = self.state.0.lock().unwrap_or_else(|p| p.into_inner());
                while matches!(*slot, HostSlot::Unloading) {
                    session.reads().check()?;
                    self.stop.reads().check()?;
                    slot = self
                        .state
                        .1
                        .wait_timeout(slot, Duration::from_millis(50))
                        .unwrap_or_else(|p| p.into_inner())
                        .0;
                }
                match &*slot {
                    HostSlot::Ready(host) => {
                        if let Some(lease) = host.try_acquire_lease() {
                            return Ok(LeasedHostGuard {
                                host: Arc::clone(host),
                                lease,
                            });
                        }
                        // Wait for on_idle_unload to move Ready -> Unloading -> Idle.
                        slot = self
                            .state
                            .1
                            .wait_timeout(slot, Duration::from_millis(10))
                            .unwrap_or_else(|p| p.into_inner())
                            .0;
                        drop(slot);
                        continue;
                    }
                    HostSlot::Failed(reason) => return Err(anyhow::Error::msg(reason.clone())),
                    HostSlot::Idle => needs_spawn = true,
                    HostSlot::Binding => {}
                    HostSlot::Unloading => unreachable!("handled by loop above"),
                }
            }

            if needs_spawn {
                if let Some(prev) = worker.take() {
                    match prev.join() {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            eprintln!(
                                "Nano previous owner exited with error before rebind: {error:#}"
                            );
                        }
                        Err(_) => {
                            eprintln!("Nano previous owner panicked before rebind");
                        }
                    }
                }
                {
                    let mut slot = self.state.0.lock().unwrap_or_else(|p| p.into_inner());
                    match &*slot {
                        HostSlot::Ready(host) => {
                            if let Some(lease) = host.try_acquire_lease() {
                                return Ok(LeasedHostGuard {
                                    host: Arc::clone(host),
                                    lease,
                                });
                            }
                            continue;
                        }
                        HostSlot::Failed(reason) => {
                            return Err(anyhow::Error::msg(reason.clone()));
                        }
                        HostSlot::Idle => {
                            *slot = HostSlot::Binding;
                        }
                        HostSlot::Binding | HostSlot::Unloading => {
                            continue;
                        }
                    }
                }
                let stop = self.stop.clone();
                let state = Arc::clone(&self.state);
                let serve_fn = serve.clone();
                let task: Box<dyn FnOnce() -> Result<()> + Send + 'static> = Box::new(move || {
                    let state_ready = Arc::clone(&state);
                    let state_unload = Arc::clone(&state);
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        serve_fn(
                            stop.clone(),
                            Box::new(move |host| {
                                let mut slot =
                                    state_ready.0.lock().unwrap_or_else(|p| p.into_inner());
                                if !matches!(*slot, HostSlot::Failed(_)) {
                                    *slot = HostSlot::Ready(host);
                                    state_ready.1.notify_all();
                                }
                                Ok(())
                            }),
                            Box::new(move |unloading| {
                                let mut slot =
                                    state_unload.0.lock().unwrap_or_else(|p| p.into_inner());
                                if let HostSlot::Ready(cur) = &*slot
                                    && Arc::ptr_eq(cur, unloading)
                                {
                                    *slot = HostSlot::Unloading;
                                    state_unload.1.notify_all();
                                }
                            }),
                        )
                    }))
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("Nano owner panicked")));
                    match result {
                        Ok(ServeExit::IdleUnloaded) => {
                            let mut slot = state.0.lock().unwrap_or_else(|p| p.into_inner());
                            if !matches!(*slot, HostSlot::Failed(_)) {
                                *slot = HostSlot::Idle;
                                state.1.notify_all();
                            }
                            Ok(())
                        }
                        Ok(ServeExit::Stopped) => {
                            let mut slot = state.0.lock().unwrap_or_else(|p| p.into_inner());
                            *slot = HostSlot::Failed("Nano owner stopped".into());
                            state.1.notify_all();
                            stop.cancel();
                            Ok(())
                        }
                        Err(error) => {
                            eprintln!("Nano model owner failed: {error:#}");
                            let reason = format!("{error:#}");
                            let mut slot = state.0.lock().unwrap_or_else(|p| p.into_inner());
                            *slot = HostSlot::Failed(reason);
                            state.1.notify_all();
                            stop.cancel();
                            Err(error)
                        }
                    }
                });
                match spawn_owner(task) {
                    Ok(handle) => {
                        *worker = Some(handle);
                    }
                    Err(error) => {
                        let mut slot = self.state.0.lock().unwrap_or_else(|p| p.into_inner());
                        if matches!(*slot, HostSlot::Binding) {
                            *slot = HostSlot::Idle;
                            self.state.1.notify_all();
                        }
                        return Err(error);
                    }
                }
            }
            drop(worker);

            let mut slot = self.state.0.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                match &*slot {
                    HostSlot::Ready(host) => {
                        if let Some(lease) = host.try_acquire_lease() {
                            return Ok(LeasedHostGuard {
                                host: Arc::clone(host),
                                lease,
                            });
                        }
                        // Host flipped to Unloaded before we woke; wait for Idle/Unloading.
                    }
                    HostSlot::Failed(reason) => return Err(anyhow::Error::msg(reason.clone())),
                    HostSlot::Idle => break,
                    HostSlot::Binding | HostSlot::Unloading => {}
                }
                session.reads().check()?;
                self.stop.reads().check()?;
                slot = self
                    .state
                    .1
                    .wait_timeout(slot, Duration::from_millis(50))
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
        }
    }

    fn finish(&self) -> Result<()> {
        *self.state.0.lock().unwrap_or_else(|p| p.into_inner()) =
            HostSlot::Failed("Nano owner stopping".into());
        self.state.1.notify_all();
        self.stop.cancel();
        if let Some(join) = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take() {
            match join.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => return Err(error),
                Err(_) => anyhow::bail!("model owner panicked"),
            }
        }
        Ok(())
    }
}

struct Sessions {
    nano: Nano,
    coordinator: HostCoordinator<NanoHost>,
    monitor: Mutex<Option<thread::JoinHandle<Result<()>>>>,
}

impl Sessions {
    fn acquire_owner(&self, session: &ResidentStop) -> Result<LeasedHostGuard<NanoHost>> {
        let nano = self.nano.clone();
        self.coordinator.acquire_leased(
            session,
            |task| {
                thread::Builder::new()
                    .name("nano-model-owner".into())
                    .spawn(task)
                    .context("spawn nano-model-owner thread")
            },
            move |stop, ready, on_idle_unload| nano.serve(&stop, ready, on_idle_unload),
        )
    }
}

impl Nano {
    fn serve(
        &self,
        stop: &ResidentStop,
        ready: impl FnOnce(Arc<NanoHost>) -> Result<()>,
        on_idle_unload: impl FnOnce(&Arc<NanoHost>),
    ) -> Result<ServeExit> {
        let p = &self.provision;
        bind_preflight_and_reclaim(
            "Nano",
            p.required_available_bytes,
            &p.resource_policy,
            p.bind_file_reclaim_bytes,
            stop,
        )?;
        let ownership = match &self.process_cuda_drain {
            Some(drain) => CudaOwnership::ProcessOwned {
                drain_bounded_uploads: Arc::clone(drain),
            },
            None => CudaOwnership::Local {
                tensor_pool_bytes: Some(p.tensor_pool_bytes),
                host_upload_bytes: p.host_upload_bytes,
            },
        };
        let idle_unload = p
            .idle_unload_secs
            .map(|secs| Duration::from_secs(secs.get()));
        startup::serve_in_process_with_idle_unload(
            self.options.clone(),
            self.slots(),
            ownership,
            idle_unload,
            stop.flag(),
            ready,
            on_idle_unload,
        )
    }
}

impl ResidentSessions for Sessions {
    fn attach(
        &self,
        prepared: PreparedShell,
        stop: ResidentStop,
    ) -> Result<(PreparedShell, Box<dyn Mind>)> {
        stop.reads().check()?;
        let native = prepared
            .native()
            .context("missing admitted workspace")?
            .clone();
        let limit = self.nano.provision.initial_token_price_limit.get();
        let admitted = startup::prepare_within(
            self.nano.options.clone(),
            prepared,
            native.catalog(),
            Some(limit),
        )?;
        ensure!(
            admitted.model_spec() == self.nano.spec,
            "prepared release differs from the declared model"
        );
        let (prompt, floor) = admitted.initial_token_counts();
        check_initial_token_price(prompt, floor, limit)?;
        eprintln!("Nano initial tokens: prompt={prompt} floor={floor} limit={limit}");
        let guard = self.acquire_owner(&stop)?;
        stop.reads().check()?;
        let (host, lease) = guard.into_parts();
        admitted.attach_with_lease(host, lease, move || stop.flag().load(Ordering::Acquire))
    }

    fn finish(&self) -> Result<()> {
        let mut failures = Vec::new();
        if let Err(error) = self.coordinator.finish() {
            failures.push(format!("model owner: {error:#}"));
        }
        if let Some(join) = self
            .monitor
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            match join.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failures.push(format!("resource observer: {error:#}")),
                Err(_) => failures.push("resource observer panicked".into()),
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("; "));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_provision(extra: &str) -> String {
        format!(
            r#"{{
              "kind": "nano",
              "workspace": "11111111111111111111111111111111",
              "model_spec": "22222222222222222222222222222222",
              "model_pile": "/tmp/model.pile",
              "model_collection": "3333333333333333333333333333333333333333333333333333333333333333",
              "model_root": "44444444444444444444444444444444",
              "system_prompt": "You exist.",
              "context_window_tokens": 1048576,
              "memory_chars": 240000,
              "initial_token_price_limit": 1048576,
              "required_available_bytes": 1024,
              "resource_policy": {{
                "evidence": "unit test",
                "bind_host_bytes": 1024,
                "bind_charged_bytes": 1024,
                "reserve_host_bytes": 1024,
                "reserve_charged_bytes": 1024,
                "reclaim_credit_cap_bytes": 0,
                "full_stall_avg10_limit_percent": 10,
                "host_full_stall_avg10_limit_percent": 10,
                "stall_telemetry_only": true
              }},
              "max_sessions": 1,
              "tensor_pool_bytes": 1024{extra}
            }}"#
        )
    }

    #[test]
    fn provision_parses_optional_idle_unload_secs_and_rejects_zero() {
        let (absent, _, _) = parse_provision(sample_provision("").as_bytes()).expect("absent");
        assert!(absent.idle_unload_secs.is_none());

        let (set, _, _) =
            parse_provision(sample_provision(r#", "idle_unload_secs": 300"#).as_bytes())
                .expect("300s");
        assert_eq!(set.idle_unload_secs.map(NonZeroU64::get), Some(300));

        assert!(
            parse_provision(sample_provision(r#", "idle_unload_secs": 0"#).as_bytes()).is_err(),
            "idle_unload_secs = 0 must be rejected"
        );
    }

    #[test]
    fn provision_parses_optional_min_p_and_validates_bounds() {
        let (_, default_opts, _) =
            parse_provision(sample_provision("").as_bytes()).expect("default sampling");
        assert_eq!(default_opts.sampling.temperature, 0.6);
        assert_eq!(default_opts.sampling.top_p, 0.95);
        assert_eq!(default_opts.sampling.top_k, 0);
        assert_eq!(default_opts.sampling.min_p, 0.0);

        let (_, card_opts, _) = parse_provision(
            sample_provision(r#", "temperature": 1.0, "top_p": 1.0, "top_k": 0, "min_p": 0.005"#)
                .as_bytes(),
        )
        .expect("Mistral recommended sampling");
        assert_eq!(card_opts.sampling.temperature, 1.0);
        assert_eq!(card_opts.sampling.top_p, 1.0);
        assert_eq!(card_opts.sampling.top_k, 0);
        assert_eq!(card_opts.sampling.min_p, 0.005);

        assert!(
            parse_provision(sample_provision(r#", "min_p": -0.01"#).as_bytes()).is_err(),
            "negative min_p must be rejected"
        );
        assert!(
            parse_provision(sample_provision(r#", "min_p": 1.01"#).as_bytes()).is_err(),
            "min_p > 1 must be rejected"
        );
    }

    struct MockHost {
        id: usize,
        lifecycle: Arc<drive::nano::HostLifecycle>,
        live_models: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Drop for MockHost {
        fn drop(&mut self) {
            self.live_models.fetch_sub(1, Ordering::AcqRel);
        }
    }

    impl LeasedHost for MockHost {
        fn try_acquire_lease(&self) -> Option<SessionLease> {
            self.lifecycle.try_acquire()
        }
    }

    #[test]
    fn leased_owner_drops_old_model_before_rebind_under_concurrent_attachers() {
        use std::sync::atomic::AtomicUsize;

        let live_models = Arc::new(AtomicUsize::new(0));
        let max_concurrent_models = Arc::new(AtomicUsize::new(0));
        let binds = Arc::new(AtomicUsize::new(0));
        let unloads = Arc::new(AtomicUsize::new(0));
        let stop = ResidentStop::default();
        let coordinator = Arc::new(HostCoordinator::<MockHost>::new(stop.clone()));

        let make_serve = {
            let live_models = Arc::clone(&live_models);
            let max_concurrent_models = Arc::clone(&max_concurrent_models);
            let binds = Arc::clone(&binds);
            let unloads = Arc::clone(&unloads);
            move |owner_stop: ResidentStop,
                  ready: Box<dyn FnOnce(Arc<MockHost>) -> Result<()> + Send>,
                  on_idle_unload: Box<dyn FnOnce(&Arc<MockHost>) + Send>|
                  -> Result<ServeExit> {
                let prev_live = live_models.fetch_add(1, Ordering::AcqRel);
                let cur_live = prev_live + 1;
                max_concurrent_models.fetch_max(cur_live, Ordering::AcqRel);
                assert_eq!(
                    prev_live, 0,
                    "rebind started while previous MockHost weights were still live!"
                );
                let id = binds.fetch_add(1, Ordering::AcqRel) + 1;
                let lifecycle = drive::nano::HostLifecycle::new();
                let host = Arc::new(MockHost {
                    id,
                    lifecycle: Arc::clone(&lifecycle),
                    live_models: Arc::clone(&live_models),
                });
                ready(Arc::clone(&host))?;
                if lifecycle.wait_idle_unload(Duration::from_millis(50), owner_stop.flag()) {
                    on_idle_unload(&host);
                    let weak = Arc::downgrade(&host);
                    drop(host);
                    assert!(
                        weak.upgrade().is_none(),
                        "old MockHost still pinned by an unleased strong Arc at unload!"
                    );
                    unloads.fetch_add(1, Ordering::AcqRel);
                    Ok(ServeExit::IdleUnloaded)
                } else {
                    Ok(ServeExit::Stopped)
                }
            }
        };

        let spawn_real = |task: Box<dyn FnOnce() -> Result<()> + Send + 'static>| {
            thread::Builder::new()
                .name("mock-nano-owner".into())
                .spawn(task)
                .map_err(anyhow::Error::from)
        };

        // 1. Two concurrent attachers share Bind #1; holding a lease prevents unload.
        let session_stop = ResidentStop::default();
        let (host_a, lease_a) = coordinator
            .acquire_leased(&session_stop, spawn_real, make_serve.clone())
            .expect("bind 1 attacher A")
            .into_parts();
        let (host_b, lease_b) = coordinator
            .acquire_leased(&session_stop, spawn_real, make_serve.clone())
            .expect("bind 1 attacher B")
            .into_parts();
        assert_eq!(host_a.id, 1);
        assert_eq!(host_b.id, 1);
        let weak_first = Arc::downgrade(&host_a);
        drop(host_a);
        drop(host_b);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(unloads.load(Ordering::Acquire), 0);
        assert_eq!(live_models.load(Ordering::Acquire), 1);

        // 2. Release both leases -> idle unload drops MockHost #1 completely before Bind #2.
        drop(lease_a);
        drop(lease_b);
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while unloads.load(Ordering::Acquire) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(unloads.load(Ordering::Acquire), 1);
        assert!(weak_first.upgrade().is_none());
        assert_eq!(live_models.load(Ordering::Acquire), 0);

        // 3. Re-acquire spawns Bind #2 cleanly with zero overlap against Bind #1.
        let (host_c, lease_c) = coordinator
            .acquire_leased(&session_stop, spawn_real, make_serve)
            .expect("bind 2")
            .into_parts();
        assert_eq!(host_c.id, 2);
        assert_eq!(binds.load(Ordering::Acquire), 2);
        assert_eq!(max_concurrent_models.load(Ordering::Acquire), 1);
        drop(host_c);
        drop(lease_c);
        coordinator.finish().expect("finish");
        assert_eq!(live_models.load(Ordering::Acquire), 0);
    }

    #[test]
    fn spawn_failure_restores_idle_slot_so_next_attacher_succeeds() {
        use std::sync::atomic::AtomicUsize;

        let live_models = Arc::new(AtomicUsize::new(0));
        let stop = ResidentStop::default();
        let coordinator = HostCoordinator::<MockHost>::new(stop);
        let session_stop = ResidentStop::default();

        let make_serve = {
            let live_models = Arc::clone(&live_models);
            move |owner_stop: ResidentStop,
                  ready: Box<dyn FnOnce(Arc<MockHost>) -> Result<()> + Send>,
                  _on_idle_unload: Box<dyn FnOnce(&Arc<MockHost>) + Send>|
                  -> Result<ServeExit> {
                live_models.fetch_add(1, Ordering::AcqRel);
                let host = Arc::new(MockHost {
                    id: 1,
                    lifecycle: drive::nano::HostLifecycle::new(),
                    live_models: Arc::clone(&live_models),
                });
                ready(host)?;
                while !owner_stop.flag().load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Ok(ServeExit::Stopped)
            }
        };

        let err = coordinator
            .acquire_leased(
                &session_stop,
                |_| anyhow::bail!("simulated OS thread spawn failure"),
                make_serve.clone(),
            )
            .err()
            .expect("first attach must fail on spawn error");
        assert!(format!("{err:#}").contains("simulated OS thread spawn failure"));

        // Slot must be back in Idle, NOT wedged in Binding.
        let (host, lease) = coordinator
            .acquire_leased(
                &session_stop,
                |task| {
                    thread::Builder::new()
                        .name("mock-nano-owner-retry".into())
                        .spawn(task)
                        .map_err(anyhow::Error::from)
                },
                make_serve,
            )
            .expect("retry after spawn failure must succeed")
            .into_parts();
        assert_eq!(host.id, 1);
        drop(host);
        drop(lease);
        coordinator.finish().expect("finish");
        assert_eq!(live_models.load(Ordering::Acquire), 0);
    }

    #[test]
    fn guard_drops_strong_host_arc_before_releasing_lease_on_early_cancel() {
        use std::sync::atomic::AtomicUsize;

        let live_models = Arc::new(AtomicUsize::new(0));
        let unloads = Arc::new(AtomicUsize::new(0));
        let stop = ResidentStop::default();
        let coordinator = HostCoordinator::<MockHost>::new(stop);

        let make_serve = {
            let live_models = Arc::clone(&live_models);
            let unloads = Arc::clone(&unloads);
            move |owner_stop: ResidentStop,
                  ready: Box<dyn FnOnce(Arc<MockHost>) -> Result<()> + Send>,
                  on_idle_unload: Box<dyn FnOnce(&Arc<MockHost>) + Send>|
                  -> Result<ServeExit> {
                live_models.fetch_add(1, Ordering::AcqRel);
                let lifecycle = drive::nano::HostLifecycle::new();
                let host = Arc::new(MockHost {
                    id: 1,
                    lifecycle: Arc::clone(&lifecycle),
                    live_models: Arc::clone(&live_models),
                });
                ready(Arc::clone(&host))?;
                if lifecycle.wait_idle_unload(Duration::from_millis(20), owner_stop.flag()) {
                    on_idle_unload(&host);
                    let weak = Arc::downgrade(&host);
                    drop(host);
                    assert!(
                        weak.upgrade().is_none(),
                        "host Arc still alive when lease hit zero after early cancel!"
                    );
                    unloads.fetch_add(1, Ordering::AcqRel);
                    Ok(ServeExit::IdleUnloaded)
                } else {
                    Ok(ServeExit::Stopped)
                }
            }
        };

        let spawn_real = |task: Box<dyn FnOnce() -> Result<()> + Send + 'static>| {
            thread::Builder::new()
                .name("mock-nano-cancel-drop".into())
                .spawn(task)
                .map_err(anyhow::Error::from)
        };

        let session_stop = ResidentStop::default();
        let early_exit = || -> Result<()> {
            let guard = coordinator.acquire_leased(&session_stop, spawn_real, make_serve)?;
            assert_eq!(guard.host.id, 1);
            // Simulate cancellation right after acquire_owner(), before attach_with_lease().
            session_stop.cancel();
            session_stop.reads().check()?;
            unreachable!();
        };
        assert!(early_exit().is_err());

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while unloads.load(Ordering::Acquire) == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(unloads.load(Ordering::Acquire), 1);
        assert_eq!(live_models.load(Ordering::Acquire), 0);
        coordinator.finish().expect("finish");
    }
}
