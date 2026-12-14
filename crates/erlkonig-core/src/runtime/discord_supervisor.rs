//! Node-owned supervision for the single-binary `erlkonig discord-live` child.
//!
//! Running Discord gateway, hearing (Voxtral), and voice (Breeze) as a
//! supervised child of the exact same `erlkonig` binary keeps one binary and
//! zero extra systemd units while preserving GPU fault isolation: a CUDA OOM or
//! panic in the voice/hearing child restarts with bounded backoff and never
//! takes down the Erlkonig owner or hosted zooids. The child reaches the pile
//! exclusively through the owner's loopback bridge (`--erlkonig-url`,
//! `--erlkonig-data-dir`, `--erlkonig-workspace`), holding zero persistent pile
//! descriptors.

use crate::status::Status;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::watch;
use triblespace::core::id::Id;

const DEFAULT_INITIAL_BACKOFF: Duration = Duration::from_secs(5);
const DEFAULT_MAX_BACKOFF: Duration = Duration::from_secs(30);
const HEALTHY_RESET_AFTER: Duration = Duration::from_secs(60);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(100);

const FORBIDDEN_ARGS: &[&str] = &[
    "--erlkonig-url",
    "--erlkonig-data-dir",
    "--erlkonig-workspace",
    "--pile",
    "--key",
    "--workspace",
];

/// Entrypoint for `erlkonig discord-live [args...]`, forwarding straight into
/// `faculties::discord::cli::run_from(["discord", "live", ...])`.
pub fn run_command<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<std::ffi::OsString>,
{
    let mut forwarded = vec![
        std::ffi::OsString::from("discord"),
        std::ffi::OsString::from("live"),
    ];
    forwarded.extend(args.into_iter().map(Into::into));
    faculties::discord::cli::run_from(forwarded)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDiscordLiveConfig {
    workspace: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    workdir: Option<PathBuf>,
    #[serde(default)]
    log_path: Option<PathBuf>,
    #[serde(default)]
    env_file: Option<PathBuf>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

/// Operator-supplied configuration for the owner-supervised `erlkonig discord-live`
/// child process. Replicated facts never provision or alter this configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiscordLiveConfig {
    pub workspace: String,
    pub args: Vec<String>,
    pub workdir: Option<PathBuf>,
    pub log_path: Option<PathBuf>,
    pub env_file: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    #[serde(skip)]
    program: Option<PathBuf>,
    #[serde(skip)]
    initial_backoff: Duration,
    #[serde(skip)]
    max_backoff: Duration,
}

impl DiscordLiveConfig {
    pub fn from_json_file(path: &Path) -> Result<Self> {
        ensure!(
            path.is_absolute(),
            "discord-live config path must be absolute: {}",
            path.display()
        );
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read discord-live config {}", path.display()))?;
        let parsed: RawDiscordLiveConfig = serde_json::from_str(&raw)
            .with_context(|| format!("parse discord-live config {}", path.display()))?;
        let config = Self {
            workspace: parsed.workspace,
            args: parsed.args,
            workdir: parsed.workdir,
            log_path: parsed.log_path,
            env_file: parsed.env_file,
            env: parsed.env.into_iter().collect(),
            program: None,
            initial_backoff: DEFAULT_INITIAL_BACKOFF,
            max_backoff: DEFAULT_MAX_BACKOFF,
        };
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        Id::from_hex(&self.workspace)
            .with_context(|| format!("discord-live workspace {:?} must be a 32-hex revision ID", self.workspace))?;
        for arg in &self.args {
            for forbidden in FORBIDDEN_ARGS {
                if arg == forbidden || arg.starts_with(&format!("{forbidden}=")) {
                    bail!(
                        "discord-live args must not override {forbidden}; the owner supplies its own loopback binding"
                    );
                }
            }
        }
        if let Some(dir) = &self.workdir {
            ensure!(
                dir.is_absolute() && dir.is_dir(),
                "discord-live workdir must be an existing absolute directory: {}",
                dir.display()
            );
        }
        if let Some(log) = &self.log_path {
            ensure!(
                log.is_absolute(),
                "discord-live log_path must be absolute: {}",
                log.display()
            );
        }
        if let Some(env_file) = &self.env_file {
            ensure!(
                env_file.is_absolute() && env_file.is_file(),
                "discord-live env_file must be an existing absolute file: {}",
                env_file.display()
            );
            let _ = parse_env_file(env_file)?;
        }
        for (key, _) in &self.env {
            ensure!(
                !key.is_empty() && !key.contains('=') && !key.contains('\0'),
                "invalid discord-live env key {key:?}"
            );
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn with_program(mut self, program: PathBuf) -> Self {
        self.program = Some(program);
        self
    }

    #[cfg(test)]
    pub(crate) fn with_backoff(mut self, initial: Duration, max: Duration) -> Self {
        self.initial_backoff = initial;
        self.max_backoff = max;
        self
    }

    fn resolve_program(&self) -> Result<PathBuf> {
        match &self.program {
            Some(path) => Ok(path.clone()),
            None => std::env::current_exe()
                .context("resolve running erlkonig executable for discord-live child"),
        }
    }

    fn build_command(&self, program: &Path, mcp_url: &str, data_dir: &Path) -> Result<Command> {
        let mut cmd = Command::new(program);
        cmd.arg("discord-live")
            .arg("--erlkonig-url")
            .arg(mcp_url)
            .arg("--erlkonig-data-dir")
            .arg(data_dir)
            .arg("--erlkonig-workspace")
            .arg(&self.workspace)
            .args(&self.args)
            .stdin(Stdio::null());
        if let Some(dir) = &self.workdir {
            cmd.current_dir(dir);
        }
        if let Some(env_file) = &self.env_file {
            for (k, v) in parse_env_file(env_file)? {
                cmd.env(k, v);
            }
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        if let Some(log_path) = &self.log_path {
            if let Some(parent) = log_path.parent() {
                fs::create_dir_all(parent)
                    .with_context(|| format!("create discord-live log dir {}", parent.display()))?;
            }
            let open_log = || {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log_path)
                    .with_context(|| format!("open discord-live log {}", log_path.display()))
            };
            cmd.stdout(Stdio::from(open_log()?))
                .stderr(Stdio::from(open_log()?));
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: pre_exec runs async-signal-safe syscalls only.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    #[cfg(target_os = "linux")]
                    {
                        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                            return Err(std::io::Error::last_os_error());
                        }
                    }
                    Ok(())
                });
            }
        }
        Ok(cmd)
    }
}

