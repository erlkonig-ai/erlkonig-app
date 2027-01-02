use super::*;
use crate::runtime::{ResidentModel, ResidentSessions, ResidentStop};
use drive::invocation::ToolInvocation;
use drive::mind::{
    ArchiveRenderer, ContextImage, ContextItem, ContextPart, ContextReplacementFailure,
    ContextSystemSegment, Decision, Mind, Turn,
};
use drive::shell::PreparedShell;
use drive::world::MergedView;
use std::sync::atomic::{AtomicUsize, Ordering};
use triblespace::core::metadata;

const NAMES: [&str; 2] = ["resident-one", "resident-two"];
fn model_identity() -> Fragment {
    entity! { metadata::name: "controlled embedded model" }
}
#[derive(Default)]
struct Measurements {
    binds: AtomicUsize,
    opening_error: Mutex<Option<anyhow::Error>>,
    goals: bool,
    non_delegating: bool,
    replies: Mutex<Vec<(String, bool, String)>>,
    permits: [AtomicUsize; 2],
    queries: [AtomicUsize; 2],
    resumed: Mutex<Vec<(usize, Id, Vec<String>)>>,
    hold_first: std::sync::atomic::AtomicBool,
    preparing: std::sync::atomic::AtomicBool,
    opening: Mutex<Vec<drive::world::Event>>,
    wake_visual_impressions: Mutex<Vec<(usize, Vec<Vec<u8>>)>>,
    visual_maintainer_starts: AtomicUsize,
    accepts_image: bool,
    camera_wake: bool,
    organ_sender: Option<iroh_base::EndpointId>,
    semantic_camera_threshold: Option<f32>,
    semantic_veto: std::sync::atomic::AtomicBool,
    semantic_calls: AtomicUsize,
    live_video_stream: bool,
    live_video_last: Mutex<Option<Vec<u8>>>,
    live_video_pending: Mutex<Option<(u64, Vec<u8>)>>,
    live_video_next_tok: AtomicUsize,
    refused_camera: Mutex<Option<u64>>,
    sensed: Mutex<Vec<(String, String, Vec<u8>, Option<drive::world::CaptureTiming>)>>,
    exhaust_on_first_result: std::sync::atomic::AtomicBool,
    always_exhaust: std::sync::atomic::AtomicBool,
    resumed_results: Mutex<Vec<(usize, Id, Vec<String>)>>,
}
#[derive(Clone)]
struct Model(
    Arc<Measurements>,
    usize,
    Option<(drive::context::ModelBudget, usize)>,
    Option<(Id, usize)>,
    Option<String>,
);
impl Model {
    fn new(slots: usize) -> Self {
        Self(Arc::default(), slots, None, None, None)
    }
    fn with_visual_memory(
        mut self,
        budget: (drive::context::ModelBudget, usize),
        visual_model: Option<(Id, usize)>,
    ) -> Self {
        self.2 = Some(budget);
        self.3 = visual_model;
        self
    }
    fn with_soma_url(mut self, url: String) -> Self {
        self.4 = Some(url);
        self
    }
}
impl ResidentModel for Model {
    fn spec(&self) -> Id {
        model_identity().root().unwrap()
    }
    fn slots(&self) -> usize {
        self.1
    }
    fn system(&self, name: &str) -> String {
        format!("Test window for {name}")
    }
    fn memory_budget(&self) -> Option<(drive::context::ModelBudget, usize)> {
        self.2
    }
    fn visual_impression_model(&self) -> Option<(Id, usize)> {
        self.3
    }
    fn folds(&self) -> bool {
        false
    }
    fn camera_wake(&self) -> Option<drive::perception::CameraWakeConfig> {
        self.0.camera_wake.then_some(drive::perception::CameraWakeConfig {
            cooldown_s: 0.0,
            semantic_threshold: self.0.semantic_camera_threshold,
            ..Default::default()
        })
    }
    fn organ_sender(&self) -> Option<iroh_base::EndpointId> {
        self.0.organ_sender
    }
    fn soma_url(&self) -> Option<&str> {
        self.4.as_deref()
    }
    fn bind(&self, _: ResidentStop) -> Result<Arc<dyn ResidentSessions>> {
        self.0.binds.fetch_add(1, Ordering::SeqCst);
        Ok(Arc::new(self.clone()))
    }
}
impl ResidentSessions for Model {
    fn attach(
        &self,
        prepared: PreparedShell,
        stop: ResidentStop,
    ) -> Result<(PreparedShell, Box<dyn Mind>)> {
        let native = prepared.native().unwrap();
        let index = NAMES
            .iter()
            .position(|name| *name == native.persona())
            .unwrap();
        if self.0.goals {
            let tools = native
                .catalog()
                .tools()
                .filter(|(t, _)| t.name.starts_with("goals_"))
                .map(|(t, _)| t.name)
                .collect::<Vec<_>>();
            assert!(tools.contains(&"goals_list"));
            assert!(tools.contains(&"goals_note"));
            if self.0.non_delegating {
                assert!(!tools.contains(&"goals_guest_list"));
                assert!(native.catalog().hidden_native_names().any(|n| n == "goals_guest_list"));
            } else {
                assert_eq!(tools.len(), 12, "eleven tools plus the guest-only alias");
                let resumed = native.resumes().is_some();
                assert_eq!(tools.contains(&"goals_guest_list"), !resumed);
                assert_eq!(tools.contains(&"goals_after_rollover"), resumed);
            }
            assert_eq!(tools.iter().filter(|t| **t == "goals_add").count(), 1);
        }
        let tail = native.resumes();
        let wake_events = prepared.wake_events(0);
        let visual_impressions: Vec<Vec<u8>> = wake_events
            .iter()
            .filter_map(|ev| match &ev.payload {
                drive::world::Payload::Result { content, .. } => Some(content.parts()),
                _ => None,
            })
            .flatten()
            .filter_map(|part| match part {
                drive::content::ContentPart::Image { bytes, mime_type }
                    if drive::content::is_nvfp4_visual_impression_mime(mime_type.as_str()) =>
                {
                    Some(bytes.to_vec())
                }
                _ => None,
            })
            .collect();
        self.0
            .wake_visual_impressions
            .lock()
            .unwrap()
            .push((index, visual_impressions));
        if index == 0 && self.0.hold_first.load(Ordering::Acquire) {
            *self.0.opening.lock().unwrap() = wake_events;
            self.0.preparing.store(true, Ordering::Release);
            tokio::runtime::Builder::new_current_thread()
                .build()?
                .block_on(stop.reads().cancelled());
            stop.reads().check()?;
        }
        Ok((
            prepared,
            Box::new(Script {
                model: self.clone(),
                index,
                stop,
                tail,
                epoch: 0,
                position: 0,
            }),
        ))
    }
    fn start_visual_impressions(&self, storage: faculties::storage::Storage) -> Result<()> {
        self.0
            .visual_maintainer_starts
            .fetch_add(1, Ordering::SeqCst);
        let mem = faculties::memory::Memory::with_storage(storage.clone());
        let model_root = self.3.unwrap();
        let _ = mem.pending_visual_impressions(model_root.0)?;
        storage.finish(Ok(()))
    }
}
struct Script {
    model: Model,
    index: usize,
    stop: ResidentStop,
    tail: Option<Id>,
    epoch: u64,
    position: u64,
}
impl Mind for Script {
    fn label(&self) -> &str {
        "controlled embedded model"
    }
    fn supports_image_input(&self) -> bool {
        self.model.0.accepts_image
    }
    fn supports_semantic_scene_change(&self) -> bool {
        self.model.0.semantic_camera_threshold.is_some()
    }
    fn preview_live_video_frame(
        &mut self,
        jpeg_bytes: &[u8],
        _camera_epoch: Option<u64>,
        force_keyframe: bool,
    ) -> Result<Option<drive::mind::LiveVideoFrame>> {
        if !self.model.0.live_video_stream {
            return Ok(None);
        }
        let prev = self.model.0.live_video_last.lock().unwrap().clone();
        if !force_keyframe && prev.as_deref() == Some(jpeg_bytes) {
            return Ok(Some(drive::mind::LiveVideoFrame::Dropped));
        }
        let is_keyframe = force_keyframe || prev.is_none();
        let tokens = if is_keyframe { 16 } else { 8 };
        let fill = if is_keyframe { 0xA5u8 } else { 0x5Au8 };
        let tok = self.model.0.live_video_next_tok.fetch_add(1, Ordering::SeqCst) as u64 + 1;
        *self.model.0.live_video_pending.lock().unwrap() = Some((tok, jpeg_bytes.to_vec()));
        Ok(Some(drive::mind::LiveVideoFrame::Compressed {
            bytes: vec![fill; tokens * 1728],
            is_keyframe,
            tokens,
            commit_token: tok,
        }))
    }
    fn commit_live_video_frame(&mut self, commit_token: u64) {
        let mut pending = self.model.0.live_video_pending.lock().unwrap();
        if pending.as_ref().is_some_and(|(t, _)| *t == commit_token) {
            if let Some((_, bytes)) = pending.take() {
                *self.model.0.live_video_last.lock().unwrap() = Some(bytes);
            }
        }
    }
    fn semantic_scene_change_score(&mut self, baseline: &[u8], candidate: &[u8]) -> Result<f32> {
        self.model.0.semantic_calls.fetch_add(1, Ordering::SeqCst);
        if baseline == candidate {
            return Ok(0.0);
        }
        if self.model.0.semantic_veto.load(Ordering::Acquire) {
            return Ok(0.35);
        }
        Ok(0.95)
    }
    fn archive_model(&self) -> Option<Fragment> {
        Some(model_identity())
    }
    fn archive_renderer(&self) -> Result<Option<ArchiveRenderer>> {
        if let Some(error) = self.model.0.opening_error.lock().unwrap().take() {
            return Err(error);
        }
        Ok(Some(ArchiveRenderer {
            template: "literal".into(),
            tokenizer: "none".into(),
            codec: "test".into(),
        }))
    }
    fn archive_system_segments(&self, text: &str) -> Result<Option<Vec<ContextSystemSegment>>> {
        Ok(Some(vec![ContextSystemSegment::Content(text.into())]))
    }
    fn archive_tool_body(&self, call: &ToolInvocation) -> Result<Option<String>> {
        Ok(Some(serde_json::to_string(&(
            call.name(),
            call.arguments(),
        ))?))
    }
    fn replay_tool_body(&self, text: &str) -> Result<ToolInvocation> {
        let (name, args): (String, _) = serde_json::from_str(text)?;
        ToolInvocation::host(name, args)
    }
    fn context_epoch(&self) -> u64 {
        self.epoch
    }
    fn replace_context(
        &mut self,
        next: u64,
        image: &ContextImage,
    ) -> std::result::Result<(), ContextReplacementFailure> {
        if let Some(tail) = self.tail.take() {
            let words = image
                .history
                .iter()
                .filter_map(|item| match item {
                    ContextItem::Response(response) => Some(&response.parts),
                    _ => None,
                })
                .flatten()
                .filter_map(|part| match part {
                    ContextPart::Text(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
            // The final guest write filled the old context. Observe its
            // result from the replacement image, before issuing another call.
            if self.model.0.goals {
                let (name, result) = image.history.iter().rev().find_map(|item| match item {
                    ContextItem::Input(drive::mind::ContextInput::CommandResult {
                        command, result, decision_id: Some(_), ..
                    }) => Some((command.name(), result)),
                    _ => None,
                }).expect("resumed guest result");
                self.model.0.replies.lock().unwrap().push((
                    name.to_owned(),
                    result.is_error,
                    result.content.text_projection().into_owned(),
                ));
            }
            let result_cmds = image
                .history
                .iter()
                .filter_map(|item| match item {
                    ContextItem::Input(drive::mind::ContextInput::CommandResult {
                        command, ..
                    }) => Some(command.name().to_owned()),
                    _ => None,
                })
                .collect();
            self.model
                .0
                .resumed_results
                .lock()
                .unwrap()
                .push((self.index, tail, result_cmds));
            self.model
                .0
                .resumed
                .lock()
                .unwrap()
                .push((self.index, tail, words));
        }
        self.epoch = next;
        self.position = image.monologue_end;
        Ok(())
    }
    fn admit_observation(
        &mut self,
        events: &[drive::world::Event],
    ) -> Result<drive::mind::ObservationAdmission> {
        if self.model.0.camera_wake {
            for event in events {
                if let drive::world::Payload::Sensed {
                    capture: Some(drive::world::CaptureTiming::CameraSceneChange(h, _)), ..
                } = &event.payload {
                    let mut refused = self.model.0.refused_camera.lock().unwrap();
                    if refused.is_none() {
                        assert_eq!(self.model.0.queries[self.index].load(Ordering::Acquire), 1);
                        *refused = Some(h.seq);
                    }
                    if *refused == Some(h.seq) {
                        return Ok(drive::mind::ObservationAdmission::ReplaceContext);
                    }
                }
            }
        }
        let has_model_result = events.iter().any(|ev| {
            matches!(
                &ev.payload,
                drive::world::Payload::Result {
                    decision_id: Some(_),
                    ..
                }
            )
        });
        if has_model_result
            && (self.model.0.always_exhaust.load(Ordering::Acquire)
                || self
                    .model
                    .0
                    .exhaust_on_first_result
                    .swap(false, Ordering::AcqRel))
        {
            return Ok(drive::mind::ObservationAdmission::ReplaceContext);
        }
        Ok(drive::mind::ObservationAdmission::Ready)
    }
    fn take_exhaust(&mut self) -> Fragment {
        entity! { metadata::name: NAMES[self.index] }
    }
    fn observe(&mut self, view: MergedView<'_>) -> Turn {
        for event in view.events {
            if let drive::world::Payload::Sensed {
                source,
                content_type,
                bytes,
                capture,
            } = &event.payload
            {
                self.model.0.sensed.lock().unwrap().push((
                    source.clone(),
                    content_type.clone(),
                    bytes.clone(),
                    capture.clone(),
                ));
            }
        }
        if self.model.0.goals {
            for event in view.events {
                if let drive::world::Payload::Result {
                    decision_id: Some(_),
                    command,
                    content,
                    is_error,
                    ..
                } = &event.payload
                {
                    self.model.0.replies.lock().unwrap().push((
                        command.name().to_owned(),
                        *is_error,
                        content.text_projection().into_owned(),
                    ));
                }
            }
        }
        let n = self.model.0.queries[self.index].fetch_add(1, Ordering::SeqCst) + 1;
        while self.model.0.permits[self.index].load(Ordering::Acquire) < n
            && !self.stop.flag().load(Ordering::Acquire)
        {
            thread::sleep(Duration::from_millis(5));
        }
        let text = format!("{} turn {n}", NAMES[self.index]);
        if self.stop.flag().load(Ordering::Acquire) {
            return Turn::new(
                text,
                Decision::no_action(0, self.position, view.watermark, "stop"),
            );
        }
        if self.model.0.camera_wake || self.model.0.live_video_stream {
            return Turn::new(text, Decision::no_action(0, self.position, view.watermark, "park"));
        }
        let (name, args) = if self.model.0.goals {
            match n {
                1 => (
                    "goals_add",
                    serde_json::json!({"title":"local guest write"}),
                ),
                2 if !self.model.0.non_delegating => ("goals_guest_list", serde_json::json!({})),
                2 => ("goals_list", serde_json::json!({})),
                3 => (
                    "goals_add",
                    serde_json::json!({"title":"must not fall through"}),
                ),
                4 => ("goals_add", serde_json::json!({"title":"after withdrawal"})),
                5 => ("goals_add", serde_json::json!({"title":"guest reselected"})),
                6 => ("goals_after_rollover", serde_json::json!({})),
                _ => unreachable!(),
            }
        } else {
            ("tool_schema", serde_json::json!({"name":"knowledge_show"}))
        };
        let call = ToolInvocation::host(name, serde_json::from_value(args).unwrap()).unwrap();
        let span = format!("\n{}\n", call.label());
        let start = self.position + text.len() as u64;
        self.position = start + span.len() as u64;
        Turn::new(
            format!("{text}{span}"),
            Decision::fire_projected(
                call,
                span,
                start,
                self.position,
                view.watermark,
                "read the named tool",
            ),
        )
    }
}
fn wait(runtime: &Runtime, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        // An Archive write may precede its index. Require both the expected
        // result and a clean placement pass, even if the result arrives first.
        let status = runtime.status();
        assert!(!status.zooid_placement_provision_lost, "{status:?}");
        if status.zooid_placement_problem.is_none() && condition() {
            return;
        }
        assert!(Instant::now() < deadline, "resident deadline: {status:?}");
        thread::sleep(Duration::from_millis(10));
    }
}
const NEWS_ROLES: &[(Id, &str)] = &[
        (
            faculties::schemas::swarm_health::DEFAULT_SCOPE_ID,
            "swarm-health",
        ),
        (
            faculties::schemas::orient::RECEIPTS_SCOPE_ID,
            "orient-receipts",
        ),
        (faculties::schemas::discord::DEFAULT_SCOPE_ID, "discord"),
        (faculties::schemas::mail::DEFAULT_SCOPE_ID, "mail"),
        (faculties::schemas::teams::DEFAULT_SCOPE_ID, "teams"),
        (faculties::schemas::habit::DEFAULT_SCOPE_ID, "habit"),
];

fn declared(temp: &tempfile::TempDir, model: &Model, names: &[&str]) -> Result<(Scratch, Spawn)> {
    let (layout, signer) = scratch_identity(&temp.path().join("node"))?;
    let policy = triblespace::core::collection::private_policy(signer.verifying_key());
    let mut fixture = Scratch::configure_switched(
        layout,
        signer,
        policy,
        genid().id,
        &Fragment::empty(),
        false,
    )?;
    let mut node = fixture.node()?;
    let view = node.config()?;
    let mut workspace = view.workspace(fixture.provision.workspace)?.unwrap();
    for (role, name) in [
        (faculties::schemas::cognition::DEFAULT_SCOPE_ID, "cognition"),
        (faculties::schemas::compass::DEFAULT_SCOPE_ID, "compass"),
        (
            faculties::schemas::memory::DEFAULT_SCOPE_ID,
            "memory-journal",
        ),
    ] {
        let collection = node.writer.private_collection(&mut node.pile, name)?;
        workspace.routes.insert(role, collection.handle());
    }
    if model.0.camera_wake || model.0.live_video_stream {
        for &(role, name) in NEWS_ROLES {
            let collection = node.writer.private_collection(&mut node.pile, name)?;
            workspace.routes.insert(role, collection.handle());
        }
    }
    fixture.provision.workspace = node.put_workspace(&view, &workspace)?;
    node.close()?;
    fixture.provision = fixture
        .provision
        .clone()
        .with_model(Arc::new(model.clone()))?;
    let publisher = fixture.fixture_spawn()?;
    for name in names {
        declare_named(&publisher, model, name)?;
    }
    Ok((fixture, publisher))
}

fn declare_named(publisher: &Spawn, model: &Model, name: &str) -> Result<()> {
    let brief = format!("Brief for {name}");
    seed_named_zooid(publisher, name, &brief)?;
    let mut declare = DeclareWish {
        model_spec: Some(model.spec()),
        ..Default::default()
    };
    if model.0.non_delegating {
        declare.launch.rights = Some(faculties::spawn::declaration::Rights::requested(
            publisher.storage(), &["read".into(), "write".into()],
        )?);
    }
    publisher.spawn(&SpawnRequest {
        name: Some(name.into()),
        brief: Some(brief),
        spawner: PUBLISHER.into(),
        place: PlaceWish::Here,
        declare,
        occurrence: None,
    })?;
    let index = NAMES.iter().position(|&n| n == name).unwrap();
    model.0.permits[index].store(1, Ordering::Release);
    Ok(())
}

#[test]
#[cfg(all(feature = "embedded-mini", target_os = "linux"))]
fn local_mind_provisioning_checks_workspace_without_opening_the_model() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (fixture, publisher) = declared(&temp, &Model::new(2), &[])?;
    let path = temp.path().join("shared-model.json");
    let model_file = temp.path().join("model-not-opened.pile");
    let spec = genid().id;
    let root = genid().id;
    let collection =
        publisher.storage().selected_workspace().unwrap().routes[&schema::DEFAULT_SCOPE_ID];
    let mut provision = serde_json::json!({
        "workspace": format!("{:x}", fixture.provision.workspace), "model_spec": format!("{spec:x}"),
        "model_root": format!("{root:x}"), "model_pile": model_file, "model_collection": hex::encode(collection.raw),
        "system_prompt": "scratch", "context_window_tokens": 1024, "memory_chars": 256,
        "initial_token_price_limit": 1024, "required_available_bytes": 1,
        "resource_policy": { "evidence": "synthetic parser fixture", "bind_host_bytes": 1, "bind_charged_bytes": 1,
            "reserve_host_bytes": 1, "reserve_charged_bytes": 1, "reclaim_credit_cap_bytes": 0,
            "full_stall_avg10_limit_percent": 10, "host_full_stall_avg10_limit_percent": 10 },
        "max_sessions": 2, "total_context_tokens": 2048, "resident_kv_tokens": 256, "tensor_pool_bytes": 1024
    });
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    let bound = fixture
        .provision
        .clone()
        .with_local_mind(&path)?
        .model
        .unwrap();
    assert_eq!(bound.spec(), spec);
    assert_eq!(bound.slots(), 2);
    // The existing provision above omits the independent upload budget.
    // A positive explicit value is accepted without opening the model;
    // zero must not silently disable the requested bound.
    provision["host_upload_bytes"] = 4096.into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    fixture.provision.clone().with_local_mind(&path)?;
    provision["host_upload_bytes"] = 0.into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    assert!(fixture.provision.clone().with_local_mind(&path).is_err());
    provision["host_upload_bytes"] = 4096.into();
    // Explicit global_kv_format values are accepted without opening the model;
    // unknown formats fail closed.
    for fmt in ["nvfp4", "fp8", "fp8_e4m3", "bf16"] {
        provision["global_kv_format"] = fmt.into();
        std::fs::write(&path, serde_json::to_vec(&provision)?)?;
        fixture.provision.clone().with_local_mind(&path)?;
    }
    provision["global_kv_format"] = "int2".into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    assert!(fixture.provision.clone().with_local_mind(&path).is_err());
    provision["global_kv_format"] = "nvfp4".into();
    provision["workspace"] = format!("{:x}", genid().id).into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    let refused = fixture.provision.with_local_mind(&path).err().unwrap();
    assert!(format!("{refused:#}").contains("another workspace"));
    assert!(!model_file.exists());
    publisher.storage().close()
}

#[test]
#[cfg(all(feature = "embedded-nano", target_os = "linux"))]
fn local_mind_nano_provisioning_checks_workspace_and_options_without_opening_the_model() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (fixture, publisher) = declared(&temp, &Model::new(2), &[])?;
    let path = temp.path().join("shared-nano.json");
    let model_file = temp.path().join("nano-not-opened.pile");
    let spec = genid().id;
    let root = genid().id;
    let collection =
        publisher.storage().selected_workspace().unwrap().routes[&schema::DEFAULT_SCOPE_ID];
    let mut provision = serde_json::json!({
        "kind": "nano",
        "workspace": format!("{:x}", fixture.provision.workspace),
        "model_spec": format!("{spec:x}"),
        "model_root": format!("{root:x}"),
        "model_pile": model_file,
        "model_collection": hex::encode(collection.raw),
        "system_prompt": "scratch",
        "context_window_tokens": 1_048_576,
        "memory_chars": 256,
        "initial_token_price_limit": 1_048_576,
        "required_available_bytes": 1,
        "resource_policy": {
            "evidence": "synthetic nano parser fixture",
            "bind_host_bytes": 1,
            "bind_charged_bytes": 1,
            "reserve_host_bytes": 1,
            "reserve_charged_bytes": 1,
            "reclaim_credit_cap_bytes": 0,
            "full_stall_avg10_limit_percent": 10,
            "host_full_stall_avg10_limit_percent": 10
        },
        "max_sessions": 2,
        "tensor_pool_bytes": 1024
    });
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    let bound = fixture
        .provision
        .clone()
        .with_local_mind(&path)?
        .model
        .unwrap();
    assert_eq!(bound.spec(), spec);
    assert_eq!(bound.slots(), 2);

