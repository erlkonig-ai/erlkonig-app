//! Native in-node Codex and Gemini zero-turn account quota probes.
//!
//! Replaces the external account-quota timers + `account-quota.sh` +
//! `quota-collect.py` stack with pure Rust probes called from
//! `periodic_tools.rs` and written directly via `WorkspaceDispatch`
//! (`quota_record`) on the owner's single open `SharedPile`.
//!
//! Security & privacy invariants:
//! - Zero model turns: Codex uses `codex app-server --stdio` JSON-RPC
//!   `account/rateLimits/read`; Gemini uses an isolated-HOME zero-turn PTY
//!   `agy --settings` status-line capture symlinking only
//!   `antigravity-oauth-token`.
//! - Never logs or returns raw `accountId`, raw `email`, OAuth tokens, or
//!   raw provider payloads; accounts are stored strictly as opaque SHA-256
//!   digests (or explicit opaque `account_file` values).
//! - Both probes honor `stop: &watch::Receiver<bool>` cancellation and bounded
//!   timeouts, always terminating and reaping child processes cleanly.

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::CStr,
    fs,
    io::{BufRead, BufReader, Write},
    os::fd::RawFd,
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt, symlink},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use tokio::sync::watch;

const MAX_ACCOUNT_LEN: usize = 128;
const GEMINI_TOKEN_NAME: &str = "antigravity-oauth-token";
pub(super) const DEFAULT_REFRESH_SECS: u64 = 3600;
pub(super) const DEFAULT_PROBE_TIMEOUT_SECS: u64 = 20;

/// Allowlisted Gemini status-line buckets mapped to their window length in seconds.
const GEMINI_BUCKETS: &[(&str, u64)] = &[
    ("gemini-5h", 18_000),
    ("gemini-weekly", 604_800),
];

/// One operator-configured provider home to probe.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaHomeTarget {
    pub path: PathBuf,
    #[serde(default)]
    pub account_file: Option<PathBuf>,
}

/// One parsed rate-limit window observation ready for `quota_record`.
#[derive(Clone, Debug, PartialEq)]
pub struct QuotaObservation {
    pub provider: String,
    pub account: String,
    pub window_secs: u64,
    pub used_percent: f64,
    pub resets_at: i64,
    pub observed_at: i64,
    pub host: String,
    pub bucket: Option<String>,
}

/// Exact dedupe key entry matching `quota-collect.py` (ignoring `observed_at`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct DedupeEntry {
    pub window_secs: u64,
    pub bucket: Option<String>,
    pub used_scaled: i64,
    pub resets_at: i64,
}

/// In-memory per-`(provider, account, host)` dedupe + periodic refresh state
/// (eliminates external `~/.local/state/account-quota` sidecar files).
#[derive(Default, Debug)]
pub(super) struct QuotaDedupeCache {
    entries: BTreeMap<(String, String, String), (Vec<DedupeEntry>, i64)>,
}

impl QuotaDedupeCache {
    pub(super) fn dedupe_key(observations: &[QuotaObservation]) -> Vec<DedupeEntry> {
        let mut out: Vec<DedupeEntry> = observations
            .iter()
            .map(|o| DedupeEntry {
                window_secs: o.window_secs,
                bucket: o.bucket.clone(),
                used_scaled: (o.used_percent * 1_000_000.0).round() as i64,
                resets_at: o.resets_at,
            })
            .collect();
        out.sort();
        out
    }

    pub(super) fn should_skip(
        &self,
        provider: &str,
        account: &str,
        host: &str,
        observations: &[QuotaObservation],
        observed_at: i64,
        refresh_secs: u64,
    ) -> bool {
        let Some((prev_key, prev_at)) =
            self.entries
                .get(&(provider.to_owned(), account.to_owned(), host.to_owned()))
        else {
            return false;
        };
        let key = Self::dedupe_key(observations);
        if &key != prev_key {
            return false;
        }
        let age = observed_at.saturating_sub(*prev_at);
        age >= 0 && (age as u64) < refresh_secs
    }

