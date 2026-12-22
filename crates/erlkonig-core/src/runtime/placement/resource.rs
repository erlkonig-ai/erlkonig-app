//! Local operator prices and bounded reclaim estimates, never an allocator
//! limit. Raw charged room and estimated clean file credit stay distinct.
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::io::Write;
use std::num::NonZeroU64;
use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ResourcePolicy {
    /// Retained measurement/estimate identity qualifying these prices.
    pub evidence: String,
    /// Incremental peak across synchronous binding and staging.
    pub bind_host_bytes: u64,
    pub bind_charged_bytes: u64,
    /// Room to leave for the host and for every finite cgroup ancestor.
    pub reserve_host_bytes: u64,
    pub reserve_charged_bytes: u64,
    /// Maximum credit qualified by this profile; zero requests strict accounting.
    pub reclaim_credit_cap_bytes: u64,
    /// When enabled, report PSI threshold crossings without cancelling the
    /// model. Byte reserves, file accounting and local OOM events still apply.
    #[serde(default)]
    pub stall_telemetry_only: bool,
    /// Actual process cgroup's full-stall avg10 threshold (percentage).
    /// PSI includes that group's descendants; it is not Mini-thread-only.
    pub full_stall_avg10_limit_percent: f64,
    /// Separate whole-host full-stall avg10 threshold, without a default.
    pub host_full_stall_avg10_limit_percent: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Limit { Unlimited, Bytes(u64) }

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Files {
    pub file: u64, pub shmem: u64, pub dirty: u64, pub writeback: u64,
    pub unevictable: u64,
}

impl Files {
    fn eligible(self) -> Result<u64> {
        let ordinary = self.file.checked_sub(self.shmem).context("file is below shmem; skewed accounting")?;
        let excluded = self.dirty.checked_add(self.writeback).and_then(|n| n.checked_add(self.unevictable))
            .context("file exclusions overflow")?;
        // Active/inactive list membership is not a free-byte classification.
        // Overlap may under-credit. No slab or other kernel credit.
        Ok(ordinary.saturating_sub(excluded))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub(super) struct Events {
    pub max: u64, pub high: u64, pub oom: u64, pub oom_kill: u64, pub oom_group_kill: u64,
}
impl Events {
    fn regressed(self, before: Self) -> bool {
        self.max < before.max || self.high < before.high || self.oom < before.oom
            || self.oom_kill < before.oom_kill || self.oom_group_kill < before.oom_group_kill
    }
    fn new_oom(self, before: Self) -> bool {
        self.oom > before.oom || self.oom_kill > before.oom_kill || self.oom_group_kill > before.oom_group_kill
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub(super) struct Charge {
    pub path: PathBuf,
    /// Larger and smaller current readings bracketing metadata, not atomic.
    pub current: Option<u64>,
    pub credit_bound: Option<u64>,
    pub max: Option<Limit>,
    pub files: Option<Files>,
    /// Only memory.events.local. Child-cap OOMs are not owner-limit evidence.
    /// oom_kill still means any OOM killer; it does not identify its cause.
    pub local_events: Option<Events>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub(super) struct Reading {
    pub available: Option<u64>,
    pub owner_full_avg10: Option<f64>,
    pub host_full_avg10: Option<f64>,
    pub charges: Vec<Charge>, // One sample's ancestry, not a retained catalogue.
    pub errors: Vec<String>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Failure { Pressure(String), Incomplete(String) }

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self { Self::Pressure(s) | Self::Incomplete(s) => f.write_str(s) }
    }
}

impl ResourcePolicy {
    pub(super) fn validate(&self) -> Result<()> {
        ensure!(!self.evidence.trim().is_empty() && self.evidence.len() <= 4096,
            "resource evidence identity must be nonempty and at most 4096 bytes");
        ensure!(self.bind_host_bytes > 0 && self.bind_charged_bytes > 0
            && self.reserve_host_bytes > 0 && self.reserve_charged_bytes > 0,
            "resource prices and reserves must be explicit positive byte counts");
        for (name, limit) in [("full_stall_avg10_limit_percent", self.full_stall_avg10_limit_percent),
            ("host_full_stall_avg10_limit_percent", self.host_full_stall_avg10_limit_percent)] {
            ensure!(limit.is_finite() && limit > 0.0 && limit <= 100.0,
                "{name} must be explicitly in (0,100]");
        }
        self.bind_host_bytes.checked_add(self.reserve_host_bytes)
            .context("host resource price overflows")?;
        self.bind_charged_bytes.checked_add(self.reserve_charged_bytes)
            .context("charged resource price overflows")?;
        Ok(())
    }

    pub(super) fn stalls(&self, sample: &Reading) -> [bool; 2] {
        [sample.owner_full_avg10.is_some_and(|v| v >= self.full_stall_avg10_limit_percent),
         sample.host_full_avg10.is_some_and(|v| v >= self.host_full_stall_avg10_limit_percent)]
    }

    pub(super) fn check(&self, sample: &Reading, binding: bool, previous: Option<&Reading>)
        -> std::result::Result<String, Failure> {
        self.validate().map_err(|e| Failure::Incomplete(format!("invalid resource policy: {e:#}")))?;
        let host = self.reserve_host_bytes.checked_add(if binding { self.bind_host_bytes } else { 0 })
            .ok_or_else(|| Failure::Incomplete("host resource price overflows".into()))?;
        let charged = self.reserve_charged_bytes.checked_add(if binding { self.bind_charged_bytes } else { 0 })
            .ok_or_else(|| Failure::Incomplete("charged resource price overflows".into()))?;
        let mut errors = sample.errors.clone();
        let mut assessment = vec![format!("host available={:?} required={host}; charged required={charged}", sample.available)];
        if let Some(available) = sample.available {
            if available < host {
                return Err(Failure::Pressure(format!("host available={available} required={host}")));
            }
        } else { errors.push("no host available-byte observation".into()); }
        for (scope, full, limit) in [
            ("process cgroup subtree", sample.owner_full_avg10, self.full_stall_avg10_limit_percent),
            ("whole host", sample.host_full_avg10, self.host_full_stall_avg10_limit_percent),
        ] {
            if self.stall_telemetry_only { continue; }
            match full {
                Some(full) if full.is_finite() && (0.0..=100.0).contains(&full) => {
                    if full >= limit {
                        return Err(Failure::Pressure(format!("{scope}: full avg10={full}% limit={limit}%")));
                    }
                }
                _ => errors.push(format!("{scope}: missing/invalid pressure")),
            }
        }
        if sample.charges.is_empty() { errors.push("no owner cgroup observation".into()); }
        for group in &sample.charges {
            let at = group.path.display();
            if let Some(Limit::Bytes(max)) = group.max {
                // Even zero usage/all qualified reclaim cannot fit this need.
                // Missing usage must not hide a proved finite-limit refusal.
                if max < charged {
                    return Err(Failure::Pressure(format!("{at}: max={max} below required={charged}, regardless of current usage")));
                }
            }
            match group.local_events {
                Some(events) => {
                    if let Some(before) = previous.and_then(|r| r.charges.iter().find(|g| g.path == group.path)).and_then(|g| g.local_events) {
                        if events.regressed(before) { errors.push(format!("{at}: event counters regressed")); }
                        if events.new_oom(before) {
                            return Err(Failure::Pressure(format!("{at}: fresh local OOM-related event {before:?} -> {events:?}; killer/cause not attributed")));
                        }
                    }
                }
                None => errors.push(format!("{at}: missing local events")),
            }
            let eligible = group.files.map(Files::eligible).transpose();
            let eligible = match eligible {
                Ok(Some(value)) => Some(value),
                Ok(None) => { errors.push(format!("{at}: missing file accounting")); None }
                Err(e) => { errors.push(format!("{at}: {e:#}")); None }
            };
            match (group.current, group.credit_bound, group.max) {
                (Some(current), Some(bound), Some(Limit::Bytes(max))) => {
                    let cap = self.reclaim_credit_cap_bytes.min(bound).min(current);
                    // Missing file metadata cannot invent credit; it also must
                    // not hide a shortage even with the entire qualified cap.
                    let upper_room = max.saturating_sub(current.saturating_sub(cap));
                    if upper_room < charged {
                        return Err(Failure::Pressure(format!("{at}: current={current} max={max} even capped estimated room={upper_room} required={charged}")));
                    }
                    if let Some(eligible) = eligible {
                        let credit = cap.min(eligible);
                        let raw_room = max.saturating_sub(current);
                        let estimated_room = max.saturating_sub(current.saturating_sub(credit));
                        if estimated_room < charged {
                            return Err(Failure::Pressure(format!("{at}: current={current} max={max} raw_room={raw_room} estimated_clean_file_credit={credit} estimated_room={estimated_room} required={charged}")));
                        }
                        assessment.push(format!("{at}: current={current} max={max} raw_room={raw_room} estimated_clean_file_credit={credit} estimated_room={estimated_room}"));
                    }
                }
                (Some(current), Some(_), Some(Limit::Unlimited)) => {
                    assessment.push(format!("{at}: current={current} max=unlimited"));
                }
                _ => errors.push(format!("{at}: missing current/max observation")),
            }
        }
        if errors.is_empty() { Ok(assessment.join("; ")) } else { Err(Failure::Incomplete(errors.join("; "))) }
    }
}

fn unsigned(text: &str) -> Result<u64> {
    let text = text.trim();
    ensure!(!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()), "invalid cgroup byte count");
    Ok(text.parse()?)
}

fn mount_path(text: &str) -> Result<PathBuf> {
    let mut bytes = Vec::new();
    let mut iter = text.as_bytes().iter().copied();
    while let Some(b) = iter.next() {
        if b == b'\\' {
            let digits = [iter.next(), iter.next(), iter.next()];
            let mut value = 0u16;
            for digit in digits {
                let digit = digit.context("truncated mount escape")?;
                ensure!((b'0'..=b'7').contains(&digit), "invalid mount escape");
                value = value * 8 + u16::from(digit - b'0');
            }
            bytes.push(u8::try_from(value)?);
        } else { bytes.push(b); }
    }
    let path = PathBuf::from(String::from_utf8(bytes)?);
    ensure!(path.is_absolute() && path.components().all(|c| matches!(c, Component::RootDir | Component::Normal(_))),
        "invalid cgroup mount path");
    Ok(path)
}

/// Resolve the process's unified hierarchy through its actual mount. A mounted
/// subtree hides ancestors and is refused. Deployment must expose the host's
/// cgroup namespace: a private namespace can hide ancestors even at mount '/'.
fn ancestry(cgroup: &str, mounts: &str) -> Result<Vec<PathBuf>> {
    let mut unified = cgroup.lines().filter_map(|line| line.strip_prefix("0::"));
    let owner = mount_path(unified.next().context("no cgroup-v2 membership")?)?;
    ensure!(unified.next().is_none(), "multiple unified memberships");
    for line in mounts.lines() {
        let Some((left, right)) = line.split_once(" - ") else { continue };
        if right.split_whitespace().next() != Some("cgroup2") { continue; }
        let fields: Vec<_> = left.split_whitespace().collect();
        ensure!(fields.len() >= 5, "malformed cgroup mount");
        let root = mount_path(fields[3])?;
        if root != Path::new("/") { continue; }
        let mount = mount_path(fields[4])?;
        let mut path = mount.join(owner.strip_prefix("/")?);
        let mut result = Vec::new();
        while path != mount {
            result.push(path.clone());
            ensure!(path.pop(), "cgroup ancestry escaped mount");
        }
        ensure!(!result.is_empty(), "controller-root membership has no charged owner accounting");
        return Ok(result);
    }
    anyhow::bail!("no complete cgroup-v2 mount; ancestor budgets are unknown")
}

fn field(text: &str, key: &str) -> Result<u64> {
    let mut rows = text.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next() == Some(key)).then(|| fields.collect::<Vec<_>>())
    });
    let fields = rows.next().with_context(|| format!("missing {key}"))?;
    ensure!(rows.next().is_none() && fields.len() == 1, "invalid {key}");
    unsigned(fields[0])
}

fn file_stats(text: &str) -> Result<Files> {
    Ok(Files { file: field(text, "file")?, shmem: field(text, "shmem")?,
        dirty: field(text, "file_dirty")?, writeback: field(text, "file_writeback")?,
        unevictable: field(text, "unevictable")? })
}

fn event_counts(text: &str) -> Result<Events> {
    Ok(Events { max: field(text, "max")?, high: field(text, "high")?, oom: field(text, "oom")?,
        oom_kill: field(text, "oom_kill")?, oom_group_kill: field(text, "oom_group_kill")? })
}

fn pressure(text: &str) -> Result<f64> {
    let full = text.lines().find(|line| line.split_whitespace().next() == Some("full"))
        .context("missing full PSI line")?;
    let value: f64 = full.split_whitespace().find_map(|s| s.strip_prefix("avg10="))
        .context("missing full avg10")?.parse()?;
    ensure!(value.is_finite() && (0.0..=100.0).contains(&value), "invalid full avg10");
    Ok(value)
}

fn observed<T>(errors: &mut Vec<String>, label: &str, read: impl FnOnce() -> Result<T>) -> Option<T> {
    match read() { Ok(value) => Some(value), Err(e) => { errors.push(format!("{label}: {e:#}")); None } }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ReclaimOutcome {
    Complete,
    Partial,
}

fn write_reclaim_once<W: Write>(writer: &mut W, bytes: NonZeroU64) -> Result<ReclaimOutcome> {
    let payload = format!("{bytes} swappiness=0\n");
    match writer.write(payload.as_bytes()) {
        Ok(n) if n == payload.len() => Ok(ReclaimOutcome::Complete),
        Ok(n) => anyhow::bail!(
            "short write to memory.reclaim ({n} of {} bytes)",
            payload.len()
        ),
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(ReclaimOutcome::Partial),
        Err(err) => Err(err).context("write memory.reclaim"),
    }
}

/// Request bounded file-only reclaim on the owner's existing cgroup `memory.reclaim`
/// without creating or truncating it. Only EAGAIN from the single write is partial reclaim.
pub(super) fn reclaim_file_bytes(cgroup_path: &Path, bytes: NonZeroU64) -> Result<ReclaimOutcome> {
    let path = cgroup_path.join("memory.reclaim");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    write_reclaim_once(&mut file, bytes)
}

pub(super) fn sample() -> Result<Reading> {
    #[cfg(target_os = "linux")]
    { Ok(sample_from(|path| Ok(std::fs::read_to_string(path)?))) }
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("resident resource accounting requires Linux cgroup-v2")
}

// The same bounded text reads accept a fixture reader in tests; no fixture
// needs a real cgroup, process, write, or pressure event.
fn sample_from(read: impl Fn(&Path) -> Result<String>) -> Reading {
    let mut reading = Reading::default();
    reading.available = observed(&mut reading.errors, "host MemAvailable", || {
        let text = read(Path::new("/proc/meminfo"))?;
        let line = text.lines().find_map(|line| line.strip_prefix("MemAvailable:"))
            .context("missing MemAvailable")?;
        let fields: Vec<_> = line.split_whitespace().collect();
        ensure!(fields.len() == 2 && fields[1] == "kB", "invalid MemAvailable units");
        unsigned(fields[0])?.checked_mul(1024).context("MemAvailable overflow")
    });
    // check() requires both PSI values unless the operator chose telemetry only.
    let read_pressure = |path: &Path| read(path).and_then(|text| pressure(&text)).ok();
    reading.host_full_avg10 = read_pressure(Path::new("/proc/pressure/memory"));
    let paths = observed(&mut reading.errors, "cgroup ancestry", || ancestry(
        &read(Path::new("/proc/self/cgroup"))?, &read(Path::new("/proc/self/mountinfo"))?));
    let Some(paths) = paths else { return reading };
    // ancestry returns the actual process owner first. Its PSI is a subtree
    // metric, not a local-only or Mini-thread observation. No slice PSI is read.
    reading.owner_full_avg10 = read_pressure(&paths[0].join("memory.pressure"));
    for path in paths {
        let label = path.display().to_string();
        let read_file = |name: &str| read(&path.join(name)).with_context(|| format!("read {name}"));
        let before = observed(&mut reading.errors, &label, || unsigned(&read_file("memory.current")?));
        let max = observed(&mut reading.errors, &label, || {
            let value = read_file("memory.max")?;
            Ok(if value.trim() == "max" { Limit::Unlimited } else { Limit::Bytes(unsigned(&value)?) })
        });
        let files = observed(&mut reading.errors, &label, || file_stats(&read_file("memory.stat")?));
        let local_events = observed(&mut reading.errors, &label, || event_counts(&read_file("memory.events.local")?));
        let after = observed(&mut reading.errors, &label, || unsigned(&read_file("memory.current")?));
        let (current, credit_bound) = match (before, after) {
            (Some(a), Some(b)) => (Some(a.max(b)), Some(a.min(b))),
            (a, b) => (a.or(b), a.or(b)),
        };
        reading.charges.push(Charge { path, current, credit_bound, max, files, local_events });
    }
    reading
}

#[cfg(test)]
mod tests {
    use super::*;
    fn policy() -> ResourcePolicy { ResourcePolicy { evidence: "scripted arithmetic, not a launch profile".into(),
        bind_host_bytes: 40, bind_charged_bytes: 30, reserve_host_bytes: 20, reserve_charged_bytes: 10,
        reclaim_credit_cap_bytes: 0, stall_telemetry_only: false, full_stall_avg10_limit_percent: 2.0,
        host_full_stall_avg10_limit_percent: 4.0 } }
    fn reading(available: u64, limits: &[(u64, Option<u64>)]) -> Reading {
        Reading { available: Some(available), owner_full_avg10: Some(0.0), host_full_avg10: Some(0.0), errors: vec![],
            charges: limits.iter().enumerate().map(|(n, &(current, max))| Charge {
                path: PathBuf::from(format!("/fixture/{n}")), current: Some(current), credit_bound: Some(current),
                max: Some(max.map_or(Limit::Unlimited, Limit::Bytes)),
                files: Some(Files { file: 0, shmem: 0, dirty: 0, writeback: 0, unevictable: 0 }),
                local_events: Some(Events::default()),
            }).collect() }
    }
    #[test]
    fn host_room_does_not_replace_owner_or_ancestor_room() {
        assert!(policy().check(&reading(60, &[(60, Some(100)), (500, None)]), true, None).is_ok());
        assert!(policy().check(&reading(600, &[(61, Some(100))]), true, None).is_err());
        assert!(policy().check(&reading(600, &[(0, None), (61, Some(100))]), true, None).is_err());
        assert!(policy().check(&reading(59, &[(0, None)]), true, None).is_err());
        // Zero credit is strict. Growth uses reserve, not the already-spent bind price.
        assert!(policy().check(&reading(20, &[(90, Some(100))]), false, None).is_ok());
        assert!(policy().check(&reading(20, &[(91, Some(100))]), false, None).is_err());
        assert!(policy().check(&reading(600, &[(101, Some(100))]), false, None).is_err());
    }
    #[test]
    fn missing_malformed_and_overflow_are_not_unlimited() {
        assert!(unsigned("-1").is_err()); assert!(unsigned("max").is_err());
        assert!(policy().check(&reading(60, &[]), true, None).is_err());
        let mut p = policy(); p.bind_host_bytes = u64::MAX; assert!(p.validate().is_err());
        p = policy(); p.evidence.clear(); assert!(p.validate().is_err());
        p = policy(); p.bind_charged_bytes = 0; assert!(p.validate().is_err());
        for limit in [0.0, -1.0, f64::NAN, f64::INFINITY, 101.0] {
            p = policy(); p.full_stall_avg10_limit_percent = limit; assert!(p.validate().is_err());
            p = policy(); p.host_full_stall_avg10_limit_percent = limit; assert!(p.validate().is_err());
        }
    }
    #[test]
    fn nearly_full_file_heavy_owner_uses_only_explicit_estimated_credit() {
        let mut p = policy();
        p.bind_charged_bytes = 5;
        p.reclaim_credit_cap_bytes = 14;
        let mut r = reading(60, &[(99, Some(100))]);
        r.charges[0].files.as_mut().unwrap().file = 80;
        // 99% charged, 80% file: raw room is 1, estimate is 15, not 81.
        assert!(p.check(&r, true, None).is_ok());
        let clean = r.charges[0].files.unwrap();
        for files in [Files { shmem: 70, ..clean },
            Files { dirty: 70, ..clean }, Files { writeback: 70, ..clean }, Files { unevictable: 70, ..clean }] {
            r.charges[0].files = Some(files);
            assert!(matches!(p.check(&r, true, None), Err(Failure::Pressure(_))));
        }
        r.charges[0].files = Some(clean);
        let before = r.clone();
        for events in [Events { oom: 1, ..Default::default() }, Events { oom_kill: 1, ..Default::default() },
            Events { oom_group_kill: 1, ..Default::default() }] {
            r.charges[0].local_events = Some(events);
            assert!(matches!(p.check(&r, true, Some(&before)), Err(Failure::Pressure(_))));
        }
        r = before;
        r.owner_full_avg10 = Some(2.0);
        assert!(matches!(p.check(&r, true, None), Err(Failure::Pressure(_))));
        r.owner_full_avg10 = Some(0.0);
        p.reclaim_credit_cap_bytes = 13;
        assert!(matches!(p.check(&r, true, None), Err(Failure::Pressure(_))));
        p.reclaim_credit_cap_bytes = 14;
        r.charges[0].credit_bound = Some(13);
        assert!(p.check(&r, true, None).is_err(), "lower bracketing charge limits credit");
        r.charges[0].credit_bound = Some(99);
        r.available = Some(59);
        assert!(p.check(&r, true, None).is_err(), "no double host credit");
    }
    #[test]
    fn ordinary_file_credit_excludes_dirty_shared_unevictable_and_slab() {
        let clean = Files { file: 80, shmem: 0, dirty: 0, writeback: 0, unevictable: 0 };
        assert_eq!(clean.eligible().unwrap(), 80);
        assert_eq!(Files { shmem: 60, ..clean }.eligible().unwrap(), 20);
        assert_eq!(Files { dirty: 10, writeback: 15, unevictable: 20, ..clean }.eligible().unwrap(), 35);
        assert_eq!(Files { dirty: 80, ..clean }.eligible().unwrap(), 0);
        assert!(Files { shmem: 81, ..clean }.eligible().is_err(), "skew is incomplete, not credit");
        let stats = "file 0\nshmem 0\nfile_dirty 0\nfile_writeback 0\ninactive_file 0\nunevictable 0\nslab_reclaimable 800\n";
        assert_eq!(file_stats(stats).unwrap().eligible().unwrap(), 0, "slab never contributes");
    }
    #[test]
    fn fresh_oom_or_pressure_stops_but_historical_max_does_not() {
        let p = policy();
        let mut before = reading(60, &[(50, Some(100))]);
        before.charges[0].local_events = Some(Events { max: 25_639, oom: 2, ..Default::default() });
        assert!(p.check(&before, true, None).is_ok(), "historical counters are only a baseline");
        let mut now = before.clone();
        now.charges[0].local_events.as_mut().unwrap().max += 1;
        now.charges[0].local_events.as_mut().unwrap().high += 1;
        assert!(p.check(&now, false, Some(&before)).is_ok());
        now.charges[0].local_events.as_mut().unwrap().oom += 1;
        now.errors.push("independent field unreadable".into());
        assert!(matches!(p.check(&now, false, Some(&before)), Err(Failure::Pressure(_))));
        now = before.clone(); now.owner_full_avg10 = Some(2.0);
        assert!(matches!(p.check(&now, false, Some(&before)), Err(Failure::Pressure(_))));
        now = before.clone(); now.charges[0].local_events.as_mut().unwrap().max = 0;
        assert!(matches!(p.check(&now, false, Some(&before)), Err(Failure::Incomplete(_))));
    }
    #[test]
    fn incomplete_metadata_cannot_hide_known_negative_evidence() {
        let p = policy();
        let mut r = reading(60, &[(50, Some(100)), (99, Some(100))]);
        r.charges[0].files = None;
        assert!(matches!(p.check(&r, false, None), Err(Failure::Pressure(_))));
        r.charges[1].current = Some(50);
        assert!(matches!(p.check(&r, false, None), Err(Failure::Incomplete(_))));
        r.available = Some(0);
        assert!(matches!(p.check(&r, false, None), Err(Failure::Pressure(_))));
        assert_eq!(pressure("some avg10=90 total=9\nfull avg10=0.25 avg60=0 total=8\n").unwrap(), 0.25);
        assert!(pressure("full avg10=NaN").is_err());
        assert!(event_counts("max 0\nhigh 0\noom 0\noom_kill 0").is_err());
    }
    #[test]
    fn finite_limit_alone_proves_refusal_even_when_usage_is_unknown() {
        let p = policy();
        let before = reading(60, &[(80, Some(100))]);
        assert!(p.check(&before, false, None).is_ok());
        let mut now = before.clone();
        now.charges[0].current = None;
        now.charges[0].credit_bound = None;
        now.errors.push("both current readings failed".into());
        now.charges[0].max = Some(Limit::Bytes(8));
        assert!(matches!(p.check(&now, false, None), Err(Failure::Pressure(_))));
        assert!(matches!(p.check(&now, false, Some(&before)), Err(Failure::Pressure(_))),
            "a max shrink during life is still a known negative");
        now.charges[0].max = Some(Limit::Bytes(10));
        assert!(matches!(p.check(&now, false, Some(&before)), Err(Failure::Incomplete(_))),
            "max can fit the need, but usage is unknown");
        now.charges[0].max = Some(Limit::Bytes(39));
        assert!(matches!(p.check(&now, true, None), Err(Failure::Pressure(_))),
            "initial admission also prices the bind burst");
    }

    // A bounded in-memory kernel-text fixture. No real proc/cgroup reads.
    fn kernel_text(path: &Path) -> Result<String> {
        Ok(match path.to_str().unwrap() {
            "/proc/meminfo" => "MemAvailable: 100 kB\n",
            "/proc/pressure/memory" | "/cg/parent/node/memory.pressure" => "full avg10=0 avg60=0 total=0\n",
            "/proc/self/cgroup" => "0::/parent/node\n",
            "/proc/self/mountinfo" => "1 0 0:1 / /cg rw - cgroup2 cgroup rw\n",
            "/cg/parent/memory.pressure" => "full avg10=90 avg60=90 total=99\n",
            p if p.ends_with("/memory.current") => "10\n",
            p if p.ends_with("/memory.max") => "100\n",
            p if p.ends_with("/memory.stat") => "file 0\nshmem 0\nfile_dirty 0\nfile_writeback 0\nunevictable 0\n",
            p if p.ends_with("/memory.events.local") || p.ends_with("/memory.events") =>
                "max 0\nhigh 0\noom 0\noom_kill 0\noom_group_kill 0\n",
            other => anyhow::bail!("unexpected fixture read: {other}"),
        }.to_owned())
    }

    #[test]
    fn sibling_and_child_cap_events_do_not_replace_local_limit_events() {
        let p = policy();
        let before = sample_from(kernel_text);
        assert!(p.check(&before, true, None).is_ok());
        let reads = std::cell::RefCell::new(Vec::<PathBuf>::new());
        let after = sample_from(|path| {
            reads.borrow_mut().push(path.to_owned());
            if path.ends_with("memory.events") || path == Path::new("/cg/parent/node/sandbox/memory.events.local") {
                return Ok("max 200\nhigh 0\noom 40\noom_kill 165\noom_group_kill 0\n".into());
            }
            kernel_text(path)
        });
        assert!(p.check(&after, false, Some(&before)).is_ok());
        assert_eq!(before, after, "only the local counters are admission evidence");
        assert!(reads.borrow().iter().all(|path| !path.ends_with("memory.events")
            && !path.starts_with("/cg/parent/node/sandbox")));
        for affected in ["/cg/parent/node/memory.events.local", "/cg/parent/memory.events.local"] {
            let local_oom = sample_from(|path| if path == Path::new(affected) {
                Ok("max 1\nhigh 0\noom 1\noom_kill 0\noom_group_kill 0\n".into())
            } else { kernel_text(path) });
            assert!(matches!(p.check(&local_oom, false, Some(&before)), Err(Failure::Pressure(_))), "{affected}");
        }
    }

    #[test]
    fn missing_local_events_never_falls_back_to_recursive_events() {
        let reads = std::cell::RefCell::new(Vec::<PathBuf>::new());
        let r = sample_from(|path| {
            reads.borrow_mut().push(path.to_owned());
            if path.ends_with("memory.events.local") { anyhow::bail!("fixture local events absent"); }
            kernel_text(path)
        });
        assert!(matches!(policy().check(&r, true, None), Err(Failure::Incomplete(_))));
        assert!(reads.borrow().iter().all(|path| !path.ends_with("memory.events")));
    }

    #[test]
    fn only_actual_owner_and_host_pressure_apply_with_independent_thresholds() {
        let p = policy();
        let reads = std::cell::RefCell::new(Vec::<PathBuf>::new());
        let healthy = sample_from(|path| { reads.borrow_mut().push(path.to_owned()); kernel_text(path) });
        assert!(p.check(&healthy, true, None).is_ok(), "ancestor full90 is a sibling aggregate");
        assert!(!reads.borrow().iter().any(|path| path == Path::new("/cg/parent/memory.pressure")));
        let no_slice_pressure = sample_from(|path| {
            if path == Path::new("/cg/parent/memory.pressure") { anyhow::bail!("unreadable sibling aggregate"); }
            kernel_text(path)
        });
        assert!(p.check(&no_slice_pressure, false, Some(&healthy)).is_ok());
        let distinct = sample_from(|path| match path.to_str().unwrap() {
            "/proc/pressure/memory" => Ok("full avg10=3\n".into()),
            "/cg/parent/node/memory.pressure" => Ok("full avg10=1\n".into()),
            _ => kernel_text(path),
        });
        assert!(p.check(&distinct, false, Some(&healthy)).is_ok(), "host threshold is4, owner is2");
        for (affected, full) in [("/proc/pressure/memory", 4), ("/cg/parent/node/memory.pressure", 2)] {
            let pressure = sample_from(|path| if path == Path::new(affected) {
                Ok(format!("full avg10={full}\n"))
            } else { kernel_text(path) });
            assert!(matches!(p.check(&pressure, false, Some(&healthy)), Err(Failure::Pressure(_))), "{affected}");
        }
        let partial = sample_from(|path| match path.to_str().unwrap() {
            "/proc/pressure/memory" => anyhow::bail!("host PSI missing"),
            "/cg/parent/node/memory.pressure" => Ok("full avg10=2\n".into()),
            _ => kernel_text(path),
        });
        assert!(matches!(p.check(&partial, false, Some(&healthy)), Err(Failure::Pressure(_))));
        // Not reading slice PSI does not remove its actual shared budget.
        let ancestor_limit = sample_from(|path| if path == Path::new("/cg/parent/memory.max") {
            Ok("8\n".into())
        } else { kernel_text(path) });
        assert!(matches!(p.check(&ancestor_limit, false, Some(&healthy)), Err(Failure::Pressure(_))));
    }

    #[test]
    fn stall_telemetry_keeps_byte_and_oom_checks() {
        let mut p = policy();
        let healthy = sample_from(kernel_text);
        let mut now = sample_from(|path| match path.to_str().unwrap() {
            "/proc/pressure/memory" => Ok("full avg10=42.81\n".into()),
            "/cg/parent/node/memory.pressure" => anyhow::bail!("no owner PSI"),
            _ => kernel_text(path),
        });
        assert_eq!(p.stalls(&now), [false, true]);
        assert!(matches!(p.check(&now, false, Some(&healthy)), Err(Failure::Pressure(_))));
        p.stall_telemetry_only = true;
        assert!(p.check(&now, false, Some(&healthy)).is_ok());
        let available = now.available;
        now.available = Some(p.reserve_host_bytes - 1);
        assert!(matches!(p.check(&now, false, Some(&healthy)), Err(Failure::Pressure(_))));
        now.available = available;
        now.charges[0].local_events.as_mut().unwrap().oom_kill += 1;
        assert!(matches!(p.check(&now, false, Some(&healthy)), Err(Failure::Pressure(_))));
    }

    #[test]
    fn active_clean_file_can_receive_capped_credit_but_dirty_or_pressure_cannot() {
        let mut p = policy();
        p.bind_charged_bytes = 5;
        p.reclaim_credit_cap_bytes = 14;
        let mut r = reading(60, &[(99, Some(100))]);
        r.charges[0].files = Some(file_stats("file 80\nshmem 0\nfile_dirty 0\nfile_writeback 0\nunevictable 0\ninactive_file 0\nactive_file 80\n").unwrap());
        let admitted = p.check(&r, true, None).unwrap();
        assert!(admitted.contains("raw_room=1 estimated_clean_file_credit=14 estimated_room=15"));
        let clean = r.clone();
        r.charges[0].files.as_mut().unwrap().dirty = 70;
        assert!(matches!(p.check(&r, true, None), Err(Failure::Pressure(_))));
        r = clean.clone(); r.charges[0].files.as_mut().unwrap().writeback = 70;
        assert!(matches!(p.check(&r, true, None), Err(Failure::Pressure(_))));
        r = clean.clone(); r.host_full_avg10 = Some(4.0);
        assert!(matches!(p.check(&r, true, None), Err(Failure::Pressure(_))));
        r = clean.clone(); r.owner_full_avg10 = Some(2.0);
        assert!(matches!(p.check(&r, true, None), Err(Failure::Pressure(_))));
        r = clean.clone(); r.available = Some(59);
        assert!(matches!(p.check(&r, true, None), Err(Failure::Pressure(_))));
        p.reclaim_credit_cap_bytes = 13;
        assert!(matches!(p.check(&clean, true, None), Err(Failure::Pressure(_))));
    }

    #[test]
    fn unified_mount_maps_owner_and_all_visible_ancestors() {
        let paths = ancestry("0::/user.slice/node\n", "1 0 0:1 / /cg\\040space rw - cgroup2 cgroup rw").unwrap();
        assert_eq!(paths, [PathBuf::from("/cg space/user.slice/node"), PathBuf::from("/cg space/user.slice")]);
        assert!(ancestry("0::/node", "1 0 0:1 /delegated /cg rw - cgroup2 cgroup rw").is_err());
        assert!(ancestry("0::/../escape", "1 0 0:1 / /cg rw - cgroup2 cgroup rw").is_err());
        assert!(ancestry("0::/", "1 0 0:1 / /cg rw - cgroup2 cgroup rw").is_err());
    }

    #[test]
    fn reclaim_write_once_handles_complete_eagain_short_and_errors() {
        struct MockWriter(std::io::Result<usize>);
        impl Write for MockWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                std::mem::replace(&mut self.0, Ok(0))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let bytes = NonZeroU64::new(25_769_803_776).unwrap();
        let expected = format!("{bytes} swappiness=0\n");

        let mut buf = Vec::new();
        assert_eq!(
            write_reclaim_once(&mut buf, bytes).unwrap(),
            ReclaimOutcome::Complete
        );
        assert_eq!(buf, expected.as_bytes());

        let mut eagain = MockWriter(Err(std::io::Error::from_raw_os_error(11)));
        assert_eq!(
            write_reclaim_once(&mut eagain, bytes).unwrap(),
            ReclaimOutcome::Partial
        );

        let mut short = MockWriter(Ok(expected.len() - 1));
        assert!(
            write_reclaim_once(&mut short, bytes)
                .unwrap_err()
                .to_string()
                .contains("short write")
        );

        let mut einval = MockWriter(Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "bad spec",
        )));
        assert!(write_reclaim_once(&mut einval, bytes).is_err());
    }

    #[test]
    fn reclaim_file_bytes_opens_existing_write_only_without_create_or_truncate() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = NonZeroU64::new(1024).unwrap();
        let reclaim_path = dir.path().join("memory.reclaim");

        // Missing file must fail and must NOT be created.
        assert!(reclaim_file_bytes(dir.path(), bytes).is_err());
        assert!(!reclaim_path.exists());

        // Existing file must be written without truncating trailing bytes.
        let initial = vec![b'x'; 64];
        std::fs::write(&reclaim_path, &initial).unwrap();
        assert_eq!(
            reclaim_file_bytes(dir.path(), bytes).unwrap(),
            ReclaimOutcome::Complete
        );
        let after = std::fs::read(&reclaim_path).unwrap();
        let expected = b"1024 swappiness=0\n";
        assert_eq!(after.len(), 64);
        assert_eq!(&after[..expected.len()], expected);
        assert!(after[expected.len()..].iter().all(|&b| b == b'x'));
    }
}