    // Optional upload and reclaim limits accept positive integers and reject zero.
    provision["host_upload_bytes"] = 4096.into();
    provision["bind_file_reclaim_bytes"] = 8192.into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    fixture.provision.clone().with_local_mind(&path)?;
    provision["host_upload_bytes"] = 0.into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    assert!(fixture.provision.clone().with_local_mind(&path).is_err());
    provision["host_upload_bytes"] = 4096.into();
    provision["bind_file_reclaim_bytes"] = 0.into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    assert!(fixture.provision.clone().with_local_mind(&path).is_err());
    provision["bind_file_reclaim_bytes"] = 8192.into();

    // Reasoning effort and sampling options fail closed on invalid values.
    for effort in ["none", "low", "high", "max"] {
        provision["reasoning_effort"] = effort.into();
        std::fs::write(&path, serde_json::to_vec(&provision)?)?;
        fixture.provision.clone().with_local_mind(&path)?;
    }
    provision["reasoning_effort"] = "medium".into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    assert!(fixture.provision.clone().with_local_mind(&path).is_err());
    provision["reasoning_effort"] = "high".into();

    provision["temperature"] = (-0.1).into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    assert!(fixture.provision.clone().with_local_mind(&path).is_err());
    provision["temperature"] = 0.6.into();

    provision["context_window_tokens"] = 1_048_577.into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    assert!(fixture.provision.clone().with_local_mind(&path).is_err());
    provision["context_window_tokens"] = 1_048_576.into();

    // Unknown kind and mismatched workspace fail closed.
    provision["kind"] = "unknown".into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    assert!(fixture.provision.clone().with_local_mind(&path).is_err());
    provision["kind"] = "nano".into();

    provision["workspace"] = format!("{:x}", genid().id).into();
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    let refused = fixture.provision.with_local_mind(&path).err().unwrap();
    assert!(format!("{refused:#}").contains("another workspace"));
    assert!(!model_file.exists());
    publisher.storage().close()
}

