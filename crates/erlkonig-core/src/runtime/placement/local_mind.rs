//! Shared local-mind provision dispatch (`mini` / `nano`) and host resource
//! admission helpers behind the node's placement executor.

use super::embedded::ResidentStop;
use super::resource;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    num::NonZeroU64,
    path::Path,
    sync::atomic::Ordering,
    thread,
    time::Duration,
};

#[derive(Deserialize)]
struct KindProbe {
    #[serde(default)]
    kind: Option<String>,
}

impl super::PlacementExecutor {
    /// Add one operator-selected shared local model (`mini` or `nano`) to this
    /// exact workspace. Omitting `kind` preserves existing Mini provisions.
    pub fn with_local_mind(self, path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "local mind configuration needs an absolute path"
        );
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let probe: KindProbe =
            serde_json::from_slice(&bytes).context("read local mind provision kind")?;
        match probe.kind.as_deref().unwrap_or("mini") {
            "mini" => {
                #[cfg(feature = "embedded-mini")]
                {
                    super::mini::from_provision_bytes(self, &bytes)
                }
                #[cfg(not(feature = "embedded-mini"))]
                {
                    let _ = bytes;
                    anyhow::bail!("local mind kind \"mini\" requires embedded-mini support")
                }
            }
            "nano" => {
                #[cfg(feature = "embedded-nano")]
                {
                    super::nano::from_provision_bytes(self, &bytes)
                }
                #[cfg(not(feature = "embedded-nano"))]
                {
                    let _ = bytes;
                    anyhow::bail!("local mind kind \"nano\" requires embedded-nano support")
                }
            }
            other => anyhow::bail!(
                "unknown local mind kind {other:?} (expected \"mini\" or \"nano\")"
            ),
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
