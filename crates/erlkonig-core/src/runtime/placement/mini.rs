//! The one locally provisioned Mini behind the node's placement executor.
mod resource;

use super::embedded::{ResidentModel, ResidentSessions, ResidentStop};
use anyhow::{Context, Result, ensure};
use drive::{
    context::ModelBudget,
    mind::Mind,
    mini::{
        host::{self, LocalSessions},
        startup::{self, KvFormat, ModelOptions},
        visual_impressions::maintain_visual_impressions,
    },
    shell::PreparedShell,
};
use faculties::{memory::Memory, storage::Storage};
use serde::Deserialize;
use std::{
    collections::HashSet,
    num::{NonZeroU64, NonZeroUsize},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex, atomic::Ordering},
    thread,
    time::Duration,
};
use triblespace::prelude::Id;

const VISUAL_IMPRESSION_BATCH_SIZE: usize = 4;
const VISUAL_IMPRESSION_IDLE_SLEEP: Duration = Duration::from_secs(15);
const VISUAL_IMPRESSION_ERROR_BACKOFF: Duration = Duration::from_secs(60);
const VISUAL_IMPRESSION_YIELD_SLEEP: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GlobalKvFormat {
    #[default]
    Nvfp4,
    #[serde(alias = "fp8")]
    Fp8E4m3,
    Bf16,
}

impl From<GlobalKvFormat> for KvFormat {
    fn from(fmt: GlobalKvFormat) -> Self {
        match fmt {
            GlobalKvFormat::Nvfp4 => KvFormat::Nvfp4,
            GlobalKvFormat::Fp8E4m3 => KvFormat::Fp8E4m3,
            GlobalKvFormat::Bf16 => KvFormat::Bf16,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Provision {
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
    total_context_tokens: NonZeroUsize,
    resident_kv_tokens: NonZeroUsize,
    tensor_pool_bytes: NonZeroU64,
    /// Optional retained upload-copy bound, independent of the device pool.
    /// Absence preserves existing loading behavior; zero is invalid.
    #[serde(default)]
    host_upload_bytes: Option<NonZeroUsize>,
    #[serde(default)]
    vision: bool,
    /// Storage format for global (full-attention) KV cache segments.
    /// Defaults to `nvfp4` (token-block-16 V^T NVFP4 SageAttention3).
    #[serde(default)]
    global_kv_format: GlobalKvFormat,
    /// Optional bounded file-only cgroup reclaim (`<bytes> swappiness=0`) requested
    /// on the owner's own cgroup right before CUDA pool install. Absence preserves
    /// existing behavior; zero is invalid.
    #[serde(default)]
    bind_file_reclaim_bytes: Option<NonZeroU64>,
}

#[derive(Clone)]
struct Mini {
    spec: Id,
    options: ModelOptions,
    provision: Arc<Provision>,
}

impl super::PlacementExecutor {
    /// Add one operator-selected shared model to this exact workspace.
    pub fn with_local_mind(self, path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "local mind configuration needs an absolute path"
        );
        let p: Provision =
            serde_json::from_slice(&std::fs::read(path)?).context("read shared Mini provision")?;
        ensure!(
            Id::from_hex(&p.workspace) == Some(self.workspace),
            "local mind belongs to another workspace"
        );
        ensure!(
            p.model_pile.is_absolute() && !p.system_prompt.trim().is_empty(),
            "local mind needs an absolute model pile and system prompt"
        );
        crate::config::parse_handle(&p.model_collection)?;
        p.resource_policy.validate()?;
        ensure!(
            p.max_sessions.get() <= 16,
            "Mini supports at most 16 resident sessions"
        );
        ensure!(
            usize::try_from(p.context_window_tokens.get())? <= p.total_context_tokens.get(),
            "one context exceeds total context tokens"
        );
        let mini = Mini {
            spec: Id::from_hex(&p.model_spec).context("invalid model specification ID")?,
            options: ModelOptions {
                path: p.model_pile.clone(),
                root: Id::from_hex(&p.model_root).context("invalid model root")?,
                collection: p.model_collection.clone(),
                vision: p.vision,
                global_kv_format: p.global_kv_format.into(),
            },
            provision: Arc::new(p),
        };
        self.with_model(Arc::new(mini))
    }
}

impl ResidentModel for Mini {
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
    fn visual_impression_model_root(&self) -> Option<Id> {
        self.options.vision.then_some(self.options.root)
    }
    fn folds(&self) -> bool {
        false
    }
    fn bind(&self, stop: ResidentStop) -> Result<Arc<dyn ResidentSessions>> {
        let policy = self.provision.resource_policy.clone();
        let mut previous = resource::sample()?;
        policy
            .check(&previous, false, None)
            .map_err(|why| anyhow::anyhow!("{why}"))?;
        let observed = stop.clone();
        let mut stalls = [false; 2];
        let monitor = thread::Builder::new()
            .name("mini-resource-observer".into())
            .spawn(move || {
                while !observed.flag().load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(250));
                    if observed.flag().load(Ordering::Acquire) {
                        break;
                    }
                    let reading = resource::sample().and_then(|now| {
                        policy
                            .check(&now, false, Some(&previous))
                            .map_err(|why| anyhow::anyhow!("{why}"))?;
                        Ok(now)
                    });
                    match reading {
                        Ok(now) => {
                            let next = policy.stalls(&now);
                            if policy.stall_telemetry_only && next != stalls {
                                eprintln!(
                                    "Mini PSI telemetry: above thresholds (owner, host)={next:?}, full avg10={:?}/{:?}, available bytes={:?}",
                                    now.owner_full_avg10, now.host_full_avg10, now.available
                                );
                            }
                            stalls = next;
                            previous = now;
                        }
                        Err(error) => {
                            eprintln!("Mini resource observer cancelling model: {error:#}");
                            observed.cancel();
                            return Err(error);
                        }
                    }
                }
                Ok(())
            })?;
        Ok(Arc::new(Sessions {
            mini: self.clone(),
            stop,
            state: Default::default(),
            worker: Default::default(),
            monitor: Mutex::new(Some(monitor)),
            visual_maintainer: Default::default(),
        }))
    }
}

