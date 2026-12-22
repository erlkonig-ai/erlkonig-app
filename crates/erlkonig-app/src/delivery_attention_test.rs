// Uses the existing acceptance fixture, the real provisioned worker, and the
// ordinary operator view. Run in a private network namespace: sync is enabled.
#[test]
#[ignore = "requires ERLKONIG_ACCEPT_FIXTURE and an isolated network namespace"]
fn terminal_codex_failure_survives_refresh_and_clears_on_owner_reopen() {
    use erlkonig_core::{init, node_store::{NodeSettings, NodeStore}, paths::ensure_private_dir,
        runtime::bind_delivery_command, status::{ServiceState, write_atomic}};
    use serde_json::{Value, json};
    use std::{fs, process::Command};

    let fixture = std::env::var_os("ERLKONIG_ACCEPT_FIXTURE").expect("fixture executable");
    // Retain the synthetic pile and held ledger for inspection after this run.
    let temp = std::mem::ManuallyDrop::new(tempfile::tempdir().unwrap());
    for leaf in ["home", "codex", "claude", "tmp"] {
        ensure_private_dir(&temp.path().join(leaf)).unwrap();
    }
    let seeded = Command::new(&fixture).arg(temp.path()).arg("--conversation-profiles")
        .env_clear().env("PATH", "/usr/bin:/bin")
        .env("HOME", temp.path().join("home"))
        .env("CODEX_HOME", temp.path().join("codex"))
        .env("CLAUDE_CONFIG_DIR", temp.path().join("claude"))
        .env("TMPDIR", temp.path().join("tmp")).output().unwrap();
    assert!(seeded.status.success(), "fixture failed: {}", String::from_utf8_lossy(&seeded.stderr));
    let seed: Value = serde_json::from_slice(&seeded.stdout).unwrap();
    let data = PathBuf::from(seed["app_data"].as_str().unwrap());
    ensure_private_dir(&data).unwrap();
    let layout = Layout::new(&data).with_node(seed["pile"].as_str().unwrap(), seed["key"].as_str().unwrap());
    let signer = init::prepare(&layout.bootstrap()).unwrap();
    let mut node = NodeStore::open(&layout.bootstrap().pile, signer).unwrap();
    let settings = NodeSettings {
        mcp_port: 0,
        maintenance_enabled: false,
        relays: Some(Default::default()),
        mesh_seeds: Default::default(),
    };
    let view = node.config().unwrap();
    node.put_settings(&view, &settings).unwrap();
    node.close().unwrap();

    let adapter = temp.path().join("adapter.py");
    // Neither requests nor reports are saved or printed. Only action and ID
    // establish whether a held offer was recovered or submitted twice.
    write_atomic(&adapter, br#"
import json, pathlib, sys
action, flag, directory = sys.argv[1:]
assert flag == '--data-dir'
directory = pathlib.Path(directory)
request = json.load(sys.stdin)
with (directory/'calls').open('a') as calls:
    print(json.dumps([action, request['delivery']]), file=calls)
if (directory/'fail').exists():
    print('SYNTHETIC PRIVATE REPORT MUST NOT REACH STATUS')
else:
    assert action != 'lookup' or 'report' not in request
    print(json.dumps(dict(delivery=request['delivery'], binding=request['binding'],
        status='accepted', turn='synthetic-provider-turn')))
"#).unwrap();
    let profiles = data.join("delivery-profiles");
    ensure_private_dir(&profiles).unwrap();
    let peer = profiles.join("healthy");
    ensure_private_dir(&peer).unwrap();
    for (dir, info) in [(&data, &seed["delivery"]), (&peer, &seed["peer"])] {
        let owner = dir.join("orient");
        ensure_private_dir(&owner).unwrap();
        write_atomic(&dir.join("delivery-policy.json"), &serde_json::to_vec(&json!({
            "provider":"codex-app-server", "expected_signer":seed["node_id"],
            "workspace":info["workspace"], "persona":info["persona"],
            "receipt_root":info["receipt_root"], "owner_dir":owner,
            "pause_files":[], "adapter":adapter
        })).unwrap()).unwrap();
    }
    write_atomic(&data.join("fail"), b"malformed acknowledgement").unwrap();
    let log = Rc::new(RefCell::new(Vec::new()));
    let mut app = App::new(Fake { log: log.clone(), ..Fake::default() }, layout.clone(), Arc::new(AtomicBool::new(false)));
    // This is the ordinary startup worker, without client discovery afterwards.
    app.start();
    app.runtime = Some(app.startup_task.take().unwrap().join().unwrap().unwrap());
    let wait = |check: &dyn Fn() -> bool| {
        let until = Instant::now() + Duration::from_secs(30);
        while !check() {
            assert!(Instant::now() < until, "scratch observation timed out");
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    let refresh = |app: &mut App<Fake>| {
        app.next_refresh = Instant::now();
        assert!(!app.tick());
        let view = app.view();
        // Only operator-visible fields leave the scratch test, never a token,
        // grant, report, or synthetic pile.
        json!({"attention":view.attention.map(|a| a.label), "details":view.details,
            "retry":view.retry.map(|r| r.label)})
    };
    wait(&|| app.runtime.as_ref().unwrap().status().node.sync_running);
    let before = refresh(&mut app);
    assert!(before["attention"].is_null());
    bind_delivery_command(&["--data-dir".into(), data.clone().into_os_string(),
        "--conversation".into(), "scratch-failed".into()]).unwrap();
    const REASON: &str = "malformed Codex acknowledgement; delivery remains held";
    wait(&|| {
        let s = app.runtime.as_ref().unwrap().status();
        s.summary().contains(REASON) || s.warnings.iter().any(|w| w.contains(REASON))
    });
    let failed = refresh(&mut app);
    bind_delivery_command(&["--data-dir".into(), data.clone().into_os_string(),
        "--profile".into(), "healthy".into(), "--conversation".into(), "scratch-healthy".into()]).unwrap();
    let receipts = |info: &Value| {
        let output = Command::new(&fixture).arg("--read-delivery-receipts")
            .arg(&layout.bootstrap().pile).arg(info["receipt_root"].as_str().unwrap())
            .arg(info["persona"].as_str().unwrap()).env_clear().env("PATH", "/usr/bin:/bin").output().unwrap();
        assert!(output.status.success(), "receipt read failed");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["events"].as_array().unwrap().clone()
    };
    wait(&|| receipts(&seed["peer"]).contains(&seed["peer"]["event"]));
    assert!(!receipts(&seed["delivery"]).contains(&seed["delivery"]["event"]));
    let runtime = app.runtime.as_ref().unwrap();
    let generation = runtime.status().config_generation;
    let sessions = runtime.status().node.sessions_started;
    // Both the configuration refresh and selection refresh run, with unchanged
    // service settings. This must not restart sync or clear the worker error.
    runtime.create_workspace(&runtime.config().unwrap(), "unrelated refresh").unwrap();
    wait(&|| runtime.status().config_generation > generation);
    let after_refresh = refresh(&mut app);
    let status = app.runtime.as_ref().unwrap().status();
    assert!(status.node.sync_running && status.node.services == ServiceState::Running);
    assert_eq!(status.node.sessions_started, sessions);
    assert!(status.problem.is_none() && status.node.problem.is_none());
    assert!(after_refresh["retry"].is_null());
    let failed_calls: Vec<Value> = fs::read_to_string(data.join("calls")).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(failed_calls.len(), 1, "no automatic retry");
    assert_eq!(failed_calls[0][0], "deliver");
    let joined = app.runtime.take().unwrap().finish().unwrap_err().to_string();
    assert_eq!(joined, REASON, "original join error, not a replaced owner error");
    fs::remove_file(data.join("fail")).unwrap();
    app.start();
    app.runtime = Some(app.startup_task.take().unwrap().join().unwrap().unwrap());
    wait(&|| receipts(&seed["delivery"]).contains(&seed["delivery"]["event"]));
    wait(&|| app.runtime.as_ref().unwrap().status().node.sync_running);
    let reopened = refresh(&mut app);
    app.runtime.take().unwrap().finish().unwrap();
    let recovered_calls: Vec<Value> = fs::read_to_string(data.join("calls")).unwrap().lines()
        .map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(recovered_calls, vec![failed_calls[0].clone(), json!(["lookup", failed_calls[0][1]])]);
    assert_eq!(fs::read_to_string(peer.join("calls")).unwrap().lines().count(), 1);
    println!("{}", json!({"before":before,"failed":failed,"after_refresh":after_refresh,
        "reopened":reopened,"join_error":joined,"sync_sessions":sessions,
        "healthy_recipient_deliveries":1,"recovered_by_lookup":true}));
    // These fail on the original code after the full recovery control completes.
    assert_eq!(failed["attention"], "Attention needed");
    assert_eq!(after_refresh["attention"], "Attention needed");
    assert!(after_refresh["details"].as_str().unwrap().contains(REASON));
    assert!(!after_refresh["details"].as_str().unwrap().contains("SYNTHETIC PRIVATE REPORT"));
    assert!(reopened["attention"].is_null());
    assert!(!reopened["details"].as_str().unwrap().contains(REASON));
    assert!(log.borrow().iter().any(|line| line == "crown true"));
}