#[test]
#[cfg(all(feature = "embedded-nano", target_os = "linux"))]
fn owner_cuda_guard_single_read_skips_mini_and_enforces_nano_admission_before_retain() -> Result<()>
{
    let temp = tempfile::tempdir()?;
    let mini_path = temp.path().join("mini-single-read.json");
    let nano_path = temp.path().join("nano-single-read.json");
    let model_file = temp.path().join("never-opened.pile");
    let ws = genid().id;
    let spec = genid().id;
    let root = genid().id;
    let collection = "00".repeat(32);

    // 1. Mini provision (omitted kind): read once, file removed, install_process_cuda_guard
    //    returns Ok(None) so Stars' Mini-only path stays untouched.
    let mini_json = serde_json::json!({
        "workspace": format!("{ws:x}"),
        "model_spec": format!("{spec:x}"),
        "model_root": format!("{root:x}"),
        "model_pile": model_file,
        "model_collection": collection,
        "system_prompt": "scratch",
        "context_window_tokens": 1024,
        "memory_chars": 256,
        "initial_token_price_limit": 1024,
        "required_available_bytes": 1,
        "resource_policy": {
            "evidence": "mini-noop",
            "bind_host_bytes": 1,
            "bind_charged_bytes": 1,
            "reserve_host_bytes": 1,
            "reserve_charged_bytes": 1,
            "reclaim_credit_cap_bytes": 0,
            "full_stall_avg10_limit_percent": 10,
            "host_full_stall_avg10_limit_percent": 10
        },
        "max_sessions": 2,
        "total_context_tokens": 2048,
        "resident_kv_tokens": 256,
        "tensor_pool_bytes": 1024
    });
    std::fs::write(&mini_path, serde_json::to_vec(&mini_json)?)?;
    let mini_control = crate::pile_upgrade::StartupControl::new(false).with_local_mind(mini_path.clone())?;
    std::fs::remove_file(&mini_path)?;
    assert!(mini_control.install_process_cuda_guard()?.is_none());
    assert!(
        mini_control
            .process_cuda_drain
            .lock()
            .unwrap()
            .is_none()
    );

    // 2. Nano provision: read once, file removed, pre-retain admission refuses
    //    impossible required_available_bytes BEFORE touching CUDA context 0.
    let nano_json = serde_json::json!({
        "kind": "nano",
        "workspace": format!("{ws:x}"),
        "model_spec": format!("{spec:x}"),
        "model_root": format!("{root:x}"),
        "model_pile": model_file,
        "model_collection": collection,
        "system_prompt": "scratch",
        "context_window_tokens": 1_048_576,
        "memory_chars": 256,
        "initial_token_price_limit": 1_048_576,
        "required_available_bytes": u64::MAX,
        "resource_policy": {
            "evidence": "nano-pre-retain",
            "bind_host_bytes": 1,
            "bind_charged_bytes": 1,
            "reserve_host_bytes": 1,
            "reserve_charged_bytes": 1,
            "reclaim_credit_cap_bytes": 0,
            "full_stall_avg10_limit_percent": 10,
            "host_full_stall_avg10_limit_percent": 10
        },
        "max_sessions": 1,
        "tensor_pool_bytes": 1024
    });
    std::fs::write(&nano_path, serde_json::to_vec(&nano_json)?)?;
    let nano_control = crate::pile_upgrade::StartupControl::new(false).with_local_mind(nano_path.clone())?;
    std::fs::remove_file(&nano_path)?;
    let refused = nano_control.install_process_cuda_guard().err().unwrap();
    assert!(format!("{refused:#}").contains("insufficient or unknown available bytes"));
    assert!(
        nano_control
            .process_cuda_drain
            .lock()
            .unwrap()
            .is_none()
    );
    assert!(!model_file.exists());
    Ok(())
}

#[test]
fn workspace_wake_uses_its_life_control_and_a_fresh_life_can_retry() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (_fixture, publisher) = declared(&temp, &Model::new(2), &[])?;
    let storage = publisher.storage();
    let archive = storage.selected_workspace().unwrap().routes
        [&faculties::schemas::blockdag::DEFAULT_SCOPE_ID];
    let owner = drive::native_faculties::NativeFaculties::with_storage(
        storage.clone(),
        NAMES[0].into(),
        archive,
    )?;
    let mut memory = drive::context::MemoryConfig::new(storage.path());
    memory.wake_selection.about = Some("scratch resident".into());
    memory.recall_budget_chars = Some(0);
    let prepare = |signal: ResidentStop| {
        PreparedShell::workspace(
            owner.clone().with_read_control(signal.reads().clone()),
            "scratch".into(),
            Some(memory.clone()),
            false,
        )
    };
    let stopped = ResidentStop::default();
    stopped.reads().cancel();
    let refusal = prepare(stopped)
        .err()
        .context("stopped life acquired a wake")?;
    assert!(
        refusal.is::<triblespace::core::repo::async_store::AcquiringReadInterrupted>(),
        "{refusal:#}"
    );
    let resumed = prepare(ResidentStop::default())?;
    assert!(resumed.wake().system_prompt.contains("scratch"));
    drop(resumed);
    storage.close()
}

#[test]
fn first_embedded_wake_uses_the_revised_brief() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let model = Model::new(2);
    model.0.hold_first.store(true, Ordering::Release);
    let (fixture, publisher) = declared(&temp, &model, &NAMES[..1])?;
    publisher.rebrief(&faculties::spawn::BriefRequest {
        name: NAMES[0].into(),
        brief: "Updated before launch".into(),
        persona: PUBLISHER.into(),
        reason: None,
    })?;
    let mut runtime = fixture.start()?;
    wait(&runtime, || model.0.preparing.load(Ordering::Acquire));
    runtime.finish()?;
    let expected = drive::world::Event::text_result(
        0,
        drive::context::brief_command("declaration")?,
        "Updated before launch",
    );
    assert_eq!(model.0.opening.lock().unwrap().last(), Some(&expected));
    publisher.storage().close()
}

#[test]
fn incomplete_spawn_during_resident_authorization_releases_the_slot() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let model = Model::new(1);
    let (fixture, publisher) = declared(&temp, &model, &NAMES[..1])?;
    let host = fixture.signer.verifying_key().to_inline();
    let placed = publisher.placed(host)?;
    let placement = placed.here().next().unwrap();
    let storage = publisher.storage();
    // A concurrent publication lands after placement was observed, before
    // the embedded worker checks the declaration's signed rights.
    let root = storage.with_authored(|writer, runtime| {
        let signer = writer.key().id();
        let root = storage.open_collection_write_as(
            writer.store(), schema::DEFAULT_SCOPE_ID, &signer, runtime,
        )?;
        writer.commit(root, entity! { metadata::name: "concurrent publication" })?;
        writer.store().flush()?;
        Ok(root)
    })?;
    let mut residents = super::super::embedded::Residents::new(
        Default::default(),
        Arc::new(crate::loaded_faculty::MigratedGoalsListRuntime::new()),
    );
    residents.start(
        &publisher, placement, Arc::new(model.clone()), host, fixture.launcher.clone(),
        &|| fixture.fixture_spawn().unwrap().storage().clone(),
        Arc::new(Mutex::new(Status::default())),
        false,
    )?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !residents.needs_attention() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let error = residents.reconcile(&placed).unwrap_err();
    assert!(format!("{error:#}").contains("read Spawn Rank9"), "{error:#}");
    assert_eq!(model.0.binds.load(Ordering::Acquire), 0);
    assert!(residents.names().is_empty(), "failed opening occupied the only slot");

    storage.with_authored(|writer, _| {
        let _ = writer.prepare_fact_indexes(root, triblespace::core::budget::Budget::SourceBytes(1 << 20))?;
        Ok(writer.store().flush()?)
    })?;
    assert!(publisher.show(NAMES[0])?.runs.is_empty());
    let mut runtime = fixture.start()?;
    wait(&runtime, || model.0.queries[0].load(Ordering::Acquire) > 0);
    runtime.finish()?;
    assert_eq!(publisher.show(NAMES[0])?.runs.len(), 1);
    storage.close()
}

#[test]
fn incomplete_spawn_during_resident_authorization_prepares_when_maintenance_enabled() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let model = Model::new(1);
    let (fixture, publisher) = declared(&temp, &model, &NAMES[..1])?;
    let host = fixture.signer.verifying_key().to_inline();
    let placed = publisher.placed(host)?;
    let placement = placed.here().next().unwrap();
    let storage = publisher.storage();
    // A concurrent publication lands after placement was observed, before
    // the embedded worker runs its pre-open and post-attach authority reads.
    storage.with_authored(|writer, runtime| {
        let signer = writer.key().id();
        let root = storage.open_collection_write_as(
            writer.store(), schema::DEFAULT_SCOPE_ID, &signer, runtime,
        )?;
        writer.commit(root, entity! { metadata::name: "concurrent publication" })?;
        writer.store().flush()?;
        Ok(())
    })?;
    let mut residents = super::super::embedded::Residents::new(
        Default::default(),
        Arc::new(crate::loaded_faculty::MigratedGoalsListRuntime::new()),
    );
    residents.start(
        &publisher, placement, Arc::new(model.clone()), host, fixture.launcher.clone(),
        &|| fixture.fixture_spawn().unwrap().storage().clone(),
        Arc::new(Mutex::new(Status::default())),
        true,
    )?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while model.0.queries[0].load(Ordering::Acquire) == 0 {
        assert!(Instant::now() < deadline, "resident never reached live query");
        assert!(
            !residents.needs_attention(),
            "resident exited early: {:?}",
            residents.reconcile(&placed)
        );
        thread::sleep(Duration::from_millis(20));
    }
    residents.finish()?;
    assert_eq!(model.0.binds.load(Ordering::Acquire), 1);
    assert_eq!(publisher.show(NAMES[0])?.runs.len(), 1);
    storage.close()
}

#[test]
fn incomplete_archive_open_retries_the_same_tail_without_a_second_declaration() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let model = Model::new(1);
    let (fixture, publisher) = declared(&temp, &model, &NAMES[..1])?;
    let mut runtime = fixture.start()?;
    wait(&runtime, || model.0.queries[0].load(Ordering::Acquire) >= 2);
    runtime.finish()?;
    let host = fixture.signer.verifying_key().to_inline();
    let placed = publisher.placed(host)?;
    let original = placed.here().next().unwrap();
    let tail = original.tip.unwrap();

    // Inject the typed read error inside NativeEpoch::open, after the
    // earlier context was installed but before publication of a new window.
    let storage = publisher.storage();
    let archive = storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        storage.open_collection_read_as(writer.store(), blockdag::DEFAULT_SCOPE_ID, &node, runtime)
    })?;
    let unread = archive.cover([triblespace::core::inline::Inline::new([7; 32])]);
    *model.0.opening_error.lock().unwrap() = Some(
        anyhow::Error::new(faculties::storage::IncompleteAttachedRead { unread })
            .context("incomplete Archive during opening"),
    );
    let before = model.0.queries[0].load(Ordering::Acquire);
    let mut restarted = fixture.start()?;
    wait(&restarted, || {
        model.0.queries[0].load(Ordering::Acquire) > before
    });
    restarted.finish()?;
    let resumed = model.0.resumed.lock().unwrap();
    assert_eq!(
        resumed.iter().map(|r| r.1).collect::<Vec<_>>(),
        [tail, tail]
    );
    assert_eq!(model.0.binds.load(Ordering::Acquire), 2);
    assert_eq!(publisher.show(NAMES[0])?.runs.len(), 2);
    assert_eq!(
        publisher.placed(host)?.here().next().unwrap().declaration,
        original.declaration
    );
    storage.close()
}

#[test]
fn node_shutdown_interrupts_preparation_while_a_peer_is_running() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let model = Model::new(2);
    model.0.hold_first.store(true, Ordering::Release);
    let (fixture, publisher) = declared(&temp, &model, &NAMES[..1])?;
    let mut runtime = fixture.start()?;
    wait(&runtime, || model.0.preparing.load(Ordering::Acquire));
    declare_named(&publisher, &model, NAMES[1])?;
    wait(&runtime, || model.0.queries[1].load(Ordering::Acquire) >= 2);
    assert!(
        runtime
            .config()?
            .workspace(fixture.provision.workspace)?
            .is_some()
    );
    runtime.begin_shutdown();
    runtime.finish()?;
    assert!(publisher.show(NAMES[0])?.runs.is_empty());
    assert!(
        publisher
            .show(NAMES[1])?
            .runs
            .iter()
            .any(|r| !r.finished.is_empty())
    );
    publisher.storage().close()
}