struct Sessions {
    mini: Mini,
    stop: ResidentStop,
    state: Arc<(Mutex<Option<Result<LocalSessions, String>>>, Condvar)>,
    worker: Mutex<Option<thread::JoinHandle<Result<()>>>>,
    monitor: Mutex<Option<thread::JoinHandle<Result<()>>>>,
    visual_maintainer: Mutex<Option<thread::JoinHandle<Result<()>>>>,
}

impl Sessions {
    /// Start at most once, after a wake has passed logical and physical pricing.
    /// A withdrawing resident can leave the wait while its peer keeps the owner.
    fn owner(&self, session: &ResidentStop) -> Result<LocalSessions> {
        let mut worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        self.stop.reads().check()?;
        session.reads().check()?;
        if worker.is_none() {
            let mini = self.mini.clone();
            let stop = self.stop.clone();
            let state = self.state.clone();
            *worker = Some(
                thread::Builder::new()
                    .name("mini-model-owner".into())
                    .spawn(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            mini.serve(&stop, |sessions| {
                                *state.0.lock().unwrap_or_else(|p| p.into_inner()) =
                                    Some(Ok(sessions));
                                state.1.notify_all();
                                Ok(())
                            })
                        }))
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Mini owner panicked")));
                        if let Err(error) = &result {
                            eprintln!("Mini model owner failed: {error:#}");
                        }
                        let reason = result
                            .as_ref()
                            .err()
                            .map(|e| format!("{e:#}"))
                            .unwrap_or_else(|| "Mini owner stopped".into());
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

impl Mini {
    fn serve(
        &self,
        stop: &ResidentStop,
        ready: impl FnOnce(LocalSessions) -> Result<()>,
    ) -> Result<()> {
        let p = &self.provision;
        let before = resource::sample()?;
        ensure!(
            before
                .available
                .is_some_and(|bytes| bytes >= p.required_available_bytes.get()),
            "insufficient or unknown available bytes at model bind"
        );
        p.resource_policy
            .check(&before, true, None)
            .map_err(|why| anyhow::anyhow!("{why}"))?;
        stop.reads().check()?;
        if let Some(reclaim_bytes) = p.bind_file_reclaim_bytes {
            let owner = before
                .charges
                .first()
                .context("missing owner cgroup for bind file reclaim")?;
            let outcome = resource::reclaim_file_bytes(&owner.path, reclaim_bytes)?;
            let after = resource::sample()?;
            let file_before = owner.files.map(|f| f.file);
            let file_after = after.charges.first().and_then(|c| c.files).map(|f| f.file);
            eprintln!(
                "Mini bind file reclaim: requested={reclaim_bytes} outcome={outcome:?} cgroup={} file={file_before:?}->{file_after:?} available={:?}->{:?}",
                owner.path.display(),
                before.available,
                after.available,
            );
            ensure!(
                after
                    .available
                    .is_some_and(|bytes| bytes >= p.required_available_bytes.get()),
                "insufficient or unknown available bytes after bind file reclaim"
            );
            p.resource_policy
                .check(&after, true, Some(&before))
                .map_err(|why| anyhow::anyhow!("{why}"))?;
            stop.reads().check()?;
        }
        host::serve_in_process_with_host_upload_limit(
            self.options.clone(),
            self.slots(),
            p.total_context_tokens.get(),
            p.resident_kv_tokens,
            p.tensor_pool_bytes,
            p.host_upload_bytes,
            stop.flag(),
            ready,
        )
    }
}

fn check_initial_token_price(prompt: usize, floor: usize, limit: usize) -> Result<()> {
    match prompt.checked_add(floor) {
        Some(total) if total <= limit => Ok(()),
        Some(total) => anyhow::bail!(
            "initial prompt plus floor exceeds operator price (prompt={prompt}, floor={floor}, total={total}, limit={limit})"
        ),
        None => anyhow::bail!(
            "initial prompt plus floor exceeds operator price (prompt={prompt}, floor={floor}, total=overflow, limit={limit})"
        ),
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
        let admitted = startup::prepare(self.mini.options.clone(), prepared, native.catalog())?;
        ensure!(
            admitted.model_spec() == self.mini.spec,
            "prepared release differs from the declared model"
        );
        let (prompt, floor) = admitted.initial_token_counts();
        let limit = self.mini.provision.initial_token_price_limit.get();
        check_initial_token_price(prompt, floor, limit)?;
        eprintln!("Mini initial tokens: prompt={prompt} floor={floor} limit={limit}");
        let sessions = self.owner(&stop)?;
        stop.reads().check()?;
        admitted.attach_in_process(&sessions, move || stop.flag().load(Ordering::Acquire))
    }
    fn start_visual_impressions(&self, storage: Storage) -> Result<()> {
        if !self.mini.options.vision {
            return storage.finish(Ok(()));
        }
        let mut slot = self
            .visual_maintainer
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if slot.is_some() {
            return storage.finish(Ok(()));
        }
        let state = self.state.clone();
        let stop = self.stop.clone();
        let model_root = self.mini.options.root;
        *slot = Some(
            thread::Builder::new()
                .name("mini-visual-impressions".into())
                .spawn(move || {
                    let result = run_visual_impression_maintainer(&storage, state, &stop, model_root);
                    let _ = storage.finish(Ok(()));
                    result
                })?,
        );
        Ok(())
    }
    fn finish(&self) -> Result<()> {
        self.stop.cancel();
        let mut failures = Vec::new();
        for (name, worker) in [
            ("visual impressions", &self.visual_maintainer),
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

fn sleep_until_stopped(stop: &ResidentStop, total: Duration) {
    let step = Duration::from_millis(100);
    let mut elapsed = Duration::ZERO;
    while elapsed < total && !stop.flag().load(Ordering::Acquire) {
        let wait = (total - elapsed).min(step);
        thread::sleep(wait);
        elapsed += wait;
    }
}

fn run_visual_impression_maintainer(
    storage: &Storage,
    state: Arc<(Mutex<Option<Result<LocalSessions, String>>>, Condvar)>,
    stop: &ResidentStop,
    model_root: Id,
) -> Result<()> {
    let sessions = {
        let mut guard = state.0.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if stop.flag().load(Ordering::Acquire) {
                return Ok(());
            }
            if let Some(res) = guard.as_ref() {
                match res {
                    Ok(sessions) => break sessions.clone(),
                    Err(_) => return Ok(()),
                }
            }
            guard = state
                .1
                .wait_timeout(guard, Duration::from_millis(100))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    };

    let Some(geometry) = sessions.vision_geometry()? else {
        return Ok(());
    };
    let memory = Memory::with_storage(storage.clone());
    let mut permanently_skipped = HashSet::new();

    while !stop.flag().load(Ordering::Acquire) {
        match maintain_visual_impressions(
            &memory,
            &sessions,
            geometry,
            model_root,
            VISUAL_IMPRESSION_BATCH_SIZE,
            &mut permanently_skipped,
            stop.flag(),
        ) {
            Ok(report) => {
                if report.attached > 0 || report.skipped_invalid_image > 0 {
                    eprintln!(
                        "Mini visual impressions: attached={} remaining={} skipped_missing={} skipped_invalid={}",
                        report.attached,
                        report.remaining,
                        report.skipped_missing_blob,
                        report.skipped_invalid_image
                    );
                }
                if report.remaining > 0 && report.attached > 0 {
                    sleep_until_stopped(stop, VISUAL_IMPRESSION_YIELD_SLEEP);
                } else {
                    sleep_until_stopped(stop, VISUAL_IMPRESSION_IDLE_SLEEP);
                }
            }
            Err(error) => {
                if stop.flag().load(Ordering::Acquire) {
                    return Ok(());
                }
                eprintln!("Mini visual impressions pass deferred: {error:#}");
                sleep_until_stopped(stop, VISUAL_IMPRESSION_ERROR_BACKOFF);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provision_global_kv_format_defaults_to_nvfp4_and_maps_all_variants() {
        let base = serde_json::json!({
            "workspace": "00000000000000000000000000000001",
            "model_spec": "00000000000000000000000000000002",
            "model_pile": "/tmp/model.pile",
            "model_collection": "00000000000000000000000000000003",
            "model_root": "00000000000000000000000000000004",
            "system_prompt": "scratch",
            "context_window_tokens": 1024,
            "memory_chars": 256,
            "initial_token_price_limit": 1024,
            "required_available_bytes": 1,
            "resource_policy": {
                "evidence": "unit",
                "bind_host_bytes": 1,
                "bind_charged_bytes": 1,
                "reserve_host_bytes": 1,
                "reserve_charged_bytes": 1,
                "reclaim_credit_cap_bytes": 0,
                "full_stall_avg10_limit_percent": 10,
                "host_full_stall_avg10_limit_percent": 10
            },
            "max_sessions": 2,
            "total_context_tokens": 2048,
            "resident_kv_tokens": 256,
            "tensor_pool_bytes": 1024
        });
        let omitted: Provision = serde_json::from_value(base.clone()).unwrap();
        assert!(!omitted.resource_policy.stall_telemetry_only);
        assert_eq!(KvFormat::from(omitted.global_kv_format), KvFormat::Nvfp4);
        for (raw, expected) in [
            ("nvfp4", KvFormat::Nvfp4),
            ("fp8", KvFormat::Fp8E4m3),
            ("fp8_e4m3", KvFormat::Fp8E4m3),
            ("bf16", KvFormat::Bf16),
        ] {
            let mut v = base.clone();
            v["global_kv_format"] = raw.into();
            let parsed: Provision = serde_json::from_value(v).unwrap();
            assert_eq!(KvFormat::from(parsed.global_kv_format), expected);
        }
        let mut bad = base.clone();
        bad["global_kv_format"] = "int2".into();
        assert!(serde_json::from_value::<Provision>(bad).is_err());

        assert_eq!(omitted.bind_file_reclaim_bytes, None);
        let mut with_reclaim = base.clone();
        with_reclaim["bind_file_reclaim_bytes"] = 25_769_803_776u64.into();
        let parsed_reclaim: Provision = serde_json::from_value(with_reclaim).unwrap();
        assert_eq!(
            parsed_reclaim.bind_file_reclaim_bytes.map(NonZeroU64::get),
            Some(25_769_803_776)
        );
        let mut zero_reclaim = base;
        zero_reclaim["bind_file_reclaim_bytes"] = 0u64.into();
        assert!(serde_json::from_value::<Provision>(zero_reclaim).is_err());
    }

    #[test]
    fn initial_token_price_refusal_reports_prompt_floor_total_and_limit() {
        check_initial_token_price(850_944, 1_024, 851_968).unwrap();

        let err = check_initial_token_price(850_945, 1_024, 851_968)
            .unwrap_err()
            .to_string();
        assert!(err.contains("initial prompt plus floor exceeds operator price"));
        assert!(err.contains("prompt=850945"));
        assert!(err.contains("floor=1024"));
        assert!(err.contains("total=851969"));
        assert!(err.contains("limit=851968"));

        let overflow = check_initial_token_price(usize::MAX, 1_024, 851_968)
            .unwrap_err()
            .to_string();
        assert!(overflow.contains("initial prompt plus floor exceeds operator price"));
        assert!(overflow.contains("total=overflow"));
        assert!(overflow.contains("limit=851968"));
    }

    #[test]
    fn mini_visual_impression_model_root_follows_vision_flag() {
        let root = triblespace::prelude::genid().id;
        let base = serde_json::json!({
            "workspace": "0123456789abcdef0123456789abcdef",
            "model_spec": "0123456789abcdef0123456789abcdef",
            "model_pile": "/tmp/model.pile",
            "model_collection": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "model_root": format!("{root:x}"),
            "system_prompt": "hello",
            "context_window_tokens": 1024,
            "memory_chars": 256,
            "initial_token_price_limit": 1024,
            "required_available_bytes": 1,
            "resource_policy": {
                "evidence": "unit",
                "bind_host_bytes": 1,
                "bind_charged_bytes": 1,
                "reserve_host_bytes": 1,
                "reserve_charged_bytes": 1,
                "reclaim_credit_cap_bytes": 0,
                "full_stall_avg10_limit_percent": 10,
                "host_full_stall_avg10_limit_percent": 10
            },
            "max_sessions": 2,
            "total_context_tokens": 2048,
            "resident_kv_tokens": 256,
            "tensor_pool_bytes": 1024
        });
        let make_mini = |vision: bool| {
            let mut v = base.clone();
            v["vision"] = vision.into();
            let p: Provision = serde_json::from_value(v).unwrap();
            Mini {
                spec: Id::from_hex(&p.model_spec).unwrap(),
                options: ModelOptions {
                    path: p.model_pile.clone(),
                    root,
                    collection: p.model_collection.clone(),
                    vision: p.vision,
                    global_kv_format: p.global_kv_format.into(),
                },
                provision: Arc::new(p),
            }
        };
        assert_eq!(make_mini(false).visual_impression_model_root(), None);
        assert_eq!(make_mini(true).visual_impression_model_root(), Some(root));
    }
}
