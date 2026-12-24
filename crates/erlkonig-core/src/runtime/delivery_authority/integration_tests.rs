//! Actual app Runtime + Faculties HTTP on disposable piles. No ambient routes,
//! background sync, model, provider process, or installed notification owner.
use super::*;
use crate::{
    init,
    node_store::{NodeSettings, NodeStore},
    paths::Layout,
    runtime::{Runtime, with_node},
    workspace::Workspace,
};
use faculties::{orient::ledger::DeliveryLedger, schemas};
use reqwest::blocking::{Client, Response};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader},
    sync::Arc,
    time::Duration,
};
use triblespace::{
    core::{
        collection::{Collection, CollectionSnapshotExt, CollectionStoreExt},
        repo::SnapshotSource,
    },
    prelude::*,
};

const BODY: &str = "synthetic launch-bound news";

struct Fixture {
    _dir: tempfile::TempDir,
    layout: Layout,
    runtime: Runtime,
    launch: Arc<LaunchDeliveryAuthority>,
    a: DeliveryIdentity,
    credential: DeliveryCredential,
    workspaces: [Workspace; 2],
    event: Id,
    client: Client,
    url: String,
    bearer: String,
}

impl Fixture {
    fn new(enabled: bool) -> Self {
        Self::configured(enabled, |_, _, _, _, _| {})
    }

    fn configured(
        enabled: bool,
        before_start: impl FnOnce(&Layout, &mut NodeStore, &ed25519_dalek::SigningKey, &[Workspace; 2], Id),
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::new(dir.path().join("node"));
        std::fs::create_dir(&layout.dir).unwrap();
        let signer = init::prepare(&layout.bootstrap()).unwrap();
        let mut node = NodeStore::open(&layout.default_pile(), signer.clone()).unwrap();
        let view = node.config().unwrap();
        node.put_settings(
            &view,
            &NodeSettings {
                mcp_port: 0,
                maintenance_enabled: false,
                relays: Some(Default::default()),
                mesh_seeds: Default::default(),
            },
        )
        .unwrap();
        let policy = faculties::collection_names::private_policy(signer.verifying_key());
        let mut workspaces = [Workspace::new("scratch A"), Workspace::new("scratch B")];
        for (index, workspace) in workspaces.iter_mut().enumerate() {
            for (role, label) in faculties::collection_names::table() {
                let source = node
                    .pile
                    .collection(&format!("scratch {index} {label}"), policy.clone())
                    .unwrap();
                workspace.routes.insert(role, source.handle());
            }
        }
        // Same news, separately scoped presentation roots. Neither workspace
        // can acknowledge the other's offer by sharing its source collection.
        for role in [
            schemas::relations::DEFAULT_SCOPE_ID,
            schemas::message::DEFAULT_SCOPE_ID,
        ] {
            let shared = workspaces[0].routes[&role];
            workspaces[1].routes.insert(role, shared);
        }
        let persona = *genid();
        let sender = *genid();
        let people = Collection::<blobencodings::SimpleArchive>::open(
            &node.pile.snapshot().unwrap(),
            workspaces[0].routes[&schemas::relations::DEFAULT_SCOPE_ID],
        )
        .unwrap();
        for (person, label) in [(persona, "scratch recipient"), (sender, "scratch sender")] {
            let (facts, _, _) = faculties::relations::person_fragment(
                person,
                faculties::relations::ProfileInput {
                    label: label.into(),
                    ..Default::default()
                },
            )
            .unwrap();
            node.pile.commit(people, &signer, facts).unwrap();
        }
        let messages = Collection::<blobencodings::SimpleArchive>::open(
            &node.pile.snapshot().unwrap(),
            workspaces[0].routes[&schemas::message::DEFAULT_SCOPE_ID],
        )
        .unwrap();
        let (facts, event) = faculties::message::message_fragment(
            sender,
            &faculties::message::Recipient::Person(persona),
            BODY,
            faculties::clock::point_now().unwrap(),
        );
        node.pile.commit(messages, &signer, facts).unwrap();
        for workspace in &mut workspaces {
            let view = node.config().unwrap();
            workspace.id = node.put_workspace(&view, workspace).unwrap();
        }
        before_start(&layout, &mut node, &signer, &workspaces, persona);
        let upkeep = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        upkeep
            .block_on(faculties::storage::ensure_downstream(
                &mut node.pile,
                people,
                &signer,
            ))
            .unwrap();
        upkeep
            .block_on(faculties::storage::ensure_downstream(
                &mut node.pile,
                messages,
                &signer,
            ))
            .unwrap();
        node.close().unwrap();
        let launch = Arc::new(LaunchDeliveryAuthority::new(persona));
        let a = DeliveryIdentity {
            binding: *genid(),
            workspace: workspaces[0].id,
            persona,
            run: Some(*genid()),
            conversation: "scratch/original".into(),
        };
        let credential = launch.admit(a.clone(), None).unwrap();
        let mut control = crate::pile_upgrade::StartupControl::new(false);
        if enabled {
            control = control.with_delivery_authority(launch.clone());
        }
        let runtime =
            Runtime::start_controlled_with_guard(&layout, &control, Arc::new(|| Ok(()))).unwrap();
        let url = runtime.status().mcp_url.unwrap();
        let bearer = crate::credentials::load(&layout.dir.join("mcp.token")).unwrap();
        Self {
            _dir: dir,
            layout,
            runtime,
            launch,
            a,
            credential,
            workspaces,
            event,
            client: Client::builder()
                .timeout(Duration::from_secs(20))
                .build()
                .unwrap(),
            url,
            bearer,
        }
    }