#[test]
fn two_declarations_share_a_model_stop_independently_and_recover_exact_tails() -> Result<()> {
    use faculties::spawn::DeclareRequest;
    let temp = tempfile::tempdir()?;
    let model = Model::new(2);
    let (fixture, publisher) = declared(&temp, &model, &NAMES)?;
    let host = fixture.signer.verifying_key().to_inline();
    // Same physical node, signer, target host and model. This declaration is
    // routed through a different workspace's Spawn collection.
    let foreign = {
        let mut node = fixture.node()?;
        let view = node.config()?;
        let mut workspace = crate::workspace::Workspace::new("other placement");
        workspace.routes = view.workspace(fixture.provision.workspace)?.unwrap().routes;
        let other_spawn = node
            .pile
            .register_collection::<blobencodings::SimpleArchive>(successor_descriptor(
                "other-spawn",
                &[fixture.typed_key()?],
            )?)?;
        workspace
            .routes
            .insert(schema::DEFAULT_SCOPE_ID, other_spawn.handle());
        let id = node.put_workspace(&view, &workspace)?;
        node.close()?;
        let other = Scratch {
            typed: fixture.typed,
            layout: fixture.layout.clone(),
            signer: fixture.signer.clone(),
            launcher: fixture.launcher.clone(),
            provision: PlacementExecutor {
                workspace: id,
                ..fixture.provision.clone()
            },
        };
        other.fixture_spawn()?
    };
    seed_named_zooid(&foreign, "outside-resident", "other route")?;
    foreign.spawn(&SpawnRequest {
        name: Some("outside-resident".into()),
        brief: Some("other route".into()),
        spawner: PUBLISHER.into(),
        place: PlaceWish::Here,
        declare: DeclareWish {
            model_spec: Some(model.spec()),
            ..Default::default()
        },
        occurrence: None,
    })?;
    let mut runtime = fixture.start()?;
    wait(&runtime, || {
        model
            .0
            .queries
            .iter()
            .all(|n| n.load(Ordering::Acquire) >= 2)
    });
    assert_eq!(model.0.binds.load(Ordering::Acquire), 1);
    publisher.despawn(&DespawnRequest {
        name: NAMES[0].into(),
        persona: PUBLISHER.into(),
        report: None,
        reason: None,
    })?;
    wait(&runtime, || {
        publisher
            .show(NAMES[0])
            .is_ok_and(|s| s.runs.iter().any(|r| !r.finished.is_empty()))
    });
    model.0.permits[1].store(2, Ordering::Release);
    wait(&runtime, || model.0.queries[1].load(Ordering::Acquire) >= 3);
    runtime.finish()?;
    // The writer drained on shutdown. Each run must lead to the turns
    // of its own model session, even when both share one workspace.
    use drive::schema::{runtime, session, turn};
    let mut node = fixture.node()?;
    let telemetry = drive::telemetry::turn_facts(&node.pile.snapshot()?, node.writer.id())?;
    node.close()?;
    let storage = publisher.storage();
    let runs = storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let collection = storage.open_collection_read_as(
            writer.store(),
            schema::DEFAULT_SCOPE_ID,
            &node,
            runtime,
        )?;
        Ok(faculties::storage::read_fact_collection(collection, &writer.store().snapshot()?)?.0)
    })?;
    for (index, name) in NAMES.into_iter().enumerate() {
        let run = publisher.show(name)?.runs[0].id;
        let sessions: Vec<_> =
            find!(id: Id, pattern!(&runs, [{ run @ session::in_session: ?id }])).collect();
        assert_eq!(sessions.len(), 1);
        let id = sessions[0];
        let samples: Vec<_> = find!(sample: Id, pattern!(&telemetry, [{
            _?turn @ metadata::tag: turn::kind_turn, session::in_session: id,
            runtime::mind_sample: ?sample
        }]))
        .collect();
        let expected = entity! { metadata::name: name }.root().unwrap();
        let count = model.0.queries[index].load(Ordering::Acquire);
        assert_eq!(samples, vec![expected; count]);
    }
    publisher.declare(&DeclareRequest {
        name: NAMES[0].into(),
        place: PlaceWish::Here,
        model_spec: Some(model.spec()),
        model_label: None,
        reason: None,
        persona: PUBLISHER.into(),
    })?;
    let placed = publisher.placed(host)?;
    let tails = NAMES.map(|name| placed.here().find(|p| p.name == name).unwrap().tip.unwrap());
    assert_ne!(tails[0], tails[1]);
    // Installing a context precedes the final Archive read. Wait until both
    // residents actually run before shutting down, even if an open retried.
    let before = model.0.queries.each_ref().map(|n| n.load(Ordering::Acquire));
    let mut restarted = fixture.start()?;
    wait(&restarted, || {
        model.0.queries.iter().zip(before).all(|(n, previous)| {
            n.load(Ordering::Acquire) > previous
        })
    });
    assert_eq!(model.0.binds.load(Ordering::Acquire), 2);
    for tail in tails {
        assert!(model.0.resumed.lock().unwrap().iter().any(|r| r.1 == tail));
    }
    for (index, tail, words) in model.0.resumed.lock().unwrap().iter() {
        assert_eq!(*tail, tails[*index]);
        assert!(
            words.contains(&format!("{} turn 1", NAMES[*index])),
            "{words:?}"
        );
        assert!(
            !words.iter().any(|word| word.starts_with(NAMES[1 - *index])),
            "{words:?}"
        );
    }
    restarted.finish()?;
    assert!(fixture.launcher.starts.lock().unwrap().is_empty());
    assert!(foreign.show("outside-resident")?.runs.is_empty());
    foreign.storage().close()?;
    publisher.storage().close()
}

#[test]
fn occupied_model_slot_is_not_provision_loss_and_edit_drains_embedded_resident() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let model = Model::new(1);
    let (mut fixture, publisher) = declared(&temp, &model, &NAMES)?;
    let mut runtime = fixture.start()?;

    // Wait for one resident to occupy the sole model slot and the second to
    // report the occupied-slot problem.
    let deadline = Instant::now() + Duration::from_secs(30);
    let active = loop {
        let status = runtime.status();
        if let Some(index) = model
            .0
            .queries
            .iter()
            .position(|q| q.load(Ordering::Acquire) >= 2)
            && status
                .zooid_placement_problem
                .as_deref()
                .is_some_and(|p| p.contains("all provisioned model sessions are occupied"))
        {
            assert!(!status.zooid_placement_provision_lost, "{status:?}");
            break NAMES[index];
        }
        assert!(
            Instant::now() < deadline,
            "did not observe occupied model slot: {status:?}"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let before = publisher.show(active)?;
    assert_eq!(before.runs.len(), 1);
    assert!(before.runs[0].finished.is_empty());
    publisher.storage().close()?;

    // Editing the provisioned workspace through Runtime::put_workspace must
    // drain the running embedded resident under the still-valid revision before
    // publishing, then mark provision_lost = true.
    let view = runtime.config()?;
    let mut edited = view
        .workspace(fixture.provision.workspace)?
        .context("provisioned workspace present")?;
    edited.label = "Stars Edited".into();
    let new_rev = runtime.put_workspace(&view, &edited)?;
    assert_ne!(new_rev, fixture.provision.workspace);

    // Check the same run before node shutdown can settle it for us.
    fixture.provision.workspace = new_rev;
    let checker = fixture.fixture_spawn()?;
    let after = checker.show(active)?;
    assert_eq!(after.runs.len(), 1);
    assert_eq!(after.runs[0].id, before.runs[0].id);
    assert!(!after.runs[0].finished.is_empty());
    assert!(after.runs[0].result.iter().any(|r| r == "success"));
    #[cfg(all(any(feature = "embedded-mini", feature = "embedded-nano"), unix))]
    {
        // The live owner must still resolve this completed run through the
        // new revision. The scripted mind only emits a name, never timing.
        let (addr, token, sid) = workspace_drain::mcp_endpoint(&runtime, &fixture.layout);
        let report = workspace_drain::call_mcp_ok(
            &addr,
            &token,
            &sid,
            2,
            "config_local_turns",
            serde_json::json!({"workspace":format!("{new_rev:X}"), "run":format!("{:X}", before.runs[0].id)}),
        );
        let session = &report["sessions"][0];
        assert!(session["drive_turn_count"].as_u64().unwrap() > 0);
        assert_eq!(session["model_sample_count"], 0);
        assert_eq!(session["samples"], serde_json::json!([]));
    }
    assert!(runtime.status().zooid_placement_provision_lost);
    runtime.finish()?;
    checker.storage().close()
}

#[test]
fn embedded_resident_loads_visual_impression_for_matching_model_root() -> Result<()> {
    let model_a = genid().id;
    let model_other = genid().id;
    let payload_bytes = vec![0x5Au8; 2 * 1296];
    let budget = (drive::context::ModelBudget::for_window(16_384), 8_192);

    // 1) Matching visual_impression_model_root receives the attached NVFP4 impression bytes.
    {
        let temp = tempfile::tempdir()?;
        let model = Model::new(1).with_visual_memory(budget, Some((model_a, 2304)));
        let (fixture, publisher) = declared(&temp, &model, &[NAMES[0]])?;
        let mem = faculties::memory::Memory::with_storage(publisher.storage().clone());
        let created = mem.create_by("seen on the wooden desk", None, &[], None)?;
        mem.attach_visual_impression(
            created.id,
            model_a,
            &payload_bytes,
            None,
            "nvfp4-hybrid-allvis-v1",
            faculties::memory::VisualImpressionOrigin::Live,
        )?;
        let mut runtime = fixture.start()?;
        wait(&runtime, || {
            !model.0.wake_visual_impressions.lock().unwrap().is_empty()
        });
        let seen = model.0.wake_visual_impressions.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, vec![payload_bytes.clone()]);
        assert_eq!(
            model.0.visual_maintainer_starts.load(Ordering::SeqCst),
            1,
            "visual impression maintainer starts once when visual_impression_model_root is set"
        );
        runtime.finish()?;
        publisher.storage().close()?;
    }

    // 2) Mismatched visual_impression_model_root receives zero impressions cleanly.
    {
        let temp = tempfile::tempdir()?;
        let model = Model::new(1).with_visual_memory(budget, Some((model_other, 2304)));
        let (fixture, publisher) = declared(&temp, &model, &[NAMES[0]])?;
        let mem = faculties::memory::Memory::with_storage(publisher.storage().clone());
        let created = mem.create_by("seen on the wooden desk", None, &[], None)?;
        mem.attach_visual_impression(
            created.id,
            model_a,
            &payload_bytes,
            None,
            "nvfp4-hybrid-allvis-v1",
            faculties::memory::VisualImpressionOrigin::Live,
        )?;
        let mut runtime = fixture.start()?;
        wait(&runtime, || {
            !model.0.wake_visual_impressions.lock().unwrap().is_empty()
        });
        let seen = model.0.wake_visual_impressions.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].1.is_empty());
        assert_eq!(model.0.visual_maintainer_starts.load(Ordering::SeqCst), 1);
        runtime.finish()?;
        publisher.storage().close()?;
    }

    // 3) Disabled vision (visual_impression_model = None) never starts visual maintainer.
    {
        let temp = tempfile::tempdir()?;
        let model = Model::new(1).with_visual_memory(budget, None);
        let (fixture, publisher) = declared(&temp, &model, &[NAMES[0]])?;
        let mut runtime = fixture.start()?;
        wait(&runtime, || {
            !model.0.wake_visual_impressions.lock().unwrap().is_empty()
        });
        assert_eq!(model.0.visual_maintainer_starts.load(Ordering::SeqCst), 0);
        runtime.finish()?;
        publisher.storage().close()?;
    }

    // 4) Nano width (hidden=3072): resolves 27,648 B (16x1728) and 20,736 B (12x1728)
    //    tagged with nano_root while excluding Mini's 20,736 B (16x1296) tagged with model_a.
    {
        let nano_root = genid().id;
        let nano_k16 = vec![0x6Bu8; 16 * 1728]; // 27,648 B (fails if hidden defaults to 2304!)
        let nano_k12 = vec![0x7Cu8; 12 * 1728]; // 20,736 B (same byte length as Mini K=16)
        let mini_k16 = vec![0x8Du8; 16 * 1296]; // 20,736 B under model_a
        let temp = tempfile::tempdir()?;
        let model = Model::new(1).with_visual_memory(budget, Some((nano_root, 3072)));
        let (fixture, publisher) = declared(&temp, &model, &[NAMES[0]])?;
        let mem = faculties::memory::Memory::with_storage(publisher.storage().clone());
        let c1 = mem.create_by("nano k16 desk scene", None, &[], None)?;
        mem.attach_visual_impression(
            c1.id,
            nano_root,
            &nano_k16,
            None,
            "nvfp4-nano-spatial-v1",
            faculties::memory::VisualImpressionOrigin::Live,
        )?;
        let c2 = mem.create_by("nano k12 vs mini k16 scene", None, &[], None)?;
        mem.attach_visual_impression(
            c2.id,
            model_a,
            &mini_k16,
            None,
            "nvfp4-spatial-v1",
            faculties::memory::VisualImpressionOrigin::Live,
        )?;
        mem.attach_visual_impression(
            c2.id,
            nano_root,
            &nano_k12,
            None,
            "nvfp4-nano-spatial-v1",
            faculties::memory::VisualImpressionOrigin::Live,
        )?;
        let mut runtime = fixture.start()?;
        wait(&runtime, || {
            !model.0.wake_visual_impressions.lock().unwrap().is_empty()
        });
        let seen = model.0.wake_visual_impressions.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1.len(), 2);
        assert!(seen[0].1.contains(&nano_k16));
        assert!(seen[0].1.contains(&nano_k12));
        assert!(!seen[0].1.contains(&mini_k16));
        assert_eq!(model.0.visual_maintainer_starts.load(Ordering::SeqCst), 1);
        runtime.finish()?;
        publisher.storage().close()?;
    }

    Ok(())
}

#[test]
fn placement_and_two_residents_borrow_independently_on_one_node() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (fixture, publisher) = declared(&temp, &Model::new(2), &[])?;
    publisher.storage().close()?;
    let mut runtime = fixture.start()?;
    {
        let session = fixture.provision.sessions(&runtime.node, runtime.binding())?;
        let placement = session();
        let first = session();
        let second = session();
        assert_eq!(placement.selected_workspace(), first.selected_workspace());
        assert_eq!(first.selected_workspace(), second.selected_workspace());
        placement.with_store(|_, _, _| {
            // The old clone cannot borrow while placement holds the session.
            assert!(
                placement
                    .clone()
                    .try_with_store(|_, _, _| Ok(()))?
                    .is_none()
            );
            first
                .try_with_store(|_, _, _| {
                    second
                        .try_with_store(|_, _, _| Ok(()))?
                        .context("second resident blocked")
                })?
                .context("first resident blocked")
        })?;
        first.close()?;
        second.with_store(|_, _, _| Ok(()))?;
        second.close()?;
        placement.close()?;
    }
    runtime.finish()
}

/// Use the real Rust guest with a scripted resident. A guest-only name
/// proves discovery without a built-in. A write after trust revocation
/// must fail even when a built-in of the same name is present.
#[test]
fn resident_goals_guest_tracks_selection_and_live_trust() -> Result<()> {
    check_resident_goals(false)
}

#[test]
fn non_delegating_resident_can_use_reselected_goals_writer() -> Result<()> {
    check_resident_goals(true)
}

