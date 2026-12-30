//! Live foreground `erlkonig serve` subprocess test for host-owned Rust
//! dependency kit loading (`b246c8b1`).
//!
//! 1. Stages the release's own `guests/` workspace via `erlkonig rust-kit stage`
//!    into `<staged>/rust-kits/erlkonig-guest/`.
//! 2. Copies `erlkonig` beside `<staged>/rust-kits/` and runs `erlkonig serve`
//!    with NO `--rust-kits-dir` flag, proving automatic release-adjacent kit
//!    discovery before HTTP opens.
//! 3. Talks to the running owner via `erlkonig call`: checks `faculty_list`
//!    surfaces `"erlkonig-guest"` with exact `source_digest` and `digest`,
//!    compiles & publishes `Code`-backed `goals_list`/`goals_add`/`goals_move`/
//!    `goals_tag` after deleting the git repo, verifies live read-after-write
//!    parity against built-in `goals_show` and `goals_list`, and stops cleanly
//!    on `SIGTERM`.
//! 4. Tampers 1 byte of a staged `.rlib` and verifies `erlkonig serve` refuses
//!    startup loudly (`KIT_DIGEST_MISMATCH`) before touching the pile or lock.

use std::fs::{self, OpenOptions};
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use erlkonig_core::{
    config::Bootstrap,
    init,
    node_store::{NodeSettings, NodeStore},
    transport::client::Client,
};
use serde_json::{Value, json};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn prepare_node(prefix: &str) -> (Scratch, PathBuf, PathBuf, PathBuf, PathBuf) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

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
    (scratch, home, tmp, data, node)
}

fn pass_toolchain_env(cmd: &mut Command) {
    for key in ["PATH", "RUSTC", "CARGO", "RUSTUP_HOME", "CARGO_HOME"] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
}