    fn post(
        &self,
        credential: &str,
        session: Option<&str>,
        body: Value,
    ) -> (u16, reqwest::header::HeaderMap, Value) {
        let mut request = self
            .client
            .post(&self.url)
            .bearer_auth(&self.bearer)
            .header("erlkonig-delivery-credential", credential)
            .header("Accept", "application/json, text/event-stream")
            .json(&body);
        if let Some(session) = session {
            request = request
                .header("Mcp-Session-Id", session)
                .header("MCP-Protocol-Version", "2025-06-18");
        }
        let response = request.send().unwrap();
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let bytes = response.bytes().unwrap();
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn initialize(&self, credential: &str, expected: bool) -> String {
        let (status, headers, result) = self.post(credential, None, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{"experimental":{"erlkonig/delivery":{}}},"clientInfo":{"name":"scratch-app","version":"0"}}}));
        assert_eq!(status, 200);
        assert_eq!(
            result
                .pointer("/result/capabilities/experimental/erlkonig~1delivery")
                .is_some(),
            expected,
            "{result}"
        );
        let session = headers["mcp-session-id"].to_str().unwrap().to_owned();
        assert_eq!(
            self.post(
                credential,
                Some(&session),
                json!({"jsonrpc":"2.0","method":"notifications/initialized"})
            )
            .0,
            202
        );
        session
    }

    fn stream(&self, credential: &str, session: &str) -> BufReader<Response> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let response = self
                .client
                .get(&self.url)
                .bearer_auth(&self.bearer)
                .header("erlkonig-delivery-credential", credential)
                .header("Accept", "text/event-stream")
                .header("Mcp-Session-Id", session)
                .header("MCP-Protocol-Version", "2025-06-18")
                .send()
                .unwrap();
            // Only a known 409 refusal is retried while the preceding body
            // drop retires its stream. Never retry an uncertain accepted GET.
            if response.status() == 409 && std::time::Instant::now() < deadline {
                drop(response);
                std::thread::sleep(Duration::from_millis(20));
                continue;
            }
            assert_eq!(response.status(), 200);
            return BufReader::new(response);
        }
    }

    fn confirm(&self, credential: &str, session: &str, delivery: Id) -> (u16, Value) {
        let (status, _, value) = self.post(credential, Some(session), json!({"jsonrpc":"2.0","id":7,"method":"erlkonig/delivery/confirm","params":{"delivery":format!("{delivery:x}")}}));
        (status, value)
    }

    fn receipts(&self, index: usize) -> usize {
        with_node(&self.runtime.node, |node| {
            // Explicit raw inspection of the scratch receipt source; this is
            // not an ordinary view and performs no upkeep or publication.
            node.pile.refresh()?;
            let snapshot = node.pile.snapshot()?;
            let source = Collection::<blobencodings::SimpleArchive>::open(&snapshot, self.workspaces[index].routes[&schemas::orient::RECEIPTS_SCOPE_ID])?;
            let facts: TribleSet = snapshot.collection(source)?.view()?;
            let event = self.event;
            Ok(triblespace::macros::find!(receipt: Id, triblespace::macros::pattern!(&facts, [{ ?receipt @ schemas::orient::presentation::event: event }])).count())
        }).unwrap()
    }

    fn ledger(&self) -> DeliveryLedger {
        DeliveryLedger::open(
            &self.layout.dir.join("delivery-ledger"),
            &self.layout.default_pile(),
            self.a.persona,
        )
        .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.runtime.finish().unwrap();
    }
}