fn check_resident_goals(non_delegating: bool) -> Result<()> {
    use crate::loaded_faculty::{
        ArtifactPublish, FACULTY_SCOPE_ID, FACULTY_SELECTION_SCOPE_ID,
        guest_manifest::parse_cargo_toml_manifest, publish_tool_revision_with_roles,
        rust_goals_tests::IMAGE, select_workspace_tool, select_workspace_tool_pinned_with_roles,
    };
    use triblespace::core::capability::CapabilityResource;

    let temp = tempfile::tempdir()?;
    let mut model = Model::new(1);
    let measurements = Arc::get_mut(&mut model.0).unwrap();
    measurements.goals = true;
    measurements.non_delegating = non_delegating;
    let (mut fixture, original) = declared(&temp, &model, &[])?;
    original.storage().close()?;
    let mut node = fixture.node()?;
    let definitions = node
        .writer
        .private_collection(&mut node.pile, "guest-definitions")?;
    let selection = node
        .writer
        .private_collection(&mut node.pile, "guest-selection")?;
    let view = node.config()?;
    let mut workspace = view.workspace(fixture.provision.workspace)?.unwrap();
    workspace
        .routes
        .insert(FACULTY_SCOPE_ID, definitions.handle());
    workspace
        .routes
        .insert(FACULTY_SELECTION_SCOPE_ID, selection.handle());
    // A real asynchronous guest call can park the shell while it runs.
    // Its host-side Orient wait needs the ordinary news sources too.
    for &(role, name) in NEWS_ROLES {
        let collection = node.writer.private_collection(&mut node.pile, name)?;
        workspace.routes.insert(role, collection.handle());
    }
    fixture.provision.workspace = node.put_workspace(&view, &workspace)?;
    let view = node.config()?;
    node.set_trusted_faculty_collection(&view, selection.handle(), true)?;
    node.close()?;

    let publisher = fixture.fixture_spawn()?;
    let storage = publisher.storage();
    let inputs = CapabilityResource::new(*blake3::hash(b"resident Goals fixture").as_bytes());
    let artifact = crate::faculty_artifact::artifact_resource(inputs, &IMAGE);
    let inputs = hex::encode(inputs.as_bytes());
    let digest = hex::encode(artifact.as_bytes());
    let mut manifest = parse_cargo_toml_manifest(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../guests/goals/Cargo.toml"
    )))?;
    assert_eq!(manifest.tools.len(), 11);
    let mut alias = manifest
        .tools
        .iter()
        .find(|t| t.name == "goals_list")
        .unwrap()
        .clone();
    alias.name = "goals_guest_list".into();
    manifest.tools.push(alias.clone());
    if !non_delegating {
        alias.name = "goals_after_rollover".into();
        manifest.tools.push(alias);
    }
    let roles = |names: &[String]| -> Result<Vec<Id>> {
        names
            .iter()
            .map(|name| crate::workspace::parse_role(name).map(|p| p.0))
            .collect()
    };
    let mut add = None;
    let mut old_alias = None;
    let mut next_alias = None;
    for tool in manifest.tools {
        let optional = roles(&tool.optional_roles)?;
        let writes = roles(&tool.write_roles)?;
        let revision = publish_tool_revision_with_roles(
            storage,
            definitions,
            &tool.name,
            tool.description
                .as_deref()
                .context("missing guest description")?,
            tool.input_schema
                .as_deref()
                .context("missing guest schema")?,
            &roles(&tool.required_roles)?,
            &optional,
            &writes,
            &tool.entry_symbol,
            None,
            Some(&ArtifactPublish {
                bytes: &IMAGE,
                build_input_digest: &inputs,
                artifact_digest: &digest,
                target: crate::HOST_TARGET,
                toolchain: None,
            }),
            &[],
        )?;
        if tool.name == "goals_after_rollover" {
            next_alias = Some((revision, optional, writes));
            continue;
        }
        let pin = select_workspace_tool_pinned_with_roles(
            storage,
            selection,
            &tool.name,
            revision,
            &inputs,
            &digest,
            &optional,
            &writes,
            &[],
        )?;
        if tool.name == "goals_guest_list" {
            old_alias = Some(pin);
        }
        if tool.name == "goals_add" {
            add = Some((pin, revision, optional, writes));
        }
    }
    let (add, revision, optional, writes) = add.context("missing Goals writer")?;
    declare_named(&publisher, &model, NAMES[0])?;
    let mut runtime = fixture.start()?;
    let step = |n| {
        model.0.permits[0].store(n, Ordering::Release);
        wait(&runtime, || model.0.replies.lock().unwrap().len() >= n);
        model.0.replies.lock().unwrap()[n - 1].clone()
    };
    let (name, error, text) = step(1);
    assert_eq!(name, "goals_add");
    assert!(!error && text.contains("Added goal"), "{text}");
    let (name, error, text) = step(2);
    assert_eq!(name, if non_delegating { "goals_list" } else { "goals_guest_list" });
    assert!(!error && text.contains("local guest write"), "{text}");
    with_node(&runtime.node, |node| {
        let view = node.config()?;
        node.set_trusted_faculty_collection(&view, selection.handle(), false)?;
        Ok(())
    })?;
    let (_, error, text) = step(3);
    assert!(error && text.contains("not consented"), "{text}");
    let withdrawn = select_workspace_tool(storage, selection, "goals_add", None, &[add])?;
    let (_, error, text) = step(4);
    assert!(!error && text.contains("Added goal"), "{text}");
    with_node(&runtime.node, |node| {
        let view = node.config()?;
        node.set_trusted_faculty_collection(&view, selection.handle(), true)?;
        Ok(())
    })?;
    select_workspace_tool_pinned_with_roles(
        storage, selection, "goals_add", revision, &inputs, &digest, &optional, &writes, &[withdrawn],
    )?;
    // Change the guest-only tool while the first context is still open.
    // The replacement must discover today's selection and retain yesterday's result.
    if let Some((revision, optional, writes)) = next_alias {
        select_workspace_tool(storage, selection, "goals_guest_list", None, &[old_alias.unwrap()])?;
        select_workspace_tool_pinned_with_roles(
            storage, selection, "goals_after_rollover", revision, &inputs, &digest,
            &optional, &writes, &[],
        )?;
        model.0.exhaust_on_first_result.store(true, Ordering::Release);
    }
    let (name, error, text) = step(5);
    assert_eq!(name, "goals_add");
    assert!(!error && text.contains("Added goal"), "{text}");
    if !non_delegating {
        let id = text.lines().find_map(|line| line.strip_prefix("Added goal ")).unwrap();
        let (name, error, listing) = step(6);
        assert_eq!(name, "goals_after_rollover");
        assert!(!error, "{listing}");
        assert_eq!(listing.matches("guest reselected").count(), 1, "{listing}");
        assert!(listing.lines().any(|line| line.contains(id) && line.contains("guest reselected")), "{listing}");
        let view = publisher.show(NAMES[0])?;
        assert_eq!(view.runs.len(), 2);
        assert!(view.runs[0].context_full);
        assert_eq!(view.runs[1].previous_context, vec![view.runs[0].id]);
    }
    runtime.finish()?;
    storage.close()
}

#[test]
fn embedded_resident_organ_camera_wakes_without_http_or_archival() -> Result<()> {
    use crate::runtime::organ::LIVE_ALPN;
    use drive::world::CaptureTiming;
    use framed_stream::{EndStatus, FramedWriter, UNIT_FRAMES};
    use soma_client::camera;

    const FIRST: &[u8] = include_bytes!("../../../tests/fixtures/camera-first.jpg");
    const LATEST: &[u8] = include_bytes!("../../../tests/fixtures/camera-latest.jpg");
    let robot = iroh::MlDsa44SecretKey::from_seed(&[5; 32])?;
    let model = Model(
        Arc::new(Measurements {
            accepts_image: true,
            camera_wake: true,
            organ_sender: Some(robot.endpoint_id()),
            ..Default::default()
        }),
        1,
        None,
        None,
        None,
    );
    let temp = tempfile::tempdir()?;
    let (fixture, _publisher) = declared(&temp, &model, &[NAMES[0]])?;
    let mut runtime = fixture.start()?;
    wait(&runtime, || {
        let node = runtime.status().node;
        node.node_id.is_some()
            && !node.bound_sockets.is_empty()
            && model.0.queries[0].load(Ordering::Acquire) == 1
    });
    let node = runtime.status().node;
    let id =
        iroh_base::EndpointId::from_raw(hex::decode(node.node_id.unwrap())?.try_into().unwrap());
    let port = node
        .bound_sockets
        .iter()
        .filter_map(|s| s.parse::<std::net::SocketAddr>().ok())
        .find(|a| a.is_ipv4())
        .unwrap()
        .port();
    let address = iroh_base::EndpointAddr::from(id)
        .with_ip_addr(std::net::SocketAddr::from(([127, 0, 0, 1], port)));
    let rt = tokio::runtime::Runtime::new()?;
    let (endpoint, conn) = rt.block_on(async {
        let endpoint = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
            .crypto_provider(triblespace_net::transport::iroh::transport_crypto_provider())
            .relay_mode(iroh::RelayMode::Disabled)
            .identity(robot)
            .bind_addr("127.0.0.1:0")?
            .bind()
            .await?;
        let conn = endpoint.connect(address, LIVE_ALPN).await?;
        Ok::<_, anyhow::Error>((endpoint, conn))
    })?;
    // The model is already parked. Give it a baseline, then keep offering
    // fresh captures through the mock mind's first refused wake preview.
    let mut seq = 0;
    let mut push = |jpeg: &[u8]| -> Result<()> {
        seq += 1;
        let header = camera::CameraHeader {
            epoch: 42,
            seq,
            capture_unix_ns: 55,
            capture_mono_ns: 44,
            width: 8,
            height: 8,
            flags: 0,
        };
        let mut bytes = b"sense-live eye\n".to_vec();
        let mut writer = FramedWriter::open(&mut bytes, camera::CONTENT_TYPE, UNIT_FRAMES)?;
        writer.record(&camera::encode_record(&header, jpeg), 1)?;
        writer.finish(EndStatus::Complete)?;
        rt.block_on(async {
            let mut stream = conn.open_uni().await?;
            stream.write_all(&bytes).await?;
            stream.finish()?;
            Ok(())
        })
    };
    for _ in 0..6 {
        push(FIRST)?;
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(model.0.queries[0].load(Ordering::Acquire), 1);
    for _ in 0..60 {
        push(LATEST)?;
        thread::sleep(Duration::from_millis(100));
        if model.0.queries[0].load(Ordering::Acquire) == 2 {
            break;
        }
    }
    wait(&runtime, || model.0.queries[0].load(Ordering::Acquire) == 2);
    let refused = model.0.refused_camera.lock().unwrap().unwrap();
    assert!(
        model
            .0
            .sensed
            .lock()
            .unwrap()
            .iter()
            .any(|(source, mime, bytes, cap)| {
                source == "soma-camera"
                    && mime == "image/jpeg"
                    && bytes == LATEST
                    && matches!(cap, Some(CaptureTiming::CameraSceneChange(h, score))
                if h.seq > refused && h.epoch == 42 && h.capture_mono_ns == 44
                    && h.capture_unix_ns == 55 && f32::from_bits(*score) >= 0.12)
            })
    );
    rt.block_on(endpoint.close());
    runtime.finish()?;
    let pile = std::fs::read(fixture.layout.selected_node()?.0.pile)?;
    for jpeg in [FIRST, LATEST] {
        assert!(!pile.windows(jpeg.len()).any(|w| w == jpeg));
    }
    Ok(())
}

#[test]
fn embedded_resident_receives_live_soma_camera_frame_without_archiving_bytes() -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    // Distinct synthetic JPEG payload (SOI .. marker payload .. EOI) so we can verify
    // both exact delivery to `Mind::observe` and zero raw bytes persisted in the pile.
    let mut jpeg = vec![0xFFu8, 0xD8, 0xFF, 0xFE, 0x00, 0x22];
    jpeg.extend_from_slice(b"EPHEMERAL_SOMA_EMBEDDED_FRAME_42");
    jpeg.extend_from_slice(&[0xFF, 0xD9]);
    let epoch: u64 = 42;
    let seq: u64 = 17;
    let unix_ns: i64 = 1_766_660_000_000_000_000;
    let mono_ns: u64 = 9_000_000_000;

    let mut record = Vec::with_capacity(56 + jpeg.len());
    record.extend_from_slice(b"SOMACAM1");
    record.extend_from_slice(&epoch.to_le_bytes());
    record.extend_from_slice(&seq.to_le_bytes());
    record.extend_from_slice(&unix_ns.to_le_bytes());
    record.extend_from_slice(&mono_ns.to_le_bytes());
    record.extend_from_slice(&8u32.to_le_bytes());
    record.extend_from_slice(&8u32.to_le_bytes());
    record.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
    record.extend_from_slice(&0u32.to_le_bytes());
    record.extend_from_slice(&jpeg);

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let camera_hits = Arc::new(AtomicUsize::new(0));
    let other_hits = Arc::new(AtomicUsize::new(0));
    let frame_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let cam_h = Arc::clone(&camera_hits);
    let oth_h = Arc::clone(&other_hits);
    let sent_flag = Arc::clone(&frame_sent);
    let stop_flag = Arc::clone(&shutdown);
    let rec_bytes = record.clone();

    let server = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let mut streams = Vec::new();
        while !stop_flag.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let mut req = BufReader::new(&mut stream);
                    let mut first = String::new();
                    if req.read_line(&mut first).unwrap_or(0) == 0 {
                        continue;
                    }
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if req.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    if first == "GET /camera/stream HTTP/1.1\r\n" {
                        cam_h.fetch_add(1, Ordering::SeqCst);
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\nContent-Type: application/vnd.soma.jpeg-frames\r\nx-soma-camera-header: magic-8,epoch-u64le,seq-u64le,capture-unix-ns-i64le,capture-mono-ns-u64le,width-u32le,height-u32le,jpeg-len-u32le,flags-u32le\r\nx-soma-camera-clock: capture_unix_ns=CLOCK_REALTIME,capture_mono_ns=CLOCK_MONOTONIC,host=producer,instant=capture\r\nx-soma-camera-epoch: {epoch}\r\nx-soma-camera-source: mock\r\n\r\n"
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = write!(stream, "{:x}\r\n", rec_bytes.len());
                        let _ = stream.write_all(&rec_bytes);
                        let _ = stream.write_all(b"\r\n");
                        let _ = stream.flush();
                        sent_flag.store(true, Ordering::Release);
                        streams.push(stream);
                    } else {
                        oth_h.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        drop(streams);
    });

    let temp = tempfile::tempdir()?;
    let mut meas = Measurements::default();
    meas.accepts_image = true;
    let model = Model(
        Arc::new(meas),
        1,
        None,
        None,
        Some(format!("http://{addr}")),
    );
    let (fixture, _publisher) = declared(&temp, &model, &[NAMES[0]])?;
    // Hold turn 1 permit until the camera stream has flushed the first frame, then release.
    model.0.permits[0].store(0, Ordering::Release);
    let mut runtime = fixture.start()?;

    let deadline = Instant::now() + Duration::from_secs(15);
    while !frame_sent.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(frame_sent.load(Ordering::Acquire), "fake Soma never received /camera/stream");
    // Brief settle so Drive's perception thread parses the 56-byte header + JPEG into pending camera slot.
    thread::sleep(Duration::from_millis(100));
    model.0.permits[0].store(2, Ordering::Release);

    wait(&runtime, || !model.0.sensed.lock().unwrap().is_empty());
    let sensed = model.0.sensed.lock().unwrap().clone();
    assert!(
        sensed.iter().any(|(src, ct, bytes, cap)| {
            src == "soma-camera"
                && ct == "image/jpeg"
                && bytes == &jpeg
                && matches!(
                    cap,
                    Some(drive::world::CaptureTiming::Camera(h))
                        if h.epoch == epoch && h.seq == seq && h.capture_unix_ns == unix_ns
                )
        }),
        "expected live soma-camera frame with exact CaptureTiming::Camera(epoch=42, seq=17), got {sensed:?}"
    );
    assert_eq!(other_hits.load(Ordering::SeqCst), 0, "native vision resident must make zero /audio or other Soma requests");
    assert!(camera_hits.load(Ordering::SeqCst) >= 1);

    shutdown.store(true, Ordering::Release);
    runtime.finish()?;
    let _ = server.join();

    // Verify ZERO raw camera bytes persisted into the node pile.
    let pile_bytes = std::fs::read(fixture.layout.selected_node()?.0.pile)?;
    assert!(
        !pile_bytes
            .windows(b"EPHEMERAL_SOMA_EMBEDDED_FRAME_42".len())
            .any(|w| w == b"EPHEMERAL_SOMA_EMBEDDED_FRAME_42"),
        "raw Soma camera frame bytes must never be archived into the pile"
    );
    Ok(())
}


