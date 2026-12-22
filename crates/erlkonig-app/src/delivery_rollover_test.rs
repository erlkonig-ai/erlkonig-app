#[test]
#[ignore = "requires ERLKONIG_ACCEPT_FIXTURE and an isolated network namespace"]
fn provisioned_delivery_continues_across_profile_changes_and_replacement() {
    use erlkonig_core::{
        init,
        node_store::{NodeSettings, NodeStore},
        paths::ensure_private_dir,
        runtime::bind_delivery_command,
        status::write_atomic,
    };
    use serde_json::{Value, json};
    use std::{ffi::OsString, fs, path::Path, process::Command};

    for outcome in ["accepted", "withdrawn", "held"] {
        let fixture = std::env::var_os("ERLKONIG_ACCEPT_FIXTURE").expect("fixture executable");
        let temp = tempfile::tempdir().unwrap();
        for leaf in ["home", "codex", "claude", "tmp"] {
            ensure_private_dir(&temp.path().join(leaf)).unwrap();
        }
        let seeded = Command::new(&fixture)
            .arg(temp.path())
            .arg("--conversation-profiles")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", temp.path().join("home"))
            .env("CODEX_HOME", temp.path().join("codex"))
            .env("CLAUDE_CONFIG_DIR", temp.path().join("claude"))
            .env("TMPDIR", temp.path().join("tmp"))
            .output()
            .unwrap();
        assert!(
            seeded.status.success(),
            "fixture: {}",
            String::from_utf8_lossy(&seeded.stderr)
        );
        let seed: Value = serde_json::from_slice(&seeded.stdout).unwrap();
        let data = PathBuf::from(seed["app_data"].as_str().unwrap());
        ensure_private_dir(&data).unwrap();
        let layout = Layout::new(&data).with_node(
            seed["pile"].as_str().unwrap(),
            seed["key"].as_str().unwrap(),
        );
        let signer = init::prepare(&layout.bootstrap()).unwrap();
        let mut node = NodeStore::open(&layout.bootstrap().pile, signer).unwrap();
        let config = node.config().unwrap();
        node.put_settings(
            &config,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        node.close().unwrap();

        let adapter = temp.path().join("adapter.py");
        write_atomic(&adapter, br#"
import json, pathlib, sys
action, flag, directory = sys.argv[1:]
assert flag == '--data-dir'
directory = pathlib.Path(directory)
request = json.load(sys.stdin)
grant = json.loads((directory/'delivery-grant.json').read_text())
address = ['binding', 'workspace', 'persona', 'run', 'conversation']
current = request['binding'] == grant['binding']
if not current:
    assert action == 'lookup' and request.get('predecessor') is True
    grant.update(grant['spawn']['predecessor'])
else:
    assert 'predecessor' not in request
assert all(request[k] == grant[k] for k in address)
assert ('report' in request) == (action == 'deliver')
with (directory/'calls').open('a') as calls:
    print(json.dumps([action, request['delivery'], request['binding'], request['persona']]), file=calls)
if current:
    status = 'accepted' if request['conversation'] == 'replacement' else (directory/'mode').read_text()
else:
    status = (directory/'predecessor-mode').read_text()
    if status == 'withdrawn':
        status = 'not_submitted'
ack = dict(delivery=request['delivery'], binding=request['binding'], status=status)
if status == 'accepted':
    ack['turn'] = 'synthetic-provider-turn'
print(json.dumps(ack))
"#).unwrap();
        let profiles = data.join("delivery-profiles");
        ensure_private_dir(&profiles).unwrap();
        let peer = profiles.join("peer");
        ensure_private_dir(&peer).unwrap(); // Partially provisioned at startup.
        let policy = |dir: &Path, info: &Value| {
            let path = dir.join("orient");
            ensure_private_dir(&path).unwrap();
            serde_json::to_vec(&json!({
                "provider":"spawn-agy", "expected_signer":seed["node_id"],
                "workspace":info["workspace"], "persona":info["persona"],
                "receipt_root":info["receipt_root"], "owner_dir":path,
                "pause_files":[dir.join("paused")], "adapter":adapter
            }))
            .unwrap()
        };
        let next_run = std::cell::Cell::new(0x10_u128);
        let bind = |name: Option<&str>, conversation: &str, previous: Option<&str>| {
            let mut args: Vec<OsString> = vec![
                "--data-dir".into(),
                data.clone().into_os_string(),
                "--conversation".into(),
                conversation.into(),
            ];
            let run = next_run.get();
            next_run.set(run + 1);
            args.extend(["--run".into(), format!("{run:032x}").into()]);
            if let Some(name) = name {
                args.extend(["--profile".into(), name.into()]);
            }
            if let Some(previous) = previous {
                args.extend(["--replaces".into(), previous.into()]);
            }
            bind_delivery_command(&args)
        };
        let calls = |dir: &Path| -> Vec<Value> {
            fs::read_to_string(dir.join("calls"))
                .unwrap_or_default()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect()
        };
        let received = |info: &Value| -> bool {
            let output = Command::new(&fixture)
                .arg("--read-delivery-receipts")
                .arg(&layout.bootstrap().pile)
                .arg(info["receipt_root"].as_str().unwrap())
                .arg(info["persona"].as_str().unwrap())
                .output()
                .unwrap();
            assert!(output.status.success(), "receipt read failed");
            serde_json::from_slice::<Value>(&output.stdout).unwrap()["events"]
                .as_array()
                .unwrap()
                .contains(&info["event"])
        };
        let wait = |label: &str, check: &dyn Fn() -> bool| {
            let until = Instant::now() + Duration::from_secs(15);
            while !check() {
                assert!(Instant::now() < until, "{outcome}: {label}");
                std::thread::sleep(Duration::from_millis(25));
            }
        };
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut app = App::new(
            Fake {
                log,
                ..Fake::default()
            },
            layout.clone(),
            Arc::new(AtomicBool::new(false)),
        );
        let start = |app: &mut App<Fake>| {
            app.start();
            app.runtime = Some(app.startup_task.take().unwrap().join().unwrap().unwrap());
        };
        start(&mut app);
        wait("initial sync", &|| {
            app.runtime.as_ref().unwrap().status().node.sync_running
        });
        let before = app.runtime.as_ref().unwrap().status();
        assert!(before.attention_label().is_none());

        // Publish A after launch. B is still an incomplete profile.
        let policy_a = policy(&data, &seed["delivery"]);
        write_atomic(&data.join("mode"), b"pending").unwrap();
        write_atomic(&data.join("delivery-policy.json"), &policy_a).unwrap();
        bind(None, "original", None).unwrap();
        wait("original deliver and lookup", &|| calls(&data).len() >= 2);
        let original = calls(&data)[0].clone();
        assert_eq!(original[0], "deliver");
        assert!(!received(&seed["delivery"]));

        // B can write receipts and the operator can write config while A waits.
        write_atomic(&peer.join("mode"), b"pending").unwrap();
        write_atomic(
            &peer.join("delivery-policy.json"),
            &policy(&peer, &seed["peer"]),
        )
        .unwrap();
        bind(Some("peer"), "peer", None).unwrap();
        wait("second recipient parked", &|| calls(&peer).len() >= 2);
        let peer_original = calls(&peer)[0].clone();
        let old_peer = temp.path().join("removed-peer");
        fs::rename(&peer, &old_peer).unwrap();
        std::thread::sleep(Duration::from_millis(450));
        let peer_removed = calls(&old_peer).len();
        let a_before = calls(&data).len();
        wait("first recipient still running after peer removal", &|| {
            calls(&data).len() > a_before
        });
        assert_eq!(calls(&old_peer).len(), peer_removed);
        assert!(!received(&seed["peer"]));
        fs::rename(&old_peer, &peer).unwrap();
        if outcome == "accepted" {
            // Lookups must still run after one complete adapter timeout has
            // elapsed. The provider has remained pending the whole time.
            std::thread::sleep(Duration::from_secs(31));
            let after_deadline = calls(&peer).len();
            wait("lookup after 30 seconds with no provider turn yet", &|| {
                calls(&peer).len() > after_deadline
            });
            assert!(!received(&seed["peer"]));
        }
        write_atomic(&peer.join("mode"), b"accepted").unwrap();
        wait("second recipient", &|| received(&seed["peer"]));
        let runtime = app.runtime.as_ref().unwrap();
        runtime
            .create_workspace(&runtime.config().unwrap(), "while delivery is pending")
            .unwrap();
        wait("configuration refresh", &|| {
            runtime.status().config_generation > before.config_generation
        });
        assert!(runtime.status().node.sync_running);
        assert_eq!(
            runtime.status().node.sessions_started,
            before.node.sessions_started
        );
        assert!(!received(&seed["delivery"]));

        let duplicate = profiles.join("duplicate");
        ensure_private_dir(&duplicate).unwrap();
        write_atomic(&duplicate.join("delivery-policy.json"), &policy_a).unwrap();
        wait("duplicate refused", &|| {
            runtime
                .status()
                .summary()
                .contains("Multiple local delivery profiles")
        });
        std::thread::sleep(Duration::from_millis(400));
        let stopped = calls(&data).len();
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(calls(&data).len(), stopped);
        fs::rename(&duplicate, temp.path().join("retired-duplicate")).unwrap();
        wait("duplicate removed", &|| calls(&data).len() > stopped);
        write_atomic(&data.join("paused"), b"paused").unwrap();
        std::thread::sleep(Duration::from_millis(500));
        let paused = calls(&data).len();
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(calls(&data).len(), paused);

        app.runtime.take().unwrap().finish().unwrap();
        start(&mut app);
        fs::remove_file(data.join("paused")).unwrap();
        wait("restart lookup only", &|| calls(&data).len() > paused);
        let peer_traffic = calls(&peer);
        assert_eq!(peer_traffic[0], peer_original);
        assert!(
            peer_traffic
                .iter()
                .skip(1)
                .all(|call| { call[0] == "lookup" && call[1] == peer_original[1] })
        );
        assert!(!received(&seed["delivery"]));

        let previous = original[2].as_str().unwrap();
        assert!(
            bind(
                None,
                "replacement",
                Some(calls(&peer)[0][2].as_str().unwrap())
            )
            .is_err()
        );
        write_atomic(&data.join("predecessor-mode"), outcome.as_bytes()).unwrap();
        wait(
            "authorized grant rotation",
            &|| match bind(None, "replacement", Some(previous)) {
                Ok(()) => true,
                Err(error) if error.to_string().contains("another application session") => false,
                Err(error) => panic!("replacement refused: {error:#}"),
            },
        );
        let runtime = app.runtime.as_ref().unwrap();
        if outcome == "held" {
            wait("held attention", &|| {
                runtime
                    .status()
                    .summary()
                    .contains("original claim remains held")
            });
            assert!(!received(&seed["delivery"]));
        } else {
            wait("delivery settled", &|| received(&seed["delivery"]));
            assert!(runtime.status().attention_label().is_none());
        }
        let offer_file = format!("{}.json", original[1].as_str().unwrap());
        let ledger_path = fs::read_dir(data.join("orient"))
            .unwrap()
            .map(|entry| entry.unwrap().path().join(&offer_file))
            .find(|path| path.is_file())
            .expect("original durable ledger entry");
        let old: Value = serde_json::from_slice(&fs::read(ledger_path).unwrap()).unwrap();
        assert_eq!(
            old["state"],
            match outcome {
                "accepted" => "settled",
                "withdrawn" => "withdrawn",
                _ => "offered",
            }
        );
        if outcome == "withdrawn" {
            let evidence = old["withdrawal"].as_str().unwrap();
            assert!(evidence.contains(original[1].as_str().unwrap()));
            assert!(evidence.contains(original[2].as_str().unwrap()));
            assert!(evidence.contains("predecessor lookup acknowledged not_submitted"));
            assert!(!evidence.contains("SYNTHETIC"));
        } else {
            assert!(old.get("withdrawal").is_none());
        }
        let traffic = calls(&data);
        assert!(
            traffic
                .iter()
                .skip(1)
                .filter(|call| call[1] == original[1])
                .all(|call| call[0] == "lookup"
                    && call[2] == original[2]
                    && call[3] == original[3])
        );
        assert_eq!(
            traffic.iter().filter(|call| call[0] == "deliver").count(),
            if outcome == "withdrawn" { 2 } else { 1 }
        );
        assert!(received(&seed["peer"]));
        app.next_refresh = Instant::now();
        assert!(!app.tick());
        let view = app.view();
        assert_eq!(
            view.attention.as_ref().map(|a| a.label.as_str()),
            (outcome == "held").then_some("Attention needed")
        );
        let finish = app.runtime.take().unwrap().finish();
        assert_eq!(finish.is_err(), outcome == "held");
        println!(
            "{}",
            json!({"outcome":outcome,"traffic":traffic,
            "old_state":old["state"],"peer_traffic":calls(&peer),"details":view.details})
        );
    }
}
