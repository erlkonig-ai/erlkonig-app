use super::*;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::{
    fs,
    os::unix::process::ExitStatusExt,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

// The detached helper is in a separate process group and session. The leader
// sleeps on stdin to exercise the descriptor actually passed to the provider.
const STUB: &str = r#"
root=$1
printf '%s\n' "$$" >"$root/leader"
/usr/bin/setsid /bin/bash -c '
    printf "%s\n" "$$" >"$1/helper"
    exec /bin/sleep 120
' helper "$root" </dev/null >/dev/null 2>&1 &
IFS= read -r frame
printf '%s\n' "$frame" >"$root/frame"
kill -TERM "$$"
"#;

#[test]
fn recovery_cannot_take_a_run_between_commit_and_scope_admission() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let scope = "fixture.scope";
    let first = claim(dir.path(), scope)?.context("first owner")?;

    assert!(claim(dir.path(), scope)?.is_none());
    assert!(claim(dir.path(), "sibling.scope")?.is_some());

    drop(first);
    assert!(claim(dir.path(), scope)?.is_some());
    Ok(())
}

// Exercise the real child and stdin, substituting only the scope's
// counters and kill file so the exit ordering is deterministic in CI.
#[test]
fn shutdown_records_only_a_live_child_before_closing_its_input() -> Result<()> {
    for (already_exited, first) in [
        (true, Stop::Shutdown),
        (false, Stop::Cancelled),
        (false, Stop::Shutdown),
    ] {
        let mut command = if already_exited {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", "exit 1"]);
            cmd
        } else {
            Command::new("/bin/cat")
        };
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        if already_exited {
            // The thread still has scope cleanup and a feeder join ahead.
            assert!(!child.wait()?.success());
        }
        let (lease, _peer) = UnixStream::pair()?;
        #[cfg(target_os = "linux")]
        let backend = {
            let mut events = tempfile::tempfile()?;
            events.write_all(b"populated 0\n")?;
            let mut memory_events = tempfile::tempfile()?;
            memory_events.write_all(b"oom_kill 0\n")?;
            Backend::CgroupScope {
                kill: tempfile::tempfile()?,
                events,
                memory_events,
            }
        };
        #[cfg(not(target_os = "linux"))]
        let backend = Backend::ProcessGroup {
            pgid: child.id() as libc::pid_t,
        };
        let process = Process {
            child,
            lease,
            backend,
        };
        let stop = OnceLock::from(first);
        // Neither the shutdown request nor finish's final cancellation
        // may replace the first reason.
        let _ = stop.set(Stop::Shutdown);
        let _ = stop.set(Stop::Cancelled);
        let expected = !already_exited && first == Stop::Shutdown;
        let recorded = AtomicBool::new(false);
        let reaped = supervise(
            process,
            &stop,
            Duration::from_secs(2),
            |_, fence| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while !fence.load(Ordering::Acquire) {
                    ensure!(Instant::now() < deadline, "input never fenced");
                    thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(recorded.load(Ordering::Acquire), expected);
                Ok(())
            },
            || assert!(!recorded.swap(true, Ordering::Release)),
            || panic!("child should exit without a signal"),
        )?;
        assert!(reaped.input_problem.is_none());
        assert_eq!(reaped.status.success(), !already_exited);
        assert_eq!(recorded.load(Ordering::Acquire), expected);
    }
    Ok(())
}

fn fixture(root: &Path) -> Result<Process> {
    static SERIAL: AtomicU32 = AtomicU32::new(0);
    let scope = format!(
        "erlkonig-hosted-process-test-{}-{}.scope",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    );
    Process::prepare(&scope, "64M", |command| {
        command.args(["/bin/bash", "-c", STUB, "stub"]).arg(root);
        Ok(())
    })
}

