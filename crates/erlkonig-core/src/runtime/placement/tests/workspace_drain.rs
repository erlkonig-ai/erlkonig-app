//! Editing or withdrawing a provisioned zooid workspace drains its active runs
//! under the still-valid binding before committing the new revision, and
//! exposes provision loss separately from per-zooid problems in `config_inspect`.
use super::*;
use serde_json::{Value, json};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;

fn post_mcp(
    addr: &str,
    token: &str,
    session: Option<&str>,
    body: &str,
) -> (u16, Option<String>, String) {
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut req = format!(
        "POST / HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\n"
    );
    if let Some(s) = session {
        req.push_str(&format!("Mcp-Session-Id: {s}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let status: u16 = raw[9..12].parse().unwrap();
    let (head, body_part) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let sid = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("mcp-session-id")
            .then(|| v.trim().to_owned())
    });
    (status, sid, body_part.to_owned())
}

fn init_mcp(addr: &str, token: &str) -> String {
    let (st, sid, body) = post_mcp(
        addr,
        token,
        None,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"drain-test","version":"1"}}}"#,
    );
    assert_eq!(st, 200, "initialize failed: {body}");
    let sid = sid.expect("mcp-session-id header");
    let (st2, _, body2) = post_mcp(
        addr,
        token,
        Some(&sid),
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
    );
    assert_eq!(st2, 202, "initialized failed: {body2}");
    sid
}

pub(super) fn call_mcp_raw(
    addr: &str,
    token: &str,
    sid: &str,
    id: u64,
    name: &str,
    arguments: Value,
) -> Value {
    let body = json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments,
        }
    })
    .to_string();
    let (st, _, raw) = post_mcp(addr, token, Some(sid), &body);
    assert_eq!(st, 200, "HTTP {st} calling {name}: {raw}");
    let payload = raw
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap_or(raw.trim());
    serde_json::from_str(payload).unwrap_or_else(|e| panic!("invalid JSON for {name}: {e}: {raw}"))
}

pub(super) fn call_mcp_ok(addr: &str, token: &str, sid: &str, id: u64, name: &str, arguments: Value) -> Value {
    let rpc = call_mcp_raw(addr, token, sid, id, name, arguments);
    assert!(
        rpc.get("error").is_none(),
        "{name} returned JSON-RPC error: {rpc}"
    );
    let result = &rpc["result"];
    assert_ne!(
        result.get("isError").and_then(Value::as_bool),
        Some(true),
        "{name} returned MCP tool error: {rpc}"
    );
    let text = result["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{name} missing text content: {rpc}"));
    serde_json::from_str(text).unwrap_or_else(|e| panic!("{name} text not JSON: {e}: {text}"))
}

pub(super) fn mcp_endpoint(runtime: &Runtime, layout: &Layout) -> (String, String, String) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let url = loop {
        if let Some(url) = runtime.status().mcp_url {
            break url;
        }
        assert!(Instant::now() < deadline, "MCP endpoint did not start");
        thread::sleep(Duration::from_millis(20));
    };
    let addr = url
        .strip_prefix("http://")
        .unwrap()
        .trim_end_matches('/')
        .to_owned();
    let token = std::fs::read_to_string(layout.dir.join("mcp.token"))
        .unwrap()
        .trim()
        .to_owned();
    let sid = init_mcp(&addr, &token);
    (addr, token, sid)
}

fn hosted_live_scratch(directory: &Path) -> Result<Scratch> {
    let (layout, signer) = scratch_identity(&directory.join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    // On the /38 line a scratch identity is a switched node: its Spawn route
    // is its keyed successor.
    let mut fixture = Scratch::configure_switched(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;
    let bin = directory.join("bin");
    std::fs::create_dir(&bin)?;
    for name in ["zooid", "faculties", "secrets", "erlkonig"] {
        let path = bin.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
    }
    let claude = bin.join("fake-claude");
    // Stay alive reading stdin until the node closes stdin or signals SIGTERM.
    std::fs::write(
        &claude,
        "#!/bin/sh\ntrap 'exit 0' TERM INT\ncat >/dev/null\nexit 0\n",
    )?;
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o700))?;
    let bin = bin.canonicalize()?;
    let mut launch = LaunchConfig::under_home(&fixture.layout.dir);
    launch.claude = claude;
    launch.spawn = bin.join("zooid").display().to_string();
    launch.spawn_args.clear();
    launch.faculties = bin.join("faculties");
    launch.secrets = bin.join("secrets").display().to_string();
    launch.path = format!("{}:{}", bin.display(), launch.path);
    let mut provision = PlacementExecutor::new(
        fixture.provision.workspace,
        fixture.layout.dir.clone(),
        Provider::Claude,
        launch,
    )?
    .with_mcp_bridge(bin.join("erlkonig"))?;
    provision.renderer = fixture.provision.renderer.clone();
    fixture.provision = provision;
    Ok(fixture)
}

