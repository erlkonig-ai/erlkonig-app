//! Real subprocess checks for `erlkonig-linux` Faculty client commands
//! (`workspaces list`, `tools list`, `call TOOL`) against a synthetic owner.

#![cfg(target_os = "linux")]

use erlkonig_core::{
    config::{Bootstrap, NodeLocator},
    init,
    node_cli,
    node_store::{NodeSettings, NodeStore},
    paths::Layout,
    pile_upgrade::StartupControl,
    runtime::Runtime,
};
use std::fs;
use std::io::Write;
use std::net::{Ipv4Addr, TcpListener};
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn start_synthetic_owner() -> (tempfile::TempDir, PathBuf, Runtime, String) {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("app");
    let node = dir.path().join("node");
    fs::create_dir_all(&data).unwrap();
    fs::create_dir_all(&node).unwrap();

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let bootstrap = Bootstrap::new(&node);
    let signer = init::prepare(&bootstrap).unwrap();
    let public: String = signer
        .verifying_key()
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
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
    (dir, data, runtime, url)
}

#[test]
fn linux_app_binary_runs_workspaces_tools_and_call_with_clean_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_erlkonig-linux");

    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success(), "{help:?}");
    let help_out = String::from_utf8_lossy(&help.stdout);
    assert!(help_out.contains("erlkonig workspaces list"), "{help_out}");
    assert!(help_out.contains("erlkonig tools list"), "{help_out}");
    assert!(help_out.contains("erlkonig call TOOL"), "{help_out}");

    let (_dir, data, mut runtime, url) = start_synthetic_owner();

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
    assert!(String::from_utf8_lossy(&tools_out.stdout).contains("\"list_workspaces\""));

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
    assert!(String::from_utf8_lossy(&ws_out.stdout).contains("\"workspaces\""));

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
    assert!(String::from_utf8_lossy(&call_out.stdout).contains("\"content\""));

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
    assert!(String::from_utf8_lossy(&err_out.stdout).contains("\"isError\": true"));

    runtime.finish().unwrap();
}
