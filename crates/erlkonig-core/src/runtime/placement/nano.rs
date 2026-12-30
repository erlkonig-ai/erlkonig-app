//! The one locally provisioned Mistral 5 Nano behind the node's placement executor.

use super::embedded::{ResidentModel, ResidentSessions, ResidentStop};
use super::local_mind::{
    bind_preflight_and_reclaim, check_initial_token_price, spawn_resource_observer,
    validate_soma_url,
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
use triblespace::core::repo::SnapshotSource;
use triblespace::core::repo::pile::PileSnapshot;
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
    /// Optional absolute path to a dedicated standalone read-only model `.pile`
    /// (retained for rollback). Omit to select Nano directly from the owner's
    /// indexed workspace snapshot without reopening the pile.
    #[serde(default)]
    model_pile: Option<PathBuf>,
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
    #[serde(default)]
    min_p: f32,
    /// Optional Soma HTTP(S) origin for live ephemeral `/camera/stream` vision perception.
    #[serde(default)]
    soma_url: Option<String>,
    #[serde(default)]
    camera_wake: Option<super::local_mind::CameraWakeProvision>,
}

#[derive(Clone)]
struct Nano {
    spec: Id,
    options: ModelOptions,
    provision: Arc<Provision>,
    process_cuda_drain: Option<Arc<AtomicBool>>,
}