#[test]
fn embedded_resident_camera_change_unparks_without_messages() -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    const FIRST: &[u8] = include_bytes!("../../../tests/fixtures/camera-first.jpg");
    const LATEST: &[u8] = include_bytes!("../../../tests/fixtures/camera-latest.jpg");
    let jpeg = FIRST.to_vec();
    let phase = Arc::new(AtomicUsize::new(0));
    let server_phase = phase.clone();
    let epoch: u64 = 42;
    let seq: u64 = 17;
    let unix_ns: i64 = 1_766_660_000_000_000_000;
    let mono_ns: u64 = 9_000_000_000;

    let mut record = Vec::with_capacity(56 + jpeg.len());
    record.extend_from_slice(b"SOMACAM1");
    record.extend_from_slice(&epoch.to_le_bytes());
    record.extend_from_slice(&seq.to_le_bytes());
    record.extend_from_slice(&unix_ns.to_le_bytes());
    record.extend_from_slice(&mono_ns.to_le_bytes());
    record.extend_from_slice(&8u32.to_le_bytes());
    record.extend_from_slice(&8u32.to_le_bytes());
    record.extend_from_slice(&(jpeg.len() as u32).to_le_bytes());
    record.extend_from_slice(&0u32.to_le_bytes());
    record.extend_from_slice(&jpeg);

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let camera_hits = Arc::new(AtomicUsize::new(0));
    let other_hits = Arc::new(AtomicUsize::new(0));
    let frame_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let cam_h = Arc::clone(&camera_hits);
    let oth_h = Arc::clone(&other_hits);
    let sent_flag = Arc::clone(&frame_sent);
    let stop_flag = Arc::clone(&shutdown);
    let rec_bytes = record.clone();

    let server = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let mut streams: Vec<std::net::TcpStream> = Vec::new();
        let mut next_seq = seq;
        while !stop_flag.load(Ordering::Acquire) {
            next_seq += 1;
            let phase = server_phase.load(Ordering::Acquire);
            let bytes = match phase { 0 => FIRST, 1 => &[0xff, 0xd8, 0xff, 0xd9][..], _ => LATEST };
            let mut record = rec_bytes[..56].to_vec();
            record[16..24].copy_from_slice(&next_seq.to_le_bytes());
            record[32..40].copy_from_slice(&(mono_ns + next_seq * 100_000_000).to_le_bytes());
            record[48..52].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            record.extend_from_slice(bytes);
            for stream in &mut streams {
                let _ = write!(stream, "{:x}\r\n", record.len());
                let _ = stream.write_all(&record);
                let _ = stream.write_all(b"\r\n");
                let _ = stream.flush();
            }
            thread::sleep(Duration::from_millis(100));
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    let mut req = BufReader::new(&mut stream);
                    let mut first = String::new();
                    if req.read_line(&mut first).unwrap_or(0) == 0 {
                        continue;
                    }
                    let mut line = String::new();
                    loop {
                        line.clear();
                        if req.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    if first == "GET /camera/stream HTTP/1.1\r\n" {
                        cam_h.fetch_add(1, Ordering::SeqCst);
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\nContent-Type: application/vnd.soma.jpeg-frames\r\nx-soma-camera-header: magic-8,epoch-u64le,seq-u64le,capture-unix-ns-i64le,capture-mono-ns-u64le,width-u32le,height-u32le,jpeg-len-u32le,flags-u32le\r\nx-soma-camera-clock: capture_unix_ns=CLOCK_REALTIME,capture_mono_ns=CLOCK_MONOTONIC,host=producer,instant=capture\r\nx-soma-camera-epoch: {epoch}\r\nx-soma-camera-source: mock\r\n\r\n"
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = write!(stream, "{:x}\r\n", rec_bytes.len());
                        let _ = stream.write_all(&rec_bytes);
                        let _ = stream.write_all(b"\r\n");
                        let _ = stream.flush();
                        sent_flag.store(true, Ordering::Release);
                        streams.push(stream);
                    } else {
                        oth_h.fetch_add(1, Ordering::SeqCst);
                        let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        drop(streams);
    });

    let temp = tempfile::tempdir()?;
    let mut meas = Measurements::default();
    meas.accepts_image = true;
    meas.camera_wake = true;
    let model = Model(
        Arc::new(meas),
        1,
        None,
        None,
        Some(format!("http://{addr}")),
    );
    let (fixture, _publisher) = declared(&temp, &model, &[NAMES[0]])?;
    // Hold turn 1 permit until the camera stream has flushed the first frame, then release.
    model.0.permits[0].store(0, Ordering::Release);
    let mut runtime = fixture.start()?;

    let deadline = Instant::now() + Duration::from_secs(15);
    while !frame_sent.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(frame_sent.load(Ordering::Acquire), "fake Soma never received /camera/stream");
    // Brief settle so Drive's perception thread parses the 56-byte header + JPEG into pending camera slot.
    thread::sleep(Duration::from_millis(100));
    model.0.permits[0].store(2, Ordering::Release);

    wait(&runtime, || model.0.queries[0].load(Ordering::Acquire) == 1);
    thread::sleep(Duration::from_millis(600));
    assert_eq!(model.0.queries[0].load(Ordering::Acquire), 1, "static scene stays parked");
    phase.store(1, Ordering::Release);
    thread::sleep(Duration::from_millis(600));
    assert_eq!(model.0.queries[0].load(Ordering::Acquire), 1, "corrupt frames stay parked");
    phase.store(2, Ordering::Release);
    wait(&runtime, || model.0.queries[0].load(Ordering::Acquire) == 2);
    thread::sleep(Duration::from_millis(600));
    assert_eq!(model.0.queries[0].load(Ordering::Acquire), 2, "admitted scene stays parked");
    assert!(model.0.sensed.lock().unwrap().iter().any(|(_, _, bytes, cap)| {
        bytes == LATEST && matches!(cap, Some(drive::world::CaptureTiming::CameraSceneChange(h, score)) if h.epoch == epoch && f32::from_bits(*score) >= 0.12)
    }));
    assert_eq!(camera_hits.load(Ordering::Acquire), 1, "corrupt image must not reconnect transport");
    let refused = model.0.refused_camera.lock().unwrap().expect("one refused preview");
    assert!(!model.0.sensed.lock().unwrap().iter().any(|(_, _, _, cap)| {
        matches!(cap, Some(drive::world::CaptureTiming::CameraSceneChange(h, _)) if h.seq == refused)
    }), "refused preview never reaches observe");
    assert_eq!(other_hits.load(Ordering::SeqCst), 0, "zero audio requests");

    shutdown.store(true, Ordering::Release);
    runtime.finish()?;
    let _ = server.join();

    // Verify ZERO raw camera bytes persisted into the node pile.
    let pile_bytes = std::fs::read(fixture.layout.selected_node()?.0.pile)?;
    for bytes in [FIRST, LATEST] {
        assert!(!pile_bytes.windows(bytes.len()).any(|w| w == bytes));
    }
    Ok(())
}


#[test]
fn embedded_resident_semantic_camera_wake_vetoes_glow_and_unparks_on_real_change() -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    const FIRST: &[u8] = include_bytes!("../../../tests/fixtures/camera-first.jpg");
    const LATEST: &[u8] = include_bytes!("../../../tests/fixtures/camera-latest.jpg");
    let phase = Arc::new(AtomicUsize::new(0)); // 0=FIRST, 1=LATEST
    let server_phase = Arc::clone(&phase);
    let epoch: u64 = 43;
    let seq: u64 = 17;
    let unix_ns: i64 = 1_766_660_000_000_000_000;
    let mono_ns: u64 = 9_000_000_000;

    let mut hdr_base = Vec::with_capacity(56);
    hdr_base.extend_from_slice(b"SOMACAM1");
    hdr_base.extend_from_slice(&epoch.to_le_bytes());
    hdr_base.extend_from_slice(&seq.to_le_bytes());
    hdr_base.extend_from_slice(&unix_ns.to_le_bytes());
    hdr_base.extend_from_slice(&mono_ns.to_le_bytes());
    hdr_base.extend_from_slice(&8u32.to_le_bytes());
    hdr_base.extend_from_slice(&8u32.to_le_bytes());
    hdr_base.extend_from_slice(&(FIRST.len() as u32).to_le_bytes());
    hdr_base.extend_from_slice(&0u32.to_le_bytes());

    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let frame_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sent_flag = Arc::clone(&frame_sent);
    let stop_flag = Arc::clone(&shutdown);

    let server = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let mut streams: Vec<std::net::TcpStream> = Vec::new();
        let mut next_seq = seq;
        while !stop_flag.load(Ordering::Acquire) {
            next_seq += 1;
            let bytes = if server_phase.load(Ordering::Acquire) == 0 { FIRST } else { LATEST };
            let mut record = hdr_base.clone();
            record[16..24].copy_from_slice(&next_seq.to_le_bytes());
            record[24..32].copy_from_slice(&(unix_ns + (next_seq - seq) as i64 * 100_000_000).to_le_bytes());
            record[32..40].copy_from_slice(&(mono_ns + (next_seq - seq) * 100_000_000).to_le_bytes());
            record[48..52].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            record.extend_from_slice(bytes);
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() && line.starts_with("GET /camera/stream ") {
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    let mut s = stream;
                    let hdr = format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\nContent-Type: application/vnd.soma.jpeg-frames\r\nx-soma-camera-header: magic-8,epoch-u64le,seq-u64le,capture-unix-ns-i64le,capture-mono-ns-u64le,width-u32le,height-u32le,jpeg-len-u32le,flags-u32le\r\nx-soma-camera-clock: capture_unix_ns=CLOCK_REALTIME,capture_mono_ns=CLOCK_MONOTONIC,host=producer,instant=capture\r\nx-soma-camera-epoch: {epoch}\r\nx-soma-camera-source: mock\r\n\r\n"); if s.write_all(hdr.as_bytes()).is_ok() {
                        streams.push(s);
                    }
                }
            }
            streams.retain_mut(|s| {
                let ok = write!(s, "{:x}\r\n", record.len()).is_ok()
                    && s.write_all(&record).is_ok()
                    && s.write_all(b"\r\n").is_ok()
                    && s.flush().is_ok();
                if ok {
                    sent_flag.store(true, Ordering::Release);
                }
                ok
            });
            thread::sleep(Duration::from_millis(20));
        }
    });

    let temp = tempfile::tempdir()?;
    let mut meas = Measurements::default();
    meas.accepts_image = true;
    meas.camera_wake = true;
    meas.semantic_camera_threshold = Some(0.84);
    meas.semantic_veto = std::sync::atomic::AtomicBool::new(true);
    *meas.refused_camera.lock().unwrap() = Some(u64::MAX);
    let model = Model(
        Arc::new(meas),
        1,
        None,
        None,
        Some(format!("http://{addr}")),
    );
    let (fixture, _publisher) = declared(&temp, &model, &[NAMES[0]])?;
    model.0.permits[0].store(0, Ordering::Release);
    let mut runtime = fixture.start()?;

    let deadline = Instant::now() + Duration::from_secs(15);
    while !frame_sent.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(frame_sent.load(Ordering::Acquire));
    thread::sleep(Duration::from_millis(100));
    model.0.permits[0].store(2, Ordering::Release);

    // Turn 1 admits FIRST and parks; static FIRST stays off semantic verifier.
    wait(&runtime, || model.0.queries[0].load(Ordering::Acquire) == 1);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(model.0.semantic_calls.load(Ordering::Acquire), 0);

    // Phase 1: LATEST passes luma (>= 0.12) and invokes semantic verifier, which vetoes (0.35 < 0.84) -> stays parked!
    phase.store(1, Ordering::Release);
    wait(&runtime, || model.0.semantic_calls.load(Ordering::Acquire) >= 3);
    thread::sleep(Duration::from_millis(400));
    assert_eq!(
        model.0.queries[0].load(Ordering::Acquire),
        1,
        "semantically vetoed frames must keep resident parked"
    );

    // Lift semantic veto (0.95 >= 0.84) -> confirmed change unparks resident with semantic score 0.95!
    model.0.semantic_veto.store(false, Ordering::Release);
    wait(&runtime, || model.0.queries[0].load(Ordering::Acquire) == 2);
    assert!(model.0.sensed.lock().unwrap().iter().any(|(_, _, bytes, cap)| {
        bytes == LATEST
            && matches!(
                cap,
                Some(drive::world::CaptureTiming::CameraSceneChange(h, score))
                if h.epoch == epoch && (f32::from_bits(*score) - 0.95).abs() < 1e-5
            )
    }));

    shutdown.store(true, Ordering::Release);
    runtime.finish()?;
    let _ = server.join();

    // Verify ZERO raw camera bytes persisted into the node pile.
    let pile_bytes = std::fs::read(fixture.layout.selected_node()?.0.pile)?;
    for bytes in [FIRST, LATEST] {
        assert!(!pile_bytes.windows(bytes.len()).any(|w| w == bytes));
    }
    Ok(())
}

