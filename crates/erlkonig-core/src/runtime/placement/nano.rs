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
    nano::startup::{
        self, CONTEXT, CudaOwnership, ModelOptions, NanoHost, ProcessCudaGuard, SamplingConfig,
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
    #[serde(default = "default_reasoning_effort")]
    reasoning_effort: String,
    #[serde(default = "default_temperature")]
    temperature: f32,
    #[serde(default = "default_top_p")]
    top_p: f32,
    #[serde(default)]
    top_k: usize,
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
            stop,
            state: Default::default(),
            worker: Default::default(),
            monitor: Mutex::new(Some(monitor)),
        }))
    }
}

struct Sessions {
    nano: Nano,
    stop: ResidentStop,
    state: Arc<(Mutex<Option<Result<Arc<NanoHost>, String>>>, Condvar)>,
    worker: Mutex<Option<thread::JoinHandle<Result<()>>>>,
    monitor: Mutex<Option<thread::JoinHandle<Result<()>>>>,
}

impl Sessions {
    /// Start at most once, after a wake has passed logical and physical pricing.
    /// A withdrawing resident can leave the wait while its peer keeps the owner.
    fn owner(&self, session: &ResidentStop) -> Result<Arc<NanoHost>> {
        let mut worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        self.stop.reads().check()?;
        session.reads().check()?;
        if worker.is_none() {
            let nano = self.nano.clone();
            let stop = self.stop.clone();
            let state = self.state.clone();
            *worker = Some(
                thread::Builder::new()
                    .name("nano-model-owner".into())
                    .spawn(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            nano.serve(&stop, |host| {
                                *state.0.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some(Ok(host));
                                state.1.notify_all();
                                Ok(())
                            })
                        }))
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Nano owner panicked")));
                        if let Err(error) = &result {
                            eprintln!("Nano model owner failed: {error:#}");
                        }
                        let reason = result
                            .as_ref()
                            .err()
                            .map(|e| format!("{e:#}"))
                            .unwrap_or_else(|| "Nano owner stopped".into());
                        *state.0.lock().unwrap_or_else(|p| p.into_inner()) = Some(Err(reason));
                        state.1.notify_all();
                        stop.cancel();
                        result
                    })?,
            );
        }
        drop(worker);
        let mut slot = self.state.0.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if let Some(result) = slot.as_ref() {
                return result.clone().map_err(anyhow::Error::msg);
            }
            session.reads().check()?;
            slot = self
                .state
                .1
                .wait_timeout(slot, Duration::from_millis(50))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }
}

impl Nano {
    fn serve(
        &self,
        stop: &ResidentStop,
        ready: impl FnOnce(Arc<NanoHost>) -> Result<()>,
    ) -> Result<()> {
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
        startup::serve_in_process_with_ownership(
            self.options.clone(),
            self.slots(),
            ownership,
            stop.flag(),
            ready,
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
        let host = self.owner(&stop)?;
        stop.reads().check()?;
        admitted.attach_in_process(&host, move || stop.flag().load(Ordering::Acquire))
    }

    fn finish(&self) -> Result<()> {
        // Release the shared Arc<NanoHost> before joining the model owner so
        // DeviceModel handles drop before BoundedDevicePool restores the pool.
        *self.state.0.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(Err("Nano owner stopping".into()));
        self.state.1.notify_all();
        self.stop.cancel();
        let mut failures = Vec::new();
        for (name, worker) in [
            ("model owner", &self.worker),
            ("resource observer", &self.monitor),
        ] {
            if let Some(join) = worker.lock().unwrap_or_else(|p| p.into_inner()).take() {
                match join.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(error)) => failures.push(format!("{name}: {error:#}")),
                    Err(_) => failures.push(format!("{name} panicked")),
                }
            }
        }
        ensure!(failures.is_empty(), "{}", failures.join("; "));
        Ok(())
    }
}
