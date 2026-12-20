//! Minimal stderr tracing setup for long-lived Erlkonig owner processes.
//!
//! Default filters stay quiet during ordinary operation while surfacing
//! discovery state and warnings (`lan.rs`, `iroh-mdns-address-lookup`,
//! `swarm-discovery`) in `owner-*.err` and `journalctl`. `RUST_LOG` overrides
//! the default filter.

use tracing_subscriber::EnvFilter;

pub const DEFAULT_OWNER_FILTER: &str =
    "triblespace_net::transport::iroh::lan=info,iroh_mdns_address_lookup=warn,swarm_discovery=warn";

/// Install the owner's stderr tracing subscriber if none is installed yet.
pub fn init_owner_tracing() {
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