#[test]
fn embedded_resident_rolls_over_cleanly_on_context_full_preserving_model_tool_result() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let model = Model::new(1);
    model.0.exhaust_on_first_result.store(true, Ordering::Release);
    let (fixture, spawn) = declared(&temp, &model, &[NAMES[0]])?;
    model.0.permits[0].store(2, Ordering::Release);

    let mut runtime = fixture.start()?;

    // Run 1 emits `tool_schema`, hits `ReplaceContext` on its result without any
    // `memory_create` receipt, commits `(call, result)` into Archive, settles with
    // `exit_code == [0]` + `TAG_CONTEXT_FULL_RUN`, and placement automatically
    // launches Run 2 carrying `previous_context == [run1]` and the resumed result.
    wait(&runtime, || {
        model.0.queries[0].load(Ordering::Acquire) >= 2
            && !model.0.resumed_results.lock().unwrap().is_empty()
    });
    let view = spawn.show(NAMES[0])?;
    assert_eq!(view.runs.len(), 2, "expected exact two-run rollover chain: {view:?}");
    let run1 = &view.runs[0];
    let run2 = &view.runs[1];
    assert!(run1.ended(), "run 1 must have settled cleanly");
    assert_eq!(run1.exit_code, [0], "context-full rollover must exit 0");
    assert!(run1.context_full, "run 1 must carry TAG_CONTEXT_FULL_RUN");
    assert_eq!(
        run2.previous_context,
        vec![run1.id],
        "run 2 must link run 1 as its previous_context"
    );
    assert!(
        !run2.resumes.is_empty(),
        "run 2 must resume from run 1's archived tail"
    );
    let resumed_results = model.0.resumed_results.lock().unwrap().clone();
    assert!(
        resumed_results
            .iter()
            .any(|(idx, _, cmds)| *idx == 0 && cmds.iter().any(|c| c.contains("tool_schema"))),
        "run 2 must receive run 1's committed model tool result without loss, got {resumed_results:?}"
    );
    assert_eq!(
        model.0.binds.load(Ordering::Acquire),
        1,
        "shared bound model must stay loaded across context rollover"
    );

    runtime.begin_shutdown();
    runtime.finish()?;
    Ok(())
}

#[test]
fn embedded_resident_rapid_context_full_loop_stops_at_spawn_guard() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let model = Model::new(1);
    model.0.always_exhaust.store(true, Ordering::Release);
    let (fixture, spawn) = declared(&temp, &model, &[NAMES[0]])?;
    model.0.permits[0].store(10, Ordering::Release);

    let mut runtime = fixture.start()?;

    let deadline = Instant::now() + Duration::from_secs(30);
    let problem = loop {
        let status = runtime.status();
        assert!(!status.zooid_placement_provision_lost, "{status:?}");
        if let Some(problem) = &status.zooid_placement_problem {
            if problem.contains("context-limit rollover stopped") {
                break problem.clone();
            }
        }
        assert!(Instant::now() < deadline, "rapid-loop guard deadline: {status:?}");
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        problem.contains("ended within"),
        "expected Spawn rapid-context guard reason, got: {problem}"
    );
    let view = spawn.show(NAMES[0])?;
    assert_eq!(
        view.runs.len(),
        3,
        "rapid context-full loop must stop at QUICK_CONTEXTS (3), got {} runs",
        view.runs.len()
    );
    assert!(view.runs.iter().all(|r| r.ended() && r.exit_code == [0] && r.context_full));
    assert_eq!(view.runs[1].previous_context, vec![view.runs[0].id]);
    assert_eq!(view.runs[2].previous_context, vec![view.runs[1].id]);
    assert_eq!(
        model.0.queries[0].load(Ordering::Acquire),
        3,
        "each of the 3 rapid context-full runs must complete exactly 1 turn before the guard stops run 4"
    );

    runtime.begin_shutdown();
    runtime.finish()?;
    Ok(())
}

#[cfg(all(feature = "embedded-mini", target_os = "linux"))]
#[test]
fn local_mind_online_learning_provision_validates_and_persists_resident_dag_cleanly() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (fixture, publisher) = declared(&temp, &Model::new(2), &[])?;
    let path = temp.path().join("shared-model-ol.json");
    let model_file = temp.path().join("model-not-opened.pile");
    let spec = genid().id;
    let base_root = genid().id;
    let collection =
        publisher.storage().selected_workspace().unwrap().routes[&schema::DEFAULT_SCOPE_ID];
    let mut provision = serde_json::json!({
        "workspace": format!("{:x}", fixture.provision.workspace),
        "model_spec": format!("{spec:x}"),
        "model_root": format!("{base_root:x}"),
        "model_pile": model_file,
        "model_collection": hex::encode(collection.raw),
        "system_prompt": "scratch",
        "context_window_tokens": 1024,
        "memory_chars": 256,
        "initial_token_price_limit": 1024,
        "required_available_bytes": 1,
        "resource_policy": {
            "evidence": "synthetic parser fixture",
            "bind_host_bytes": 1,
            "bind_charged_bytes": 1,
            "reserve_host_bytes": 1,
            "reserve_charged_bytes": 1,
            "reclaim_credit_cap_bytes": 0,
            "full_stall_avg10_limit_percent": 10,
            "host_full_stall_avg10_limit_percent": 10
        },
        "max_sessions": 2,
        "total_context_tokens": 2048,
        "resident_kv_tokens": 256,
        "tensor_pool_bytes": 1024,
        "online_learning": {
            "lr": 0.05,
            "stochastic": true,
            "anchor_weight": 1.0,
            "seed": 42,
            "anchor_rows": 4,
            "learn_cover": false,
            "residents": ["resident-alpha"]
        }
    });
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    fixture.provision.clone().with_local_mind(&path)?;

    // Reject invalid lr, negative anchor_weight, empty resident, duplicate resident, bad collection hex.
    for bad in [
        serde_json::json!({"lr": 0.0, "residents": ["resident-alpha"]}),
        serde_json::json!({"lr": -0.1, "residents": ["resident-alpha"]}),
        serde_json::json!({"anchor_weight": -1.0, "residents": ["resident-alpha"]}),
        serde_json::json!({"residents": ["   "]}),
        serde_json::json!({"residents": ["resident-alpha", "resident-alpha"]}),
        serde_json::json!({"collection": "not-64-hex"}),
    ] {
        provision["online_learning"] = bad;
        std::fs::write(&path, serde_json::to_vec(&provision)?)?;
        assert!(
            fixture.provision.clone().with_local_mind(&path).is_err(),
            "expected invalid online_learning provision to fail closed"
        );
    }

    // Storage round-trip: persist step 3, persist step 7, persist another persona at step 99,
    // verify reload picks step 7 for pazaz, ignores makap, and 0-step persist writes nothing.
    let storage = publisher.storage();
    let opts = drive::mini::OnlineLearnOptions::default();
    let hidden = 64usize;
    let inter = 32usize;
    let patch1 = vec![drive::mind::LearnedExpertPatch {
        layer: 23,
        expert: 5,
        w13_codes: Some(vec![0x3Cu8; 2 * inter * hidden]),
        w2_codes: Some(vec![0x40u8; hidden * inter]),
    }];
    let patch2 = vec![drive::mind::LearnedExpertPatch {
        layer: 23,
        expert: 5,
        w13_codes: Some(vec![0x42u8; 2 * inter * hidden]),
        w2_codes: None,
    }];
    let (r1, leaves1) = super::super::mini::persist_resident_overrides_to_storage(
        storage,
        collection,
        base_root,
        "resident-alpha",
        Some(genid().id),
        3,
        &opts,
        hidden,
        inter,
        &patch1,
    )?
    .expect("step 3 persisted");
    assert_eq!(leaves1, 2);
    let (r2, leaves2) = super::super::mini::persist_resident_overrides_to_storage(
        storage,
        collection,
        base_root,
        "resident-alpha",
        Some(genid().id),
        7,
        &opts,
        hidden,
        inter,
        &patch2,
    )?
    .expect("step 7 persisted");
    assert_eq!(leaves2, 1);
    assert_ne!(r1, r2);
    let _other = super::super::mini::persist_resident_overrides_to_storage(
        storage,
        collection,
        base_root,
        "resident-beta",
        None,
        99,
        &opts,
        hidden,
        inter,
        &patch1,
    )?;
    // Zero-step persist is a clean no-op.
    assert!(
        super::super::mini::persist_resident_overrides_to_storage(
            storage,
            collection,
            base_root,
            "resident-alpha",
            None,
            0,
            &opts,
            hidden,
            inter,
            &patch2,
        )?
        .is_none()
    );

    let (got_root, got_steps, got_experts) =
        super::super::mini::load_resident_overrides_from_storage(
            storage,
            collection,
            base_root,
            "resident-alpha",
        )?
        .expect("expected pazaz override");
    assert_eq!(got_root, r2);
    assert_eq!(got_steps, 7);
    assert_eq!(got_experts.len(), 1);
    assert_eq!(got_experts[0].expert, 5);
    assert_eq!(
        got_experts[0].w13_codes.as_deref(),
        Some(vec![0x42u8; 2 * inter * hidden].as_slice())
    );
    assert!(
        super::super::mini::load_resident_overrides_from_storage(
            storage,
            collection,
            base_root,
            "resident-unlisted",
        )?
        .is_none()
    );
    Ok(())
}

#[test]
fn unretire_opening_marks_only_prewrite_incomplete_and_recovers_retired_resident() -> Result<()> {
    use faculties::relations::{ProfileInput, Relations};
    use faculties::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS_SCOPE;
    use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
    use triblespace::core::blob::Blob;
    use triblespace::core::collection::{empty_metadata_handle, KeyedCommit};
    use triblespace::core::inline::Inline;
    use triblespace::core::repo::{BlobStorePut, KeyedCommitStore, StorageFlush};
    use triblespace::core::signing::{SigningPublicKey, SigningSignature};
    use triblespace::core::signing_key_file::{self, LoadedKey};

    let temp = tempfile::tempdir()?;
    let model = Model::new(1);
    let (fixture, publisher) = declared(&temp, &model, &NAMES[..1])?;
    let storage = publisher.storage();
    let people = Relations::with_storage(storage.clone());

    // Add and retire the resident's persona, matching a dormant resident.
    let added = people
        .add(
            ProfileInput {
                label: NAMES[0].to_owned(),
                ..Default::default()
            },
            None,
            &[],
        )?
        .value;
    people.retire(NAMES[0])?;
    assert!(people.person_state(NAMES[0])?.unwrap().retired);

    // Strand a keyed Relations commit whose payload blob has not arrived yet
    // (reproducing a retired resident's `people.unretire` failure where
    // `seed_attached_keyed` cannot fold the unresident foundation).
    let LoadedKey::Typed(typed) = signing_key_file::load_any(&fixture.layout.default_key())?
    else {
        anyhow::bail!("expected keyed test fixture");
    };
    let late = entity! { metadata::name: "remote-relations-before-unretire" };
    let late_blob: Blob<SimpleArchive> = late.facts().to_blob();
    let late_handle = late_blob.get_handle();
    storage.with_authored(|writer, runtime| {
        let signer = writer.key().id();
        let root = storage.open_collection_write_as(
            writer.store(),
            RELATIONS_SCOPE,
            &signer,
            runtime,
        )?;
        let (record, pub_blob, sig_blob) = KeyedCommit::sign(
            &typed,
            root.handle(),
            Inline::new(late_handle.raw),
            empty_metadata_handle(),
        )?;
        writer.store().put::<SigningPublicKey, _>(pub_blob)?;
        writer.store().put::<SigningSignature, _>(sig_blob)?;
        writer.store().insert_keyed_commit(&record)?;
        writer.store().flush()?;
        Ok(())
    })?;

    // With maintenance_enabled=false, unretire_opening fails with BOTH Opening
    // and IncompleteAttachedRead (so embedded::Residents::reconcile evicts the
    // dead worker instead of permanently stranding the slot), and writes nothing.
    let err = super::super::embedded::unretire_opening(&publisher, &people, added.person, false)
        .expect_err("unresident Relations commit must refuse unretire");
    assert!(
        super::super::embedded::Opening::incomplete(&err),
        "expected Opening::incomplete on pre-write IncompleteAttachedRead: {err:#}"
    );

    // Once the missing payload blob arrives, unretire_opening with
    // maintenance_enabled=true prepares Relations Rank9 and unretires cleanly.
    storage.with_authored(|writer, _| {
        writer.store().put::<SimpleArchive, _>(late_blob.clone())?;
        writer.store().flush()?;
        Ok(())
    })?;
    super::super::embedded::unretire_opening(&publisher, &people, added.person, true)?;
    assert!(!people.person_state(NAMES[0])?.unwrap().retired);

    // Negative control (on a complete store): a non-incomplete error (unknown
    // person ID) must NEVER receive the Opening marker.
    let unknown = triblespace::prelude::genid().id;
    let non_incomplete =
        super::super::embedded::unretire_opening(&publisher, &people, unknown, true)
            .expect_err("unknown person must fail");
    assert!(
        !super::super::embedded::Opening::incomplete(&non_incomplete),
        "non-incomplete error must not trigger Opening::incomplete: {non_incomplete:#}"
    );
    assert!(
        !non_incomplete.is::<super::super::embedded::Opening>(),
        "non-incomplete error must not carry Opening: {non_incomplete:#}"
    );
    storage.close()
}

