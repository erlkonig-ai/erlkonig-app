//! Explicit host-local `erlkonig body` runner.
//!
//! Hardware-only verbs (`pose`, `wake`, `sleep`, `gesture`, `act`, `observe`,
//! `feel`) touch neither the pile nor the running owner. Storage-backed verbs
//! (`look`, `feel --keep`, `gaze`) route through the running owner's
//! authenticated local MCP client (`mcp.token`), pinned to one exact 32-hex
//! workspace revision, with a real `body_write_preflight` BEFORE any hardware
//! request and ZERO retry on lost response.

use std::ffi::OsString;
use std::path::Path;

use anyhow::{Context, Result, bail};
use faculties::body::gaze_wire::GazeRunWire;
use faculties::body::host::{BodyStore, HostCli, execute_with_store};
use serde_json::{Value, json};

use crate::paths::{self, Layout};
use crate::transport::{client::Client, client_cli};

struct OwnerBodyStore {
    rt: tokio::runtime::Runtime,
    client: Option<Client>,
    pinned_workspace: String,
}

impl OwnerBodyStore {
    fn connect(layout: &Layout, url: &str, workspace_selector: &str) -> Result<Self> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("start client runtime for erlkonig body")?;
        let (client, pinned_workspace) = rt.block_on(async {
            let mut client = Client::connect(layout, url).await?;
            let result = client
                .call("list_workspaces", json!({"selector": workspace_selector}))
                .await?;
            let report = client_cli::workspace_report(&result)?;
            let pinned = client_cli::selected_workspace(&report)?.to_owned();
            Ok::<_, anyhow::Error>((client, pinned))
        })?;
        Ok(Self {
            rt,
            client: Some(client),
            pinned_workspace,
        })
    }

    fn call_tool(&mut self, name: &str, mut arguments: Value) -> Result<String> {
        client_cli::insert_workspace(&mut arguments, &self.pinned_workspace)?;
        let client = self
            .client
            .as_mut()
            .context("owner client already closed")?;
        let result = self.rt.block_on(client.call(name, arguments))?;
        let text = extract_text(&result);
        if result.get("isError").and_then(Value::as_bool) == Some(true) {
            if text.trim().is_empty() {
                bail!("owner tool {name} failed");
            }
            bail!("{}", text.trim());
        }
        Ok(text)
    }
}

impl Drop for OwnerBodyStore {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            self.rt.block_on(client.close());
        }
    }
}

