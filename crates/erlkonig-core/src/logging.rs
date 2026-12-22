//! Minimal stderr tracing setup for long-lived Erlkonig owner processes.
//!
//! Default filters stay quiet during ordinary operation while surfacing
//! OS DNS-SD discovery state and warnings (`dnssd.rs`) in `owner-*.err`
//! and `journalctl`. `RUST_LOG` overrides the default filter.

use tracing_subscriber::EnvFilter;

pub const DEFAULT_OWNER_FILTER: &str =
    "triblespace_net::transport::iroh::dnssd=info,triblespace_net::phase_io=info";

fn log_slow_keyed_replay(report: triblespace::core::collection::covered::SlowKeyedReplay) {
    eprintln!(
        "phase-io: keyed_replay_evidence collection={} reason={} tid={:?} elapsed_ms={} majflt={:?} read_bytes={:?} user_ms={:?} sys_ms={:?} claims={} proofs={} attaches={} merges={}",
        hex::encode(&report.collection.raw[..8]),
        report.reason,
        report.usage.tid,
        report.usage.elapsed.as_millis() as u64,
        report.usage.majflt,
        report.usage.read_bytes(),
        report.usage.user_ns.map(|ns| ns / 1_000_000),
        report.usage.sys_ns.map(|ns| ns / 1_000_000),
        report.claims,
        report.proofs,
        report.attaches,
        report.merges,
    );
}

/// Install the owner's stderr tracing subscriber if none is installed yet.
pub fn init_owner_tracing() {
    triblespace::core::collection::covered::set_slow_keyed_replay_observer(Some(
        log_slow_keyed_replay,
    ));
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(DEFAULT_OWNER_FILTER));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_ansi(false)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_owner_filter_parses() {
        EnvFilter::try_new(DEFAULT_OWNER_FILTER).expect("valid default tracing filter");
    }
}