#[cfg(all(feature = "embedded-nano", target_os = "linux"))]
#[test]
fn local_mind_nano_online_learning_provision_validates_and_persists_resident_dag_cleanly() -> Result<()> {
    let temp = tempfile::tempdir()?;
    let (fixture, publisher) = declared(&temp, &Model::new(2), &[])?;
    let path = temp.path().join("shared-nano-ol.json");
    let model_file = temp.path().join("nano-not-opened.pile");
    let spec = genid().id;
    let base_root = genid().id;
    let collection =
        publisher.storage().selected_workspace().unwrap().routes[&schema::DEFAULT_SCOPE_ID];
    let mut provision = serde_json::json!({
        "kind": "nano",
        "workspace": format!("{:x}", fixture.provision.workspace),
        "model_spec": format!("{spec:x}"),
        "model_root": format!("{base_root:x}"),
        "model_pile": model_file,
        "model_collection": hex::encode(collection.raw),
        "system_prompt": "scratch",
        "context_window_tokens": 1024,
        "memory_chars": 256,
        "initial_token_price_limit": 1024,
        "required_available_bytes": 1,
        "resource_policy": {
            "evidence": "synthetic parser fixture",
            "bind_host_bytes": 1,
            "bind_charged_bytes": 1,
            "reserve_host_bytes": 1,
            "reserve_charged_bytes": 1,
            "reclaim_credit_cap_bytes": 0,
            "full_stall_avg10_limit_percent": 10,
            "host_full_stall_avg10_limit_percent": 10
        },
        "max_sessions": 2,
        "tensor_pool_bytes": 1024,
        "online_learning": {
            "residents": ["resident-alpha"]
        }
    });
    std::fs::write(&path, serde_json::to_vec(&provision)?)?;
    fixture.provision.clone().with_local_mind(&path)?;

    // Reject invalid lr, negative anchor_weight, empty resident, duplicate resident, bad collection hex.
    for bad in [
        serde_json::json!({"lr": 0.0, "residents": ["resident-alpha"]}),
        serde_json::json!({"lr": -0.1, "residents": ["resident-alpha"]}),
        serde_json::json!({"anchor_weight": -1.0, "residents": ["resident-alpha"]}),
        serde_json::json!({"residents": ["   "]}),
        serde_json::json!({"residents": ["resident-alpha", "resident-alpha"]}),
        serde_json::json!({"collection": "not-64-hex"}),
    ] {
        provision["online_learning"] = bad;
        std::fs::write(&path, serde_json::to_vec(&provision)?)?;
        assert!(
            fixture.provision.clone().with_local_mind(&path).is_err(),
            "expected invalid Nano online_learning provision to fail closed"
        );
    }

    // Storage round-trip: persist step 3, persist step 7, persist another persona at step 99,
    // verify reload picks step 7 for resident-alpha, ignores resident-beta, and 0-step writes nothing.
    use drive::nano::startup::{E67_W1_EXPERT_BYTES as E67_W1_BYTES, E67_W2_EXPERT_BYTES as E67_W2_BYTES};
    let storage = publisher.storage();
    let opts = drive::nano::OnlineLearnOptions::default();
    let patch1 = vec![drive::mind::LearnedExpertPatch {
        layer: 66,
        expert: 5,
        w13_codes: Some(vec![0x3Cu8; E67_W1_BYTES]),
        w2_codes: Some(vec![0x40u8; E67_W2_BYTES]),
    }];
    let patch2 = vec![drive::mind::LearnedExpertPatch {
        layer: 66,
        expert: 5,
        w13_codes: Some(vec![0x42u8; E67_W1_BYTES]),
        w2_codes: None,
    }];
    let patch_other = vec![drive::mind::LearnedExpertPatch {
        layer: 66,
        expert: 11,
        w13_codes: Some(vec![0x11u8; E67_W1_BYTES]),
        w2_codes: None,
    }];

    assert!(
        super::super::nano::persist_resident_overrides_to_storage(
            storage,
            collection,
            base_root,
            "resident-alpha",
            None,
            0,
            &opts,
            &patch1,
        )?
        .is_none()
    );

    let (r1, leaves1) = super::super::nano::persist_resident_overrides_to_storage(
        storage,
        collection,
        base_root,
        "resident-alpha",
        Some(genid().id),
        3,
        &opts,
        &patch1,
    )?
    .expect("step 3 persisted");
    assert_eq!(leaves1, 2);

    let (r2, leaves2) = super::super::nano::persist_resident_overrides_to_storage(
        storage,
        collection,
        base_root,
        "resident-alpha",
        Some(genid().id),
        7,
        &opts,
        &patch2,
    )?
    .expect("step 7 persisted");
    assert_eq!(leaves2, 1);
    assert_ne!(r1, r2);

    let (r_other, leaves_other) = super::super::nano::persist_resident_overrides_to_storage(
        storage,
        collection,
        base_root,
        "resident-beta",
        Some(genid().id),
        99,
        &opts,
        &patch_other,
    )?
    .expect("resident-beta persisted");
    assert_eq!(leaves_other, 1);
    assert_ne!(r_other, r2);

    let (got_root, got_steps, got_patches) =
        super::super::nano::load_resident_overrides_from_storage(
            storage,
            collection,
            base_root,
            "resident-alpha",
        )?
        .expect("reloaded resident-alpha overrides");
    assert_eq!(got_root, r2);
    assert_eq!(got_steps, 7);
    assert_eq!(got_patches, patch2);

    assert!(
        super::super::nano::load_resident_overrides_from_storage(
            storage,
            collection,
            base_root,
            "resident-nobody",
        )?
        .is_none()
    );
    Ok(())
}

#[test]
fn embedded_resident_live_video_stream_compresses_ambient_without_parked_wake_or_archival() -> Result<()> {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    const FIRST: &[u8] = include_bytes!("../../../tests/fixtures/camera-first.jpg");
    const LATEST: &[u8] = include_bytes!("../../../tests/fixtures/camera-latest.jpg");
    let listener = TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let phase = Arc::new(AtomicUsize::new(0));
    let frame_sent = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_flag = Arc::clone(&shutdown);
    let phase_flag = Arc::clone(&phase);
    let sent_flag = Arc::clone(&frame_sent);
    let epoch = 77u64;
    let unix_ns = 1_764_412_800_000_000_000i64;
    let mono_ns = 10_000_000_000u64;
    let server = thread::spawn(move || {
        let mut streams: Vec<std::net::TcpStream> = Vec::new();
        let mut next_seq = 1u64;
        while !stop_flag.load(Ordering::Acquire) {
            let p = phase_flag.load(Ordering::Acquire);
            let bytes = if p == 0 { FIRST } else { LATEST };
            let mut record = vec![0u8; 56];
            record[..8].copy_from_slice(b"SOMACAM1");
            record[8..16].copy_from_slice(&epoch.to_le_bytes());
            record[16..24].copy_from_slice(&next_seq.to_le_bytes());
            record[24..32].copy_from_slice(&(unix_ns + (next_seq as i64) * 100_000_000).to_le_bytes());
            record[32..40].copy_from_slice(&(mono_ns + next_seq * 100_000_000).to_le_bytes());
            record[40..44].copy_from_slice(&8u32.to_le_bytes());
            record[44..48].copy_from_slice(&8u32.to_le_bytes());
            record[48..52].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
            record.extend_from_slice(bytes);
            next_seq += 1;
            if let Ok((stream, _)) = listener.accept() {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                if reader.read_line(&mut line).is_ok() && line.starts_with("GET /camera/stream ") {
                    loop {
                        line.clear();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                    }
                    let mut s = stream;
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\
                         Content-Type: application/vnd.soma.jpeg-frames\r\n\
                         x-soma-camera-header: magic-8,epoch-u64le,seq-u64le,capture-unix-ns-i64le,capture-mono-ns-u64le,width-u32le,height-u32le,jpeg-len-u32le,flags-u32le\r\n\
                         x-soma-camera-clock: capture_unix_ns=CLOCK_REALTIME,capture_mono_ns=CLOCK_MONOTONIC,host=producer,instant=capture\r\n\
                         x-soma-camera-epoch: {epoch}\r\n\
                         x-soma-camera-source: mock\r\n\r\n"
                    );
                    if s.write_all(hdr.as_bytes()).is_ok() {
                        streams.push(s);
                    }
                }
            }
            streams.retain_mut(|s| {
                let ok = write!(s, "{:x}\r\n", record.len()).is_ok()
                    && s.write_all(&record).is_ok()
                    && s.write_all(b"\r\n").is_ok()
                    && s.flush().is_ok();
                if ok {
                    sent_flag.store(true, Ordering::Release);
                }
                ok
            });
            thread::sleep(Duration::from_millis(20));
        }
    });

    // soma_url + live_video_stream WITHOUT camera_wake: compresses ambient frames
    // into NVFP4 impressions while leaving parked scene-change wake disabled.
    let temp = tempfile::tempdir()?;
    let mut meas = Measurements::default();
    meas.accepts_image = true;
    meas.camera_wake = false;
    meas.live_video_stream = true;
    let model = Model(
        Arc::new(meas),
        1,
        None,
        None,
        Some(format!("http://{addr}")),
    );
    let (fixture, publisher) = declared(&temp, &model, &[NAMES[0]])?;
    model.0.permits[0].store(0, Ordering::Release);
    let mut runtime = fixture.start()?;

    let deadline = Instant::now() + Duration::from_secs(15);
    while !frame_sent.load(Ordering::Acquire) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(frame_sent.load(Ordering::Acquire));
    thread::sleep(Duration::from_millis(80));
    model.0.permits[0].store(3, Ordering::Release);

    // Turn 1 admits compressed 16-token Keyframe (NVFP4_VISUAL_IMPRESSION_MIME, NOT raw JPEG).
    wait(&runtime, || model.0.queries[0].load(Ordering::Acquire) == 1);
    {
        let sensed = model.0.sensed.lock().unwrap();
        assert!(sensed.iter().any(|(_, ct, bytes, _)| {
            ct == drive::content::NVFP4_VISUAL_IMPRESSION_MIME && bytes.len() == 16 * 1728
        }));
        assert!(!sensed.iter().any(|(_, ct, _, _)| ct == "image/jpeg"));
    }

    // Turn 2: static FIRST stays on camera while text message wakes resident -> static frame Dropped (still 1 visual impression).
    faculties::message::Message::with_storage(publisher.storage().clone()).send(
        &faculties::message::operations::SendOptions {
            from: PUBLISHER,
            to: NAMES[0],
            text: "ambient-static-check",
        },
    )?;
    wait(&runtime, || model.0.queries[0].load(Ordering::Acquire) == 2);
    {
        let sensed = model.0.sensed.lock().unwrap();
        let vis_count = sensed
            .iter()
            .filter(|(_, ct, _, _)| ct == drive::content::NVFP4_VISUAL_IMPRESSION_MIME)
            .count();
        assert_eq!(vis_count, 1, "static ambient repeat must drop with 0 visual tokens");
    }

    // Turn 3: LATEST arrives while camera_wake is disabled (must NOT self-wake until text news arrives!),
    // then text news arrives and admits compressed 8-token Delta!
    phase.store(1, Ordering::Release);
    thread::sleep(Duration::from_millis(250));
    assert_eq!(
        model.0.queries[0].load(Ordering::Acquire),
        2,
        "live_video_stream without camera_wake must not enable parked scene-change wake"
    );
    faculties::message::Message::with_storage(publisher.storage().clone()).send(
        &faculties::message::operations::SendOptions {
            from: PUBLISHER,
            to: NAMES[0],
            text: "ambient-changed-check",
        },
    )?;
    wait(&runtime, || model.0.queries[0].load(Ordering::Acquire) == 3);
    let impressions: Vec<Vec<u8>> = {
        let sensed = model.0.sensed.lock().unwrap();
        assert!(!sensed.iter().any(|(_, ct, _, _)| ct == "image/jpeg"));
        sensed
            .iter()
            .filter(|(_, ct, _, _)| ct == drive::content::NVFP4_VISUAL_IMPRESSION_MIME)
            .map(|(_, _, b, _)| b.clone())
            .collect()
    };
    assert_eq!(
        impressions.iter().map(|b| b.len()).collect::<Vec<_>>(),
        vec![16 * 1728, 8 * 1728]
    );

    shutdown.store(true, Ordering::Release);
    runtime.finish()?;
    let _ = server.join();

    // Verify ZERO raw JPEG bytes AND ZERO compressed NVFP4 impression bytes entered the node pile.
    let pile_bytes = std::fs::read(fixture.layout.selected_node()?.0.pile)?;
    for bytes in [FIRST, LATEST]
        .into_iter()
        .chain(impressions.iter().map(|b| b.as_slice()))
    {
        assert!(!pile_bytes.windows(bytes.len()).any(|w| w == bytes));
    }
    Ok(())
}
