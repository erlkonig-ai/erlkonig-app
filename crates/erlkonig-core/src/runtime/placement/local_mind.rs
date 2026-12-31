//! Shared local-mind provision dispatch (`mini` / `nano`), single-read
//! provision storage, owner-thread CUDA guard, and host resource admission
//! helpers behind the node's placement executor.

use super::embedded::ResidentStop;
use super::resource;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    num::NonZeroU64,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct CameraWakeProvision {
    change_threshold: f32,
    cooldown_s: f64,
    confirm_frames: usize,
    pub(super) semantic_threshold: Option<f32>,
}

impl Default for CameraWakeProvision {
    fn default() -> Self {
        let config = drive::perception::CameraWakeConfig::default();
        Self {
            change_threshold: config.change_threshold,
            cooldown_s: config.cooldown_s,
            confirm_frames: config.confirm_frames,
            semantic_threshold: config.semantic_threshold,
        }
    }
}

impl CameraWakeProvision {
    pub(super) fn into_config(self) -> Result<drive::perception::CameraWakeConfig> {
        let config = drive::perception::CameraWakeConfig {
            change_threshold: self.change_threshold,
            cooldown_s: self.cooldown_s,
            confirm_frames: self.confirm_frames,
            semantic_threshold: self.semantic_threshold,
        };
        config.validate()?;
        Ok(config)
    }
}

#[derive(Deserialize)]
struct KindProbe {
    #[serde(default)]
    kind: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LocalMindKind {
    Mini,
    Nano,
}

/// Single-read, validated-kind local-mind provision bytes so owner-level CUDA
/// setup and `Runtime::start_controlled` inspect the exact same snapshot.
#[derive(Clone, Debug)]
pub(crate) struct LocalMindProvision {
    kind: LocalMindKind,
    bytes: Arc<[u8]>,
}

impl LocalMindProvision {
    pub(crate) fn from_path(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "local mind configuration needs an absolute path"
        );
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let probe: KindProbe =
            serde_json::from_slice(&bytes).context("read local mind provision kind")?;
        let kind = match probe.kind.as_deref().unwrap_or("mini") {
            "mini" => LocalMindKind::Mini,
            "nano" => LocalMindKind::Nano,
            other => anyhow::bail!(
                "unknown local mind kind {other:?} (expected \"mini\" or \"nano\")"
            ),
        };
        Ok(Self {
            kind,
            bytes: Arc::from(bytes),
        })
    }

    pub(crate) fn kind(&self) -> LocalMindKind {
        self.kind
    }

    pub(crate) fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Foreground owner-thread guard holding the process-wide CUDA device pool
/// across `Runtime::start_controlled` through `runtime.finish()` (including
/// error teardown). `!Send` when `embedded-nano` is enabled so it stays on its
/// owning thread until every worker (WeMM, Discord voice/hearing, Nano) drops
/// its last device tensor.
pub struct OwnerCudaGuard {
    #[cfg(feature = "embedded-nano")]
    _nano: drive::nano::startup::ProcessCudaGuard,
}

/// Install the process-wide CUDA policy guard on the foreground owner thread
/// BEFORE any CUDA client (WeMM, Discord voice/hearing, or local mind) exists.
///
/// - For Mini (`kind` omitted or `"mini"`): returns `(None, None)`, leaving
///   Stars' existing Mini-only lazy setup untouched.
/// - For Nano (`kind == "nano"`): validates the single-read provision and runs
///   pre-retain host/cgroup resource admission before retaining CUDA context 0.
pub(crate) fn install_owner_cuda_guard(
    provision: &LocalMindProvision,
) -> Result<(Option<OwnerCudaGuard>, Option<Arc<AtomicBool>>)> {
    match provision.kind() {
        LocalMindKind::Mini => Ok((None, None)),
        LocalMindKind::Nano => {
            #[cfg(feature = "embedded-nano")]
            {
                let (guard, drain) = super::nano::install_owner_cuda_guard(provision.bytes())?;
                Ok((Some(OwnerCudaGuard { _nano: guard }), Some(drain)))
            }
            #[cfg(not(feature = "embedded-nano"))]
            {
                anyhow::bail!("local mind kind \"nano\" requires embedded-nano support")
            }
        }
    }
}

impl super::PlacementExecutor {
    /// Add one operator-selected shared local model (`mini` or `nano`) to this
    /// exact workspace. Omitting `kind` preserves existing Mini provisions.
    pub fn with_local_mind(self, path: &Path) -> Result<Self> {
        let provision = LocalMindProvision::from_path(path)?;
        self.with_local_mind_provision(&provision, None)
    }