fn parse_env_file(path: &Path) -> Result<Vec<(String, String)>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("read discord-live env_file {}", path.display()))?;
    let mut pairs = Vec::new();
    for (idx, raw_line) in text.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map(str::trim_start).unwrap_or(line);
        let Some((key, value)) = line.split_once('=') else {
            bail!(
                "invalid line {} in {}: expected KEY=VALUE",
                idx + 1,
                path.display()
            );
        };
        let key = key.trim();
        ensure!(
            !key.is_empty() && !key.contains('\0'),
            "empty env key on line {} in {}",
            idx + 1,
            path.display()
        );
        let value = value.trim();
        let unquoted = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        pairs.push((key.to_owned(), unquoted.to_owned()));
    }
    Ok(pairs)
}

fn describe_exit(status: ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exit {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return format!("signal {sig}");
        }
    }
    status.to_string()
}

fn stop_child(child: &mut Child) {
    let pid = child.id();
    #[cfg(unix)]
    {
        let pgid = -(pid as libc::pid_t);
        // SAFETY: sending SIGTERM to the child's own process group created via setpgid(0, 0).
        unsafe {
            let _ = libc::kill(pgid, libc::SIGTERM);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => thread::sleep(POLL_INTERVAL),
            _ => break,
        }
    }
    #[cfg(unix)]
    {
        let pgid = -(pid as libc::pid_t);
        // SAFETY: escalating to SIGKILL on the child's process group after grace expiry.
        unsafe {
            let _ = libc::kill(pgid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

pub(crate) fn spawn(
    config: DiscordLiveConfig,
    mcp_url: String,
    data_dir: PathBuf,
    stop: watch::Receiver<bool>,
    status: Arc<Mutex<Status>>,
) -> Result<JoinHandle<Result<()>>> {
    config.validate()?;
    let program = config.resolve_program()?;
    thread::Builder::new()
        .name("erlkonig-discord-live".into())
        .spawn(move || {
            let mut backoff = config.initial_backoff;
            while !*stop.borrow() {
                let started_at = Instant::now();
                let spawned = config
                    .build_command(&program, &mcp_url, &data_dir)
                    .and_then(|mut cmd| {
                        cmd.spawn().with_context(|| {
                            format!("spawn discord-live child {}", program.display())
                        })
                    });
                let mut child = match spawned {
                    Ok(child) => {
                        eprintln!(
                            "Erlkonig discord-live started PID {} (workspace {}).",
                            child.id(),
                            config.workspace
                        );
                        super::update(&status, |s| {
                            s.discord_live_running = true;
                            s.discord_live_problem = None;
                        });
                        child
                    }
                    Err(error) => {
                        let problem = format!("{error:#}");
                        eprintln!("Erlkonig discord-live launch failed: {problem}");
                        super::update(&status, |s| {
                            s.discord_live_running = false;
                            s.discord_live_restarts = s.discord_live_restarts.saturating_add(1);
                            s.discord_live_problem = Some(problem);
                        });
                        if sleep_interruptible(backoff, &stop) {
                            break;
                        }
                        backoff = (backoff * 2).min(config.max_backoff);
                        continue;
                    }
                };

                loop {
                    if *stop.borrow() {
                        stop_child(&mut child);
                        super::update(&status, |s| {
                            s.discord_live_running = false;
                        });
                        return Ok(());
                    }
                    match child.try_wait() {
                        Ok(Some(exit)) => {
                            let uptime = started_at.elapsed();
                            if uptime >= HEALTHY_RESET_AFTER {
                                backoff = config.initial_backoff;
                            }
                            let why = describe_exit(exit);
                            let problem = format!(
                                "discord-live exited ({why}) after {}s; restarting in {}s",
                                uptime.as_secs(),
                                backoff.as_secs()
                            );
                            eprintln!("Erlkonig discord-live: {problem}");
                            super::update(&status, |s| {
                                s.discord_live_running = false;
                                s.discord_live_restarts =
                                    s.discord_live_restarts.saturating_add(1);
                                s.discord_live_problem = Some(problem);
                            });
                            break;
                        }
                        Ok(None) => thread::sleep(POLL_INTERVAL),
                        Err(error) => {
                            let problem = format!("poll discord-live child failed: {error}");
                            eprintln!("Erlkonig discord-live: {problem}");
                            stop_child(&mut child);
                            super::update(&status, |s| {
                                s.discord_live_running = false;
                                s.discord_live_restarts =
                                    s.discord_live_restarts.saturating_add(1);
                                s.discord_live_problem = Some(problem);
                            });
                            break;
                        }
                    }
                }

                if sleep_interruptible(backoff, &stop) {
                    break;
                }
                backoff = (backoff * 2).min(config.max_backoff);
            }
            super::update(&status, |s| {
                s.discord_live_running = false;
            });
            Ok(())
        })
        .context("spawn erlkonig-discord-live supervisor thread")
}

fn sleep_interruptible(duration: Duration, stop: &watch::Receiver<bool>) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if *stop.borrow() {
            return true;
        }
        thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
    *stop.borrow()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[test]
    fn config_validation_rejects_forbidden_args_and_loads_env_file() {
        let dir = tempfile::tempdir().unwrap();
        let ws = format!("{:X}", *triblespace::core::id::genid());
        let env_file = dir.path().join("collections.env");
        fs::write(
            &env_file,
            "# comment\nexport FOO='bar baz'\nQUX=\"123\"\nPLAIN=ok\n",
        )
        .unwrap();
        assert_eq!(
            parse_env_file(&env_file).unwrap(),
            vec![
                ("FOO".to_owned(), "bar baz".to_owned()),
                ("QUX".to_owned(), "123".to_owned()),
                ("PLAIN".to_owned(), "ok".to_owned()),
            ]
        );

        let bad_cfg = dir.path().join("bad.json");
        fs::write(
            &bad_cfg,
            serde_json::json!({
                "workspace": ws,
                "args": ["--erlkonig-url", "http://127.0.0.1:9999/"]
            })
            .to_string(),
        )
        .unwrap();
        assert!(DiscordLiveConfig::from_json_file(&bad_cfg).is_err());

        let good_cfg = dir.path().join("good.json");
        fs::write(
            &good_cfg,
            serde_json::json!({
                "workspace": ws,
                "args": ["--intake-dms", "--hear"],
                "workdir": dir.path(),
                "env_file": env_file,
                "env": { "FACULTIES_VOICE_BACKEND": "breeze" }
            })
            .to_string(),
        )
        .unwrap();
        let parsed = DiscordLiveConfig::from_json_file(&good_cfg).unwrap();
        assert_eq!(parsed.args, vec!["--intake-dms", "--hear"]);
    }

    #[test]
    fn supervisor_restarts_after_crash_and_cleans_process_group_on_stop() {
        let dir = tempfile::tempdir().unwrap();
        let ws = format!("{:X}", *triblespace::core::id::genid());
        let count_file = dir.path().join("runs.txt");
        let argv_file = dir.path().join("argv.txt");
        let child_pid_file = dir.path().join("grandchild.pid");
        let log_file = dir.path().join("discord.log");
        let script = write_script(
            dir.path(),
            "fake-erlkonig.sh",
            &format!(
                r#"#!/bin/sh
echo "run" >> "{count}"
printf '%s\n' "$@" > "{argv}"
n=$(wc -l < "{count}" | tr -d ' ')
if [ "$n" = "1" ]; then
    echo "simulated gpu crash" >&2
    exit 42
fi
/bin/sleep 60 &
echo "$!" > "{gpid}"
trap 'exit 0' TERM
wait
"#,
                count = count_file.display(),
                argv = argv_file.display(),
                gpid = child_pid_file.display(),
            ),
        );

        let cfg = DiscordLiveConfig {
            workspace: ws.clone(),
            args: vec!["--intake-dms".into(), "--hear".into()],
            workdir: Some(dir.path().to_path_buf()),
            log_path: Some(log_file.clone()),
            env_file: None,
            env: vec![("TEST_SENTINEL".into(), "yes".into())],
            program: None,
            initial_backoff: Duration::from_millis(150),
            max_backoff: Duration::from_millis(300),
        }
        .with_program(script)
        .with_backoff(Duration::from_millis(150), Duration::from_millis(300));

        let (stop_tx, stop_rx) = watch::channel(false);
        let status = Arc::new(Mutex::new(Status::default()));
        let handle = spawn(
            cfg,
            "http://127.0.0.1:41773/".to_owned(),
            dir.path().to_path_buf(),
            stop_rx,
            status.clone(),
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let st = status.lock().unwrap().clone();
            if st.discord_live_restarts >= 1 && st.discord_live_running && child_pid_file.exists() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for restart; status={st:?}"
            );
            thread::sleep(Duration::from_millis(50));
        }

        let argv_lines: Vec<String> = fs::read_to_string(&argv_file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            argv_lines,
            vec![
                "discord-live",
                "--erlkonig-url",
                "http://127.0.0.1:41773/",
                "--erlkonig-data-dir",
                dir.path().to_str().unwrap(),
                "--erlkonig-workspace",
                &ws,
                "--intake-dms",
                "--hear",
            ]
        );
        assert!(
            fs::read_to_string(&log_file)
                .unwrap()
                .contains("simulated gpu crash")
        );

        let gpid: i32 = fs::read_to_string(&child_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        stop_tx.send_replace(true);
        handle.join().unwrap().unwrap();

        let st = status.lock().unwrap().clone();
        assert!(!st.discord_live_running);
        assert!(st.discord_live_restarts >= 1);
        // Verify grandchild in the process group was also terminated (no orphan).
        let alive_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            // SAFETY: kill(pid, 0) checks process existence.
            let alive = unsafe { libc::kill(gpid, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                Instant::now() < alive_deadline,
                "grandchild PID {gpid} survived supervisor stop"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}