    pub(super) fn mark_recorded(
        &mut self,
        provider: &str,
        account: &str,
        host: &str,
        observations: &[QuotaObservation],
        observed_at: i64,
    ) {
        let key = Self::dedupe_key(observations);
        self.entries.insert(
            (provider.to_owned(), account.to_owned(), host.to_owned()),
            (key, observed_at),
        );
    }
}

pub(super) fn sha256_hex(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    hex::encode(digest)
}

pub(super) fn validate_opaque_account(account: &str) -> Result<String> {
    let trimmed = account.trim();
    ensure!(!trimmed.is_empty(), "account identifier must be non-empty");
    ensure!(
        trimmed.len() <= MAX_ACCOUNT_LEN,
        "account identifier exceeds {MAX_ACCOUNT_LEN} bytes"
    );
    ensure!(
        !trimmed.contains('@')
            && !trimmed.chars().any(|c| c.is_whitespace() || c.is_control()),
        "account identifier must be an opaque digest (no whitespace, control chars, or @)"
    );
    Ok(trimmed.to_owned())
}

fn read_account_file(path: &Path) -> Result<String> {
    let raw = fs::read_to_string(path)
        .with_context(|| format!("read account digest file {}", path.display()))?;
    validate_opaque_account(&raw)
}

fn resolve_codex_account(result: &Value, account_file: Option<&Path>) -> Result<String> {
    if let Some(path) = account_file {
        return read_account_file(path);
    }
    if let Some(raw) = result.get("accountId").and_then(Value::as_str) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(sha256_hex(trimmed));
        }
    }
    bail!("codex response has no accountId and no account_file was configured")
}

fn resolve_gemini_account(payload: &Value, account_file: Option<&Path>) -> Result<String> {
    if let Some(path) = account_file {
        return read_account_file(path);
    }
    if let Some(raw) = payload.get("email").and_then(Value::as_str) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Ok(sha256_hex(&trimmed.to_ascii_lowercase()));
        }
    }
    bail!("gemini status-line payload has no email and no account_file was configured")
}

/// Convert civil `(year, month 1..=12, day 1..=31)` to days since `1970-01-01`
/// (Howard Hinnant's exact algorithm).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Parse an RFC 3339 / ISO-8601 timestamp with an explicit timezone offset
/// (`Z` or `±HH:MM` / `±HHMM`) into positive Unix seconds. Rejects naive
/// timestamps and epoch (`<= 0`) values.
pub(super) fn parse_iso_utc_unix(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if s.len() < 20 {
        return None;
    }
    let bytes = s.as_bytes();
    if bytes[4] != b'-' || bytes[7] != b'-' || !matches!(bytes[10], b'T' | b't' | b' ') {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    if month < 1 || month > 12 || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) || !(0..=59).contains(&second) {
        return None;
    }

    let mut rest = &s[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if frac_len == 0 {
            return None;
        }
        rest = &after_dot[frac_len..];
    }

    let tz_offset_secs: i64 = if rest.eq_ignore_ascii_case("z") {
        0
    } else if rest.len() == 6 && (rest.starts_with('+') || rest.starts_with('-')) && &rest[3..4] == ":" {
        let sign = if rest.starts_with('+') { 1 } else { -1 };
        let th: i64 = rest[1..3].parse().ok()?;
        let tm: i64 = rest[4..6].parse().ok()?;
        if !(0..=23).contains(&th) || !(0..=59).contains(&tm) {
            return None;
        }
        sign * (th * 3600 + tm * 60)
    } else if rest.len() == 5 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign = if rest.starts_with('+') { 1 } else { -1 };
        let th: i64 = rest[1..3].parse().ok()?;
        let tm: i64 = rest[3..5].parse().ok()?;
        if !(0..=23).contains(&th) || !(0..=59).contains(&tm) {
            return None;
        }
        sign * (th * 3600 + tm * 60)
    } else {
        // Reject naive timestamps without explicit timezone.
        return None;
    };

    let days = days_from_civil(year, month, day);
    let unix = days
        .checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)?
        .checked_sub(tz_offset_secs)?;
    (unix > 0).then_some(unix)
}