fn next(reader: &mut impl BufRead) -> Value {
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "stream ended before event"
        );
        if let Some(data) = line.strip_prefix("data: ") {
            return serde_json::from_str(data.trim_end()).unwrap();
        }
    }
}

#[test]
fn runtime_delivery_is_opt_in_and_unknown_credentials_remain_tools_only() {
    let f = Fixture::new(false);
    let session = f.initialize(f.credential.secret(), false);
    let (status, _, tools) = f.post(
        f.credential.secret(),
        Some(&session),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    );
    assert_eq!(status, 200);
    assert!(tools["result"]["tools"].as_array().unwrap().len() > 1);
    assert!(!f.layout.dir.join("delivery-ledger").exists());
    drop(f);
    let f = Fixture::new(true);
    f.initialize("unknown-scratch-credential", false);
    assert!(!f.layout.dir.join("delivery-ledger").exists());
}

#[test]
fn runtime_delivery_reconnect_confirms_original_binding_once_and_revocation_fences_it() {
    let f = Fixture::new(true);
    let session = f.initialize(f.credential.secret(), true);
    let mut stream = f.stream(f.credential.secret(), &session);
    let news = next(&mut stream);
    assert_eq!(news["method"], "notifications/erlkonig/news");
    assert!(news["params"]["report"].as_str().unwrap().contains(BODY));
    let delivery = Id::from_hex(news["params"]["delivery"].as_str().unwrap()).unwrap();
    assert_eq!(f.receipts(0), 0);
    assert_eq!(f.receipts(1), 0);
    assert_eq!(f.ledger().unresolved().unwrap().len(), 1);
    drop(stream);
    // A fresh protocol session confirms the same offer. No selection is rerun
    // to decide what was accepted, and B's identical source is not receipted.
    let again = f.initialize(f.credential.secret(), true);
    let mut stream = f.stream(f.credential.secret(), &again);
    let held = next(&mut stream);
    assert_eq!(held["method"], "notifications/erlkonig/held");
    assert_eq!(held["params"]["blocked"], false);
    assert_eq!(held["params"]["deliveries"].as_array().unwrap().len(), 1);
    assert_eq!(
        held["params"]["deliveries"][0]["delivery"],
        format!("{delivery:x}")
    );
    assert_eq!(
        f.confirm(f.credential.secret(), &again, delivery).1["result"]["already"],
        false
    );
    assert_eq!(
        f.confirm(f.credential.secret(), &again, delivery).1["result"]["already"],
        true
    );
    assert_eq!(f.receipts(0), 1);
    assert_eq!(f.receipts(1), 0);
    f.launch.revoke(f.a.binding).unwrap();
    assert_eq!(f.confirm(f.credential.secret(), &again, delivery).0, 403);
    f.runtime.begin_shutdown();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !f.runtime.is_finished() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        f.runtime.is_finished(),
        "idle SSE must not prevent Runtime shutdown"
    );
    drop(stream);
}