fn appear(path: &Path) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        match fs::read_to_string(path) {
            Ok(text) if !text.trim().is_empty() => return Ok(text.trim().to_owned()),
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        ensure!(
            Instant::now() < deadline,
            "{} did not arrive",
            path.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(target_os = "linux")]
fn cgroup(pid: u32) -> Result<PathBuf> {
    let path = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    let relative = path
        .trim()
        .strip_prefix("0::/")
        .context("Linux cgroup v2")?;
    Ok(Path::new("/sys/fs/cgroup").join(relative))
}

fn exited(pid: u32) -> Result<bool> {
    #[cfg(target_os = "linux")]
    {
        match fs::read_to_string(format!("/proc/{pid}/status")) {
            Ok(status) => Ok(status.lines().any(|line| line.starts_with("State:\tZ"))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            Ok(false)
        } else {
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::ESRCH) => Ok(true),
                Some(libc::EPERM) => Ok(false),
                _ => Err(error.into()),
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs scratch Linux user systemd and cgroup v2"]
fn direct_child_input_exit_and_scope_cleanup() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut process = fixture(root.path())?;
    assert!(!root.path().join("leader").exists());
    let mut input = process.stdin().context("provider stdin")?;
    process.start()?;
    let leader = appear(&root.path().join("leader"))?.parse::<u32>()?;
    let helper = appear(&root.path().join("helper"))?.parse::<u32>()?;
    assert_eq!(process.child.id(), leader);
    let group = cgroup(leader)?;
    assert_eq!(cgroup(helper)?, group);
    let scope = group
        .file_name()
        .and_then(|name| name.to_str())
        .context("scope name")?;
    assert!(!scope_idle(scope)?);
    let second = Process::prepare(scope, "64M", |command| {
        command.arg("/bin/true");
        Ok(())
    });
    assert!(second.is_err());
    assert!(process.try_wait()?.is_none());
    assert_eq!(
        fs::read_to_string(group.join("memory.max"))?.trim(),
        "67108864"
    );
    input.write_all(b"fixture input\n")?;
    assert_eq!(appear(&root.path().join("frame"))?, "fixture input");
    let deadline = Instant::now() + Duration::from_secs(5);
    while process.try_wait()?.is_none() {
        ensure!(Instant::now() < deadline, "provider did not exit");
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(process.oom_killed()?, Some(false));
    assert_eq!(process.drain()?.signal(), Some(libc::SIGTERM));
    assert!(exited(helper)?);
    assert!(!process.populated()?);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !scope_idle(scope)? {
        ensure!(Instant::now() < deadline, "ended scope still active");
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[test]
#[ignore = "helper for owner_sigkill_fences_provider_and_detached_helper"]
fn sigkill_owner_fixture() -> Result<()> {
    let root = std::env::var_os("ERLKONIG_HOSTED_SIGKILL_FIXTURE").context("fixture path")?;
    let mut process = fixture(Path::new(&root))?;
    // Keep the pipe open so the provider cannot see EOF before owner death.
    let _input = process.stdin().context("provider stdin")?;
    process.start()?;
    loop {
        thread::park();
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs scratch Linux user systemd and cgroup v2"]
fn owner_sigkill_fences_provider_and_detached_helper() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut owner = Command::new(std::env::current_exe()?)
        .args(["sigkill_owner_fixture", "--ignored"])
        .env("ERLKONIG_HOSTED_SIGKILL_FIXTURE", root.path())
        .stdout(Stdio::null())
        .spawn()?;
    let pids = (|| -> Result<(u32, u32, PathBuf)> {
        let leader = appear(&root.path().join("leader"))?.parse::<u32>()?;
        let helper = appear(&root.path().join("helper"))?.parse::<u32>()?;
        let group = cgroup(leader)?;
        Ok((leader, helper, group))
    })();
    owner.kill()?;
    assert_eq!(owner.wait()?.signal(), Some(libc::SIGKILL));
    let (leader, helper, group) = pids?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !exited(leader)? || !exited(helper)? || group.exists() {
        ensure!(
            Instant::now() < deadline,
            "dead owner left its process tree in {}",
            group.display()
        );
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

#[test]
#[ignore = "needs scratch Linux user systemd and cgroup v2"]
fn producer_closes_input_before_orderly_wait() -> Result<()> {
    let root = tempfile::tempdir()?;
    let scope = format!("erlkonig-hosted-eof-test-{}.scope", std::process::id());
    let mut process = Process::prepare(&scope, "64M", |command| {
        command.args([
            "/bin/bash",
            "-c",
            r#"IFS= read -r frame && [[ $frame = prompt ]] && ! IFS= read -r _ && printf '%s\n' eof >"$1""#,
            "stub",
        ]).arg(root.path().join("eof"));
        Ok(())
    })?;
    process.start()?;
    let stop = OnceLock::new();
    let reaped = supervise(
        process,
        &stop,
        Duration::from_secs(2),
        |pipe, _| {
            pipe.write_all(b"prompt\n")?;
            Ok(())
        },
        || panic!("no shutdown requested"),
        || panic!("the provider closed at EOF"),
    )?;
    assert!(reaped.status.success());
    assert!(reaped.input_problem.is_none());
    assert_eq!(appear(&root.path().join("eof"))?, "eof");
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "helper for owner_sigkill_before_start_never_execs_provider"]
fn sigkill_before_start_fixture() -> Result<()> {
    let root = std::env::var_os("ERLKONIG_HOSTED_SIGKILL_FIXTURE").context("fixture path")?;
    let process = fixture(Path::new(&root))?;
    let group = cgroup(process.child.id())?;
    fs::write(
        Path::new(&root).join("prepared"),
        group.to_str().context("scope path")?,
    )?;
    loop {
        thread::park();
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs scratch Linux user systemd and cgroup v2"]
fn owner_sigkill_before_start_never_execs_provider() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut owner = Command::new(std::env::current_exe()?)
        .args(["sigkill_before_start_fixture", "--ignored"])
        .env("ERLKONIG_HOSTED_SIGKILL_FIXTURE", root.path())
        .stdout(Stdio::null())
        .spawn()?;
    let prepared = appear(&root.path().join("prepared"));
    owner.kill()?;
    assert_eq!(owner.wait()?.signal(), Some(libc::SIGKILL));
    let prepared_group = PathBuf::from(prepared?);
    let deadline = Instant::now() + Duration::from_secs(5);
    while prepared_group.exists() {
        ensure!(Instant::now() < deadline, "unstarted scope did not drain");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!root.path().join("leader").exists());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs the real Agy binary and a scratch Gemini endpoint in an isolated network namespace"]
fn direct_native_agy_two_turns() -> Result<()> {
    let provider = std::env::var_os("ERLKONIG_HOSTED_NATIVE_AGY").context("scratch Agy path")?;
    let home = std::env::var_os("HOME").context("scratch Agy home")?;
    let evidence = PathBuf::from(
        std::env::var_os("ERLKONIG_HOSTED_AGY_EVIDENCE").context("scratch evidence path")?,
    );
    let scope = format!("erlkonig-hosted-real-agy-test-{}.scope", std::process::id());
    let report = evidence.join("provider.jsonl");
    let mut process = Process::prepare(&scope, "512M", |command| {
        command
            .arg(&provider)
            .args([
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--disable-slash-commands",
            ])
            .stdout(File::create(&report)?)
            .stderr(File::create(evidence.join("provider.stderr"))?);
        Ok(())
    })?;
    let mut input = process.stdin().context("native provider stdin")?;
    process.start()?;
    let mut conversation = None;
    for (index, marker) in [
        "RUST_SCOPE_ACTUAL_AGY_INPUT_ONE",
        "RUST_SCOPE_ACTUAL_AGY_INPUT_TWO",
    ]
    .into_iter()
    .enumerate()
    {
        let event = serde_json::json!({"event":"user", "message":{"content":marker}});
        writeln!(input, "{event}")?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let records = fs::read_to_string(&report)?;
            let result = records
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|value| value["event"] == "result")
                .nth(index);
            if let Some(result) = result {
                let result = &result["result"];
                assert_eq!(result["status"], "SUCCESS", "{result}");
                assert_eq!(result["num_turns"].as_u64(), Some(index as u64 + 1));
                let session = result["conversation_id"]
                    .as_str()
                    .context("Agy conversation")?;
                assert!(!session.is_empty());
                if let Some(first) = &conversation {
                    assert_eq!(first, session);
                } else {
                    conversation = Some(session.to_owned());
                }
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "native Agy did not answer the synthetic turn"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    let pid = process.id();
    assert_eq!(
        fs::read_link(format!("/proc/{pid}/exe"))?,
        PathBuf::from(provider)
    );
    let status = fs::read_to_string(format!("/proc/{pid}/status"))?;
    let parent = status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:\t"))
        .context("native provider parent")?
        .parse::<u32>()?;
    assert_eq!(parent, std::process::id());
    let group = cgroup(pid)?;
    assert_eq!(
        fs::read_to_string(group.join("memory.max"))?.trim(),
        "536870912"
    );
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(8);
    while process.try_wait()?.is_none() {
        ensure!(Instant::now() < deadline, "Agy did not close on stdin EOF");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(process.drain()?.success());
    assert!(!process.populated()?);
    let conversation = conversation.context("missing Agy conversation")?;
    let transcript = PathBuf::from(home)
        .join(".gemini/antigravity-cli/brain")
        .join(&conversation)
        .join(".system_generated/logs/transcript_full.jsonl");
    let records = fs::read_to_string(transcript)?;
    let inputs = records
        .lines()
        .map(serde_json::from_str::<serde_json::Value>)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|record| record["type"] == "USER_INPUT")
        .collect::<Vec<_>>();
    assert_eq!(inputs.len(), 2);
    assert!(
        inputs[0]["content"]
            .as_str()
            .is_some_and(|text| text.contains("RUST_SCOPE_ACTUAL_AGY_INPUT_ONE"))
    );
    assert!(
        inputs[1]["content"]
            .as_str()
            .is_some_and(|text| text.contains("RUST_SCOPE_ACTUAL_AGY_INPUT_TWO"))
    );
    println!(
        "node owner {parent}, real child {pid}, conversation {conversation}, two synthetic turns, exit 0, cgroup drained"
    );
    Ok(())
}

#[test]
#[ignore = "needs scratch Linux user systemd and cgroup v2"]
fn owner_stop_joins_an_idle_producer_before_settlement() -> Result<()> {
    let scope = format!(
        "erlkonig-hosted-idle-feed-test-{}.scope",
        std::process::id()
    );
    let mut process = Process::prepare(&scope, "64M", |command| {
        command.args(["/bin/bash", "-c", "cat >/dev/null"]);
        Ok(())
    })?;
    process.start()?;
    let stop = Arc::new(OnceLock::new());
    let gave_up_input = Arc::new(AtomicBool::new(false));
    let stop_worker = stop.clone();
    let closed = gave_up_input.clone();
    let (ready, waiting) = std::sync::mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        supervise(
            process,
            &stop_worker,
            Duration::from_secs(2),
            |_, fence| {
                ready.send(())?;
                while !fence.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(10));
                }
                closed.store(true, Ordering::Release);
                Ok(())
            },
            || panic!("ordinary cancellation"),
            || panic!("the provider accepted EOF"),
        )
    });
    let ready = waiting.recv_timeout(Duration::from_secs(5));
    let _ = stop.set(Stop::Cancelled);
    let end = worker
        .join()
        .map_err(|_| anyhow::anyhow!("scope worker panicked"))??;
    ready?;
    assert!(end.status.success());
    assert!(end.input_problem.is_none());
    assert!(gave_up_input.load(Ordering::Acquire));
    Ok(())
}

#[test]
#[ignore = "needs scratch Linux user systemd and cgroup v2"]
fn outlived_input_is_recorded_before_terminating_the_child() -> Result<()> {
    let root = tempfile::tempdir()?;
    let scope = format!("erlkonig-hosted-outlived-test-{}.scope", std::process::id());
    let note = root.path().join("recorded");
    let mut process = Process::prepare(&scope, "64M", |command| {
        command
            .args([
                "/bin/bash",
                "-c",
                r#"trap '[[ -f "$1" ]] && exit 42; exit 78' TERM; cat; while :; do /bin/sleep .02; done"#,
                "stub",
            ])
            .arg(&note);
        Ok(())
    })?;
    process.start()?;
    let reaped = supervise(
        process,
        &OnceLock::new(),
        Duration::from_millis(300),
        |_, _| Ok(()),
        || panic!("input ended without a shutdown request"),
        || Ok(fs::write(&note, b"input closed")?),
    )?;
    assert_eq!(reaped.status.code(), Some(42));
    assert!(reaped.input_problem.is_none());
    Ok(())
}

// Direct Unix process-group supervision tests (the macOS backend, exercised
// natively without systemd or cgroup v2 on every Unix host).
const PGROUP_STUB: &str = r#"
root=$1
printf '%s\n' "$$" >"$root/leader"
/bin/sh -c '
    printf "%s\n" "$$" >"$1/helper"
    exec /bin/sleep 120
' helper "$root" </dev/null >/dev/null 2>&1 &
IFS= read -r frame
printf '%s\n' "$frame" >"$root/frame"
exit 0
"#;

fn pgroup_fixture(root: &Path) -> Result<Process> {
    static SERIAL: AtomicU32 = AtomicU32::new(0);
    let scope = format!(
        "erlkonig-pgroup-test-{}-{}.scope",
        std::process::id(),
        SERIAL.fetch_add(1, Ordering::Relaxed)
    );
    Process::prepare_process_group(&scope, |command| {
        command.args(["/bin/sh", "-c", PGROUP_STUB, "stub"]).arg(root);
        Ok(())
    })
}

#[test]
fn process_group_direct_child_input_exit_and_drain() -> Result<()> {
    // The host can have many files open when it starts a provider.
    let _open: Vec<_> = (0..12).map(|_| std::fs::File::open("/dev/null")).collect::<std::io::Result<_>>()?;
    let root = tempfile::tempdir()?;
    let mut process = pgroup_fixture(root.path())?;
    assert!(
        !root.path().join("leader").exists(),
        "provider must not exec before start()"
    );
    let mut input = process.stdin().context("pgroup stdin")?;
    process.start()?;
    let leader = appear(&root.path().join("leader"))?.parse::<u32>()?;
    let helper = appear(&root.path().join("helper"))?.parse::<u32>()?;
    assert_eq!(leader, process.id());
    writeln!(input, "hello-pgroup")?;
    drop(input);
    assert_eq!(appear(&root.path().join("frame"))?, "hello-pgroup");
    assert_eq!(process.oom_killed()?, None);
    let status = process.drain()?;
    assert!(status.success(), "unexpected exit status: {status:?}");
    assert!(!process.populated()?);
    assert!(exited(leader)?);
    assert!(exited(helper)?);
    Ok(())
}

#[test]
fn process_group_shutdown_records_only_live_child_before_closing_input() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut process = Process::prepare_process_group("pgroup-shutdown-test", |command| {
        command
            .args([
                "/bin/sh",
                "-c",
                r#"printf '%s\n' "$$" >"$1/live"; trap 'exit 0' TERM; /bin/cat >/dev/null"#,
                "stub",
            ])
            .arg(root.path());
        Ok(())
    })?;
    process.start()?;
    let _ = appear(&root.path().join("live"))?;
    let stop = OnceLock::from(Stop::Shutdown);
    let recorded = AtomicBool::new(false);
    let reaped = supervise(
        process,
        &stop,
        Duration::from_secs(2),
        |_, fence| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !fence.load(Ordering::Acquire) {
                ensure!(Instant::now() < deadline, "pgroup input never fenced");
                thread::sleep(Duration::from_millis(5));
            }
            assert!(recorded.load(Ordering::Acquire));
            Ok(())
        },
        || assert!(!recorded.swap(true, Ordering::Release)),
        || panic!("child should exit cleanly when stdin closes"),
    )?;
    assert!(recorded.load(Ordering::Acquire));
    assert!(reaped.status.success());
    assert!(reaped.input_problem.is_none());
    Ok(())
}

#[test]
#[ignore = "helper for process_group_sigkill_owner_fences_provider_and_child_in_group"]
fn pgroup_sigkill_owner_fixture() -> Result<()> {
    let root = std::env::var_os("ERLKONIG_PGROUP_SIGKILL_FIXTURE").context("fixture path")?;
    let mut process = pgroup_fixture(Path::new(&root))?;
    let _input = process.stdin().context("pgroup stdin")?;
    process.start()?;
    loop {
        thread::park();
    }
}

#[test]
fn process_group_sigkill_owner_fences_provider_and_child_in_group() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut owner = Command::new(std::env::current_exe()?)
        .args([
            "runtime::placement::hosted::process::tests::pgroup_sigkill_owner_fixture",
            "--exact",
            "--ignored",
        ])
        .env("ERLKONIG_PGROUP_SIGKILL_FIXTURE", root.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let pids = (|| -> Result<(u32, u32)> {
        let leader = appear(&root.path().join("leader"))?.parse::<u32>()?;
        let helper = appear(&root.path().join("helper"))?.parse::<u32>()?;
        Ok((leader, helper))
    })();
    owner.kill()?;
    assert_eq!(owner.wait()?.signal(), Some(libc::SIGKILL));
    let (leader, helper) = pids?;
    let deadline = Instant::now() + Duration::from_secs(6);
    while !exited(leader)? || !exited(helper)? {
        ensure!(
            Instant::now() < deadline,
            "dead owner left pgroup processes alive: leader={leader} helper={helper}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

#[test]
#[ignore = "helper for process_group_sigkill_before_start_never_execs_provider"]
fn pgroup_sigkill_before_start_fixture() -> Result<()> {
    let root = std::env::var_os("ERLKONIG_PGROUP_SIGKILL_FIXTURE").context("fixture path")?;
    let process = pgroup_fixture(Path::new(&root))?;
    fs::write(Path::new(&root).join("prepared"), process.id().to_string())?;
    loop {
        thread::park();
    }
}

#[test]
fn process_group_sigkill_before_start_never_execs_provider() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut owner = Command::new(std::env::current_exe()?)
        .args([
            "runtime::placement::hosted::process::tests::pgroup_sigkill_before_start_fixture",
            "--exact",
            "--ignored",
        ])
        .env("ERLKONIG_PGROUP_SIGKILL_FIXTURE", root.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let pid = appear(&root.path().join("prepared"))?.parse::<u32>()?;
    owner.kill()?;
    assert_eq!(owner.wait()?.signal(), Some(libc::SIGKILL));
    let deadline = Instant::now() + Duration::from_secs(5);
    while !exited(pid)? {
        ensure!(
            Instant::now() < deadline,
            "unstarted pgroup shell {pid} did not exit"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !root.path().join("leader").exists(),
        "provider exec'd despite owner SIGKILL before start()"
    );
    Ok(())
}
