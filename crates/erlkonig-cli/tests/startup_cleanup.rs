//! Real `erlkonig serve` subprocess checks on a synthetic isolated node.
//! Any startup failure before `Runtime` exists must close the node pile
//! explicitly before releasing the owner lock, leaving the pile reopenable.

use erlkonig_core::{
    config::Bootstrap,
    init,
    node_store::{NodeSettings, NodeStore},
};
use std::fs::{self, OpenOptions};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Scratch directory removed on drop, including on failure.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open_store(node: &Path) -> NodeStore {
    let bootstrap = Bootstrap::new(node);
    NodeStore::open(&bootstrap.pile, init::prepare(&bootstrap).unwrap()).unwrap()
}

fn prepare_synthetic_node(
    prefix: &str,
    mcp_port: u16,
) -> (Scratch, PathBuf, PathBuf, PathBuf, Vec<u8>, String) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let scratch = Scratch(
        Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{prefix}-{}-{nanos}", std::process::id())),
    );
    let home = scratch.0.join("home");
    let tmp = scratch.0.join("tmp");
    let data = scratch.0.join("data");
    let node = home.join(".local/share/triblespace/custody");
    for dir in [&home, &tmp, &data, &node] {
        fs::create_dir_all(dir).unwrap();
    }
    let bootstrap = Bootstrap::new(&node);
    let signer = init::prepare(&bootstrap).unwrap();
    let public: String = signer
        .verifying_key()
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut store = open_store(&node);
    let view = store.config().unwrap();
    store
        .put_settings(
            &view,
            &NodeSettings {
                mcp_port,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
    store.close().unwrap();
    let before = fs::read(&bootstrap.pile).unwrap();
    (scratch, home, data, node, before, public)
}

fn run_serve(root: &Path, home: &Path, data: &Path) -> (ExitStatus, String) {
    run_serve_until(root, home, data, None)
}

fn run_serve_until(
    root: &Path,
    home: &Path,
    data: &Path,
    mut stop: Option<i32>,
) -> (ExitStatus, String) {
    let log = root.join("serve.stderr");
    let mut child = Command::new(env!("CARGO_BIN_EXE_erlkonig"))
        .args(["serve", "--data-dir"])
        .arg(data)
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", root.join("tmp"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let limit = Instant::now() + Duration::from_secs(60);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if stop.is_some()
            && fs::read_to_string(&log)
                .unwrap()
                .contains("Local endpoint:")
        {
            // SAFETY: this is our own unreaped child. Send just once.
            assert_eq!(
                unsafe { libc::kill(child.id() as i32, stop.take().unwrap()) },
                0
            );
        }
        if Instant::now() > limit {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "serve did not exit within 60 s:\n{}",
                fs::read_to_string(&log).unwrap()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(stop.is_none(), "serve exited before the requested stop");
    let stderr = fs::read_to_string(&log).unwrap();
    (status, stderr)
}

#[cfg(target_os = "linux")]
#[test]
fn foreground_stop_signals_drain_the_node() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGUSR1] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (scratch, home, data, _, _, _) = prepare_synthetic_node("clean-stop", port);
        drop(listener);
        let (status, stderr) = run_serve_until(&scratch.0, &home, &data, Some(signal));
        assert!(stderr.contains("Local endpoint:"), "{stderr}");
        assert!(status.success(), "signal {signal}: {status}, {stderr}");
        assert!(
            !stderr.contains("dropped without calling close()"),
            "{stderr}"
        );
    }
}

