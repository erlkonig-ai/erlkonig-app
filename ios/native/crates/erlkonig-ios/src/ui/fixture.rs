//! Explicit synthetic UI modes. The caller selects these before opening any replica.
use crate::{
    ReplayProgress, Status, SyncProgress,
    collections::{PAGE_SIZE, Page, Row},
    network::Observation,
    storage::{self, Counts},
};
use std::sync::Arc;
pub(super) struct Fixture {
    pub rows: Vec<Row>,
    pub reduced: bool,
    pub peer_observation: Option<Observation>,
    prefix: bool,
}
impl Fixture {
    pub fn new(args: &[String], status: &mut Status) -> Self {
        let has = |arg: &str| args.iter().any(|s| s == arg);
        let mode = args
            .iter()
            .find_map(|s| s.strip_prefix("--crown-fixture="))
            .unwrap_or("working");
        let many = has("--collections-fixture-many");
        let prefix = has("--collections-fixture-prefix");
        let partial_storage = has("--collections-fixture-partial");
        let zero_storage = has("--collections-fixture-zero");
        let collections = args.iter().any(|s| s.starts_with("--collections-fixture"));
        status.ready = true;
        status.replay_complete = !prefix;
        status.running = !prefix && !matches!(mode, "idle" | "error");
        status.selected = usize::from(mode != "idle");
        status.listening = collections && !prefix;
        if mode == "error" {
            status.error = Some("Synthetic fixture error".into());
        }
        let n = if !collections {
            0
        } else if many {
            70
        } else {
            3
        };
        let rows: Vec<_> = (1..=n)
            .map(|i| {
                let root = format!("{i:064x}");
                let selected = i == 1 || (i == 2 && has("--collection-payload-fixture"));
                let conflicted = i == 3;
                Row {
                    handle: crate::parse_handle(&root).expect("32 byte fixture root"),
                    root,
                    name: match i {
                        1 => "Atlas (synthetic)".into(),
                        2 => "Later grant (synthetic)".into(),
                        3 => "Conflicting choice (synthetic)".into(),
                        _ => format!("Collection {i} with a longer synthetic name"),
                    },
                    state: if selected {
                        "selected"
                    } else if conflicted {
                        "conflicted:visual"
                    } else if prefix && i == 2 {
                        "unknown"
                    } else {
                        "unset"
                    }
                    .into(),
                    selected,
                    conflicted,
                    readable: true,
                    counts: Some(Counts {
                        records: if i == 2 { 0 } else { 12 },
                        direct_present: if i == 2 {
                            0
                        } else if i == 3 {
                            12
                        } else {
                            9
                        },
                    }),
                    count_error: None,
                    counts_replay_complete: Some(!prefix),
                }
            })
            .collect();
        if collections && !prefix {
            let segments: Vec<_> = rows
                .iter()
                .enumerate()
                .filter(|(i, _)| if partial_storage { *i == 0 } else { *i != 1 || zero_storage })
                .map(|(i, r)| storage::Segment {
                    root: r.root.clone(),
                    name: r.name.clone(),
                    bytes: match i {
                        0 if partial_storage => 9_600_000_000,
                        0 => 12_000_000_000,
                        1 => 0,
                        2 => 8_000_000_000,
                        _ => 100_000_000,
                    },
                })
                .collect();
            let shared_bytes = if partial_storage { 4_800_000_000 } else { 4_000_000_000 };
            status.composition = Some(Arc::new(storage::Composition {
                shared_bytes,
                known_bytes: shared_bytes + segments.iter().map(|s| s.bytes).sum::<u64>(),
                known_inventories: rows.len() - usize::from(!zero_storage),
                unknown_inventories: usize::from(!zero_storage),
                partial: partial_storage,
                error: None,
                segments,
            }));
        }
        if prefix {
            status.replay_progress = Some(ReplayProgress {
                prefix_bytes: if has("--progress-fixture-small") {
                    2
                } else {
                    40
                },
                observed_bytes: 100,
                activity_serial: 0,
                records_per_second: has("--replay-rate-fixture").then(|| crate::ReplayRate {
                    records_per_second: 1234,
                    measured_at: std::time::Instant::now(),
                }),
            });
        }
        if has("--collections-fixture-network") {
            status.replay_progress = Some(ReplayProgress {
                prefix_bytes: 100,
                observed_bytes: 100,
                activity_serial: 0,
                records_per_second: None,
            });
            status.sync_progress = Some(SyncProgress {
                records: 12,
                direct_present: 9,
                unknown_roots: 0,
            });
        }
        let peer_observation = has("--sync-fixture").then(|| {
            use triblespace_net::health::{CollectionBytes, CollectionHealth, ConnectionHealth, PeerRate};
            use triblespace_net::transport::TrafficStats;
            let mut snapshot = crate::network::synthetic_health();
            if has("--collection-payload-fixture") {
                snapshot.collections = rows.iter().take(2).map(|row| CollectionHealth {
                    collection: row.handle,
                    local_frontier: None,
                    last_local_change_at: None,
                    peers: Default::default(),
                }).collect();
                snapshot.received_payload.window_ns = 10_000_000_000;
                snapshot.received_payload.unattributed_bytes = 44_000_000;
                snapshot.received_payload.collections = rows.first().map(|row| CollectionBytes {
                    collection: row.handle,
                    bytes: 27_500_000,
                }).into_iter().collect();
            }
            if !has("--sync-fixture-empty") {
                snapshot.connections = [
                    ConnectionHealth {
                        peer: [42; 32],
                        id: 2,
                        traffic: Some(TrafficStats {
                            received_bytes: 100,
                            sent_bytes: 50,
                            rtt: Some(std::time::Duration::from_millis(12)),
                        }),
                    },
                    ConnectionHealth {
                        peer: [59; 32],
                        id: 1,
                        traffic: None,
                    },
                ]
                .into_iter()
                .collect();
                snapshot.traffic_rates = [
                    PeerRate {
                        peer: [42; 32],
                        received_bytes: Some(12_500_000),
                        sent_bytes: Some(320_000),
                        window_ns: 10_000_000_000,
                    },
                    PeerRate {
                        peer: [59; 32],
                        received_bytes: None,
                        sent_bytes: None,
                        window_ns: 10_000_000_000,
                    },
                    PeerRate {
                        peer: [76; 32],
                        received_bytes: Some(2_560),
                        sent_bytes: Some(0),
                        window_ns: 10_000_000_000,
                    },
                ]
                .into_iter()
                .collect();
            }
            let mut sampled = None;
            Observation::update(crate::network::Subject::Peers, &mut sampled, Some(Arc::new(snapshot)));
            sampled.expect("fixture has a host timestamp")
        });
        Self {
            rows,
            reduced: mode == "reduced",
            peer_observation,
            prefix,
        }
    }
    pub fn page(&self, offset: usize) -> Page {
        let total = self.rows.len();
        let start = offset.min(total);
        let end = (start + PAGE_SIZE).min(total);
        Page {
            rows: self.rows[start..end].to_vec(),
            offset: start,
            total,
            has_more: end < total,
            ..Default::default()
        }
    }
    pub fn choose(&mut self, root: &str, expected: &str, enabled: bool) -> Option<String> {
        let Some(row) = self
            .rows
            .iter_mut()
            .find(|r| r.root == root && r.state == expected)
        else {
            return Some("Collection choice changed".into());
        };
        row.selected = enabled;
        row.state = if enabled { "selected" } else { "unselected" }.into();
        row.conflicted = false;
        None
    }
    pub fn storage(&self, roots: &[String]) -> Vec<storage::ByteObservation> {
        if self.prefix {
            return Vec::new();
        }
        roots
            .iter()
            .filter_map(|root| {
                self.rows
                    .iter()
                    .position(|r| r.root == *root)
                    .map(|i| storage::ByteObservation {
                        root: root.clone(),
                        resident_bytes: match i {
                            0 => Some(16_000_000_000),
                            1 => None,
                            2 => Some(12_000_000_000),
                            _ => Some(100_000_000),
                        },
                        resident_error: None,
                        pending: false,
                    })
            })
            .collect()
    }
}
