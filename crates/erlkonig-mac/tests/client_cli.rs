//! Real subprocess checks for `erlkonig-mac` Faculty client commands
//! (`workspaces list`, `tools list`, `call TOOL`) against a synthetic owner.

#![cfg(target_os = "macos")]

use erlkonig_core::{
    config::{Bootstrap, NodeLocator},
    init,
    node_cli,
    node_store::{NodeSettings, NodeStore},
    paths::Layout,
    pile_upgrade::StartupControl,
    runtime::Runtime,
};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn start_synthetic_owner(prefix: &str) -> (Scratch, PathBuf, Runtime, String) {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let scratch = Scratch(
        Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{prefix}-{}-{nanos}", std::process::id())),
    );
    let data = scratch.0.join("app");
    let node = scratch.0.join("node");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&node).unwrap();

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let bootstrap = Bootstrap::new(&node);
    let signer = init::prepare(&bootstrap).unwrap();
    let public = hex::encode(signer.verifying_key().to_bytes());
    let mut store = NodeStore::open(&bootstrap.pile, signer).unwrap();
    let view = store.config().unwrap();
    store
        .put_settings(
            &view,
            &NodeSettings {
                mcp_port: port,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
    store.close().unwrap();

    let locator = NodeLocator {
        pile: bootstrap.pile,
        key: bootstrap.key,
        expected_signer: public,
    };
    let app_layout = Layout::application(&data).unwrap();
    node_cli::bind(&app_layout, &locator).unwrap();

    let runtime = Runtime::start_controlled(&app_layout, &StartupControl::new(false)).unwrap();
    let url = runtime.status().mcp_url.expect("owner loopback URL");
    (scratch, data, runtime, url)
}

#[test]
fn mac_app_binary_runs_workspaces_tools_and_call_with_clean_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_erlkonig-mac");

    // 1. Top-level --help advertises the client verbs.
    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success(), "{help:?}");
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("erlkonig workspaces list"), "{help_out}");
    assert!(help_out.contains("erlkonig tools list"), "{help_out}");
    assert!(help_out.contains("erlkonig call TOOL"), "{help_out}");

    let (_scratch, data, mut runtime, url) = start_synthetic_owner("mac-client-cli");

    // 2. tools list --output json (with leading --data-dir / --url before verb too).
    let tools_out = Command::new(bin)
        .arg("--data-dir")
        .arg(&data)
        .args(["--url", &url, "tools", "list", "--output", "json"])
        .output()
        .unwrap();
    assert!(
        tools_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&tools_out.stderr)
    );
    let tools: Vec<Value> = serde_json::from_slice(&tools_out.stdout).unwrap();
    assert!(tools.iter().any(|t| t["name"] == "list_workspaces"));

    // 3. workspaces list --output json
    let ws_out = Command::new(bin)
        .args(["workspaces", "list", "--data-dir"])
        .arg(&data)
        .args(["--url", &url, "--output", "json"])
        .output()
        .unwrap();
    assert!(
        ws_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ws_out.stderr)
    );
    let ws_report: Value = serde_json::from_slice(&ws_out.stdout).unwrap();
    assert!(ws_report["workspaces"].is_array());

    // 4. call list_workspaces --json - (stdin JSON object)
    let mut child = Command::new(bin)
        .args(["call", "list_workspaces", "--data-dir"])
        .arg(&data)
        .args(["--url", &url, "--json", "-", "--output", "json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"{}").unwrap();
    let call_out = child.wait_with_output().unwrap();
    assert!(
        call_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&call_out.stderr)
    );
    let call_res: Value = serde_json::from_slice(&call_out.stdout).unwrap();
    assert_ne!(call_res.get("isError").and_then(Value::as_bool), Some(true));

    // 5. call returning isError: true exits 1 with clean stdout and empty stderr.
    let err_out = Command::new(bin)
        .args(["call", "list_workspaces", "--data-dir"])
        .arg(&data)
        .args([
            "--url",
            &url,
            "--json",
            r#"{"selector":"missing-workspace-label"}"#,
            "--output",
            "json",
        ])
        .output()
        .unwrap();
    assert_eq!(err_out.status.code(), Some(1));
    assert!(
        err_out.stderr.is_empty(),
        "isError call must not emit extra transport error on stderr: {}",
        String::from_utf8_lossy(&err_out.stderr)
    );
    let err_res: Value = serde_json::from_slice(&err_out.stdout).unwrap();
    assert_eq!(err_res["isError"], Value::Bool(true));

    // 6. Client usage error does not fall through to mcp-stdio usage.
    let missing_url = Command::new(bin)
        .args(["call", "list_workspaces", "--data-dir"])
        .arg(&data)
        .output()
        .unwrap();
    assert_eq!(missing_url.status.code(), Some(1));
    let missing_stderr = String::from_utf8_lossy(&missing_url.stderr);
    assert!(missing_stderr.contains("require --url"), "{missing_stderr}");
    assert!(!missing_stderr.contains("mcp-stdio"), "{missing_stderr}");

    runtime.finish().unwrap();
}