fn wait_for_run_count(spawn: &Spawn, name: &str, count: usize) -> Vec<faculties::spawn::RunView> {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Ok(view) = spawn.show(name) {
            if view.runs.len() >= count {
                return view.runs;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {name} to reach {count} run(s)"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_sync_addresses_recorded(runtime: &Runtime, fixture: &Scratch) -> Result<()> {
    // `node_session` commits its initial `record_sync_addresses(&bound)` to
    // `self.config` once the peer binds. Wait for that exact config fact so
    // `config_inspect` + `config_edit_workspace` / `config_remove_workspace`
    // does not race against the startup address write.
    use triblespace::core::collection::selection;
    let handle = fixture.typed_key()?.get_handle();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let view = runtime.config()?;
        let facts: TribleSet = view.observed.view()?;
        if !selection::keyed_sync_addresses(&facts, handle).is_empty() {
            return Ok(());
        }
        anyhow::ensure!(
            Instant::now() < deadline,
            "timed out waiting for initial sync addresses to be recorded: {:?}",
            runtime.status()
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn config_edit_workspace_over_http_drains_hosted_child_and_resumes_on_new_owner() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let fixture = hosted_live_scratch(directory.path())?;
    let name = format!("drain-edit-{}", std::process::id());
    let publisher = fixture.fixture_spawn()?;
    publish(&publisher, &name, PlaceWish::Here)?;
    publisher.storage().close()?;

    let mut runtime = fixture.start()?;
    let start = wait_for_start(&runtime);
    assert_eq!(start.name, name);
    wait_for_sync_addresses_recorded(&runtime, &fixture)?;

    let (addr, token, sid) = mcp_endpoint(&runtime, &fixture.layout);
    let inspect = call_mcp_ok(&addr, &token, &sid, 2, "config_inspect", json!({}));
    assert_eq!(inspect["runtime"]["zooid_placement_failed"], false);
    assert_eq!(inspect["runtime"]["zooid_placement_provision_lost"], false);
    let obs = inspect["observation"].as_str().unwrap().to_owned();
    let ws0 = format!("{:X}", fixture.provision.workspace);

    // Invalid edit (blank label) must fail BEFORE draining and leave the live child untouched.
    let bad = call_mcp_raw(
        &addr,
        &token,
        &sid,
        3,
        "config_edit_workspace",
        json!({"observation": obs, "workspace": ws0, "label": "   "}),
    );
    assert!(
        bad.get("error").is_some()
            || bad["result"].get("isError").and_then(Value::as_bool) == Some(true),
        "blank label edit should fail: {bad}"
    );
    let after_bad = call_mcp_ok(&addr, &token, &sid, 4, "config_inspect", json!({}));
    assert_eq!(after_bad["runtime"]["zooid_placement_provision_lost"], false);
    let check_live = fixture.fixture_spawn()?;
    let live_view = check_live.show(&name)?;
    assert_eq!(live_view.runs.len(), 1);
    assert!(
        !live_view.runs[0].ended(),
        "invalid edit must not drain the live child"
    );
    check_live.storage().close()?;

    // Valid edit of the provisioned workspace over the SAME owner's HTTP MCP:
    // must drain the hosted child under the still-valid W0 (tagging parent_stopped
    // and finishing it) BEFORE publishing W1, with zero deadlock.
    let edited = call_mcp_ok(
        &addr,
        &token,
        &sid,
        5,
        "config_edit_workspace",
        json!({"observation": obs, "workspace": ws0, "label": "private", "add_private_role": "rules"}),
    );
    let ws1_hex = edited["workspace"].as_str().unwrap().to_owned();
    let ws1 = Id::from_hex(&ws1_hex).context("parse ws1 id")?;
    assert_ne!(ws1, fixture.provision.workspace);

    let after_edit = call_mcp_ok(&addr, &token, &sid, 6, "config_inspect", json!({}));
    assert_eq!(after_edit["runtime"]["zooid_placement_failed"], true);
    assert_eq!(after_edit["runtime"]["zooid_placement_provision_lost"], true);

    let routes = |view: &Value, id: &str| view["workspaces"].as_array().unwrap().iter()
        .find(|ws| ws["workspace"] == id).unwrap()["roles"].as_array().unwrap().clone();
    let old = routes(&inspect, &ws0);
    let new = routes(&after_edit, &ws1_hex);
    assert_eq!(new.len(), old.len() + 1);
    assert!(old.iter().all(|route| new.contains(route)));
    assert!(new.iter().any(|route| route["role"] == "rules"));
    // Roll the name back without dropping the new collection. The old ID
    // remains withdrawn and the new revision is selected on restart.
    let obs1 = after_edit["observation"].as_str().unwrap().to_owned();
    let edited2 = call_mcp_ok(
        &addr,
        &token,
        &sid,
        7,
        "config_edit_workspace",
        json!({"observation": obs1, "workspace": ws1_hex, "label": "Placement fixture"}),
    );
    let ws2_hex = edited2["workspace"].as_str().unwrap().to_owned();
    let ws2 = Id::from_hex(&ws2_hex).context("parse ws2 id")?;
    assert_ne!(ws2, ws1);

    runtime.finish()?;

    // Verify run 1 was cleanly ended WITH parent_stopped (never Lost).
    let mut fixture2 = fixture;
    fixture2.provision.workspace = ws2;
    let checker = fixture2.fixture_spawn()?;
    let after_stop = checker.show(&name)?;
    assert_eq!(after_stop.runs.len(), 1);
    assert!(
        after_stop.runs[0].parent_stopped,
        "draining for workspace edit must tag parent_stopped before publishing"
    );
    assert!(
        after_stop.runs[0].ended(),
        "draining for workspace edit must finish the run under the still-valid binding"
    );
    assert!(
        !after_stop.runs[0].result.iter().any(|r| r == "lost"),
        "drained run must not be marked lost: {:?}",
        after_stop.runs[0].result
    );

    // A label change alone needs no new rights. The added Rules root does.
    let old = after_stop.declared.heads[0].rights.as_ref().unwrap();
    let routes_now = checker.storage().collection_routes().unwrap();
    assert!(old.access(routes_now).is_none());
    let rights = schema::Rights::primary(checker.storage())?;
    publish_with_rights(&checker, &name, PlaceWish::Here, Some(rights))?;

    // Restarting the owner on W2 now resumes the zooid with a successor run.
    let control = StartupControl::new(false).with_placement_executor(
        fixture2.provision.clone().bind("Placement fixture".to_owned()));
    let mut runtime2 = Runtime::start_controlled_with_guard(
        &fixture2.layout, &control, Arc::new(|| Ok(())))?;
    assert_eq!(runtime2.services.provisioned_zooid_workspace(), Some(ws2));
    let runs = wait_for_run_count(&checker, &name, 2);
    assert_eq!(runs.len(), 2);
    let (addr2, token2, sid2) = mcp_endpoint(&runtime2, &fixture2.layout);
    let inspect2 = call_mcp_ok(&addr2, &token2, &sid2, 8, "config_inspect", json!({}));
    assert_eq!(routes(&inspect2, &ws2_hex), new);
    assert_eq!(inspect2["runtime"]["zooid_placement_failed"], false);
    assert_eq!(inspect2["runtime"]["zooid_placement_provision_lost"], false);
    checker.storage().close()?;
    runtime2.finish()?;
    Ok(())
}

#[test]
fn config_remove_workspace_over_http_drains_without_parent_stopped() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let fixture = hosted_live_scratch(directory.path())?;
    let name = format!("drain-rm-{}", std::process::id());
    let saved_routes = {
        let mut node = fixture.node()?;
        let routes = node
            .config()?
            .workspace(fixture.provision.workspace)?
            .context("W0 present before removal")?
            .routes;
        node.close()?;
        routes
    };
    let publisher = fixture.fixture_spawn()?;
    publish(&publisher, &name, PlaceWish::Here)?;
    publisher.storage().close()?;

    let mut runtime = fixture.start()?;
    let start = wait_for_start(&runtime);
    assert_eq!(start.name, name);
    wait_for_sync_addresses_recorded(&runtime, &fixture)?;

    let (addr, token, sid) = mcp_endpoint(&runtime, &fixture.layout);
    let inspect = call_mcp_ok(&addr, &token, &sid, 2, "config_inspect", json!({}));
    let obs = inspect["observation"].as_str().unwrap().to_owned();
    let ws0 = format!("{:X}", fixture.provision.workspace);

    let removed = call_mcp_ok(
        &addr,
        &token,
        &sid,
        3,
        "config_remove_workspace",
        json!({"observation": obs, "workspace": ws0}),
    );
    assert_eq!(removed["data_retained"], true);

    let after_rm = call_mcp_ok(&addr, &token, &sid, 4, "config_inspect", json!({}));
    assert_eq!(after_rm["runtime"]["zooid_placement_failed"], true);
    assert_eq!(after_rm["runtime"]["zooid_placement_provision_lost"], true);
    runtime.finish()?;

    // Read Spawn directly using the preserved Spawn root (W0 is withdrawn in config).
    let mut node = fixture.node()?;
    let view = node.config()?;
    assert!(view.workspace(fixture.provision.workspace)?.is_none());
    node.close()?;

    let storage = Storage::new(
        fixture.layout.default_pile(),
        Some(fixture.layout.default_key()),
    )
    .with_collections(saved_routes);
    let checker = Spawn::new(storage, fixture.provision.launch.clone());
    let view = checker.show(&name)?;
    assert_eq!(view.runs.len(), 1);
    assert!(
        view.runs[0].ended(),
        "withdrawal drain must finish the run cleanly"
    );
    assert!(
        !view.runs[0].parent_stopped,
        "withdrawal drain must NOT tag parent_stopped"
    );
    assert!(
        !view.runs[0].result.iter().any(|r| r == "lost"),
        "withdrawal drain must not leave the run lost: {:?}",
        view.runs[0].result
    );
    checker.storage().close()?;
    Ok(())
}

#[test]
fn aborted_drain_restores_placement_against_unchanged_revision() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let fixture = hosted_live_scratch(directory.path())?;
    let name = format!("drain-resume-{}", std::process::id());
    let publisher = fixture.fixture_spawn()?;
    publish(&publisher, &name, PlaceWish::Here)?;
    publisher.storage().close()?;

    let mut runtime = fixture.start()?;
    let start = wait_for_start(&runtime);
    assert_eq!(start.name, name);

    // Acquire a Shutdown drain guard and drop it WITHOUT committing (simulating
    // a failed re-validation / failed commit after draining).
    let guard = runtime
        .services
        .drain_placement_for(fixture.provision.workspace, DrainMode::Shutdown)?
        .expect("provisioned workspace must return an active drain guard");
    assert!(runtime.status().zooid_placement_provision_lost);
    drop(guard);

    // Placement must resume automatically against the unchanged workspace and
    // launch the successor run cleanly.
    let checker = fixture.fixture_spawn()?;
    let runs = wait_for_run_count(&checker, &name, 2);
    assert_eq!(runs.len(), 2);
    assert!(runs[0].parent_stopped);
    assert!(runs[0].ended());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let status = runtime.status();
        if !status.zooid_placement_provision_lost && status.zooid_placement_problem.is_none() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "placement status did not clear after resume: {status:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    checker.storage().close()?;
    runtime.finish()?;
    Ok(())
}

// These tests commit a parented run without executing its child. Give
// that run the same scoped transport as the runtime that recovers it.
fn pending_launch(fixture: &Scratch) -> Result<LaunchConfig> {
    fixture.provision.hosted_launch(Some(faculties::spawn::HostedMcp {
        program: fixture.provision.resolve_mcp_bridge()?,
        url: "http://127.0.0.1:41234/".into(),
        credential_dir: fixture.layout.dir.join("hosted-mcp"),
        extra_servers: Vec::new(),
    }))
}

/// A standing zooid whose run its own node lost (the owner crashed, or could
/// not record stopping it) is started again by the node's placement pass, as
/// one its node stopped is: no operator recovery, nothing surfaced. An exit-0
/// control short of its limit stays down (goal ad12ea7f).
#[test]
fn lost_run_of_a_standing_zooid_is_restarted_by_its_node() -> Result<()> {
    use faculties::spawn::{ChildExit, Commit, LaunchRequest};

    let directory = tempfile::tempdir()?;
    let fixture = hosted_live_scratch(directory.path())?;
    let lost_name = format!("restart-lost-{}", std::process::id());
    let ok_name = format!("restart-ok-{}", std::process::id());

    let publisher = fixture.fixture_spawn()?;
    let lost_decl = publish(&publisher, &lost_name, PlaceWish::Here)?;
    let ok_decl = publish(&publisher, &ok_name, PlaceWish::Here)?;

    let parent = Spawn::new(
        publisher.storage().clone(),
        pending_launch(&fixture)?,
    )
    .with_launcher(fixture.launcher.clone())
    .with_renderer(fixture.provision.renderer.clone().unwrap());

    let commit_run = |name: &str, declaration: Id| -> Result<Id> {
        let request = RealiseRequest {
            name: name.into(),
            workdir: Some(fixture.layout.dir.clone()),
            effort: None,
            provider: Some(Provider::Claude),
            cover: CoverWish::default(),
            resident: false,
            spawner: None,
            declaration: Some(declaration),
            first_only: true,
            occurrence: None,
            workdir_root: Some(fixture.layout.dir.clone()),
        };
        match parent.commit(&LaunchRequest::Realise(request))? {
            Commit::Committed(launched) => Ok(launched.run),
            other => anyhow::bail!("expected Committed for {name}, got {other:?}"),
        }
    };

    // The owner crashed with this run committed and unreaped: the next
    // owner's startup recovery finishes it as lost (and must not refuse a
    // lost run that is due), then its placement pass starts the next one.
    let lost_run = commit_run(&lost_name, lost_decl.declaring.declaration)?;
    let ok_run = commit_run(&ok_name, ok_decl.declaring.declaration)?;
    parent.finish(
        &ok_name,
        ok_run,
        ChildExit::Exited {
            code: Some(0),
            signal: None,
        },
    )?;

    let mut runtime = fixture.start()?;
    let runs = wait_for_run_count(&publisher, &lost_name, 2);
    assert_eq!(runs.len(), 2);
    assert_eq!(
        runs[0].result,
        ["lost"],
        "recovery finished the crashed run as lost"
    );
    assert_eq!(
        runs[1].previous_context,
        [lost_run],
        "the next context follows the lost one"
    );
    assert_eq!(
        runs[1].realises, runs[0].realises,
        "the same standing declaration"
    );
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let status = runtime.status();
        if status
            .last_zooid_start
            .as_ref()
            .is_some_and(|start| start.name == lost_name)
        {
            assert_eq!(status.zooid_placement_lost_runs, 0, "{status:?}");
            assert!(
                status
                    .zooid_placement_problem
                    .as_deref()
                    .is_none_or(|problem| !problem.contains(&lost_name)),
                "a restarted lost run is no problem: {status:?}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the node did not start the lost run's next context: {status:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        publisher.show(&ok_name)?.runs.len(),
        1,
        "an exit-0 end short of its limit starts nothing"
    );

    publisher.storage().close()?;
    runtime.finish()?;
    Ok(())
}

/// What the node still leaves for a person: a context started for a lost run
/// that is itself lost before its first turn (no crash loop). It is surfaced
/// with why, and clears after rest and re-declare.
#[test]
fn lost_run_is_surfaced_as_placement_problem_and_clears_after_recovery() -> Result<()> {
    use faculties::spawn::{ChildExit, Commit, DeclareRequest, LaunchRequest};

    let directory = tempfile::tempdir()?;
    let fixture = hosted_live_scratch(directory.path())?;
    let lost_name = format!("drain-lost-{}", std::process::id());
    let ok_name = format!("drain-ok-{}", std::process::id());

    let publisher = fixture.fixture_spawn()?;
    let lost_decl = publish(&publisher, &lost_name, PlaceWish::Here)?;
    let ok_decl = publish(&publisher, &ok_name, PlaceWish::Here)?;

    let parent = Spawn::new(
        publisher.storage().clone(),
        pending_launch(&fixture)?,
    )
    .with_launcher(fixture.launcher.clone())
    .with_renderer(fixture.provision.renderer.clone().unwrap());

    let commit_run = |name: &str, declaration: Id| -> Result<Id> {
        let request = RealiseRequest {
            name: name.into(),
            workdir: Some(fixture.layout.dir.clone()),
            effort: None,
            provider: Some(Provider::Claude),
            cover: CoverWish::default(),
            resident: false,
            spawner: None,
            declaration: Some(declaration),
            first_only: true,
            occurrence: None,
            workdir_root: Some(fixture.layout.dir.clone()),
        };
        match parent.commit(&LaunchRequest::Realise(request))? {
            Commit::Committed(launched) => Ok(launched.run),
            other => anyhow::bail!("expected Committed for {name}, got {other:?}"),
        }
    };

    // A crashed/lost run (no parent_stopped), its next context lost in turn
    // before its first turn, and one normal exit-0 control.
    let first_lost = commit_run(&lost_name, lost_decl.declaring.declaration)?;
    parent.finish(&lost_name, first_lost, ChildExit::Lost)?;
    let lost_run = match parent.commit(&LaunchRequest::Next {
        name: lost_name.clone(),
        after: first_lost,
    })? {
        Commit::Committed(launched) => launched.run,
        other => anyhow::bail!("expected the lost run's next context, got {other:?}"),
    };
    parent.finish(&lost_name, lost_run, ChildExit::Lost)?;
    let ok_run = commit_run(&ok_name, ok_decl.declaring.declaration)?;
    parent.finish(
        &ok_name,
        ok_run,
        ChildExit::Exited {
            code: Some(0),
            signal: None,
        },
    )?;

    let mut runtime = fixture.start()?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let status = runtime.status();
        if status.zooid_placement_lost_runs == 1 {
            let problem = status
                .zooid_placement_problem
                .as_deref()
                .expect("lost run must populate zooid_placement_problem");
            assert!(
                problem.contains(&lost_name)
                    && problem.contains(&format!("{lost_run:x}"))
                    && problem.contains("ended lost")
                    && problem.contains("first turn"),
                "unexpected problem text: {problem}"
            );
            assert!(
                !problem.contains(&ok_name),
                "normal exit-0 control must not be flagged as lost: {problem}"
            );
            assert!(
                !status.zooid_placement_provision_lost,
                "lost run is distinct from provision loss"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "lost run was not surfaced in status: {status:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }

    let (addr, token, sid) = mcp_endpoint(&runtime, &fixture.layout);
    let inspect = call_mcp_ok(&addr, &token, &sid, 2, "config_inspect", json!({}));
    assert_eq!(inspect["runtime"]["zooid_placement_failed"], true);
    assert_eq!(inspect["runtime"]["zooid_placement_provision_lost"], false);
    assert_eq!(inspect["runtime"]["zooid_placement_lost_runs"], 1);

    // Operator recovery: rest (despawn) then re-declare PlaceWish::Here.
    publisher.despawn(&DespawnRequest {
        name: lost_name.clone(),
        persona: PUBLISHER.into(),
        report: None,
        reason: Some("recover lost run".into()),
    })?;
    publisher.declare(&DeclareRequest {
        name: lost_name.clone(),
        place: PlaceWish::Here,
        model_spec: None,
        model_label: None,
        reason: Some("re-declare after lost run".into()),
        persona: PUBLISHER.into(),
    })?;

    let runs = wait_for_run_count(&publisher, &lost_name, 3);
    assert_eq!(runs.len(), 3);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let status = runtime.status();
        if status.zooid_placement_lost_runs == 0 && status.zooid_placement_problem.is_none() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "lost run count did not clear after recovery: {status:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    let inspect2 = call_mcp_ok(&addr, &token, &sid, 3, "config_inspect", json!({}));
    assert_eq!(inspect2["runtime"]["zooid_placement_failed"], false);
    assert_eq!(inspect2["runtime"]["zooid_placement_provision_lost"], false);
    assert_eq!(inspect2["runtime"]["zooid_placement_lost_runs"], 0);

    publisher.storage().close()?;
    runtime.finish()?;
    Ok(())
}

#[path = "scheduled.rs"]
mod scheduled;

#[path = "demand.rs"]
mod demand;

/// A pause stands until it is resumed: it ends the live child with its way
/// back recorded, starts nobody meanwhile and refuses a workspace edit at
/// once. A paused node that stops signs nothing others would need.
#[test]
fn pause_over_http_holds_placement_until_resumed() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let fixture = hosted_live_scratch(directory.path())?;
    let name = format!("pause-{}", std::process::id());
    let late = format!("pause-late-{}", std::process::id());
    let publisher = fixture.fixture_spawn()?;
    publish(&publisher, &name, PlaceWish::Here)?;

    let mut runtime = fixture.start()?;
    assert_eq!(wait_for_start(&runtime).name, name);
    wait_for_sync_addresses_recorded(&runtime, &fixture)?;
    let (addr, token, sid) = mcp_endpoint(&runtime, &fixture.layout);
    let call = |id, tool: &str, arguments| call_mcp_ok(&addr, &token, &sid, id, tool, arguments);
    let before = call(2, "config_inspect", json!({}));
    assert_eq!(before["runtime"]["zooid_placement_paused"], false);

    // Nothing is paused yet, so there is nothing to resume.
    let idle = call(3, "config_pause_placement", json!({"paused": false}));
    assert_eq!(idle, json!({"paused": false, "resumed": false}));

    let paused = call(4, "config_pause_placement", json!({"paused": true}));
    let run = publisher.show(&name)?.runs[0].id;
    assert_eq!(
        paused,
        json!({"paused": true, "stopped": [
            {"name": name, "run": format!("{run:x}"), "returns": true}
        ]})
    );
    let again = call(5, "config_pause_placement", json!({"paused": true}));
    assert_eq!(again, paused, "a repeated pause reports the same runs");

    let during = call(6, "config_inspect", json!({}));
    assert_eq!(during["runtime"]["zooid_placement_paused"], true);
    assert_eq!(during["runtime"]["zooid_placement_failed"], false);
    assert_eq!(during["runtime"]["services"], before["runtime"]["services"]);
    assert_eq!(during["workspaces"], before["workspaces"]);

    let refused = call_mcp_raw(
        &addr,
        &token,
        &sid,
        7,
        "config_edit_workspace",
        json!({"observation": during["observation"],
            "workspace": format!("{:X}", fixture.provision.workspace), "label": "Renamed"}),
    );
    assert!(refused.to_string().contains("placement is paused"), "{refused}");

    publish(&publisher, &late, PlaceWish::Here)?;
    thread::sleep(Duration::from_secs(3));
    assert!(publisher.show(&late)?.runs.is_empty(), "a pause starts nobody");
    assert_eq!(publisher.show(&name)?.runs.len(), 1);

    let resumed = call(8, "config_pause_placement", json!({"paused": false}));
    assert_eq!(resumed, json!({"paused": false, "resumed": true}));
    wait_for_run_count(&publisher, &name, 2);
    wait_for_run_count(&publisher, &late, 1);

    // Stopping a paused node finds nobody left to settle.
    let last = call(9, "config_pause_placement", json!({"paused": true}));
    assert_eq!(last["stopped"].as_array().map(Vec::len), Some(2));
    publisher.storage().close()?;
    let records = || -> Result<_> {
        let mut node = NodeStore::open(&fixture.layout.default_pile(), fixture.signer.clone())?;
        let records = node.pile.snapshot()?.records()?.collect::<Result<Vec<_>, _>>()?;
        let metrics = node.metrics.handle();
        node.close()?;
        Ok((records, metrics))
    };
    let (quiet, metrics) = records()?;
    runtime.finish()?;
    let (after, _) = records()?;
    assert!(
        after
            .iter()
            .filter(|record| !quiet.contains(record))
            .all(|record| record.collection() == metrics),
        "stopping a paused node may write its own private metrics and nothing else"
    );
    Ok(())
}

/// A run can end well without the marker that brings its zooid back. The
/// pause has to say so instead of promising a return.
#[test]
fn a_pause_reports_a_run_whose_return_was_not_recorded() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let fixture = hosted_live_scratch(directory.path())?;
    let name = format!("pause-unmarked-{}", std::process::id());
    let checker = fixture.fixture_spawn()?;
    publish(&checker, &name, PlaceWish::Here)?;
    let mut runtime = fixture.start()?;
    assert_eq!(wait_for_start(&runtime).name, name);
    let guard = runtime
        .services
        .drain_placement_for(fixture.provision.workspace, DrainMode::Cancel)?
        .expect("provisioned workspace must drain");
    let run = checker.show(&name)?.runs[0].clone();
    assert!(run.ended() && !run.parent_stopped);
    assert_eq!(
        hosted::ended_runs(&checker, vec![(name.clone(), run.id)])?,
        [StoppedRun { name, run: Some(format!("{:x}", run.id)), returns: Some(false) }]
    );
    guard.commit();
    assert!(runtime.services.pause_placement().is_err(), "nothing is left to pause");
    checker.storage().close()?;
    runtime.finish()?;
    Ok(())
}
