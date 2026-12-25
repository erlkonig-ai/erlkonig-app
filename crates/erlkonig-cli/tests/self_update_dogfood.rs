//! End-to-end single-machine self-update dogfooding test against the real
//! compiled `erlkonig` executable (`serve`, `update`, and `call`) over a real
//! disposable `self.pile`, ML-DSA-44 signed manifests, and an offline local
//! workspace with zero peers or external swap scripts.

use erlkonig_core::{
    config::Bootstrap,
    init,
    node_store::{NodeSettings, NodeStore},
    paths::ensure_private_dir,
    self_update::{
        UpdateManifest, hash_artifact_tree,
    },
};
use serde_json::Value;
use std::{
    collections::BTreeSet,
    fs,
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "{prefix}-{}-{nanos}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct OwnerGuard {
    pid: Option<u32>,
}

impl OwnerGuard {
    fn new(pid: u32) -> Self {
        Self { pid: Some(pid) }
    }

    fn set(&mut self, pid: u32) {
        self.pid = Some(pid);
    }

    fn stop_clean(&mut self, timeout: Duration) {
        let Some(pid) = self.pid.take() else {
            return;
        };
        stop_pid(pid, timeout);
    }
}

impl Drop for OwnerGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.pid.take() {
            stop_pid(pid, Duration::from_secs(15));
        }
    }
}