#[test]
fn bind_refusal_closes_the_node_pile_before_releasing_the_owner_lock() {
    let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = held.local_addr().unwrap().port();
    let (scratch, home, data, node, before, _public) = prepare_synthetic_node("bind-refusal", port);

    let (status, stderr) = run_serve(&scratch.0, &home, &data);
    eprintln!("serve {status}, stderr:\n{stderr}");

    assert_eq!(status.code(), Some(1));
    assert!(
        stderr.contains("cannot open the local authenticated MCP service"),
        "{stderr}"
    );
    assert!(!stderr.contains("Local endpoint:"), "{stderr}");
    assert!(
        !stderr.contains("dropped without calling close()"),
        "unclosed pile on bind refusal:\n{stderr}"
    );
    assert!(!stderr.contains("cleanup also failed"), "{stderr}");
    assert_eq!(
        fs::read(Bootstrap::new(&node).pile).unwrap(),
        before,
        "the refused start changed the pile"
    );

    // Owner lock is released and the next owner reopens the pile with unchanged settings.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(data.join("node.lock"))
        .unwrap();
    lock.try_lock().expect("owner lock was not released");
    let mut store = open_store(&node);
    assert_eq!(store.config().unwrap().settings().unwrap().mcp_port, port);
    store.close().unwrap();
    drop(lock);
    drop(held);
}

#[test]
fn mcp_token_failure_closes_the_node_pile_before_releasing_the_owner_lock() {
    let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = held.local_addr().unwrap().port();
    drop(held);
    let (scratch, home, data, node, before, _public) = prepare_synthetic_node("token-failure", port);

    // Place a directory at mcp.token so credentials::load_or_create fails
    // after NodeStore::from_pile succeeded and before Runtime exists.
    fs::create_dir(data.join("mcp.token")).unwrap();

    let (status, stderr) = run_serve(&scratch.0, &home, &data);
    eprintln!("serve {status}, stderr:\n{stderr}");

    assert_eq!(status.code(), Some(1));
    assert!(
        stderr.contains("MCP credential must be a regular private mode-0600 file"),
        "expected credential-specific failure:\n{stderr}"
    );
    assert!(!stderr.contains("Local endpoint:"), "{stderr}");
    assert!(
        !stderr.contains("dropped without calling close()"),
        "unclosed pile on mcp.token failure:\n{stderr}"
    );
    assert!(!stderr.contains("cleanup also failed"), "{stderr}");
    assert_eq!(
        fs::read(Bootstrap::new(&node).pile).unwrap(),
        before,
        "the refused start changed the pile"
    );

    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(data.join("node.lock"))
        .unwrap();
    lock.try_lock().expect("owner lock was not released");
    let mut store = open_store(&node);
    assert_eq!(store.config().unwrap().settings().unwrap().mcp_port, port);
    store.close().unwrap();
    drop(lock);
}

#[test]
fn inspect_node_closes_read_only_pile_cleanly() {
    let held = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = held.local_addr().unwrap().port();
    drop(held);
    let (scratch, home, _data, node, before, public) = prepare_synthetic_node("inspect-node", port);
    let bootstrap = Bootstrap::new(&node);

    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "inspect_node_child", "--ignored", "--nocapture"])
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", scratch.0.join("tmp"))
        .env("ERLKONIG_TEST_PILE", &bootstrap.pile)
        .env("ERLKONIG_TEST_PUBLIC", &public)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "stdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("ERLKONIG_INSPECT_NODE_HANDLED_OK"),
        "inspect_node_child did not confirm handled==true:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("\"handle\""),
        "inspect-node did not emit JSON node report:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("dropped without calling close()"),
        "unclosed read-only pile on inspect-node:\n{stderr}"
    );
    assert_eq!(fs::read(&bootstrap.pile).unwrap(), before);
}

#[test]
#[ignore = "subprocess helper invoked by inspect_node_closes_read_only_pile_cleanly"]
fn inspect_node_child() {
    use std::ffi::OsString;
    let pile = std::env::var_os("ERLKONIG_TEST_PILE").unwrap();
    let public = std::env::var_os("ERLKONIG_TEST_PUBLIC").unwrap();
    let handled = erlkonig_core::node_cli::run(&[
        OsString::from("inspect-node"),
        OsString::from("--pile"),
        pile,
        OsString::from("--public"),
        public,
    ])
    .unwrap();
    assert!(handled);
    println!("ERLKONIG_INSPECT_NODE_HANDLED_OK");
}