fn extract_text(result: &Value) -> String {
    result
        .get("content")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    (item.get("type").and_then(Value::as_str) == Some("text"))
                        .then(|| item.get("text").and_then(Value::as_str))
                        .flatten()
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

impl BodyStore for OwnerBodyStore {
    fn preflight_write(&mut self) -> Result<()> {
        let reply = self.call_tool("body_write_preflight", json!({}))?;
        if reply.trim() != "ready" {
            bail!(
                "body_write_preflight returned unexpected response {:?} (expected \"ready\")",
                reply.trim()
            );
        }
        Ok(())
    }

    fn capture_vision(
        &mut self,
        path: &Path,
        mime: &str,
        width: u64,
        height: u64,
        pose: &str,
        note: Option<&str>,
    ) -> Result<String> {
        let mut args = json!({
            "modality": "vision",
            "path": path.display().to_string(),
            "mime": mime,
            "width": width,
            "height": height,
            "pose": pose,
        });
        if let Some(note) = note {
            args["note"] = Value::String(note.to_owned());
        }
        self.call_tool("body_capture", args)
    }

    fn capture_touch(&mut self, pose: &str, note: Option<&str>) -> Result<String> {
        let mut args = json!({
            "modality": "touch",
            "pose": pose,
        });
        if let Some(note) = note {
            args["note"] = Value::String(note.to_owned());
        }
        self.call_tool("body_capture", args)
    }

    fn record_gaze(&mut self, wire: &GazeRunWire, note: Option<&str>) -> Result<String> {
        let mut args = json!({
            "run": wire,
        });
        if let Some(note) = note {
            args["note"] = Value::String(note.to_owned());
        }
        self.call_tool("body_gaze_record", args)
    }
}

/// Run the embedded `erlkonig body` subcommand reading process environment.
pub fn run_body_command(args: &[OsString]) -> Result<()> {
    run_body_command_with_env(args, |key| std::env::var(key).ok())
}

/// Run the embedded `erlkonig body` subcommand with an explicit environment lookup
/// (isolated tests pass `|_| None` so inherited `REACHY_MOTION`/`SOMA_URL`/`REACHY_DAEMON`
/// can never point a test at a real controller).
pub fn run_body_command_with_env(
    args: &[OsString],
    env_lookup: impl Fn(&str) -> Option<String>,
) -> Result<()> {
    faculties::tls::install_default_provider();
    let cli = HostCli::parse_args(args.iter().cloned()).with_env(env_lookup)?;
    if cli.command.is_none() {
        print!("{}", HostCli::help_text());
        return Ok(());
    }
    cli.validate_controller()?;
    if cli.needs_owner_store() {
        let url = cli
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("this command stores captures through the running owner: require --url (or ERLKONIG_URL)")?
            .to_owned();
        let workspace = cli
            .workspace
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .context("this command stores captures through the running owner: require --workspace (or ERLKONIG_WORKSPACE)")?
            .to_owned();
        let data_dir = match &cli.data_dir {
            Some(dir) => dir.clone(),
            None => paths::default_data_dir()?,
        };
        let layout = Layout::new(data_dir);
        let mut store = OwnerBodyStore::connect(&layout, &url, &workspace)?;
        let mut stdin = std::io::stdin();
        return faculties::cli::with_output("body", |out| {
            execute_with_store(cli, Some(&mut store), &mut stdin, out)
        });
    }
    let mut stdin = std::io::stdin();
    faculties::cli::with_output("body", |out| execute_with_store(cli, None, &mut stdin, out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config_mcp::ConfigMcp,
        credentials,
        node_store::NodeStore,
        runtime::{NodeBinding, ServiceControl},
        status::Status,
        workspace_dispatch::WorkspaceDispatch,
    };
    use clap::Parser;
    use faculties::mcp::http;
    use faculties::out::{Out, Part};
    use faculties::storage::Storage;
    use std::io::{Cursor, Read, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use tokio::sync::watch;
    use triblespace::core::signing_key_file;

    struct OwnerHarness {
        _dir: tempfile::TempDir,
        layout: Layout,
        url: String,
        ws_with_body: String,
        ws_with_body_col: triblespace::core::collection::CollectionHandle,
        ws_without_body: String,
        ws_readonly_body: String,
        stop: watch::Sender<bool>,
        worker: Option<thread::JoinHandle<Result<()>>>,
    }

    impl OwnerHarness {
        fn start() -> Self {
            use triblespace::core::collection::{
                AdmissionPolicy, CollectionPolicy, CollectionStoreExt,
            };
            let dir = tempfile::tempdir().unwrap();
            let layout = Layout::new(dir.path());
            let pile = dir.path().join("node.pile");
            std::fs::File::create(&pile).unwrap();
            let key = dir.path().join("node.key");
            let signer = signing_key_file::init(&key).unwrap();
            let foreign_key = dir.path().join("foreign.key");
            let foreign_signer = signing_key_file::init(&foreign_key).unwrap();
            // Seed a foreign-owned read-only Body collection before NodeStore opens the pile
            // so READ is admitted (Open) while WRITE is restricted to `foreign_signer`.
            let ro_handle = {
                let mut pile_handle = faculties::storage::open_pile_strict(&pile).unwrap();
                let policy = CollectionPolicy::new(
                    AdmissionPolicy::Open,
                    AdmissionPolicy::direct(foreign_signer.verifying_key()),
                );
                let col = pile_handle
                    .collection("foreign-readonly-body", policy)
                    .unwrap();
                let h = col.handle();
                pile_handle.close().unwrap();
                h
            };
            let binding = NodeBinding {
                pile: pile.clone(),
                key: key.clone(),
                signer: signer.verifying_key().to_bytes(),
            };
            let mut store = NodeStore::open(&pile, signer).unwrap();
            let view = store.config().unwrap();
            let ws_with_id = store.create_workspace(&view, "Body Ready").unwrap();
            let view = store.config().unwrap();
            let ws_with_body_col = *view
                .workspace(ws_with_id)
                .unwrap()
                .unwrap()
                .routes
                .get(&faculties::schemas::body::DEFAULT_SCOPE_ID)
                .expect("Body Ready workspace has Body route");
            // Second workspace: missing Body route altogether.
            let ws_no_id = store.create_workspace(&view, "No Body").unwrap();
            let view = store.config().unwrap();
            let mut ws_no = view.workspace(ws_no_id).unwrap().unwrap();
            ws_no
                .routes
                .remove(&faculties::schemas::body::DEFAULT_SCOPE_ID);
            let ws_no_edited = store.put_workspace(&view, &ws_no).unwrap();

            // Third workspace: configured Body route with READ admitted (Open)
            // and WRITE restricted to `foreign_signer` (denied for this node).
            let view = store.config().unwrap();
            let ws_ro_id = store.create_workspace(&view, "Read-Only Body").unwrap();
            let view = store.config().unwrap();
            let mut ws_ro = view.workspace(ws_ro_id).unwrap().unwrap();
            ws_ro
                .routes
                .insert(faculties::schemas::body::DEFAULT_SCOPE_ID, ro_handle);
            let ws_ro_edited = store.put_workspace(&view, &ws_ro).unwrap();

            let node = Arc::new(Mutex::new(Some(store)));
            let storage = Storage::shared(pile, Some(binding.content_key().unwrap()));
            let token = credentials::load_or_create(&layout.dir.join("mcp.token")).unwrap();
            let config = http::Config::new(
                SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                http::BearerToken::new(&token).unwrap(),
            );
            let endpoint = http::Endpoint::bind(config).unwrap();
            let url = format!("http://{}/", endpoint.local_addr().unwrap());
            let (stop, mut stopping) = watch::channel(false);
            let status = Arc::new(Mutex::new(Status::default()));
            let (services, _retries) = ServiceControl::new(status, stop.clone());
            let node_cfg = node.clone();
            let node_disp = node.clone();
            let binding_w = binding.clone();
            let storage_w = storage.clone();
            let url_w = url.clone();
            let worker = thread::spawn(move || {
                let config_mcp = ConfigMcp::new(binding_w.clone(), node_cfg, url_w, 0, services);
                let dispatch = WorkspaceDispatch::with_shared_storage(
                    binding_w,
                    storage_w,
                    move || node_disp.lock().unwrap().as_mut().unwrap().config(),
                )?;
                dispatch.finish(endpoint.serve_until(
                    &[&dispatch, &config_mcp],
                    async move {
                        let _ = stopping.wait_for(|done| *done).await;
                    },
                ))
            });
            Self {
                _dir: dir,
                layout,
                url,
                ws_with_body: format!("{ws_with_id:x}"),
                ws_with_body_col,
                ws_without_body: format!("{ws_no_edited:x}"),
                ws_readonly_body: format!("{ws_ro_edited:x}"),
                stop,
                worker: Some(worker),
            }
        }
    }

    impl Drop for OwnerHarness {
        fn drop(&mut self) {
            let _ = self.stop.send(true);
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    const PNG_4X2: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 4, 0, 0, 0, 2, 8,
        2, 0, 0, 0, 240, 202, 234, 52, 0, 0, 0, 16, 73, 68, 65, 84, 120, 156, 99, 56, 81, 161, 1,
        71, 12, 200, 28, 0, 151, 90, 11, 65, 249, 84, 254, 122, 0, 0, 0, 0, 73, 69, 78, 68, 174,
        66, 96, 130,
    ];

    fn fake_soma(
        hits: Arc<Mutex<Vec<(String, String)>>>,
        fail_goto: bool,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let img = PNG_4X2.to_vec();
        let cal = serde_json::json!({
            "width": 4, "height": 2, "fx": 10.0, "fy": 10.0, "cx": 2.0, "cy": 1.0,
            "distortion": [0.0, 0.0, 0.0, 0.0, 0.0],
            "source": "mock"
        })
        .to_string();
        let state = serde_json::json!({
            "joints": {"body_yaw": 0.0, "stewart": [0.0, 0.0, 0.0, 0.0, 0.0, 0.0], "antennas": [-0.2, 0.3], "t": 0.0},
            "head_pose": [[1.0,0.0,0.0,0.0],[0.0,1.0,0.0,0.0],[0.0,0.0,1.0,0.0],[0.0,0.0,0.0,1.0]],
            "current_ma": null,
            "torque": true,
            "servo_limits": null,
            "audio_active": false,
            "motor_stream": {"held": false, "targets": {}},
        })
        .to_string();
        let live_status = r#"{"status":"running","backend":"soma","motors":"live motors on /dev/ttyAMA3","audio":"x","camera":"y"}"#.to_owned();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let header_end = loop {
                    let n = match stream.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    raw.extend_from_slice(&buf[..n]);
                    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                let first = head.lines().next().unwrap_or("");
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or("").to_owned();
                let path = parts.next().unwrap_or("").to_owned();
                hits.lock().unwrap().push((method.clone(), path.clone()));
                let (status, headers, payload): (u16, Vec<(&str, &str)>, Vec<u8>) =
                    match (method.as_str(), path.as_str()) {
                        ("GET", "/camera/calibration") => (200, vec![], cal.as_bytes().to_vec()),
                        ("GET", "/camera/frame") => (
                            200,
                            vec![
                                ("content-type", "image/png"),
                                ("x-soma-camera-frame", "1,10,1765600000000000000,9000000000"),
                                ("x-soma-served-mono-ns", "9020000000"),
                                ("x-soma-capture-bound", "lower-bound"),
                            ],
                            img.clone(),
                        ),
                        ("GET", "/state") => (200, vec![], state.as_bytes().to_vec()),
                        ("GET", "/api/daemon/status") => (200, vec![], live_status.as_bytes().to_vec()),
                        ("POST", "/motion/goto") if fail_goto => {
                            (503, vec![], br#"{"error":"motor 11 fault"}"#.to_vec())
                        }
                        ("POST", "/motion/goto") => (200, vec![], b"{}".to_vec()),
                        _ => (404, vec![], vec![]),
                    };
                let mut resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\n",
                    payload.len()
                );
                for (k, v) in headers {
                    resp.push_str(&format!("{k}: {v}\r\n"));
                }
                resp.push_str("Connection: close\r\n\r\n");
                let _ = stream.write_all(resp.as_bytes());
                let _ = stream.write_all(&payload);
            }
        });
        base
    }

    #[test]
    fn owner_backed_body_preflight_look_and_stopped_gaze_enforce_boundaries() {
        let owner = OwnerHarness::start();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let soma = fake_soma(Arc::clone(&hits), true);

        // 1. Denied WRITE workspace fails preflight with ZERO Soma hits.
        let mut denied_store =
            OwnerBodyStore::connect(&owner.layout, &owner.url, &owner.ws_without_body).unwrap();
        let cli = HostCli::try_parse_from([
            "body",
            "--motion",
            "soma",
            "--soma",
            &soma,
            "--url",
            &owner.url,
            "--workspace",
            &owner.ws_without_body,
            "look",
        ])
        .unwrap();
        let mut stdin = Cursor::new(b"");
        let err = execute_with_store(
            cli,
            Some(&mut denied_store),
            &mut stdin,
            &mut Out::new(&mut |_| Ok(())),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("preflight"), "{err:#}");
        assert!(
            hits.lock().unwrap().is_empty(),
            "missing Body route must make ZERO Soma requests: {:?}",
            hits.lock().unwrap()
        );
        drop(denied_store);

        // 1b. Configured READ-ONLY Body route: `body_list` succeeds (proving the
        // route exists and is readable), while `body_write_preflight` fails with
        // ZERO Soma requests!
        let mut ro_store =
            OwnerBodyStore::connect(&owner.layout, &owner.url, &owner.ws_readonly_body).unwrap();
        let ro_list = ro_store.call_tool("body_list", json!({})).unwrap();
        assert!(
            ro_list.contains("no captures yet"),
            "expected empty Body list on read-only grant, got {ro_list:?}"
        );
        let cli = HostCli::try_parse_from([
            "body",
            "--motion",
            "soma",
            "--soma",
            &soma,
            "--url",
            &owner.url,
            "--workspace",
            &owner.ws_readonly_body,
            "look",
        ])
        .unwrap();
        let err = execute_with_store(
            cli,
            Some(&mut ro_store),
            &mut stdin,
            &mut Out::new(&mut |_| Ok(())),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("preflight"), "{err:#}");
        assert!(
            hits.lock().unwrap().is_empty(),
            "read-only Body grant must make ZERO Soma requests: {:?}",
            hits.lock().unwrap()
        );
        drop(ro_store);

        // 2. Real `look` stores vision capture in owner's workspace (verified via `body_list`).
        let mut store =
            OwnerBodyStore::connect(&owner.layout, &owner.url, &owner.ws_with_body).unwrap();
        let cli = HostCli::try_parse_from([
            "body",
            "--motion",
            "soma",
            "--soma",
            &soma,
            "--url",
            &owner.url,
            "--workspace",
            &owner.ws_with_body,
            "look",
            "--note",
            "mock look check",
        ])
        .unwrap();
        let mut look_out = String::new();
        execute_with_store(
            cli,
            Some(&mut store),
            &mut stdin,
            &mut Out::new(&mut |part| {
                if let Part::Text { text } = part {
                    look_out.push_str(&text);
                }
                Ok(())
            }),
        )
        .unwrap();
        assert!(!look_out.trim().is_empty(), "{look_out}");
        let listed = store.call_tool("body_list", json!({})).unwrap();
        assert!(listed.contains("mock look check"), "{listed}");

        // 3. Real stopped `gaze` records its stopped run on the owner, prints its ID, and exits non-zero.
        let cli = HostCli::try_parse_from([
            "body",
            "--motion",
            "soma",
            "--soma",
            &soma,
            "--url",
            &owner.url,
            "--workspace",
            &owner.ws_with_body,
            "gaze",
            "3.0",
            "1.0",
            "--note",
            "mock stopped gaze",
        ])
        .unwrap();
        let mut gaze_out = String::new();
        let err = execute_with_store(
            cli,
            Some(&mut store),
            &mut stdin,
            &mut Out::new(&mut |part| {
                if let Part::Text { text } = part {
                    gaze_out.push_str(&text);
                }
                Ok(())
            }),
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("gaze stopped"), "{err:#}");
        // Verify exact recorded 32-hex gaze ID line (`  id   <32-hex>`) from presentation::gazed.
        let id_line = gaze_out
            .lines()
            .find(|line| line.trim_start().starts_with("id "))
            .unwrap_or_else(|| panic!("missing `  id   <hex>` receipt line in {gaze_out:?}"));
        let gaze_id = id_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_else(|| panic!("missing gaze id in {id_line:?}"));
        assert!(
            gaze_id.len() == 32 && gaze_id.bytes().all(|b| b.is_ascii_hexdigit()),
            "expected exact 32-hex gaze ID in {id_line:?}"
        );
        assert!(
            gaze_out.contains("  stopped:"),
            "gaze receipt must include stopped reason line: {gaze_out:?}"
        );
        // Cross-check that the printed 32-hex gaze ID equals the actual persisted
        // KIND_GAZE entity ID in the workspace's Body collection (not just hex format).
        let persisted_id = triblespace::prelude::Id::from_hex(gaze_id).unwrap();
        let body_facts = {
            use triblespace::core::collection::{Collection, CollectionSnapshotExt};
            use triblespace::core::repo::pile::PileFile;
            use triblespace::core::repo::SnapshotSource;
            use triblespace::prelude::blobencodings::SimpleArchive;
            let pile_path = owner.layout.dir.join("node.pile");
            let mut pile = PileFile::open_read_only(&pile_path).unwrap();
            let snap = pile.snapshot().unwrap();
            let col = Collection::<SimpleArchive>::open(&snap, owner.ws_with_body_col).unwrap();
            let view = snap.collection(col).unwrap().view().unwrap();
            pile.close().unwrap();
            view
        };
        let persisted_gazes: Vec<triblespace::prelude::Id> = triblespace::macros::find!(
            id: triblespace::prelude::Id,
            triblespace::macros::pattern!(&body_facts, [{
                ?id @ triblespace::core::metadata::tag: &faculties::schemas::body::KIND_GAZE
            }])
        )
        .collect();
        assert_eq!(
            persisted_gazes,
            vec![persisted_id],
            "printed gaze ID must equal the exact persisted KIND_GAZE entity ID"
        );
        let listed_after = store.call_tool("body_list", json!({})).unwrap();
        assert!(
            listed_after.contains("mock stopped gaze"),
            "stopped gaze aimed_in frame must be recorded: {listed_after}"
        );
    }
}