#[test]
fn runtime_delivery_two_workspaces_withdrawal_and_explicit_recovery_never_redirects_receipt() {
    let f = Fixture::new(true);
    let session = f.initialize(f.credential.secret(), true);
    let mut stream = f.stream(f.credential.secret(), &session);
    let news = next(&mut stream);
    let delivery = Id::from_hex(news["params"]["delivery"].as_str().unwrap()).unwrap();
    with_node(&f.runtime.node, |node| {
        let view = node.config()?;
        node.remove_workspace_revision(&view, f.a.workspace)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        f.confirm(f.credential.secret(), &session, delivery).1["error"]["code"],
        -32010
    );
    assert_eq!(f.receipts(0), 0);
    assert_eq!(f.receipts(1), 0);
    assert_eq!(f.ledger().unresolved().unwrap().len(), 1);
    drop(stream);

    let b = DeliveryIdentity {
        binding: *genid(),
        workspace: f.workspaces[1].id,
        persona: f.a.persona,
        run: Some(*genid()),
        conversation: "scratch/successor".into(),
    };
    let credential = f.launch.admit(b.clone(), Some(f.a.binding)).unwrap();
    let b_session = f.initialize(credential.secret(), true);
    let mut held = f.stream(credential.secret(), &b_session);
    let notice = next(&mut held);
    assert_eq!(notice["method"], "notifications/erlkonig/held");
    assert_eq!(notice["params"], json!({"deliveries":[],"blocked":true}));
    assert_eq!(
        f.confirm(credential.secret(), &b_session, delivery).1["error"]["code"],
        -32602
    );
    drop(held);
    // Explicit operator reconciliation, not MCP and not automatic on handoff.
    // The operator decides the old offer was not presented; the successor must
    // receive a new offer, never confirm the withdrawn scope's old delivery.
    f.ledger()
        .release(&Binding::from(f.a.clone()), delivery)
        .unwrap();
    let retry = f.initialize(credential.secret(), true);
    let mut stream = f.stream(credential.secret(), &retry);
    let news = next(&mut stream);
    assert_eq!(news["method"], "notifications/erlkonig/news");
    let successor = Id::from_hex(news["params"]["delivery"].as_str().unwrap()).unwrap();
    assert_ne!(successor, delivery);
    assert_eq!(
        f.confirm(credential.secret(), &retry, successor).1["result"]["settled"],
        true
    );
    assert_eq!(f.receipts(0), 0);
    assert_eq!(f.receipts(1), 1);
    assert!(f.ledger().unresolved().unwrap().is_empty());
    drop(stream);
}

/// A real on-disk profile, not injected launch authority, crosses an exact
/// workspace revision and receipt-root change with one unpresented offer.
#[test]
fn provisioned_profile_direct_workspace_handoff_preserves_receipt_scope_after_reopen() {
    use crate::runtime::delivery_policy::{POLICY, PROFILES, Provisioned, bind_command};
    use faculties::mcp::delivery::DeliveryAuthority;
    use faculties::schemas::{config::config, workspace::PROJECT_DESTINATION};
    use std::{fs, os::unix::fs::PermissionsExt};
    use triblespace::core::{metadata, repo::StorageFlush};

    fn provision(
        layout: &Layout,
        signer: [u8; 32],
        workspace: Id,
        persona: Id,
        root: [u8; 32],
        replaces: Option<Id>,
        conversation: &str,
    ) -> (String, DeliveryIdentity) {
        let profiles = layout.dir.join(PROFILES);
        let profile = profiles.join("handoff");
        let owner = layout.dir.join("orient");
        let client = layout.dir.join("client");
        for dir in [&layout.dir, &profiles, &profile, &owner, &client] {
            fs::create_dir_all(dir).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        crate::status::write_atomic(&profile.join(POLICY), &serde_json::to_vec(&json!({
            "provider":"claude-channel", "expected_signer":hex::encode(signer),
            "workspace":format!("{workspace:x}"), "persona":format!("{persona:x}"),
            "receipt_root":hex::encode(root), "owner_dir":owner, "pause_files":[]
        })).unwrap()).unwrap();
        let credential = client.join(conversation);
        let mut args = vec![
            "--data-dir".into(), layout.dir.clone().into_os_string(),
            "--profile".into(), "handoff".into(),
            "--conversation".into(), conversation.into(),
            "--credential-file".into(), credential.clone().into_os_string(),
        ];
        if let Some(previous) = replaces {
            args.extend(["--replaces".into(), format!("{previous:x}").into()]);
        }
        bind_command(&args).unwrap();
        let identity = Provisioned::load(&profile, Some(signer)).unwrap().unwrap()
            .current().unwrap().unwrap();
        (crate::credentials::load(&credential).unwrap(), identity)
    }

    let mut original = None;
    let mut signer_bytes = [0; 32];
    let mut f = Fixture::configured(false, |layout, _, signer, workspaces, persona| {
        signer_bytes = signer.verifying_key().to_bytes();
        original = Some(provision(layout, signer_bytes, workspaces[0].id, persona,
            workspaces[0].routes[&schemas::orient::RECEIPTS_SCOPE_ID].raw, None, "original"));
    });
    let (old_token, old_identity) = original.unwrap();
    f.a = old_identity.clone();
    let old_binding = Binding::from(old_identity);
    let owner_dir = f.layout.dir.join("orient");
    let pile_path = f.layout.default_pile();
    let persona = f.a.persona;
    let ledger = || DeliveryLedger::open(&owner_dir, &pile_path, persona).unwrap();
    let old_root = f.workspaces[0].routes[&schemas::orient::RECEIPTS_SCOPE_ID];
    let old_session = f.initialize(&old_token, true);
    let mut stream = f.stream(&old_token, &old_session);
    let news = next(&mut stream);
    assert_eq!(news["method"], "notifications/erlkonig/news");
    assert!(news["params"]["report"].as_str().unwrap().contains(BODY));
    let old_offer = Id::from_hex(news["params"]["delivery"].as_str().unwrap()).unwrap();
    assert_eq!(f.receipts(0), 0);
    assert_eq!(ledger().unresolved().unwrap().len(), 1);
    drop(stream); // No confirmation or provider presentation has happened.

    let (new_revision, new_root) = with_node(&f.runtime.node, |node| {
        let ws = &f.workspaces[0];
        let view = node.config()?;
        let carried = node.carry_workspace_sources(&view, ws,
            ws.routes.iter().map(|(&role, &root)| (role, root)).collect(), vec![], None, true)?;
        assert_eq!((carried.missing_after, carried.outstanding_after), (Some(0), Some(0)));
        let target = carried.target.unwrap();
        assert_ne!(target, old_root);
        let route = entity! { metadata::tag: PROJECT_DESTINATION, config::selects: target };
        let edit = entity! { metadata::tag: crate::node_schema::WORKSPACE,
            config::anchor: ws.anchor, metadata::name: ws.label.as_str(),
            crate::node_schema::enrolled: true, metadata::supersedes: ws.id,
            crate::node_schema::workspace_route*: route };
        let revision = edit.root().unwrap();
        node.writer.commit(&mut node.pile, node.config, edit)?;
        node.pile.flush()?;
        let view = node.config()?;
        assert!(view.runtime_workspace(ws.id)?.is_none());
        let successor = view.runtime_workspace(revision)?.unwrap();
        assert_eq!(successor.anchor, ws.anchor);
        assert_eq!(successor.label, ws.label);
        assert_eq!(successor.routes[&schemas::orient::RECEIPTS_SCOPE_ID], target);
        Ok((revision, target))
    }).unwrap();
    assert_eq!(f.confirm(&old_token, &old_session, old_offer).1["error"]["code"], -32010);
    assert_eq!(f.receipts(0), 0);
    assert_eq!(ledger().unresolved().unwrap().len(), 1);

    let (new_token, new_identity) = provision(&f.layout, signer_bytes, new_revision,
        f.a.persona, new_root.raw, Some(f.a.binding), "successor");
    assert_ne!(new_identity.binding, f.a.binding);
    // Let the ordinary profile watcher discover the changed policy. No injected
    // authority or direct refresh call participates in this rehearsal.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while f.runtime.delivery.resolve(&new_token).is_err() {
        assert!(std::time::Instant::now() < deadline, "profile was not refreshed");
        std::thread::sleep(Duration::from_millis(20));
    }
    let successor_session = f.initialize(&new_token, true);
    let mut held = f.stream(&new_token, &successor_session);
    let notice = next(&mut held);
    assert_eq!(notice["method"], "notifications/erlkonig/held");
    assert_eq!(notice["params"], json!({"deliveries":[],"blocked":true}));
    assert_eq!(f.confirm(&new_token, &successor_session, old_offer).1["error"]["code"], -32602);
    let retired = f.confirm(&old_token, &old_session, old_offer);
    assert_eq!(retired.0, 403, "retired profile credential: {retired:?}");
    assert_eq!(ledger().unresolved().unwrap().len(), 1);
    drop(held);

    let receipts_at = |node: &mut NodeStore, root| -> anyhow::Result<usize> {
        node.pile.refresh()?;
        let snapshot = node.pile.snapshot()?;
        let source = Collection::<blobencodings::SimpleArchive>::open(&snapshot, root)?;
        let facts: TribleSet = snapshot.collection(source)?.view()?;
        let event = f.event;
        Ok(triblespace::macros::find!(receipt: Id, triblespace::macros::pattern!(&facts,
            [{ ?receipt @ schemas::orient::presentation::event: event }])).count())
    };
    assert_eq!(with_node(&f.runtime.node, |node| receipts_at(node, new_root)).unwrap(), 0);
    assert_eq!(f.receipts(0), 0);
    // The test knows this synthetic offer was never presented. Release only
    // its original binding, then let the successor obtain its own new offer.
    ledger().release(&old_binding, old_offer).unwrap();
    let retry = f.initialize(&new_token, true);
    let mut stream = f.stream(&new_token, &retry);
    let news = next(&mut stream);
    assert_eq!(news["method"], "notifications/erlkonig/news");
    assert!(news["params"]["report"].as_str().unwrap().contains(BODY));
    let fresh = Id::from_hex(news["params"]["delivery"].as_str().unwrap()).unwrap();
    assert_ne!(fresh, old_offer);
    let first = f.confirm(&new_token, &retry, fresh).1;
    assert_eq!(first["result"]["settled"], true);
    assert_eq!(first["result"]["already"], false);
    assert_eq!(f.confirm(&new_token, &retry, fresh).1["result"]["already"], true);
    assert_eq!(f.receipts(0), 0);
    assert_eq!(with_node(&f.runtime.node, |node| receipts_at(node, new_root)).unwrap(), 1);
    assert!(ledger().unresolved().unwrap().is_empty());
    drop(stream);
    f.runtime.finish().unwrap();
    let mut reopened = NodeStore::open_node(&f.layout.default_pile(), &f.layout.bootstrap().key).unwrap();
    assert_eq!(receipts_at(&mut reopened, old_root).unwrap(), 0);
    assert_eq!(receipts_at(&mut reopened, new_root).unwrap(), 1);
    reopened.close().unwrap();
    assert!(ledger().unresolved().unwrap().is_empty());
}

#[test]
fn runtime_delivery_actual_stdio_bridge_offers_idle_news_then_confirms_its_flush() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let f = Fixture::new(true);
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let (mut client, input) = tokio::io::duplex(8192);
        let (output, received) = tokio::io::duplex(65536);
        let bridge = crate::transport::channel::forward(&f.layout, &f.url, f.credential.secret(), input, output);
        let client = async {
            let mut lines = tokio::io::BufReader::new(received).lines();
            client.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"original-id\",\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"scratch\",\"version\":\"0\"}}}\n").await.unwrap();
            let initialized: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(initialized["id"], "original-id");
            assert!(initialized.pointer("/result/capabilities/experimental/claude~1channel").is_some());
            client.write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n").await.unwrap();
            // Stdin stays open and idle: this line is initiated by Runtime.
            let news: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(news["method"], "notifications/claude/channel");
            assert!(news["params"]["content"].as_str().unwrap().contains(BODY));
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while f.receipts(0) == 0 {
                assert!(tokio::time::Instant::now() < deadline, "bridge never confirmed flushed offer");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert_eq!(f.receipts(0), 1);
            assert_eq!(f.receipts(1), 0);
            assert!(f.ledger().unresolved().unwrap().is_empty());
            client.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":\"still-tools\",\"method\":\"tools/list\"}\n").await.unwrap();
            let reply: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(reply["id"], "still-tools", "internal confirmation must not leak to stdout");
            assert!(reply["result"]["tools"].as_array().unwrap().len() > 1);
            drop(client);
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async { tokio::join!(bridge, client) }).await.unwrap();
        result.unwrap();
    });
}

