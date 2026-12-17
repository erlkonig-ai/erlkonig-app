//! The node's direct child, with a Linux cgroup scope or Unix process-group
//! lease so the owner supervises and cleans up the provider tree without
//! depending on systemd on macOS.

use anyhow::{Context, Result, ensure};
#[cfg(target_os = "linux")]
use std::io::Seek;
use std::{
    fs::{File, OpenOptions, TryLockError},
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::OpenOptionsExt, net::UnixStream, process::CommandExt},
    },
    path::Path,
    process::{Child, ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

// A scope moves this process into a capped cgroup and execs it in place. The
// guard holds just the read end of the node's lease. Even if the node is
// SIGKILLed, EOF kills the whole cgroup, including helpers that call setsid.
// The provider inherits no lease descriptor. Its exit is the direct child's.
#[cfg(target_os = "linux")]
const RUN_IN_SCOPE: &str = r#"
lease=$1
scope=$2
shift 2
IFS=: read -r hierarchy controllers cgroup </proc/self/cgroup || exit 78
[[ $hierarchy == 0 && -z $controllers && $cgroup == /*/"$scope" ]] || exit 78
kill_file=/sys/fs/cgroup$cgroup/cgroup.kill
[[ -w $kill_file ]] || exit 78
case $1 in
    */*) [[ -f $1 && -x $1 ]] || { printf 'provider executable is unavailable\n' >&2; exit 127; } ;;
    *) type -P -- "$1" >/dev/null || { printf 'provider executable is unavailable\n' >&2; exit 127; } ;;
esac
printf '%s\n' "$cgroup" >&"$lease" || exit 78
IFS= read -r -u "$lease" start && [[ $start == start ]] || exit 78
(
    IFS= read -r -u "$lease" ignored
    printf '1' >"$kill_file"
) </dev/null >/dev/null 2>/dev/null &
exec {lease}>&-
exec "$@"
"#;

// Use Bash because /bin/sh may refuse lease descriptors above 9. Compatible with macOS
// Bash 3.2, without systemd or Bash 4+ fd syntax. The parent sets
// `process_group(0)` so `$$` is both PID and PGID. The background guard holds
// only the read end of the lease: if the node is SIGKILLed, EOF terminates and
// then kills the entire process group.
const RUN_IN_PGROUP: &str = r#"
lease=$1
shift
case "$1" in
    */*) [ -f "$1" ] && [ -x "$1" ] || { printf 'provider executable is unavailable\n' >&2; exit 127; } ;;
    *) command -v "$1" >/dev/null 2>&1 || { printf 'provider executable is unavailable\n' >&2; exit 127; } ;;
esac
pgid=$$
eval "printf '%s\n' \"\$pgid\" >&$lease" || exit 78
eval "IFS= read -r start <&$lease" || exit 78
[ "$start" = "start" ] || exit 78
(
    trap '' TERM
    eval "IFS= read -r ignored <&$lease" || true
    kill -TERM "-$pgid" 2>/dev/null || true
    sleep 1
    kill -KILL "-$pgid" 2>/dev/null || true
) </dev/null >/dev/null 2>/dev/null &
eval "exec ${lease}>&-"
exec "$@"
"#;

#[cfg(target_os = "linux")]
const SCOPE_SLICE: &str = "app.slice";
const START_TIMEOUT: Duration = Duration::from_secs(10);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Exclusive per-scope owner lock. Explicitly unlocks on drop so a transient
/// `fork()` in a sibling thread (before `exec()` closes `O_CLOEXEC` descriptors)
/// cannot keep the flock alive past our own release.
pub(super) struct OwnerLock(File);

#[cfg(test)]
impl OwnerLock {
    pub(super) fn from_file(file: File) -> Self {
        Self(file)
    }
}

impl Drop for OwnerLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Keep another node with this launch state from recovering a committed
/// run while its first owner is between commit and scope admission.
pub(super) fn claim(state_dir: &Path, scope: &str) -> Result<Option<OwnerLock>> {
    std::fs::create_dir_all(state_dir)?;
    let path = state_dir.join(format!(".{scope}.owner"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("open hosted owner lock {}", path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(OwnerLock(file))),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error).context("lock hosted owner"),
    }
}

enum Backend {
    #[cfg(target_os = "linux")]
    CgroupScope {
        kill: File,
        events: File,
        memory_events: File,
    },
    ProcessGroup {
        pgid: libc::pid_t,
    },
}

pub(super) struct Process {
    child: Child,
    lease: UnixStream,
    backend: Backend,
}

impl Process {
    pub(super) fn prepare(
        scope: &str,
        memory_max: &str,
        command: impl FnOnce(&mut Command) -> Result<()>,
    ) -> Result<Self> {
        #[cfg(target_os = "linux")]
        {
            Self::prepare_cgroup_scope(scope, memory_max, command)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = memory_max;
            Self::prepare_process_group(scope, command)
        }
    }

    #[cfg(target_os = "linux")]
    fn prepare_cgroup_scope(
        scope: &str,
        memory_max: &str,
        command: impl FnOnce(&mut Command) -> Result<()>,
    ) -> Result<Self> {
        let (lease, child_lease) = UnixStream::pair().context("create hosted child lease")?;
        lease.set_read_timeout(Some(START_TIMEOUT))?;
        lease.set_write_timeout(Some(START_TIMEOUT))?;
        let lease_fd = child_lease.as_raw_fd();
        let mut launch = Command::new("/usr/bin/systemd-run");
        launch.args([
            "--user",
            "--scope",
            "--quiet",
            "--collect",
            "--expand-environment=no",
            "--slice",
            SCOPE_SLICE,
            "--unit",
            scope,
            "-p",
            &format!("MemoryMax={memory_max}"),
            "-p",
            "OOMPolicy=kill",
        ]);
        launch
            .args(["--", "/bin/bash", "-c", RUN_IN_SCOPE, "hosted-provider"])
            .arg(lease_fd.to_string())
            .arg(scope)
            .process_group(0)
            .stdin(Stdio::piped());
        command(&mut launch)?;
        // Clear close-on-exec only in the forked launcher. The node-side lease
        // and every other hosted child's descriptor remain close-on-exec.
        unsafe {
            launch.pre_exec(move || {
                if libc::fcntl(lease_fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = launch.spawn().with_context(|| format!("spawn {scope}"))?;
        drop(child_lease);
        let files = (|| {
            let mut relative = String::new();
            BufReader::new((&lease).take(4096))
                .read_line(&mut relative)
                .with_context(|| format!("wait for {scope} resource scope"))?;
            let relative = relative.trim_end();
            let cgroup = scope_path(scope, relative)?;
            Ok((
                OpenOptions::new()
                    .write(true)
                    .open(cgroup.join("cgroup.kill"))?,
                File::open(cgroup.join("cgroup.events"))?,
                File::open(cgroup.join("memory.events"))?,
            ))
        })();
        let (kill, events, memory_events) = match files {
            Ok(files) => files,
            Err(error) => {
                drop(lease);
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        Ok(Self {
            child,
            lease,
            backend: Backend::CgroupScope {
                kill,
                events,
                memory_events,
            },
        })
    }

    /// Direct Unix process-group supervision without systemd. Used on macOS
    /// and exercised natively in Linux unit tests.
    pub(super) fn prepare_process_group(
        scope: &str,
        command: impl FnOnce(&mut Command) -> Result<()>,
    ) -> Result<Self> {
        let (lease, child_lease) = UnixStream::pair().context("create hosted child lease")?;
        lease.set_read_timeout(Some(START_TIMEOUT))?;
        lease.set_write_timeout(Some(START_TIMEOUT))?;
        let lease_fd = child_lease.as_raw_fd();
        let mut launch = Command::new("/bin/bash");
        launch
            .args(["-c", RUN_IN_PGROUP, "hosted-provider"])
            .arg(lease_fd.to_string())
            .process_group(0)
            .stdin(Stdio::piped());
        command(&mut launch)?;
        // Clear close-on-exec only in the forked launcher. The node-side lease
        // and every other hosted child's descriptor remain close-on-exec.
        unsafe {
            launch.pre_exec(move || {
                if libc::fcntl(lease_fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = launch.spawn().with_context(|| format!("spawn {scope}"))?;
        drop(child_lease);
        let expected_pgid = child.id() as libc::pid_t;
        let pgid = (|| {
            let mut line = String::new();
            BufReader::new((&lease).take(256))
                .read_line(&mut line)
                .with_context(|| format!("wait for {scope} process group"))?;
            let parsed = line
                .trim()
                .parse::<libc::pid_t>()
                .with_context(|| format!("{scope} did not report a valid process group"))?;
            ensure!(
                parsed == expected_pgid && parsed > 0,
                "{scope} reported unexpected process group {parsed} (expected {expected_pgid})"
            );
            Ok(parsed)
        })();
        let pgid = match pgid {
            Ok(pgid) => pgid,
            Err(error) => {
                drop(lease);
                let _ = unsafe { libc::kill(-expected_pgid, libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        Ok(Self {
            child,
            lease,
            backend: Backend::ProcessGroup { pgid },
        })
    }

    pub(super) fn start(&mut self) -> Result<()> {
        self.lease
            .write_all(b"start\n")
            .context("release hosted child")
    }

    pub(super) fn id(&self) -> u32 {
        self.child.id()
    }

    pub(super) fn stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub(super) fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        self.child.try_wait().context("reap hosted child")
    }

    fn terminate(&mut self) -> Result<()> {
        drop(self.child.stdin.take());
        if self.try_wait()?.is_none() {
            // The unreaped direct child's PID cannot have been reused.
            if unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) } == -1 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error).context("terminate hosted child");
                }
            }
        }
        Ok(())
    }

    pub(super) fn oom_killed(&mut self) -> Result<Option<bool>> {
        match &mut self.backend {
            #[cfg(target_os = "linux")]
            Backend::CgroupScope { memory_events, .. } => {
                let events = match counters(memory_events) {
                    Ok(events) => events,
                    Err(error) if error.raw_os_error() == Some(libc::ENODEV) => return Ok(None),
                    Err(error) => return Err(error).context("read hosted cgroup memory events"),
                };
                let count = events
                    .lines()
                    .find_map(|line| line.strip_prefix("oom_kill "));
                let count = count
                    .context("hosted cgroup memory.events has no oom_kill count")?
                    .parse::<u64>()?;
                Ok(Some(count > 0))
            }
            Backend::ProcessGroup { .. } => Ok(None),
        }
    }

    pub(super) fn drain(&mut self) -> Result<ExitStatus> {
        let killed: std::io::Result<()> = match &mut self.backend {
            #[cfg(target_os = "linux")]
            Backend::CgroupScope { kill, .. } => {
                // The FDs refer to the original cgroup even if systemd has already
                // removed its path and another observation reuses the scope name.
                kill.write_all(b"1")
            }
            Backend::ProcessGroup { pgid } => {
                let rc = unsafe { libc::kill(-*pgid, libc::SIGKILL) };
                if rc == -1 {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() == Some(libc::ESRCH) {
                        Ok(())
                    } else {
                        Err(error)
                    }
                } else {
                    Ok(())
                }
            }
        };
        let _ = self.lease.shutdown(std::net::Shutdown::Both);
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        loop {
            if let Some(status) = self.try_wait()?
                && !self.populated()?
            {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                killed.context("kill hosted process group")?;
                anyhow::bail!("hosted process tree did not drain");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn populated(&mut self) -> Result<bool> {
        match &mut self.backend {
            #[cfg(target_os = "linux")]
            Backend::CgroupScope { events, .. } => match counters(events) {
                Ok(events) => populated(&events),
                // The original cgroup has been removed. The kernel only removes
                // empty cgroups and the open descriptor cannot resolve a new one.
                Err(error) if error.raw_os_error() == Some(libc::ENODEV) => Ok(false),
                Err(error) => Err(error).context("read hosted cgroup population"),
            },
            Backend::ProcessGroup { pgid } => {
                let rc = unsafe { libc::kill(-*pgid, 0) };
                if rc == 0 {
                    Ok(true)
                } else {
                    let error = std::io::Error::last_os_error();
                    match error.raw_os_error() {
                        Some(libc::ESRCH) => Ok(false),
                        Some(libc::EPERM) => Ok(true),
                        _ => Err(error).context("inspect hosted process group"),
                    }
                }
            }
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(Some(_))) && matches!(self.populated(), Ok(false)) {
            return;
        }
        let _ = self.drain();
    }
}

/// The provider's exit is available even when its input producer failed.
pub(super) struct Reaped {
    pub status: ExitStatus,
    pub oom_killed: Result<Option<bool>>,
    pub input_problem: Option<anyhow::Error>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
    Cancelled,
    Shutdown,
}

/// The producer owns its presentation state. This loop only drives its pipe
/// and closes that pipe before waiting for a successor or settling the run.
pub(super) fn supervise(
    mut process: Process,
    stop: &OnceLock<Stop>,
    grace: Duration,
    feed: impl FnOnce(&mut dyn Write, &AtomicBool) -> Result<()> + Send,
    record_shutdown: impl Fn(),
    before_terminate: impl Fn() -> Result<()>,
) -> Result<Reaped> {
    let fence = AtomicBool::new(false);
    let input = process
        .stdin()
        .map(|pipe| Input::new(pipe, &fence))
        .transpose()?;
    thread::scope(|tasks| {
        let feeder = input.map(|mut input| {
            let fence = &fence;
            tasks.spawn(move || feed(&mut input, fence))
        });
        let mut interrupt_at = None;
        let mut force_at = None;
        let mut termination_note_error = None;
        let observed = (|| {
            loop {
                // Sample the request first. A shutdown arriving during
                // cleanup must never turn an observed exit into a restart.
                let request = stop.get().copied();
                if process.try_wait()?.is_some()
                    || force_at.is_some_and(|deadline| Instant::now() >= deadline)
                {
                    return Ok::<_, anyhow::Error>(());
                }
                let input_ended = feeder.as_ref().is_some_and(|task| task.is_finished());
                if interrupt_at.is_none() && (request.is_some() || input_ended) {
                    // A finished feeder already closed stdin. Only record
                    // a host stop when we initiate the interruption.
                    if request == Some(Stop::Shutdown) && !input_ended {
                        record_shutdown();
                    }
                    fence.store(true, Ordering::Release);
                    interrupt_at = Some(
                        Instant::now()
                            + if feeder.is_some() {
                                grace
                            } else {
                                Duration::ZERO
                            },
                    );
                }
                if force_at.is_none()
                    && interrupt_at.is_some_and(|deadline| Instant::now() >= deadline)
                {
                    termination_note_error = before_terminate().err();
                    process.terminate()?;
                    force_at = Some(Instant::now() + grace);
                }
                thread::sleep(Duration::from_millis(50));
            }
        })();
        // Stop the old producer before any new run could see its offers.
        // Drain the scope before joining so an inherited read end can't hold
        // up a feeder that was finishing an input write.
        fence.store(true, Ordering::Release);
        let oom_killed = process.oom_killed();
        let status = process.drain();
        let input_problem = feeder.and_then(|task| match task.join() {
            Ok(result) => result.err(),
            Err(_) => Some(anyhow::anyhow!("hosted input producer panicked")),
        });
        observed?;
        Ok(Reaped {
            status: status?,
            oom_killed,
            input_problem: input_problem.or(termination_note_error),
        })
    })
}

struct Input<'a> {
    pipe: ChildStdin,
    fence: &'a AtomicBool,
}

impl<'a> Input<'a> {
    fn new(pipe: ChildStdin, fence: &'a AtomicBool) -> Result<Self> {
        let fd = pipe.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
        {
            return Err(std::io::Error::last_os_error()).context("set hosted input nonblocking");
        }
        Ok(Self { pipe, fence })
    }
}

impl Write for Input<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        loop {
            if self.fence.load(Ordering::Acquire) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "hosted input fenced",
                ));
            }
            match self.pipe.write(bytes) {
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    let mut poll = libc::pollfd {
                        fd: self.pipe.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    match unsafe { libc::poll(&mut poll, 1, 50) } {
                        -1 => {
                            let error = std::io::Error::last_os_error();
                            if error.kind() == std::io::ErrorKind::Interrupted {
                                continue;
                            }
                            return Err(error);
                        }
                        0 | _ => continue,
                    }
                }
                result => return result,
            }
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.pipe.flush()
    }
}

#[cfg(test)]
mod input_tests {
    use super::*;

    #[test]
    fn input_waits_for_slow_child_past_200ms_and_delivers_full_payload() -> Result<()> {
        let mut child = Command::new("/usr/bin/python3")
            .args([
                "-c",
                "import sys, time; time.sleep(0.35); data = sys.stdin.buffer.read(); print(len(data))",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let fence = AtomicBool::new(false);
        let payload = vec![b'a'; 256 * 1024];
        {
            let mut input = Input::new(child.stdin.take().unwrap(), &fence)?;
            input.write_all(&payload)?;
        }
        let output = child.wait_with_output()?;
        assert!(output.status.success(), "{:?}", output.status);
        let count: usize = std::str::from_utf8(&output.stdout)?.trim().parse()?;
        assert_eq!(count, payload.len());
        Ok(())
    }

    #[test]
    fn input_unblocks_promptly_when_fenced_on_full_pipe() -> Result<()> {
        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .stdin(Stdio::piped())
            .spawn()?;
        let fence = AtomicBool::new(false);
        let payload = vec![b'b'; 512 * 1024];
        let mut input = Input::new(child.stdin.take().unwrap(), &fence)?;
        let started = Instant::now();
        let error = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_millis(100));
                fence.store(true, Ordering::Release);
            });
            input.write_all(&payload).unwrap_err()
        });
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(error.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(started.elapsed() < Duration::from_secs(2));
        Ok(())
    }
}

/// Recovery has no `Child` to wait on. On Linux, read the exact scope and its
/// resource state before treating the prior owner's processes as fenced.
#[cfg(target_os = "linux")]
pub(super) fn scope_idle(scope: &str) -> Result<bool> {
    let output = Command::new("/usr/bin/systemctl")
        .args([
            "--user",
            "show",
            "-p",
            "Id",
            "-p",
            "LoadState",
            "-p",
            "ActiveState",
            "-p",
            "ControlGroup",
            SCOPE_SLICE,
            scope,
        ])
        .output()
        .with_context(|| format!("inspect provider scope {scope}"))?;
    ensure!(
        output.status.success(),
        "cannot inspect provider scope {scope}: {}",
        output.status
    );
    let output = std::str::from_utf8(&output.stdout)?;
    let properties = |unit: &str| {
        output
            .split("\n\n")
            .find(|section| {
                section
                    .lines()
                    .any(|line| line.strip_prefix("Id=") == Some(unit))
            })
            .with_context(|| format!("missing scope evidence for {unit}"))
    };
    let scope_properties = properties(scope)?;
    let state = scope_properties
        .lines()
        .find_map(|line| line.strip_prefix("ActiveState="))
        .with_context(|| format!("no ActiveState for {scope}"))?;
    let loaded = scope_properties
        .lines()
        .find_map(|line| line.strip_prefix("LoadState="))
        .with_context(|| format!("no LoadState for {scope}"))?;
    if !matches!(state, "inactive" | "failed") || loaded != "not-found" {
        return Ok(false);
    }
    let relative = scope_properties
        .lines()
        .find_map(|line| line.strip_prefix("ControlGroup="))
        .with_context(|| format!("no ControlGroup for {scope}"))?;
    let path = if relative.is_empty() {
        // If the manager lost its scope record, check the exact kernel
        // location under the slice the launcher always used.
        let parent = properties(SCOPE_SLICE)?
            .lines()
            .find_map(|line| line.strip_prefix("ControlGroup="))
            .context("no ControlGroup for the provider slice")?;
        if parent.is_empty() {
            return Ok(true);
        }
        scope_path(SCOPE_SLICE, parent)?.join(scope)
    } else {
        scope_path(scope, relative)?
    };
    match std::fs::read_to_string(path.join("cgroup.events")) {
        Ok(events) => Ok(!populated(&events)?),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ENODEV) =>
        {
            Ok(true)
        }
        Err(error) => Err(error).with_context(|| format!("inspect provider cgroup {scope}")),
    }
}

#[cfg(not(target_os = "linux"))]
pub(super) fn scope_idle(_scope: &str) -> Result<bool> {
    // Non-Linux Unix uses direct process-group supervision without systemd
    // scopes; cross-process exclusion is owned by the flock lease in `claim`.
    Ok(true)
}

#[cfg(target_os = "linux")]
fn scope_path(scope: &str, relative: &str) -> Result<std::path::PathBuf> {
    let cgroup = Path::new(relative);
    ensure!(
        cgroup.is_absolute()
            && cgroup.file_name().and_then(|part| part.to_str()) == Some(scope)
            && !cgroup
                .components()
                .any(|part| part == std::path::Component::ParentDir),
        "{scope} did not enter its resource scope"
    );
    Ok(Path::new("/sys/fs/cgroup").join(cgroup.strip_prefix("/")?))
}

#[cfg(target_os = "linux")]
fn populated(events: &str) -> Result<bool> {
    match events
        .lines()
        .find_map(|line| line.strip_prefix("populated "))
    {
        Some("0") => Ok(false),
        Some("1") => Ok(true),
        _ => anyhow::bail!("hosted cgroup did not report population"),
    }
}

#[cfg(target_os = "linux")]
fn counters(file: &mut File) -> std::io::Result<String> {
    file.rewind()?;
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

#[cfg(test)]
mod tests;