/// Parse a Codex `account/rateLimits/read` result (or full JSON-RPC envelope)
/// into normalized quota observations, matching `quota-collect.py`.
pub(super) fn parse_codex_rate_limits(
    payload: &Value,
    observed_at: i64,
    host: &str,
    account_file: Option<&Path>,
) -> Result<Vec<QuotaObservation>> {
    let result = payload
        .get("result")
        .filter(|v| v.is_object())
        .unwrap_or(payload);
    ensure!(
        result.is_object(),
        "codex rate-limit payload must be a JSON object"
    );

    let account = resolve_codex_account(result, account_file)?;
    let mut snapshots: Vec<(Option<String>, &Value)> = Vec::new();
    if let Some(by_id) = result.get("rateLimitsByLimitId").and_then(Value::as_object)
        && !by_id.is_empty()
    {
        let mut keys: Vec<&String> = by_id.keys().collect();
        keys.sort();
        for key in keys {
            let snap = &by_id[key];
            if !snap.is_object() {
                continue;
            }
            let bucket = {
                let k = key.trim();
                if !k.is_empty() {
                    Some(k.to_owned())
                } else {
                    snap.get("limitId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                }
            };
            snapshots.push((bucket, snap));
        }
    } else if let Some(single) = result.get("rateLimits").filter(|v| v.is_object()) {
        let bucket = single
            .get("limitId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        snapshots.push((bucket, single));
    }

    let mut observations = Vec::new();
    let mut seen: BTreeSet<(Option<String>, u64, u64, i64)> = BTreeSet::new();
    for (bucket, snap) in snapshots {
        for slot in ["primary", "secondary"] {
            let Some(window) = snap.get(slot).and_then(Value::as_object) else {
                continue;
            };
            let Some(used) = window.get("usedPercent").and_then(Value::as_f64) else {
                continue;
            };
            if !used.is_finite() || used < 0.0 {
                continue;
            }
            let Some(duration_mins) = window.get("windowDurationMins").and_then(Value::as_i64)
            else {
                continue;
            };
            if duration_mins <= 0 {
                continue;
            }
            let Some(resets_at) = window.get("resetsAt").and_then(Value::as_i64) else {
                continue;
            };
            if resets_at <= 0 {
                continue;
            }
            let window_secs = (duration_mins as u64).saturating_mul(60);
            let dedupe = (bucket.clone(), window_secs, used.to_bits(), resets_at);
            if !seen.insert(dedupe) {
                continue;
            }
            observations.push(QuotaObservation {
                provider: "codex".to_owned(),
                account: account.clone(),
                window_secs,
                used_percent: used,
                resets_at,
                observed_at,
                host: host.to_owned(),
                bucket: bucket.clone(),
            });
        }
    }
    Ok(observations)
}

/// Parse an Antigravity CLI status-line JSON payload into Gemini observations,
/// matching `quota-collect.py`.
pub(super) fn parse_gemini_statusline(
    payload: &Value,
    observed_at: i64,
    host: &str,
    account_file: Option<&Path>,
) -> Result<Vec<QuotaObservation>> {
    ensure!(
        payload.is_object(),
        "gemini status-line payload must be a JSON object"
    );
    let Some(quota) = payload.get("quota").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    let account = resolve_gemini_account(payload, account_file)?;
    let mut observations = Vec::new();
    for &(bucket, window_secs) in GEMINI_BUCKETS {
        let Some(entry) = quota.get(bucket).and_then(Value::as_object) else {
            continue;
        };
        if entry.get("disabled").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(remaining) = entry.get("remaining_fraction").and_then(Value::as_f64) else {
            continue;
        };
        if !remaining.is_finite() || !(0.0..=1.0).contains(&remaining) {
            continue;
        }
        let Some(reset_str) = entry.get("reset_time").and_then(Value::as_str) else {
            continue;
        };
        let Some(resets_at) = parse_iso_utc_unix(reset_str) else {
            continue;
        };
        let used_percent = (((1.0 - remaining) * 100.0) * 1_000_000.0).round() / 1_000_000.0;
        let used_percent = used_percent.max(0.0);
        observations.push(QuotaObservation {
            provider: "gemini".to_owned(),
            account: account.clone(),
            window_secs,
            used_percent,
            resets_at,
            observed_at,
            host: host.to_owned(),
            bucket: Some(bucket.to_owned()),
        });
    }
    Ok(observations)
}

fn terminate_and_reap(child: &mut Child) {
    if let Ok(Some(_)) = child.try_wait() {
        return;
    }
    let pid = child.id() as libc::pid_t;
    if pid > 1 {
        let _ = unsafe { libc::kill(pid, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(25));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Query `codex app-server --stdio` for `account/rateLimits/read` with zero
/// model turns.
pub(super) fn probe_codex_home(
    codex_home: &Path,
    codex_bin: &Path,
    timeout: Duration,
    stop: &watch::Receiver<bool>,
) -> Result<Value> {
    if *stop.borrow() {
        bail!("cancelled before codex quota probe");
    }
    ensure!(
        codex_home.is_dir(),
        "codex home does not exist: {}",
        codex_home.display()
    );
    ensure!(
        codex_home.join("auth.json").exists(),
        "codex home is not authenticated (missing auth.json): {}",
        codex_home.display()
    );
    ensure!(
        codex_bin.is_file(),
        "codex binary not found: {}",
        codex_bin.display()
    );

    let mut child = Command::new(codex_bin)
        .args(["app-server", "--stdio"])
        .env("CODEX_HOME", codex_home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("spawn codex app-server ({})", codex_bin.display()))?;

    let mut stdin = child
        .stdin
        .take()
        .context("codex app-server missing stdin pipe")?;
    let stdout = child
        .stdout
        .take()
        .context("codex app-server missing stdout pipe")?;

    let (tx, rx) = mpsc::channel::<Option<String>>();
    let reader = thread::spawn(move || {
        let mut buf = BufReader::new(stdout);
        loop {
            let mut line = String::new();
            match buf.read_line(&mut line) {
                Ok(0) => {
                    let _ = tx.send(None);
                    break;
                }
                Ok(_) => {
                    if tx.send(Some(line)).is_err() {
                        break;
                    }
                }
                Err(_) => {
                    let _ = tx.send(None);
                    break;
                }
            }
        }
    });

    let outcome: Result<Value> = (|| {
        let init_msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {"clientInfo": {"name": "erlkonig-quota-probe", "version": "0.1"}}
        });
        writeln!(stdin, "{init_msg}").context("write codex initialize")?;
        stdin.flush().context("flush codex initialize")?;

        let deadline = Instant::now() + timeout;
        let mut sent_read = false;
        loop {
            if *stop.borrow() {
                bail!("codex quota probe cancelled during shutdown");
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "codex app-server timed out after {}s",
                    timeout.as_secs()
                );
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
                Ok(Some(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    if !msg.is_object() {
                        continue;
                    }
                    let msg_id = msg.get("id").and_then(Value::as_i64);
                    if msg_id == Some(1) && !sent_read {
                        if msg.get("error").is_some() {
                            bail!("codex app-server initialize returned an error");
                        }
                        sent_read = true;
                        writeln!(
                            stdin,
                            "{}",
                            serde_json::json!({"jsonrpc": "2.0", "method": "initialized"})
                        )
                        .context("write codex initialized")?;
                        writeln!(
                            stdin,
                            "{}",
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": 2,
                                "method": "account/rateLimits/read",
                                "params": {"excludeResetCreditDetails": true}
                            })
                        )
                        .context("write codex account/rateLimits/read")?;
                        stdin.flush().context("flush codex rateLimits/read")?;
                    } else if msg_id == Some(2) {
                        if let Some(err) = msg.get("error") {
                            let code = err.get("code").and_then(Value::as_i64);
                            bail!("codex account/rateLimits/read failed (rpc code={code:?})");
                        }
                        let Some(result) = msg.get("result").filter(|v| v.is_object()) else {
                            bail!("codex account/rateLimits/read returned no result object");
                        };
                        return Ok(result.clone());
                    }
                }
                Ok(None) => {
                    bail!("codex app-server closed stdout before responding");
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if let Some(status) = child.try_wait().context("poll codex child")? {
                        bail!("codex app-server exited early ({status})");
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("codex app-server stdout reader disconnected");
                }
            }
        }
    })();

    drop(stdin);
    terminate_and_reap(&mut child);
    let _ = reader.join();
    outcome
}

static PTSNAME_LOCK: Mutex<()> = Mutex::new(());

struct OwnedFd(RawFd);

impl Drop for OwnedFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            let _ = unsafe { libc::close(self.0) };
            self.0 = -1;
        }
    }
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open_posix_pty() -> Result<(OwnedFd, OwnedFd)> {
    let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if master_fd < 0 {
        return Err(std::io::Error::last_os_error()).context("posix_openpt");
    }
    let master = OwnedFd(master_fd);
    if unsafe { libc::grantpt(master.0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("grantpt");
    }
    if unsafe { libc::unlockpt(master.0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("unlockpt");
    }
    let slave_path = {
        let _guard = PTSNAME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let ptr = unsafe { libc::ptsname(master.0) };
        if ptr.is_null() {
            return Err(std::io::Error::last_os_error()).context("ptsname");
        }
        unsafe { CStr::from_ptr(ptr) }.to_owned()
    };
    let slave_fd = unsafe { libc::open(slave_path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if slave_fd < 0 {
        return Err(std::io::Error::last_os_error()).context("open PTY slave");
    }
    Ok((master, OwnedFd(slave_fd)))
}

fn shell_single_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Run an isolated-HOME zero-turn PTY `agy --settings` session to capture the
/// status-line quota JSON payload without Python or touching the live `$HOME`.
pub(super) fn probe_gemini_home(
    gemini_home: &Path,
    agy_bin: &Path,
    timeout: Duration,
    stop: &watch::Receiver<bool>,
) -> Result<Value> {
    if *stop.borrow() {
        bail!("cancelled before gemini quota probe");
    }
    let token_src = gemini_home.join(GEMINI_TOKEN_NAME);
    ensure!(
        token_src.exists(),
        "gemini home missing {GEMINI_TOKEN_NAME}: {}",
        gemini_home.display()
    );
    ensure!(
        agy_bin.is_file(),
        "agy binary not found: {}",
        agy_bin.display()
    );

    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(|e| anyhow!("getrandom failed: {e}"))?;
    let tmp_path = std::env::temp_dir().join(format!(
        "erlkonig-quota-agy-{}-{}",
        std::process::id(),
        hex::encode(nonce)
    ));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&tmp_path)
        .with_context(|| format!("create isolated agy temp dir {}", tmp_path.display()))?;
    let _tmp_guard = TempDirGuard(tmp_path.clone());

    let cli_dir = tmp_path.join(".gemini/antigravity-cli");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&cli_dir)?;
    symlink(&token_src, cli_dir.join(GEMINI_TOKEN_NAME))
        .context("symlink antigravity-oauth-token")?;

    let out_file = tmp_path.join("statusline.json");
    let out_str = out_file
        .to_str()
        .context("non-UTF-8 statusline temp path")?;
    let hook_sh = tmp_path.join("capture.sh");
    let hook_body = format!(
        "#!/bin/sh\nset -eu\nout={}\ntmp=\"${{out}}.tmp.$$\"\ncat > \"$tmp\"\nmv -f \"$tmp\" \"$out\"\nprintf '\\n'\n",
        shell_single_quote(out_str)
    );
    fs::write(&hook_sh, hook_body).context("write agy statusline capture hook")?;
    fs::set_permissions(&hook_sh, fs::Permissions::from_mode(0o700))?;

    let settings_file = tmp_path.join("settings.json");
    let settings = serde_json::json!({
        "trustedWorkspaces": [tmp_path.to_string_lossy()],
        "statusLine": {
            "type": "command",
            "command": hook_sh.to_string_lossy(),
        }
    });
    fs::write(&settings_file, serde_json::to_vec(&settings)?)
        .context("write isolated agy settings.json")?;

    let (master, slave) = open_posix_pty()?;
    let master_raw = master.0;
    let slave_raw = slave.0;

    // Put master fd into non-blocking mode so we drain PTY output without blocking.
    let flags = unsafe { libc::fcntl(master_raw, libc::F_GETFL) };
    if flags >= 0 {
        let _ = unsafe { libc::fcntl(master_raw, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    }

    let mut cmd = Command::new(agy_bin);
    cmd.arg("--settings")
        .arg(&settings_file)
        .current_dir(&tmp_path)
        .env("HOME", &tmp_path)
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // SAFETY: only async-signal-safe syscalls (`setsid`, `ioctl`, `dup2`, `close`)
    // run inside `pre_exec`.
    unsafe {
        cmd.pre_exec(move || {
            let _ = libc::setsid();
            let _ = libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0);
            if libc::dup2(slave_raw, 0) < 0
                || libc::dup2(slave_raw, 1) < 0
                || libc::dup2(slave_raw, 2) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            if master_raw > 2 {
                let _ = libc::close(master_raw);
            }
            if slave_raw > 2 {
                let _ = libc::close(slave_raw);
            }
            Ok(())
        });
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("spawn agy status-line probe ({})", agy_bin.display()))?;
    drop(slave);

    let deadline = Instant::now() + timeout;
    let mut fallback: Option<Value> = None;
    let mut drain_buf = [0u8; 4096];

    let outcome: Result<Value> = loop {
        if *stop.borrow() {
            break Err(anyhow!("gemini quota probe cancelled during shutdown"));
        }
        // Drain any PTY output so the child never stalls on a full buffer.
        loop {
            let n = unsafe {
                libc::read(
                    master_raw,
                    drain_buf.as_mut_ptr().cast(),
                    drain_buf.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }
        if let Ok(bytes) = fs::read(&out_file)
            && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
            && let Some(quota) = val.get("quota").and_then(Value::as_object)
            && !quota.is_empty()
        {
            let has_allowlisted = GEMINI_BUCKETS
                .iter()
                .any(|(bucket, _)| quota.contains_key(*bucket));
            fallback = Some(val.clone());
            if has_allowlisted {
                break Ok(val);
            }
        }
        if child.try_wait().context("poll agy probe")?.is_some() {
            if let Some(val) = fallback.take() {
                break Ok(val);
            }
            break Err(anyhow!("agy status-line probe exited without quota payload"));
        }
        if Instant::now() >= deadline {
            if let Some(val) = fallback.take() {
                break Ok(val);
            }
            break Err(anyhow!(
                "agy status-line probe timed out after {}s without quota payload",
                timeout.as_secs()
            ));
        }
        thread::sleep(Duration::from_millis(50));
    };

    terminate_and_reap(&mut child);
    drop(master);
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parse_iso_utc_unix_handles_z_offsets_leap_years_and_rejects_naive_or_epoch() {
        assert_eq!(parse_iso_utc_unix("1970-01-01T00:00:00Z"), None);
        assert_eq!(parse_iso_utc_unix("2026-12-25T16:00:00"), None);
        assert_eq!(parse_iso_utc_unix("2026-02-29T00:00:00Z"), None);
        assert_eq!(
            parse_iso_utc_unix("2024-02-29T00:00:00Z"),
            Some(1_709_164_800)
        );
        assert_eq!(
            parse_iso_utc_unix("2026-12-25T16:30:00.123456Z"),
            Some(1_798_216_200)
        );
        assert_eq!(
            parse_iso_utc_unix("2026-12-25T17:30:00+01:00"),
            Some(1_798_216_200)
        );
        assert_eq!(
            parse_iso_utc_unix("2026-12-25T11:30:00-0500"),
            Some(1_798_216_200)
        );
    }

    #[test]
    fn parse_codex_rate_limits_hashes_account_and_filters_invalid_windows() {
        let payload = json!({
            "accountId": "acct-secret-123",
            "rateLimitsByLimitId": {
                "codex": {
                    "limitId": "codex",
                    "primary": { "usedPercent": 12.5, "windowDurationMins": 300, "resetsAt": 1798230000 },
                    "secondary": { "usedPercent": 45.0, "windowDurationMins": 10080, "resetsAt": 1798800000 }
                },
                "bad": {
                    "primary": { "usedPercent": -1.0, "windowDurationMins": 300, "resetsAt": 1798230000 },
                    "secondary": { "usedPercent": 10.0, "windowDurationMins": 0, "resetsAt": 0 }
                }
            }
        });
        let obs = parse_codex_rate_limits(&payload, 1_798_216_000, "stars", None).unwrap();
        assert_eq!(obs.len(), 2);
        let expected_acct = sha256_hex("acct-secret-123");
        assert_eq!(obs[0].account, expected_acct);
        assert_eq!(obs[0].window_secs, 18_000);
        assert_eq!(obs[0].used_percent, 12.5);
        assert_eq!(obs[0].bucket.as_deref(), Some("codex"));
        assert_eq!(obs[1].window_secs, 604_800);
        assert_eq!(obs[1].used_percent, 45.0);
    }

    #[test]
    fn parse_gemini_statusline_allowlists_buckets_and_normalizes_email_hash() {
        let payload = json!({
            "email": "  User@Example.COM ",
            "quota": {
                "gemini-5h": { "remaining_fraction": 0.75, "reset_time": "2026-12-25T20:00:00Z" },
                "gemini-weekly": { "remaining_fraction": 0.20, "reset_time": "2026-12-30T12:00:00+00:00" },
                "gemini-disabled": { "disabled": true, "remaining_fraction": 0.5, "reset_time": "2026-12-25T20:00:00Z" },
                "third-party": { "remaining_fraction": 0.5, "reset_time": "2026-12-25T20:00:00Z" }
            }
        });
        let obs = parse_gemini_statusline(&payload, 1_798_216_000, "stars", None).unwrap();
        assert_eq!(obs.len(), 2);
        let expected_acct = sha256_hex("user@example.com");
        assert_eq!(obs[0].account, expected_acct);
        assert_eq!(obs[0].bucket.as_deref(), Some("gemini-5h"));
        assert_eq!(obs[0].window_secs, 18_000);
        assert_eq!(obs[0].used_percent, 25.0);
        assert_eq!(obs[1].bucket.as_deref(), Some("gemini-weekly"));
        assert_eq!(obs[1].window_secs, 604_800);
        assert_eq!(obs[1].used_percent, 80.0);

        let dir = tempfile::tempdir().unwrap();
        let bad_acct_file = dir.path().join("bad.acct");
        fs::write(&bad_acct_file, "raw@email.example\n").unwrap();
        assert!(
            parse_gemini_statusline(&payload, 1_798_216_000, "stars", Some(&bad_acct_file))
                .is_err()
        );
    }
}