fn is_pid_alive(pid: u32) -> bool {
    let mut status: libc::c_int = 0;
    let waited = unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
    if waited == pid as libc::pid_t {
        return false;
    }
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

fn stop_pid(pid: u32, timeout: Duration) {
    if pid <= 1 || !is_pid_alive(pid) {
        return;
    }
    let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
    let deadline = Instant::now() + timeout;
    while is_pid_alive(pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(50));
    }
    if is_pid_alive(pid) {
        let _ = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        let kill_deadline = Instant::now() + Duration::from_secs(3);
        while is_pid_alive(pid) && Instant::now() < kill_deadline {
            thread::sleep(Duration::from_millis(25));
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn pick_free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

fn build_bundle(dir: &Path, bin_src: Option<&Path>, version_marker: &str) {
    let bin_dir = dir.join("bin");
    let res_dir = dir.join("Resources");
    fs::create_dir_all(&bin_dir).unwrap();
    fs::create_dir_all(&res_dir).unwrap();
    let entry = bin_dir.join("erlkonig");
    match bin_src {
        Some(src) => {
            fs::copy(src, &entry).expect("copy real erlkonig binary into bundle");
        }
        None => {
            fs::write(&entry, "#!/bin/sh\nexit 42\n").expect("write crashing stub");
        }
    }
    let mut perms = fs::metadata(&entry).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&entry, perms).unwrap();
    fs::write(res_dir.join("version.txt"), version_marker).unwrap();
}

fn run_isolated(bin: &Path, home: &Path, xdg: &Path, args: &[&str]) -> Output {
    Command::new(bin)
        .args(args)
        .env("HOME", home)
        .env("XDG_DATA_HOME", xdg)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|e| panic!("failed to execute {} {:?}: {e}", bin.display(), args))
}

fn run_ok(bin: &Path, home: &Path, xdg: &Path, args: &[&str]) -> String {
    let out = run_isolated(bin, home, xdg, args);
    assert!(
        out.status.success(),
        "command failed ({:?}): {} {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        bin.display(),
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn inspect_owner(bin: &Path, home: &Path, xdg: &Path, data_dir: &Path, url: &str) -> Result<Value, String> {
    let data_s = data_dir.to_str().unwrap();
    let out = run_isolated(
        bin,
        home,
        xdg,
        &["call", "config_inspect", "--data-dir", data_s, "--url", url],
    );
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(text.trim()).map_err(|e| format!("parse config_inspect JSON: {e}: {text}"))
}

fn wait_owner_ready(bin: &Path, home: &Path, xdg: &Path, data_dir: &Path, url: &str, timeout: Duration) -> Value {
    let deadline = Instant::now() + timeout;
    let mut last_err = String::new();
    while Instant::now() < deadline {
        match inspect_owner(bin, home, xdg, data_dir, url) {
            Ok(doc)
                if doc["runtime"]["services"].as_str() == Some("running")
                    && doc["runtime"]["sync_running"].as_bool() == Some(true)
                    && doc["owner_pid"].as_u64().is_some() =>
            {
                return doc;
            }
            Ok(doc) => {
                last_err = format!("not yet running: {}", doc["runtime"]);
            }
            Err(err) => {
                last_err = err;
            }
        }
        thread::sleep(Duration::from_millis(150));
    }
    panic!("owner did not become ready at {url} within {timeout:?}: {last_err}");
}

#[test]
fn real_binary_single_machine_self_update_rollback_recovery_and_upgrade() {
    let real_erlkonig = PathBuf::from(env!("CARGO_BIN_EXE_erlkonig"));
    let tmp = TempDirGuard::new("erlkonig-su-dogfood");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    let data_dir = tmp.path().join("data");
    let state_dir = data_dir.join("self-update");
    let custody_dir = home.join(".local/share/triblespace/custody");
    fs::create_dir_all(&custody_dir).unwrap();
    fs::create_dir_all(&xdg).unwrap();
    ensure_private_dir(&data_dir).unwrap();

    // Seed an isolated offline single-machine pile with a dedicated free loopback port
    // and maintenance_enabled = false (exercising the real settings-aware health check).
    let port = pick_free_port();
    let url = format!("http://127.0.0.1:{port}/");
    let bootstrap = Bootstrap::new(&custody_dir);
    init::prepare(&bootstrap).expect("prepare isolated disposable pile & key");
    {
        let mut store =
            NodeStore::open_node(&bootstrap.pile, &bootstrap.key).expect("open disposable NodeStore");
        let view = store.config().expect("read initial config");
        let settings = NodeSettings {
            mcp_port: port,
            maintenance_enabled: false,
            relays: Some(BTreeSet::new()),
            mesh_seeds: BTreeSet::new(),
        };
        store
            .put_settings(&view, &settings)
            .expect("save offline dogfood settings");
        let view2 = store.config().expect("read updated config");
        store
            .create_workspace(&view2, "Dogfood")
            .expect("create Dogfood workspace");
        store.close().expect("close disposable NodeStore");
    }

    // Build three real bundles on the same filesystem:
    // - installed.bundle (v1, real erlkonig binary)
    // - v2-good.bundle   (v2, real erlkonig binary with distinct bundle digest)
    // - v2-bad.bundle    (signed crashing candidate exiting 42 immediately)
    let installed = tmp.path().join("installed.bundle");
    let v1_backup_copy = tmp.path().join("v1-ref.bundle");
    let v2_good = tmp.path().join("v2-good.bundle");
    let v2_bad = tmp.path().join("v2-bad.bundle");
    build_bundle(&installed, Some(&real_erlkonig), "0.1.0-dogfood");
    build_bundle(&v1_backup_copy, Some(&real_erlkonig), "0.1.0-dogfood");
    build_bundle(&v2_good, Some(&real_erlkonig), "0.2.0-dogfood");
    build_bundle(&v2_bad, None, "0.2.0-bad");

    let trusted_seed = tmp.path().join("trusted.seed");
    let untrusted_seed = tmp.path().join("untrusted.seed");
    fs::write(&trusted_seed, "11".repeat(32)).unwrap();
    fs::write(&untrusted_seed, "22".repeat(32)).unwrap();

    let v2_good_manifest = tmp.path().join("v2-good.manifest.toml");
    let v2_untrusted_manifest = tmp.path().join("v2-untrusted.manifest.toml");
    let v2_bad_manifest = tmp.path().join("v2-bad.manifest.toml");

    run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "sign",
            "--artifact",
            v2_good.to_str().unwrap(),
            "--version",
            "0.2.0-dogfood",
            "--entrypoint",
            "bin/erlkonig",
            "--seed-file",
            trusted_seed.to_str().unwrap(),
            "--out",
            v2_good_manifest.to_str().unwrap(),
        ],
    );
    let parsed_good =
        UpdateManifest::parse_toml(&fs::read_to_string(&v2_good_manifest).unwrap()).unwrap();
    let trusted_pub_hex = parsed_good.public_key.clone();
    let v2_good_blake3 = parsed_good.artifact_blake3.clone();

    run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "sign",
            "--artifact",
            v2_good.to_str().unwrap(),
            "--version",
            "0.2.0-untrusted",
            "--entrypoint",
            "bin/erlkonig",
            "--seed-file",
            untrusted_seed.to_str().unwrap(),
            "--out",
            v2_untrusted_manifest.to_str().unwrap(),
        ],
    );
    run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "sign",
            "--artifact",
            v2_bad.to_str().unwrap(),
            "--version",
            "0.2.0-bad",
            "--entrypoint",
            "bin/erlkonig",
            "--seed-file",
            trusted_seed.to_str().unwrap(),
            "--out",
            v2_bad_manifest.to_str().unwrap(),
        ],
    );

    // Launch real v1 `erlkonig serve` owner.
    let v1_child = Command::new(installed.join("bin/erlkonig"))
        .args(["serve", "--data-dir", data_dir.to_str().unwrap()])
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn initial real v1 erlkonig serve");
    let v1_pid = v1_child.id();
    let mut owner = OwnerGuard::new(v1_pid);
    // Reap v1_child on a background thread once apply drains it so v1 doesn't linger as a zombie
    // inside this test process while apply waits for v1 to exit.
    let v1_reaper = thread::spawn(move || {
        let mut child = v1_child;
        let _ = child.wait();
    });

    let before_doc = wait_owner_ready(
        &real_erlkonig,
        &home,
        &xdg,
        &data_dir,
        &url,
        Duration::from_secs(30),
    );
    let node_id = before_doc["node_id"].as_str().unwrap().to_owned();
    assert_eq!(before_doc["owner_pid"].as_u64(), Some(v1_pid as u64));
    assert_eq!(
        before_doc["settings"]["maintenance_enabled"].as_bool(),
        Some(false)
    );
    assert_eq!(
        before_doc["runtime"]["maintenance_running"].as_bool(),
        Some(false)
    );

    // Create a real pre-update Goal in the Dogfood workspace via `erlkonig call`.
    let add_out = run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "call",
            "goals_add",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--url",
            &url,
            "--workspace",
            "Dogfood",
            "--json",
            r#"{"title":"Preserve across single-machine self-update"}"#,
        ],
    );
    assert!(
        add_out.contains("Preserve across single-machine self-update")
            || add_out.contains("Goal")
            || add_out.contains("Added"),
        "unexpected goals_add output: {add_out}"
    );

    let data_s = data_dir.to_str().unwrap();
    let state_s = state_dir.to_str().unwrap();
    let installed_s = installed.to_str().unwrap();

    // 1. Untrusted build must be refused BEFORE draining v1.
    let untrusted_out = run_isolated(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "apply",
            "--installed",
            installed_s,
            "--old-entrypoint",
            "bin/erlkonig",
            "--artifact",
            v2_good.to_str().unwrap(),
            "--manifest",
            v2_untrusted_manifest.to_str().unwrap(),
            "--trust-key",
            &trusted_pub_hex,
            "--state-dir",
            state_s,
            "--data-dir",
            data_s,
            "--url",
            &url,
            "--",
            "serve",
            "--data-dir",
            data_s,
        ],
    );
    assert!(!untrusted_out.status.success(), "untrusted apply must fail");
    let after_untrusted = inspect_owner(&real_erlkonig, &home, &xdg, &data_dir, &url).unwrap();
    assert_eq!(
        after_untrusted["owner_pid"].as_u64(),
        Some(v1_pid as u64),
        "untrusted refusal must never drain live owner"
    );
    assert_eq!(
        fs::read_to_string(installed.join("Resources/version.txt")).unwrap(),
        "0.1.0-dogfood"
    );

    // 2. Stage + Defer + Clear user deferral flow.
    run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "stage",
            "--state-dir",
            state_s,
            "--artifact",
            v2_good.to_str().unwrap(),
            "--manifest",
            v2_good_manifest.to_str().unwrap(),
            "--trust-key",
            &trusted_pub_hex,
        ],
    );
    run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "defer",
            "--state-dir",
            state_s,
            "--blake3",
            &v2_good_blake3,
            "--version",
            "0.2.0-dogfood",
        ],
    );
    let status_deferred = run_ok(&real_erlkonig, &home, &xdg, &["update", "status", "--state-dir", state_s]);
    assert!(status_deferred.contains("deferred: version=0.2.0-dogfood"));
    run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &["update", "defer", "--state-dir", state_s, "--clear"],
    );
    let status_cleared = run_ok(&real_erlkonig, &home, &xdg, &["update", "status", "--state-dir", state_s]);
    assert!(status_cleared.contains("deferred: none"));

    // 3. Signed crashing v2-bad -> automatic rollback + setsid owner + retry-loop suppression.
    let bad_out = run_isolated(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "apply",
            "--installed",
            installed_s,
            "--old-entrypoint",
            "bin/erlkonig",
            "--artifact",
            v2_bad.to_str().unwrap(),
            "--manifest",
            v2_bad_manifest.to_str().unwrap(),
            "--trust-key",
            &trusted_pub_hex,
            "--state-dir",
            state_s,
            "--data-dir",
            data_s,
            "--url",
            &url,
            "--",
            "serve",
            "--data-dir",
            data_s,
        ],
    );
    assert!(!bad_out.status.success(), "crashing v2 apply must report rollback failure");
    let bad_err = String::from_utf8_lossy(&bad_out.stderr);
    assert!(
        bad_err.contains("rolled back cleanly"),
        "expected rollback message, got: {bad_err}"
    );
    v1_reaper.join().expect("initial v1 must have exited cleanly");

    let after_rollback = inspect_owner(&real_erlkonig, &home, &xdg, &data_dir, &url).unwrap();
    let restored_pid = after_rollback["owner_pid"].as_u64().unwrap() as u32;
    owner.set(restored_pid);
    assert_ne!(restored_pid, v1_pid);
    assert_eq!(after_rollback["node_id"].as_str(), Some(node_id.as_str()));
    assert_eq!(
        unsafe { libc::getsid(restored_pid as libc::pid_t) },
        restored_pid as libc::pid_t,
        "restored owner must run in its own detached session (setsid)"
    );
    assert_eq!(
        fs::read_to_string(installed.join("Resources/version.txt")).unwrap(),
        "0.1.0-dogfood"
    );

    // Retry of v2-bad must be blocked immediately without draining restored v1.
    let retry_bad = run_isolated(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "apply",
            "--installed",
            installed_s,
            "--old-entrypoint",
            "bin/erlkonig",
            "--artifact",
            v2_bad.to_str().unwrap(),
            "--manifest",
            v2_bad_manifest.to_str().unwrap(),
            "--trust-key",
            &trusted_pub_hex,
            "--state-dir",
            state_s,
            "--data-dir",
            data_s,
            "--url",
            &url,
            "--",
            "serve",
            "--data-dir",
            data_s,
        ],
    );
    assert!(!retry_bad.status.success());
    let retry_err = String::from_utf8_lossy(&retry_bad.stderr);
    assert!(
        retry_err.contains("rejected"),
        "expected retry-loop suppression, got: {retry_err}"
    );
    let still_restored = inspect_owner(&real_erlkonig, &home, &xdg, &data_dir, &url).unwrap();
    assert_eq!(still_restored["owner_pid"].as_u64(), Some(restored_pid as u64));

    // 4. Interrupted-handover crash recovery (`erlkonig update recover`) with no terminal/network/peer.
    owner.stop_clean(Duration::from_secs(15));
    let old_blake3 = hex_encode(&hash_artifact_tree(&v1_backup_copy).unwrap());
    let bad_blake3 = hex_encode(&hash_artifact_tree(&v2_bad).unwrap());
    let exchange_dir = state_dir.join("exchange");
    ensure_private_dir(&exchange_dir).unwrap();
    let exchange_slot = exchange_dir.join("previous");
    let _ = fs::remove_dir_all(&exchange_slot);
    fs::rename(&installed, &exchange_slot).unwrap();
    build_bundle(&installed, None, "0.2.0-bad");
    let pending_toml = format!(
        "phase = \"swapped\"\ninstalled_path = {:?}\nexchange_path = {:?}\nold_entrypoint = \"bin/erlkonig\"\nentrypoint = \"bin/erlkonig\"\nold_blake3 = {:?}\nnew_blake3 = {:?}\nnew_version = \"0.2.0-interrupted\"\nexpected_node_id = {:?}\nrollback_compatible = true\nstarted_at_tai = \"2026-12-25T15:20:00 TAI\"\n",
        installed.to_string_lossy(),
        exchange_slot.to_string_lossy(),
        old_blake3,
        bad_blake3,
        node_id,
    );
    fs::write(state_dir.join("pending-handover.toml"), pending_toml).unwrap();

    let recover_out = run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "recover",
            "--state-dir",
            state_s,
            "--data-dir",
            data_s,
            "--url",
            &url,
            "--",
            "serve",
            "--data-dir",
            data_s,
        ],
    );
    assert!(
        recover_out.contains("recover: RestoredPrevious"),
        "unexpected recover output: {recover_out}"
    );
    let after_recover = inspect_owner(&real_erlkonig, &home, &xdg, &data_dir, &url).unwrap();
    let recovered_pid = after_recover["owner_pid"].as_u64().unwrap() as u32;
    owner.set(recovered_pid);
    assert_eq!(after_recover["node_id"].as_str(), Some(node_id.as_str()));
    assert_eq!(
        fs::read_to_string(installed.join("Resources/version.txt")).unwrap(),
        "0.1.0-dogfood"
    );
    assert!(!state_dir.join("pending-handover.toml").exists());

    // 5. Healthy v1 -> v2-good upgrade from the staged candidate.
    let staged_candidate = state_dir.join("staged/candidate");
    let staged_manifest = state_dir.join("staged/manifest.toml");
    assert!(staged_candidate.exists() && staged_manifest.exists());

    let upgrade_out = run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "apply",
            "--installed",
            installed_s,
            "--old-entrypoint",
            "bin/erlkonig",
            "--artifact",
            staged_candidate.to_str().unwrap(),
            "--manifest",
            staged_manifest.to_str().unwrap(),
            "--trust-key",
            &trusted_pub_hex,
            "--state-dir",
            state_s,
            "--data-dir",
            data_s,
            "--url",
            &url,
            "--",
            "serve",
            "--data-dir",
            data_s,
        ],
    );
    assert!(
        upgrade_out.contains("updated: version=0.2.0-dogfood"),
        "unexpected upgrade output: {upgrade_out}"
    );
    let after_upgrade = inspect_owner(&real_erlkonig, &home, &xdg, &data_dir, &url).unwrap();
    let v2_pid = after_upgrade["owner_pid"].as_u64().unwrap() as u32;
    owner.set(v2_pid);
    assert_ne!(v2_pid, recovered_pid);
    assert_eq!(after_upgrade["node_id"].as_str(), Some(node_id.as_str()));
    assert_eq!(
        unsafe { libc::getsid(v2_pid as libc::pid_t) },
        v2_pid as libc::pid_t,
        "upgraded owner must survive in its own detached session (setsid)"
    );
    assert_eq!(
        fs::read_to_string(installed.join("Resources/version.txt")).unwrap(),
        "0.2.0-dogfood"
    );
    assert!(
        !state_dir.join("staged").exists(),
        "successful apply must clear matching staged candidate"
    );
    let final_status = run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &["update", "status", "--state-dir", state_s],
    );
    assert!(final_status.contains("pending: none"));
    assert!(final_status.contains("last_update: version=0.2.0-dogfood"));

    // Confirm preserved pre-update Goal AND live post-update write on real v2 owner!
    let goals_after = run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "call",
            "goals_list",
            "--data-dir",
            data_s,
            "--url",
            &url,
            "--workspace",
            "Dogfood",
        ],
    );
    assert!(
        goals_after.contains("Preserve across single-machine self-update"),
        "pre-update Goal must survive rollback, crash recovery, and upgrade: {goals_after}"
    );
    let post_add = run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "call",
            "goals_add",
            "--data-dir",
            data_s,
            "--url",
            &url,
            "--workspace",
            "Dogfood",
            "--json",
            r#"{"title":"Created on v2 after self-update"}"#,
        ],
    );
    assert!(
        post_add.contains("Created on v2 after self-update")
            || post_add.contains("Goal")
            || post_add.contains("Added"),
        "post-update write must succeed on upgraded owner: {post_add}"
    );

    owner.stop_clean(Duration::from_secs(15));
    assert!(!is_pid_alive(v2_pid));
}