fn parse_provision(bytes: &[u8]) -> Result<(Provision, ModelOptions, Id)> {
    let p: Provision = serde_json::from_slice(bytes).context("read shared Nano provision")?;
    ensure!(p.kind == "nano", "expected local mind kind \"nano\"");
    ensure!(
        !p.system_prompt.trim().is_empty(),
        "local mind needs a non-empty system prompt"
    );
    if let Some(ref pile) = p.model_pile {
        ensure!(
            pile.is_absolute(),
            "local mind model_pile must be an absolute path when set"
        );
    }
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
    if let Some(cw) = p.camera_wake {
        ensure!(p.soma_url.is_some(), "camera_wake requires soma_url");
        cw.into_config()?;
    }
    if let Some(ref url) = p.soma_url {
        validate_soma_url(url)?;
    }
    let spec = Id::from_hex(&p.model_spec).context("invalid model specification ID")?;
    let root = Id::from_hex(&p.model_root).context("invalid model root")?;
    let options = ModelOptions {
        path: p.model_pile.clone().unwrap_or_default(),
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
    fn camera_wake(&self) -> Option<drive::perception::CameraWakeConfig> {
        self.provision.camera_wake.map(|cw| cw.into_config().expect("validated provision"))
    }
    fn soma_url(&self) -> Option<&str> {
        self.provision.soma_url.as_deref()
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

// Drive owns the strong host reference from binding until explicit stop.
// Callers share one startup result, even if the initiating session withdraws.
struct Binding<H> {
    worker: Option<thread::JoinHandle<Result<()>>>,
    ready: Option<Result<std::sync::Weak<H>, String>>,
}

struct HostCoordinator<H> {
    stop: ResidentStop,
    state: Arc<(Mutex<Binding<H>>, Condvar)>,
}

type Ready<H> = Box<dyn FnOnce(Arc<H>) -> Result<()> + Send>;
type OwnerTask = Box<dyn FnOnce() -> Result<()> + Send>;

impl<H: Send + Sync + 'static> HostCoordinator<H> {
    fn new(stop: ResidentStop) -> Self {
        let binding = Binding {
            worker: None,
            ready: None,
        };
        Self {
            stop,
            state: Arc::new((Mutex::new(binding), Condvar::new())),
        }
    }

    fn acquire(
        &self,
        session: &ResidentStop,
        spawn: impl FnOnce(OwnerTask) -> Result<thread::JoinHandle<Result<()>>>,
        serve: impl FnOnce(ResidentStop, Ready<H>) -> Result<()> + Send + 'static,
    ) -> Result<Arc<H>> {
        let mut binding = self.state.0.lock().unwrap_or_else(|p| p.into_inner());
        if binding.worker.is_none() {
            session.reads().check()?;
            self.stop.reads().check()?;
            let stop = self.stop.clone();
            let state = self.state.clone();
            // A failed thread spawn leaves no worker, so a later caller can retry.
            binding.worker = Some(spawn(Box::new(move || {
                let ready = state.clone();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    serve(
                        stop.clone(),
                        Box::new(move |host| {
                            let weak = Arc::downgrade(&host);
                            drop(host);
                            ready.0.lock().unwrap_or_else(|p| p.into_inner()).ready =
                                Some(Ok(weak));
                            ready.1.notify_all();
                            Ok(())
                        }),
                    )
                }))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("Nano owner panicked")));
                // Publish a bind error before cancelling child sessions. A normal
                // shutdown leaves their typed cancellation intact.
                let failure = result.as_ref().err().map(|error| {
                    eprintln!("Nano model owner failed: {error:#}");
                    Err(format!("{error:#}"))
                });
                state.0.lock().unwrap_or_else(|p| p.into_inner()).ready = failure;
                stop.cancel();
                state.1.notify_all();
                result
            }))?);
        }
        loop {
            if let Some(Err(reason)) = &binding.ready {
                anyhow::bail!("{reason}");
            }
            session.reads().check()?;
            self.stop.reads().check()?;
            if let Some(Ok(host)) = &binding.ready {
                return host.upgrade().context("Nano owner stopped");
            }
            // Session cancellation is independent of the owner's ready signal.
            binding = self
                .state
                .1
                .wait_timeout(binding, Duration::from_millis(50))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    fn finish(&self) -> Result<()> {
        self.stop.cancel();
        self.state.1.notify_all();
        let worker = self
            .state
            .0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .worker
            .take();
        if let Some(worker) = worker {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("Nano owner panicked"))??;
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
    fn acquire_owner(
        &self,
        session: &ResidentStop,
        shared_store: Option<(ModelOptions, PileSnapshot)>,
    ) -> Result<Arc<NanoHost>> {
        let nano = self.nano.clone();
        self.coordinator.acquire(
            session,
            |task| {
                thread::Builder::new()
                    .name("nano-model-owner".into())
                    .spawn(task)
                    .context("spawn nano-model-owner thread")
            },
            move |stop, ready| nano.serve(&stop, shared_store, ready),
        )
    }
}

impl Nano {
    fn serve(
        &self,
        stop: &ResidentStop,
        shared_store: Option<(ModelOptions, PileSnapshot)>,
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
        match shared_store {
            Some((options, store)) => startup::serve_in_process_with_ownership_from_store(
                options,
                store,
                self.slots(),
                ownership,
                stop.flag(),
                ready,
            ),
            None => startup::serve_in_process_with_ownership(
                self.options.clone(),
                self.slots(),
                ownership,
                stop.flag(),
                ready,
            ),
        }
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
        let (admitted, shared_store) = match &self.nano.provision.model_pile {
            None => {
                let owner_snapshot = native
                    .storage()
                    .with_authored(|a, _| Ok(a.store().store().snapshot()?))
                    .context("snapshot owner pile for shared Nano selection")?;
                let mut options = self.nano.options.clone();
                options.path = native.storage().path().to_path_buf();
                let admitted = startup::prepare_within_from_store(
                    options.clone(),
                    owner_snapshot.clone(),
                    prepared,
                    native.catalog(),
                    Some(limit),
                )?;
                (admitted, Some((options, owner_snapshot)))
            }
            Some(explicit_pile) => {
                let owner_path = native.storage().path();
                let explicit_meta = std::fs::metadata(explicit_pile).with_context(|| {
                    format!("stat Nano provision model_pile {}", explicit_pile.display())
                })?;
                let owner_meta = std::fs::metadata(owner_path).with_context(|| {
                    format!("stat owner pile {} for Nano selection", owner_path.display())
                })?;
                if crate::node_store::external_import::same_backing_file(
                    &explicit_meta,
                    &owner_meta,
                ) {
                    anyhow::bail!(
                        "Nano provision model_pile {} points to the owner's own pile; \
                         omit model_pile to select Nano from the owner's indexed workspace snapshot",
                        explicit_pile.display()
                    );
                }
                let admitted = startup::prepare_within(
                    self.nano.options.clone(),
                    prepared,
                    native.catalog(),
                    Some(limit),
                )?;
                (admitted, None)
            }
        };
        ensure!(
            admitted.model_spec() == self.nano.spec,
            "prepared release differs from the declared model"
        );
        let (prompt, floor) = admitted.initial_token_counts();
        check_initial_token_price(prompt, floor, limit)?;
        eprintln!("Nano initial tokens: prompt={prompt} floor={floor} limit={limit}");
        let host = self.acquire_owner(&stop, shared_store)?;
        stop.reads().check()?;
        admitted.attach_in_process(&host, move || stop.flag().load(Ordering::Acquire))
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

    fn spawn_mock(task: OwnerTask) -> Result<thread::JoinHandle<Result<()>>> {
        Ok(thread::Builder::new().spawn(task)?)
    }

    fn serve_mock(stop: ResidentStop, ready: Ready<()>) -> Result<()> {
        let host = Arc::new(());
        ready(host.clone())?;
        while !stop.flag().load(Ordering::Acquire) {
            thread::park_timeout(Duration::from_millis(5));
        }
        Ok(())
    }

    #[test]
    fn concurrent_sessions_reuse_one_owner_across_zero_clients() -> Result<()> {
        let owner = HostCoordinator::new(ResidentStop::default());
        let binds = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let acquire = || {
            let binds = binds.clone();
            owner.acquire(&ResidentStop::default(), spawn_mock, move |stop, ready| {
                binds.fetch_add(1, Ordering::Relaxed);
                serve_mock(stop, ready)
            })
        };
        let weak = thread::scope(|scope| -> Result<_> {
            let other = scope.spawn(acquire);
            let first = acquire()?;
            let second = other.join().unwrap()?;
            assert!(Arc::ptr_eq(&first, &second));
            Ok(Arc::downgrade(&first))
        })?;
        // Only the serving thread owns the model between attachments.
        assert_eq!(weak.strong_count(), 1);
        let next = acquire()?;
        assert!(std::sync::Weak::ptr_eq(&weak, &Arc::downgrade(&next)));
        assert_eq!(binds.load(Ordering::Relaxed), 1);
        drop(next);
        owner.finish()?;
        assert!(weak.upgrade().is_none());
        Ok(())
    }

    #[test]
    fn spawn_failure_leaves_the_owner_available_for_retry() -> Result<()> {
        let owner = HostCoordinator::new(ResidentStop::default());
        let session = ResidentStop::default();
        let err = owner
            .acquire(&session, |_| anyhow::bail!("spawn failed"), serve_mock)
            .unwrap_err();
        assert_eq!(err.to_string(), "spawn failed");
        drop(owner.acquire(&session, spawn_mock, serve_mock)?);
        owner.finish()
    }

    #[test]
    fn withdrawing_the_first_waiter_keeps_the_owner_for_its_peer() -> Result<()> {
        let owner = HostCoordinator::new(ResidentStop::default());
        let session = ResidentStop::default();
        let (started, binding) = std::sync::mpsc::channel();
        let (release, proceed) = std::sync::mpsc::channel();
        thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                owner.acquire(&session, spawn_mock, move |stop, ready| {
                    started.send(())?;
                    proceed.recv_timeout(Duration::from_secs(5))?;
                    serve_mock(stop, ready)
                })
            });
            binding.recv_timeout(Duration::from_secs(5)).unwrap();
            session.cancel();
            assert!(waiter.join().unwrap().is_err());
            release.send(()).unwrap();
        });
        let peer = owner.acquire(
            &ResidentStop::default(),
            |_| panic!("second bind"),
            serve_mock,
        )?;
        drop(peer);
        owner.finish()
    }

    #[test]
    fn owner_cancellation_blocks_new_sessions_and_joins_the_worker() -> Result<()> {
        let stop = ResidentStop::default();
        let owner = HostCoordinator::new(stop.clone());
        let session = ResidentStop::default();
        let host = owner.acquire(&session, spawn_mock, serve_mock)?;
        stop.cancel();
        assert!(owner.acquire(&session, spawn_mock, serve_mock).is_err());
        owner.finish()?;
        assert_eq!(Arc::strong_count(&host), 1);
        Ok(())
    }

    #[test]
    fn bind_failure_reaches_waiter_and_shutdown() {
        // Observe the same cancellation as a child of the failed owner.
        let stop = ResidentStop::default();
        let owner = HostCoordinator::<()>::new(stop.clone());
        let err = owner
            .acquire(&stop, spawn_mock, |_, _| anyhow::bail!("bind failed"))
            .unwrap_err();
        assert_eq!(err.to_string(), "bind failed");
        // Even a waiter arriving after cancellation must see the stored cause.
        stop.cancel();
        let late = owner.acquire(&stop, spawn_mock, serve_mock).unwrap_err();
        assert_eq!(late.to_string(), "bind failed");
        assert_eq!(owner.finish().unwrap_err().to_string(), "bind failed");
    }

    #[test]
    fn provision_parses_and_validates_optional_soma_url() {
        let (def, _, _) = parse_provision(sample_provision("").as_bytes()).unwrap();
        assert_eq!(def.soma_url, None);

        let (ok, _, _) = parse_provision(
            sample_provision(r#", "soma_url": "http://127.0.0.1:8765""#).as_bytes(),
        )
        .unwrap();
        assert_eq!(ok.soma_url.as_deref(), Some("http://127.0.0.1:8765"));
        let mut camera = serde_json::from_str::<serde_json::Value>(&sample_provision(r#", "soma_url": "http://127.0.0.1:8765""#)).unwrap();
        for value in [serde_json::json!({}), serde_json::json!({"change_threshold":0.3,"cooldown_s":0.0,"confirm_frames":3})] {
            camera["camera_wake"] = value.clone();
            let (parsed, _, _) = parse_provision(&serde_json::to_vec(&camera).unwrap()).unwrap();
            let config = parsed.camera_wake.unwrap().into_config().unwrap();
            let defaults = drive::perception::CameraWakeConfig::default();
            assert_eq!(config.change_threshold, value["change_threshold"].as_f64().map(|v| v as f32).unwrap_or(defaults.change_threshold));
            assert_eq!(config.cooldown_s, value["cooldown_s"].as_f64().unwrap_or(defaults.cooldown_s));
            assert_eq!(config.confirm_frames, value["confirm_frames"].as_u64().map(|v| v as usize).unwrap_or(defaults.confirm_frames));
        }
        for value in [serde_json::json!({"typo":1}), serde_json::json!({"change_threshold":0}), serde_json::json!({"change_threshold":1.1}), serde_json::json!({"cooldown_s":-1}), serde_json::json!({"confirm_frames":0})] {
            camera["camera_wake"] = value;
            assert!(parse_provision(&serde_json::to_vec(&camera).unwrap()).is_err());
        }
        camera["camera_wake"] = serde_json::json!({});
        camera.as_object_mut().unwrap().remove("soma_url");
        assert!(parse_provision(&serde_json::to_vec(&camera).unwrap()).is_err());


        assert!(
            parse_provision(
                sample_provision(r#", "soma_url": "http://127.0.0.1:8765/extra""#).as_bytes()
            )
            .is_err()
        );
    }

    #[test]
    fn provision_allows_omitting_model_pile_for_shared_owner_selection() {
        let mut value: serde_json::Value =
            serde_json::from_str(&sample_provision("")).unwrap();
        // Explicit absolute path remains accepted for rollback.
        let (with_path, opts_with_path, _) =
            parse_provision(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(
            with_path.model_pile.as_deref(),
            Some(std::path::Path::new("/tmp/model.pile"))
        );
        assert_eq!(opts_with_path.path, PathBuf::from("/tmp/model.pile"));

        // Relative model_pile is rejected.
        value["model_pile"] = serde_json::json!("relative/model.pile");
        assert!(parse_provision(&serde_json::to_vec(&value).unwrap()).is_err());

        // Omitting model_pile selects shared-owner indexed mode.
        value.as_object_mut().unwrap().remove("model_pile");
        let (shared, opts_shared, _) =
            parse_provision(&serde_json::to_vec(&value).unwrap()).unwrap();
        assert_eq!(shared.model_pile, None);
        assert_eq!(opts_shared.path, PathBuf::new());
    }
}