fn cli_call(bin: &Path, data: &Path, url: &str, tool: &str, args: &Value) -> Value {
    let out = Command::new(bin)
        .args(["call", tool, "--data-dir"])
        .arg(data)
        .args(["--url", url, "--json"])
        .arg(args.to_string())
        .args(["--output", "json"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    // `erlkonig call --output json` prints the JSON tool result even when
    // `isError: true` causes exit status 1; let callers inspect `isError`.
    if let Ok(parsed) = serde_json::from_str::<Value>(&stdout)
        && parsed.get("isError").is_some()
    {
        return parsed;
    }
    panic!(
        "erlkonig call {tool} failed ({}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status
    );
}

fn call_text(reply: &Value) -> String {
    assert_eq!(
        reply["isError"],
        Value::Bool(false),
        "expected success reply, got {reply}"
    );
    reply["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

fn call_config_mut(bin: &Path, data: &Path, url: &str, tool: &str, mut args: Value) -> Value {
    for attempt in 0..4 {
        let inspect: Value = serde_json::from_str(&call_text(&cli_call(
            bin,
            data,
            url,
            "config_inspect",
            &json!({}),
        )))
        .unwrap();
        args["observation"] = inspect["observation"].clone();
        let reply = cli_call(bin, data, url, tool, &args);
        if reply["isError"] == Value::Bool(true)
            && reply
                .to_string()
                .contains("node configuration changed since inspection")
            && attempt < 3
        {
            continue;
        }
        return serde_json::from_str(&call_text(&reply)).unwrap();
    }
    unreachable!()
}

#[test]
fn staged_rust_kit_loads_at_serve_startup_compiles_goals_guest_and_rejects_tampering() {
    exercise_goals(false);
}

#[test]
fn excluded_goals_require_selected_guests_and_never_fall_back() {
    exercise_goals(true);
}

// Bypass the CLI catalog pre-check so negative calls actually reach tools/call.
fn assert_guest_required(data: &Path, url: &str, unselected: &str, advertised: bool) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut client = Client::connect_with_credential_file(&data.join("mcp.token"), url)
                .await
                .unwrap();
            let tools = client.tools().await.unwrap();
            assert!(tools.iter().any(|t| t.name == "goals_show"));
            for name in ["goals_list", "goals_add"] {
                assert_eq!(
                    tools.iter().filter(|t| t.name == name).count(),
                    usize::from(advertised),
                    "{name} advertised={advertised}"
                );
                let mut args = json!({"workspace": unselected});
                if name == "goals_add" {
                    args["title"] = json!("No fallback");
                }
                let error = client.call(name, args).await.unwrap_err();
                assert!(error.to_string().contains("local MCP rejected"), "{name}: {error:#}");
            }
            client.close().await;
        });
}

fn exercise_goals(retire: bool) {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let guests_dir = manifest_dir
        .join("../../guests")
        .canonicalize()
        .expect("guests workspace must exist");
    let kit_target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| guests_dir.join("target"));
    let src_bin = PathBuf::from(env!("CARGO_BIN_EXE_erlkonig"));

    let (scratch, home, tmp, data, node) = prepare_node("rust-kit-serve");
    let staged_dir = scratch.0.join("staged-release");
    let staged_kits = staged_dir.join("rust-kits");
    let staged_bin = staged_dir.join("erlkonig");
    fs::create_dir_all(&staged_dir).unwrap();
    fs::copy(&src_bin, &staged_bin).unwrap();

    // 1. Stage the release's default `erlkonig-guest` kit using `erlkonig rust-kit stage`.
    let mut stage_cmd = Command::new(&staged_bin);
    stage_cmd
        .args(["rust-kit", "stage", "--guests-dir"])
        .arg(&guests_dir)
        .arg("--out-dir")
        .arg(&staged_kits)
        .arg("--target-dir")
        .arg(&kit_target);
    let stage_out = stage_cmd.output().unwrap();
    assert!(
        stage_out.status.success(),
        "rust-kit stage failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&stage_out.stdout),
        String::from_utf8_lossy(&stage_out.stderr)
    );
    let receipt: Value = serde_json::from_slice(&stage_out.stdout).unwrap();
    assert_eq!(receipt["name"], json!("erlkonig-guest"));
    let expected_source_digest = receipt["source_digest"].as_str().unwrap().to_owned();
    let expected_digest = receipt["digest"].as_str().unwrap().to_owned();
    assert_eq!(expected_source_digest.len(), 64);
    assert_eq!(expected_digest.len(), 64);

    // 2. Start the staged `erlkonig serve` with NO `--rust-kits-dir` flag:
    //    it discovers `<staged>/rust-kits` automatically before opening HTTP.
    let serve_log = scratch.0.join("serve.stderr");
    let mut serve_cmd = Command::new(&staged_bin);
    serve_cmd
        .args(["serve", "--data-dir"])
        .arg(&data)
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", &tmp)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&serve_log).unwrap());
    if retire {
        serve_cmd.args(["--exclude-builtins", "goals_list,goals_add"]);
    }
    pass_toolchain_env(&mut serve_cmd);
    let mut child = ChildGuard(Some(serve_cmd.spawn().unwrap()));

    let deadline = Instant::now() + Duration::from_secs(60);
    let url = loop {
        let log = fs::read_to_string(&serve_log).unwrap_or_default();
        if let Some(line) = log.lines().find(|l| l.starts_with("Local endpoint: ")) {
            break line
                .strip_prefix("Local endpoint: ")
                .unwrap()
                .trim()
                .to_owned();
        }
        if let Some(status) = child.0.as_mut().unwrap().try_wait().unwrap() {
            panic!("erlkonig serve exited early ({status}):\n{log}");
        }
        assert!(
            Instant::now() < deadline,
            "erlkonig serve did not print Local endpoint within 60 s:\n{log}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };

    // 3. Provision a workspace, trust faculty + faculty-selection, and verify
    //    `faculty_list` already surfaces the release-bundled `erlkonig-guest` kit.
    let ws0 = call_config_mut(
        &staged_bin,
        &data,
        &url,
        "config_create_workspace",
        json!({"label": "Scratch Serve Rust Kit"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let ws1 = call_config_mut(
        &staged_bin,
        &data,
        &url,
        "config_edit_workspace",
        json!({"workspace": ws0, "add_private_role": "faculty"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();
    let ws = call_config_mut(
        &staged_bin,
        &data,
        &url,
        "config_edit_workspace",
        json!({"workspace": ws1, "add_private_role": "faculty-selection"}),
    )["workspace"]
        .as_str()
        .unwrap()
        .to_owned();

    let inspect: Value = serde_json::from_str(&call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "config_inspect",
        &json!({}),
    )))
    .unwrap();
    let roles = inspect["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["workspace"].as_str() == Some(ws.as_str()))
        .unwrap()["roles"]
        .as_array()
        .unwrap();
    let role_root = |name: &str| -> String {
        roles
            .iter()
            .find(|r| r["role"].as_str() == Some(name))
            .unwrap()["root"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let faculty_root = role_root("faculty");
    let selection_root = role_root("faculty-selection");

    if retire {
        assert_guest_required(&data, &url, &ws, false);
    } else {
        // Seed one baseline goal via built-in `goals_add` so the LWW register is attached.
        call_text(&cli_call(
            &staged_bin,
            &data,
            &url,
            "goals_add",
            &json!({"workspace": ws, "title": "Serve baseline goal", "status": "curious"}),
        ));
    }

    call_config_mut(
        &staged_bin,
        &data,
        &url,
        "config_set_trusted_faculty_collection",
        json!({"root": faculty_root, "trusted": true}),
    );
    call_config_mut(
        &staged_bin,
        &data,
        &url,
        "config_set_trusted_faculty_collection",
        json!({"root": selection_root, "trusted": true}),
    );

    let listed: Value = serde_json::from_str(&call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "faculty_list",
        &json!({"workspace": ws}),
    )))
    .unwrap();
    let kit_entry = listed["rust_kits"]
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["name"].as_str() == Some("erlkonig-guest"))
        .unwrap_or_else(|| panic!("erlkonig-guest kit missing from faculty_list: {listed}"));
    assert_eq!(
        kit_entry["source_digest"].as_str(),
        Some(expected_source_digest.as_str())
    );
    assert_eq!(kit_entry["digest"].as_str(), Some(expected_digest.as_str()));

    // 4. Ingest verbatim unmodified `guests/goals/Cargo.toml` + `src/lib.rs`
    //    (from a literal `erlkonig-app` repo) plus `faculties` schema/read
    //    sources into `Code`, delete both repos from disk, and compile/publish
    //    all 11 Goals tools via live `faculty_compile_publish` manifest mode
    //    against the startup-loaded `erlkonig-guest` kit. The manifest itself
    //    must supply every description and schema after the checkouts disappear.
    let raw_toml = fs::read_to_string(guests_dir.join("goals/Cargo.toml")).unwrap();
    let raw_lib = fs::read_to_string(guests_dir.join("goals/src/lib.rs")).unwrap();
    assert!(
        raw_lib.contains(r#"#[path = "../../../../faculties/src/schemas/compass.rs"]"#)
            && raw_lib.contains(r#"#[path = "../../../../faculties/src/goals/read.rs"]"#),
        "expected verbatim parent-relative #[path] declarations in guests/goals/src/lib.rs"
    );
    let compass_src =
        fs::read_to_string(manifest_dir.join("../../../faculties/src/schemas/compass.rs")).unwrap();
    let read_src =
        fs::read_to_string(manifest_dir.join("../../../faculties/src/goals/read.rs")).unwrap();

    let run_git = |dir: &Path, args: &[&str]| -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "Test Author")
            .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test Author")
            .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };

    let app_repo = scratch.0.join("erlkonig-app");
    fs::create_dir_all(app_repo.join("guests/goals/src")).unwrap();
    fs::write(app_repo.join("guests/goals/Cargo.toml"), &raw_toml).unwrap();
    fs::write(app_repo.join("guests/goals/src/lib.rs"), &raw_lib).unwrap();
    run_git(&app_repo, &["init", "-b", "main"]);
    run_git(
        &app_repo,
        &["add", "guests/goals/Cargo.toml", "guests/goals/src/lib.rs"],
    );
    run_git(&app_repo, &["commit", "-m", "verbatim goals guest + manifest"]);
    let app_sha = run_git(&app_repo, &["rev-parse", "HEAD"]);

    let fac_repo = scratch.0.join("faculties");
    fs::create_dir_all(fac_repo.join("src/schemas")).unwrap();
    fs::create_dir_all(fac_repo.join("src/goals")).unwrap();
    fs::write(fac_repo.join("src/schemas/compass.rs"), &compass_src).unwrap();
    fs::write(fac_repo.join("src/goals/read.rs"), &read_src).unwrap();
    run_git(&fac_repo, &["init", "-b", "main"]);
    run_git(
        &fac_repo,
        &["add", "src/schemas/compass.rs", "src/goals/read.rs"],
    );
    run_git(&fac_repo, &["commit", "-m", "faculties goals sources"]);
    let fac_sha = run_git(&fac_repo, &["rev-parse", "HEAD"]);

    call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "code_ingest",
        &json!({
            "workspace": ws,
            "dirs": [app_repo.to_str().unwrap(), fac_repo.to_str().unwrap()],
            "refs": ["main"]
        }),
    ));
    fs::remove_dir_all(&app_repo).unwrap();
    fs::remove_dir_all(&fac_repo).unwrap();

    // Omitted `activate` in manifest mode publishes all 11 tools inactive by default.
    let publish_out: Value = serde_json::from_str(&call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "faculty_compile_publish",
        &json!({
            "workspace": ws,
            "manifest": {"repo": "erlkonig-app", "path": "guests/goals/Cargo.toml"},
            "revisions": {
                "erlkonig-app": app_sha,
                "faculties": fac_sha,
            }
        }),
    )))
    .unwrap();
    assert_eq!(
        publish_out["activated"],
        Value::Bool(false),
        "omitted activate in manifest mode must publish inactive: {publish_out}"
    );
    assert_eq!(
        publish_out["manifest_code_ref"],
        json!({
            "repo": "erlkonig-app",
            "revision": app_sha,
            "path": "guests/goals/Cargo.toml"
        })
    );
    assert_eq!(
        publish_out["schema_source"],
        "explicit manifest descriptions and schemas",
        "Goals must publish from the pinned manifest without host schemas: {publish_out}"
    );
    let published_entries = publish_out["published"]
        .as_array()
        .expect("published array");
    assert_eq!(
        published_entries.len(),
        11,
        "expected all 11 Goals tools from manifest: {publish_out}"
    );
    let listed_before_select: Value = serde_json::from_str(&call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "faculty_list",
        &json!({"workspace": ws}),
    )))
    .unwrap();
    assert!(
        listed_before_select["active_tools"]
            .as_array()
            .unwrap()
            .is_empty(),
        "omitted manifest activate must leave active_tools empty: {listed_before_select}"
    );

    let build_input_digest = publish_out["build_input_digest"]
        .as_str()
        .expect("build_input_digest");
    let artifact_digest = publish_out["artifact_digest"]
        .as_str()
        .expect("artifact_digest");
    let rev_of = |tool: &str| -> String {
        published_entries
            .iter()
            .find(|e| e["tool"].as_str() == Some(tool))
            .unwrap_or_else(|| panic!("tool {tool:?} missing from published: {publish_out}"))
            ["revision"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let published_rev = rev_of("goals_list");

    let call = |tool, args| call_text(&cli_call(&staged_bin, &data, &url, tool, &args));
    let select = |tool: &str, writes: &[&str]| {
        call("faculty_select", json!({
            "workspace": ws,
            "tool": tool,
            "active": true,
            "revision": rev_of(tool),
            "build_input_digest": build_input_digest,
            "artifact_digest": artifact_digest,
            "allowed_write_roles": writes,
        }));
    };
    if retire {
        // Publication alone is insufficient. Selection advertises the name
        // node-wide, but even then a different workspace has no fallback.
        assert_guest_required(&data, &url, &ws, false);
        select("goals_list", &[]);
        select("goals_add", &["compass"]);
        let other = call_config_mut(
            &staged_bin,
            &data,
            &url,
            "config_create_workspace",
            json!({"label": "No guests"}),
        );
        assert_guest_required(&data, &url, other["workspace"].as_str().unwrap(), true);
        let added = call("goals_add", json!({"workspace": ws, "title": "Guest only"}));
        let id = added.lines().find_map(|line| line.strip_prefix("Added goal ")).unwrap();
        assert_eq!(id.len(), 32);
        let board = call("goals_list", json!({"workspace": ws}));
        assert!(board.contains(id) && board.contains("Guest only"), "{board}");
        for tool in ["goals_list", "goals_add"] {
            call("faculty_select", json!({"workspace": ws, "tool": tool, "active": false}));
        }
        assert_guest_required(&data, &url, &ws, false);
        return stop_serve(child, &serve_log);
    }

    // Explicitly activate the 4 Goals tools exercised below. Start `goals_add`
    // read-only (`allowed_write_roles: []`) first to prove live HTTP dispatch
    // actually runs the compiled Rust guest (built-in fallback could never fail
    // with "undeclared write_role").
    select("goals_list", &[]);
    select("goals_add", &[]);
    select("goals_move", &["compass"]);
    select("goals_tag", &["compass"]);
    let listed_active: Value = serde_json::from_str(&call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "faculty_list",
        &json!({"workspace": ws}),
    )))
    .unwrap();
    let active_map: std::collections::BTreeMap<&str, &str> = listed_active["active_tools"]
        .as_array()
        .expect("active_tools array")
        .iter()
        .map(|entry| {
            (
                entry["tool"].as_str().expect("tool name"),
                entry["revision"].as_str().expect("revision id"),
            )
        })
        .collect();
    for tool in ["goals_list", "goals_add", "goals_move", "goals_tag"] {
        assert_eq!(
            active_map.get(tool).copied(),
            Some(rev_of(tool).as_str()),
            "expected {tool} active at selected revision: {listed_active}"
        );
    }

    let inspected: Value = serde_json::from_str(&call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "faculty_list",
        &json!({"workspace": ws, "revision": published_rev}),
    )))
    .unwrap();
    assert_eq!(inspected["active"], Value::Bool(true), "{inspected}");
    assert_eq!(inspected["consented"], Value::Bool(true), "{inspected}");
    assert_eq!(
        inspected["source"].as_str(),
        Some(raw_lib.as_str()),
        "published source must match verbatim guests/goals/src/lib.rs byte-for-byte"
    );

    // Live guest dispatch witness: with `allowed_write_roles: []`, `goals_add`
    // must fail specifically with "undeclared write_role" and leave the board
    // untouched.
    let withdrawal_args =
        json!({"workspace": ws, "title": "Blocked read-only guest goal", "status": "curious"});
    let ro_add_reply = cli_call(
        &staged_bin,
        &data,
        &url,
        "goals_add",
        &withdrawal_args,
    );
    assert_eq!(
        ro_add_reply["isError"],
        Value::Bool(true),
        "read-only goals_add guest must fail: {ro_add_reply}"
    );
    let ro_add_err = ro_add_reply["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        ro_add_err.contains("undeclared write_role"),
        "expected guest host-ABI refusal 'undeclared write_role', got: {ro_add_err}"
    );
    let board_after_ro_add = call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "goals_list",
        &json!({"workspace": ws}),
    ));
    assert!(
        board_after_ro_add.contains("Serve baseline goal")
            && !board_after_ro_add.contains("Blocked read-only guest goal"),
        "refused read-only goals_add must leave board unchanged:\n{board_after_ro_add}"
    );

    // Withdraw the override without changing the workspace or granting guest writes.
    // The identical call must now reach the built-in and create the previously
    // refused goal. Equal list output alone cannot distinguish the two paths.
    call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "faculty_select",
        &json!({"workspace": ws, "tool": "goals_add", "active": false}),
    ));
    let builtin_add = call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "goals_add",
        &withdrawal_args,
    ));
    let builtin_goal = builtin_add
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("Added goal "))
        .expect("built-in must accept the same write after guest withdrawal");
    let builtin_readback = call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "goals_show",
        &json!({"workspace": ws, "id": builtin_goal}),
    ));
    assert!(
        builtin_readback.contains("Blocked read-only guest goal"),
        "withdrawal must restore a real built-in write: {builtin_readback}"
    );

    // Re-select the exact same `goals_add` revision with `compass` write authority,
    // then exercise live Rust guest writes + reads through the real `erlkonig serve` owner.
    select("goals_add", &["compass"]);
    let add_out = call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "goals_add",
        &json!({"workspace": ws, "title": "Live serve Rust goal", "status": "curious", "tags": ["serve"]}),
    ));
    let goal_hex = add_out
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("Added goal "))
        .expect("Added goal line")
        .to_owned();
    assert_eq!(
        call_text(&cli_call(
            &staged_bin,
            &data,
            &url,
            "goals_move",
            &json!({"workspace": ws, "id": &goal_hex[..10], "status": "committed"}),
        )),
        format!("Moved goal {goal_hex} to committed\n")
    );
    assert_eq!(
        call_text(&cli_call(
            &staged_bin,
            &data,
            &url,
            "goals_tag",
            &json!({"workspace": ws, "id": &goal_hex[..10], "tags": ["verified", "serve"]}),
        )),
        format!("Tagged goal {goal_hex}: verified\nGoal {goal_hex} already has: serve\n")
    );

    let guest_board = call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "goals_list",
        &json!({"workspace": ws}),
    ));
    assert!(guest_board.contains("== COMMITTED (1) =="), "{guest_board}");
    assert!(
        guest_board.contains("Live serve Rust goal"),
        "{guest_board}"
    );

    // Withdraw Rust `goals_list`, verify selection state drops it while keeping
    // collection trust intact, and compare byte-for-byte against built-in `goals_list`.
    call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "faculty_select",
        &json!({"workspace": ws, "tool": "goals_list", "active": false}),
    ));
    let inspected_after: Value = serde_json::from_str(&call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "faculty_list",
        &json!({"workspace": ws, "revision": published_rev}),
    )))
    .unwrap();
    assert_eq!(inspected_after["active"], Value::Bool(false), "{inspected_after}");
    assert_eq!(inspected_after["consented"], Value::Bool(false), "{inspected_after}");
    assert_eq!(
        inspected_after["faculty_collection_trusted"],
        Value::Bool(true),
        "{inspected_after}"
    );
    let listed_after_withdraw: Value = serde_json::from_str(&call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "faculty_list",
        &json!({"workspace": ws}),
    )))
    .unwrap();
    assert!(
        !listed_after_withdraw["active_tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["tool"].as_str() == Some("goals_list")),
        "withdrawn goals_list must leave active_tools: {listed_after_withdraw}"
    );
    let hosted_board = call_text(&cli_call(
        &staged_bin,
        &data,
        &url,
        "goals_list",
        &json!({"workspace": ws}),
    ));
    assert_eq!(guest_board, hosted_board);

    stop_serve(child, &serve_log);

    // 6. Negative check: tamper 1 byte of one staged `.rlib` inside `<staged>/rust-kits/erlkonig-guest/`.
    //    `erlkonig serve` MUST refuse before opening the pile or holding `node.lock`.
    let pile_before = fs::read(Bootstrap::new(&node).pile).unwrap();
    let rlib = fs::read_dir(staged_kits.join("erlkonig-guest"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("rlib"))
        .expect("at least one .rlib in staged kit");
    let mut bytes = fs::read(&rlib).unwrap();
    bytes[0] ^= 0xFF;
    fs::write(&rlib, &bytes).unwrap();

    let tampered = Command::new(&staged_bin)
        .args(["serve", "--data-dir"])
        .arg(&data)
        .env_clear()
        .env("HOME", &home)
        .env("TMPDIR", &tmp)
        .output()
        .unwrap();
    let tampered_err = String::from_utf8_lossy(&tampered.stderr);
    assert!(!tampered.status.success(), "tampered kit must fail startup");
    assert!(
        tampered_err.contains("KIT_DIGEST_MISMATCH"),
        "{tampered_err}"
    );
    assert!(!tampered_err.contains("Local endpoint:"), "{tampered_err}");
    assert_eq!(fs::read(Bootstrap::new(&node).pile).unwrap(), pile_before);
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .open(data.join("node.lock"))
        .unwrap();
    lock.try_lock().expect("owner lock must remain unheld");
}

fn stop_serve(mut child: ChildGuard, serve_log: &Path) {
    // 5. Clean SIGTERM shutdown.
    let pid = child.0.as_ref().unwrap().id() as i32;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
    let status = child.0.take().unwrap().wait().unwrap();
    let final_log = fs::read_to_string(serve_log).unwrap();
    assert!(status.success(), "serve exit {status}:\n{final_log}");
    assert!(
        !final_log.contains("dropped without calling close()"),
        "{final_log}"
    );
}