#[test]
fn ephemeral_port_self_update_and_rollback_discovers_live_endpoint() {
    let real_erlkonig = PathBuf::from(env!("CARGO_BIN_EXE_erlkonig"));
    let tmp = TempDirGuard::new("erlkonig-su-ephemeral");
    let home = tmp.path().join("home");
    let xdg = tmp.path().join("xdg");
    let data_dir = tmp.path().join("data");
    let state_dir = data_dir.join("self-update");
    let custody_dir = home.join(".local/share/triblespace/custody");
    fs::create_dir_all(&custody_dir).unwrap();
    fs::create_dir_all(&xdg).unwrap();
    ensure_private_dir(&data_dir).unwrap();

    // Seed an isolated single-machine pile with mcp_port = 0 (default desktop ephemeral port).
    let bootstrap = Bootstrap::new(&custody_dir);
    init::prepare(&bootstrap).expect("prepare isolated disposable pile & key");
    {
        let mut store =
            NodeStore::open_node(&bootstrap.pile, &bootstrap.key).expect("open disposable NodeStore");
        let view = store.config().expect("read initial config");
        let settings = NodeSettings {
            mcp_port: 0,
            maintenance_enabled: false,
            relays: Some(BTreeSet::new()),
            mesh_seeds: BTreeSet::new(),
        };
        store
            .put_settings(&view, &settings)
            .expect("save ephemeral-port settings");
        let view2 = store.config().expect("read updated config");
        store
            .create_workspace(&view2, "EphemeralDogfood")
            .expect("create EphemeralDogfood workspace");
        store.close().expect("close disposable NodeStore");
    }

    let installed = tmp.path().join("installed.bundle");
    let v2_good = tmp.path().join("v2-good.bundle");
    let v2_bad = tmp.path().join("v2-bad.bundle");
    build_bundle(&installed, Some(&real_erlkonig), "0.1.0-ephemeral");
    build_bundle(&v2_good, Some(&real_erlkonig), "0.2.0-ephemeral");
    build_bundle(&v2_bad, None, "0.2.0-ephemeral-bad");

    let trusted_seed = tmp.path().join("trusted.seed");
    fs::write(&trusted_seed, "33".repeat(32)).unwrap();
    let v2_good_manifest = tmp.path().join("v2-good.manifest.toml");
    let v2_bad_manifest = tmp.path().join("v2-bad.manifest.toml");

    run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "sign",
            "--artifact",
            v2_good.to_str().unwrap(),
            "--version",
            "0.2.0-ephemeral",
            "--entrypoint",
            "bin/erlkonig",
            "--seed-file",
            trusted_seed.to_str().unwrap(),
            "--out",
            v2_good_manifest.to_str().unwrap(),
        ],
    );
    let parsed_good =
        UpdateManifest::parse_toml(&fs::read_to_string(&v2_good_manifest).unwrap()).unwrap();
    let trusted_pub_hex = parsed_good.public_key.clone();

    run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "sign",
            "--artifact",
            v2_bad.to_str().unwrap(),
            "--version",
            "0.2.0-ephemeral-bad",
            "--entrypoint",
            "bin/erlkonig",
            "--seed-file",
            trusted_seed.to_str().unwrap(),
            "--out",
            v2_bad_manifest.to_str().unwrap(),
        ],
    );

    let data_s = data_dir.to_str().unwrap();
    let state_s = state_dir.to_str().unwrap();
    let installed_s = installed.to_str().unwrap();
    let endpoint_path = data_dir.join("mcp.url");

    // Start v1 on ephemeral port (mcp_port == 0) and wait for Runtime to publish mcp.url.
    let v1_bin = installed.join("bin/erlkonig");
    let v1_child = Command::new(&v1_bin)
        .args(["serve", "--data-dir", data_s])
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &xdg)
        .env_remove("TRIBLESPACE_PILE")
        .env_remove("TRIBLESPACE_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ephemeral v1 owner");
    let v1_pid = v1_child.id();
    let mut owner = OwnerGuard::new(v1_pid);
    let v1_reaper = thread::spawn(move || {
        let mut child = v1_child;
        let _ = child.wait();
    });

    let wait_endpoint = || -> String {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Some(url) = erlkonig_core::paths::read_loopback_endpoint(&endpoint_path) {
                return url;
            }
            thread::sleep(Duration::from_millis(100));
        }
        panic!("timed out waiting for live mcp.url at {}", endpoint_path.display());
    };

    let url1 = wait_endpoint();
    let snap1 = wait_owner_ready(
        &real_erlkonig,
        &home,
        &xdg,
        &data_dir,
        &url1,
        Duration::from_secs(45),
    );
    assert_eq!(snap1["owner_pid"].as_u64(), Some(v1_pid as u64));

    // Write a live Goal before updating.
    let _ = run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "call",
            "goals_add",
            "--data-dir",
            data_s,
            "--url",
            &url1,
            "--workspace",
            "EphemeralDogfood",
            "--json",
            r#"{"title":"Survive ephemeral-port self-update"}"#,
        ],
    );

    // 1. Signed crashing v2: pass ONLY stale url1 -> automatic rollback restarts v1 on a NEW
    //    ephemeral port, discovered automatically via mcp.url!
    let out_bad = run_isolated(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "apply",
            "--artifact",
            v2_bad.to_str().unwrap(),
            "--manifest",
            v2_bad_manifest.to_str().unwrap(),
            "--installed",
            installed_s,
            "--old-entrypoint",
            "bin/erlkonig",
            "--state-dir",
            state_s,
            "--trust-key",
            &trusted_pub_hex,
            "--data-dir",
            data_s,
            "--url",
            &url1,
            "--",
            "serve",
            "--data-dir",
            data_s,
        ],
    );
    let _ = v1_reaper.join();
    assert!(
        !out_bad.status.success(),
        "crashing v2 apply must exit non-zero after automatic rollback"
    );
    let bad_err = String::from_utf8_lossy(&out_bad.stderr);
    assert!(
        bad_err.contains("rolled back cleanly"),
        "expected automatic rollback message: {bad_err}"
    );
    let url_after_rollback = erlkonig_core::paths::read_loopback_endpoint(&endpoint_path)
        .expect("mcp.url must be published by rolled-back v1");
    let snap_rb = wait_owner_ready(
        &real_erlkonig,
        &home,
        &xdg,
        &data_dir,
        &url_after_rollback,
        Duration::from_secs(30),
    );
    let rb_pid = snap_rb["owner_pid"].as_u64().unwrap() as u32;
    owner.set(rb_pid);
    assert_ne!(rb_pid, v1_pid);

    // 2. Signed healthy v2: OMIT --url completely (discovering live mcp.url before and after
    //    restart onto another fresh ephemeral port!).
    let out_good = run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "update",
            "apply",
            "--artifact",
            v2_good.to_str().unwrap(),
            "--manifest",
            v2_good_manifest.to_str().unwrap(),
            "--installed",
            installed_s,
            "--old-entrypoint",
            "bin/erlkonig",
            "--state-dir",
            state_s,
            "--trust-key",
            &trusted_pub_hex,
            "--data-dir",
            data_s,
            "--",
            "serve",
            "--data-dir",
            data_s,
        ],
    );
    assert!(
        out_good.contains("updated: version=0.2.0-ephemeral"),
        "expected healthy ephemeral upgrade: {out_good}"
    );
    let url_v2 = erlkonig_core::paths::read_loopback_endpoint(&endpoint_path)
        .expect("mcp.url must be published by upgraded v2");
    let snap_v2 = wait_owner_ready(
        &real_erlkonig,
        &home,
        &xdg,
        &data_dir,
        &url_v2,
        Duration::from_secs(30),
    );
    let v2_pid = snap_v2["owner_pid"].as_u64().unwrap() as u32;
    owner.set(v2_pid);
    assert_ne!(v2_pid, rb_pid);
    assert_eq!(snap_v2["node_id"], snap1["node_id"]);

    let goals_after = run_ok(
        &real_erlkonig,
        &home,
        &xdg,
        &[
            "call",
            "goals_list",
            "--data-dir",
            data_s,
            "--url",
            &url_v2,
            "--workspace",
            "EphemeralDogfood",
        ],
    );
    assert!(
        goals_after.contains("Survive ephemeral-port self-update"),
        "Goal must survive ephemeral-port rollback and upgrade: {goals_after}"
    );

    owner.stop_clean(Duration::from_secs(15));
    assert!(!is_pid_alive(v2_pid));
    assert!(
        !endpoint_path.exists(),
        "clean Runtime::finish must remove mcp.url"
    );
}