/// Keep four independent offers open. A confirmed last reader must not wait
/// for the first reader, or publish any of its neighbours' receipts.
#[test]
fn runtime_delivery_four_profiles_share_one_store_while_waiting_for_confirmation() {
    use crate::runtime::delivery_policy::{POLICY, PROFILES, bind_command};
    use std::{fs, os::unix::fs::PermissionsExt};

    let mut recipients = Vec::new();
    let mut f = Fixture::configured(false, |layout, node, signer, workspaces, _| {
        let profiles = layout.dir.join(PROFILES);
        let owner = layout.dir.join("orient");
        for dir in [&profiles, &owner] {
            fs::create_dir(dir).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::set_permissions(&layout.dir, fs::Permissions::from_mode(0o700)).unwrap();
        let snapshot = node.pile.snapshot().unwrap();
        let people = Collection::<blobencodings::SimpleArchive>::open(
            &snapshot,
            workspaces[0].routes[&schemas::relations::DEFAULT_SCOPE_ID],
        )
        .unwrap();
        let messages = Collection::<blobencodings::SimpleArchive>::open(
            &snapshot,
            workspaces[0].routes[&schemas::message::DEFAULT_SCOPE_ID],
        )
        .unwrap();
        for index in 0..4 {
            let name = format!("recipient-{index}");
            let persona = *genid();
            let workspace = &workspaces[index % 2];
            let (facts, _, _) = faculties::relations::person_fragment(
                persona,
                faculties::relations::ProfileInput {
                    label: name.clone(),
                    ..Default::default()
                },
            )
            .unwrap();
            node.pile.commit(people, signer, facts).unwrap();
            let (facts, event) = faculties::message::message_fragment(
                *genid(),
                &faculties::message::Recipient::Person(persona),
                &name,
                faculties::clock::point_now().unwrap(),
            );
            node.pile.commit(messages, signer, facts).unwrap();
            let dir = profiles.join(&name);
            fs::create_dir(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
            let policy = json!({
                "provider":"claude-channel", "expected_signer":hex::encode(signer.verifying_key().to_bytes()),
                "workspace":format!("{:x}",workspace.id), "persona":format!("{persona:x}"),
                "receipt_root":hex::encode(workspace.routes[&schemas::orient::RECEIPTS_SCOPE_ID].raw),
                "owner_dir":owner, "pause_files":[]
            });
            crate::status::write_atomic(&dir.join(POLICY), &serde_json::to_vec(&policy).unwrap())
                .unwrap();
            let child = layout.dir.parent().unwrap().join(&name);
            fs::create_dir(&child).unwrap();
            fs::set_permissions(&child, fs::Permissions::from_mode(0o700)).unwrap();
            let file = child.join("token");
            bind_command(&[
                "--data-dir".into(),
                layout.dir.clone().into_os_string(),
                "--profile".into(),
                name.clone().into(),
                "--conversation".into(),
                name.clone().into(),
                "--credential-file".into(),
                file.clone().into_os_string(),
            ])
            .unwrap();
            recipients.push((crate::credentials::load(&file).unwrap(), event, name));
        }
    });
    #[cfg(target_os = "linux")]
    let descriptors = {
        let path = f.layout.default_pile().canonicalize().unwrap();
        move || {
            fs::read_dir("/proc/self/fd")
                .unwrap()
                .flatten()
                .filter_map(|entry| fs::read_link(entry.path()).ok())
                .filter(|target| target == &path)
                .count()
        }
    };
    let mut pending = Vec::new();
    #[cfg(target_os = "linux")]
    let mut counts = Vec::new();
    for (token, _, name) in &recipients {
        let session = f.initialize(token, true);
        let mut stream = f.stream(token, &session);
        let news = next(&mut stream);
        assert!(news["params"]["report"].as_str().unwrap().contains(name));
        let id = Id::from_hex(news["params"]["delivery"].as_str().unwrap()).unwrap();
        pending.push((session, stream, id));
        // A pending acceptance must release the store needed to confirm it.
        // Check before starting the next stream so a lifetime lock fails fast.
        assert!(
            f.runtime
                .delivery
                .storage
                .try_with_store(|_, _, _| Ok(()))
                .unwrap()
                .is_some()
        );
        #[cfg(target_os = "linux")]
        {
            let count = descriptors();
            let status = fs::read_to_string("/proc/self/status").unwrap();
            let anon = status
                .lines()
                .find(|line| line.starts_with("RssAnon:"))
                .unwrap();
            eprintln!("profiles={} pile_fds={count} {anon}", pending.len());
            counts.push(count);
        }
    }
    #[cfg(target_os = "linux")]
    assert_eq!(counts, [counts[0]; 4]);
    for i in [3, 0] {
        let (token, event, _) = &recipients[i];
        let (session, _, id) = &pending[i];
        f.event = *event;
        assert_eq!(f.receipts(i % 2), 0);
        assert_eq!(f.confirm(token, session, *id).1["result"]["already"], false);
        assert_eq!(f.receipts(i % 2), 1);
        assert_eq!(f.receipts(1 - i % 2), 0);
    }
    f.event = recipients[1].1;
    assert_eq!(f.receipts(1), 0);
    f.runtime.begin_shutdown();
    drop(pending);
    f.runtime.finish().unwrap();
    #[cfg(target_os = "linux")]
    assert_eq!(descriptors(), 0);
}