    pub(crate) fn with_local_mind_provision(
        self,
        provision: &LocalMindProvision,
        process_cuda_drain: Option<Arc<AtomicBool>>,
    ) -> Result<Self> {
        match provision.kind() {
            LocalMindKind::Mini => {
                #[cfg(feature = "embedded-mini")]
                {
                    let _ = process_cuda_drain;
                    super::mini::from_provision_bytes(self, provision.bytes())
                }
                #[cfg(not(feature = "embedded-mini"))]
                {
                    let _ = process_cuda_drain;
                    anyhow::bail!("local mind kind \"mini\" requires embedded-mini support")
                }
            }
            LocalMindKind::Nano => {
                #[cfg(feature = "embedded-nano")]
                {
                    super::nano::from_provision_bytes(self, provision.bytes(), process_cuda_drain)
                }
                #[cfg(not(feature = "embedded-nano"))]
                {
                    let _ = process_cuda_drain;
                    anyhow::bail!("local mind kind \"nano\" requires embedded-nano support")
                }
            }
        }
    }
}

pub(super) fn check_initial_token_price(prompt: usize, floor: usize, limit: usize) -> Result<()> {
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

pub(super) fn spawn_resource_observer(
    label: &'static str,
    thread_name: &'static str,
    policy: resource::ResourcePolicy,
    stop: ResidentStop,
) -> Result<thread::JoinHandle<Result<()>>> {
    let mut previous = resource::sample()?;
    policy
        .check(&previous, false, None)
        .map_err(|why| anyhow::anyhow!("{why}"))?;
    let mut stalls = [false; 2];
    thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            while !stop.flag().load(Ordering::Acquire) {
                thread::sleep(Duration::from_millis(250));
                if stop.flag().load(Ordering::Acquire) {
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
                                "{label} PSI telemetry: above thresholds (owner, host)={next:?}, full avg10={:?}/{:?}, available bytes={:?}",
                                now.owner_full_avg10, now.host_full_avg10, now.available
                            );
                        }
                        stalls = next;
                        previous = now;
                    }
                    Err(error) => {
                        eprintln!("{label} resource observer cancelling model: {error:#}");
                        stop.cancel();
                        return Err(error);
                    }
                }
            }
            Ok(())
        })
        .map_err(Into::into)
}

pub(super) fn bind_preflight_and_reclaim(
    label: &'static str,
    required_available_bytes: NonZeroU64,
    policy: &resource::ResourcePolicy,
    bind_file_reclaim_bytes: Option<NonZeroU64>,
    stop: &ResidentStop,
) -> Result<()> {
    let before = resource::sample()?;
    ensure!(
        before
            .available
            .is_some_and(|bytes| bytes >= required_available_bytes.get()),
        "insufficient or unknown available bytes at model bind"
    );
    policy
        .check(&before, true, None)
        .map_err(|why| anyhow::anyhow!("{why}"))?;
    stop.reads().check()?;
    if let Some(reclaim_bytes) = bind_file_reclaim_bytes {
        let owner = before
            .charges
            .first()
            .context("missing owner cgroup for bind file reclaim")?;
        let outcome = resource::reclaim_file_bytes(&owner.path, reclaim_bytes)?;
        let after = resource::sample()?;
        let file_before = owner.files.map(|f| f.file);
        let file_after = after.charges.first().and_then(|c| c.files).map(|f| f.file);
        eprintln!(
            "{label} bind file reclaim: requested={reclaim_bytes} outcome={outcome:?} cgroup={} file={file_before:?}->{file_after:?} available={:?}->{:?}",
            owner.path.display(),
            before.available,
            after.available,
        );
        ensure!(
            after
                .available
                .is_some_and(|bytes| bytes >= required_available_bytes.get()),
            "insufficient or unknown available bytes after bind file reclaim"
        );
        policy
            .check(&after, true, Some(&before))
            .map_err(|why| anyhow::anyhow!("{why}"))?;
        stop.reads().check()?;
    }
    Ok(())
}

/// Validate an optional Soma HTTP(S) origin matching `drive::perception::base_url`.
pub(crate) fn validate_soma_url(raw: &str) -> Result<()> {
    let url = reqwest::Url::parse(raw).context("parse local mind soma_url")?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && matches!(url.path(), "" | "/")
            && url.query().is_none()
            && url.fragment().is_none(),
        "local mind soma_url must be an HTTP(S) origin"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::validate_soma_url;

    #[test]
    fn validate_soma_url_accepts_origins_and_rejects_paths_queries_and_userinfo() {
        assert!(validate_soma_url("http://127.0.0.1:8765").is_ok());
        assert!(validate_soma_url("http://127.0.0.1:8765/").is_ok());
        assert!(validate_soma_url("https://reachy.local:8443").is_ok());
        assert!(validate_soma_url("ftp://127.0.0.1:8765").is_err());
        assert!(validate_soma_url("http://127.0.0.1:8765/camera/stream").is_err());
        assert!(validate_soma_url("http://127.0.0.1:8765/?a=1").is_err());
        assert!(validate_soma_url("http://127.0.0.1:8765/#frag").is_err());
        assert!(validate_soma_url("http://user:pass@127.0.0.1:8765").is_err());
    }
}
