//! Exercise the manifest, precompiled library, scoped host and actual pile.
//! Offline siblings are committed independently, without an ordering edge.
use super::*;
use crate::faculty_artifact::artifact_resource;
use blobencodings::{SimpleArchive, UTF8String};
use faculties::out::Part;
use inlineencodings::{Handle, NsTAIInterval, U256BE};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::Command;
use triblespace::core::collection::{CollectionStoreExt, private_policy};

#[path = "../../../../guests/tabletop/src/schema.rs"]
mod table;
use table::TABLETOP_SCOPE_ID as ROLE;

fn image() -> Result<Vec<u8>> {
    let guests = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../guests");
    let target = std::env::var_os("ERLKONIG_GUEST_TARGET_DIR")
        .map_or_else(|| guests.join("target"), PathBuf::from);
    let build = Command::new(env!("CARGO"))
        .args([
            "build",
            "--locked",
            "-p",
            "erlkonig-tabletop-guest",
            "--target-dir",
        ])
        .arg(&target)
        .current_dir(guests)
        .output()?;
    anyhow::ensure!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    Ok(std::fs::read(target.join("debug").join(format!(
        "{}erlkonig_tabletop_guest{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    )))?)
}

struct Table {
    storage: Storage,
    events: Collection<SimpleArchive>,
    tools: BTreeMap<String, FacultyToolRevision>,
    runtime: WorkspaceFacultyRuntime,
    workspace: Id,
    _dir: tempfile::TempDir,
}

impl Table {
    fn new() -> Result<Self> {
        let dir = tempfile::tempdir()?;
        let layout = crate::paths::Layout::new(dir.path().join("data"));
        std::fs::create_dir_all(&layout.dir)?;
        crate::init::prepare(&layout.bootstrap()).map_err(anyhow::Error::msg)?;
        let storage = Storage::shared_local(layout.default_pile(), Some(layout.default_key()));
        let (faculty, events) = storage.with_store(|store, signer, _| {
            let faculty = store
                .collection("faculty", private_policy(signer.verifying_key()))
                .map_err(|e| anyhow!("{e:?}"))?;
            let events = store
                .collection("campaign", private_policy(signer.verifying_key()))
                .map_err(|e| anyhow!("{e:?}"))?;
            store.flush()?;
            Ok((faculty, events))
        })?;
        let bytes = image()?;
        let manifest = include_str!("../../../../guests/tabletop/Cargo.toml");
        let input = CapabilityResource::new(*blake3::hash(manifest.as_bytes()).as_bytes());
        let build = hex::encode(input.as_bytes());
        let digest = hex::encode(artifact_resource(input, &bytes).as_bytes());
        let artifact = ArtifactPublish {
            bytes: &bytes,
            build_input_digest: &build,
            artifact_digest: &digest,
            target: crate::HOST_TARGET,
            toolchain: None,
        };
        for tool in guest_manifest::parse_cargo_toml_manifest(manifest)?.tools {
            assert_eq!(tool.required_roles, [format!("{ROLE:X}")]);
            let writes = matches!(
                tool.name.as_str(),
                "dice_roll" | "deck_create" | "deck_shuffle" | "deck_draw"
            );
            let roles = if writes { vec![ROLE] } else { vec![] };
            assert_eq!(
                tool.write_roles,
                roles.iter().map(|r| format!("{r:X}")).collect::<Vec<_>>()
            );
            publish_tool_revision_with_writes(
                &storage,
                faculty,
                &tool.name,
                tool.description.as_deref().unwrap(),
                tool.input_schema.as_deref().unwrap(),
                &[ROLE],
                &roles,
                &tool.entry_symbol,
                None,
                Some(&artifact),
                &[],
            )?;
        }
        let admin = storage
            .clone()
            .with_collections(BTreeMap::from([(FACULTY_SCOPE_ID, faculty.handle())]));
        let tools = active_workspace_tools(&admin)?;
        assert_eq!(tools.len(), 7);
        let workspace = genid().id;
        assert!(prepare_scoped_host(workspace, &admin, &tools["deck_create"]).is_err());
        Ok(Self {
            storage: storage.with_collections(BTreeMap::from([
                (ROLE, events.handle()),
                (FACULTY_SCOPE_ID, faculty.handle()),
            ])),
            events,
            tools,
            runtime: WorkspaceFacultyRuntime::with_host_trusted_collections([faculty.handle()]),
            workspace,
            _dir: dir,
        })
    }
    fn call(&self, name: &str, args: Value) -> Result<String> {
        let revision = &self.tools[name];
        let host = prepare_scoped_host(self.workspace, &self.storage, revision)?;
        let handler = self.runtime.load(revision, &self.storage)?;
        let mut text = String::new();
        let mut emit = |part| {
            match part {
                Part::Text { text: t } => text.push_str(&t),
                other => panic!("unexpected {other:?}"),
            }
            Ok(())
        };
        handler.invoke(
            &host,
            Bytes::from(serde_json::to_vec(&args)?),
            &mut Out::new(&mut emit),
        )?;
        Ok(text)
    }
    fn facts(&self) -> Result<TribleSet> {
        self.storage.with_store(|store, _, _| {
            Ok(faculties::storage::read_fact_collection(self.events, &store.snapshot()?)?.0)
        })
    }
    fn sibling(&self, fragment: Fragment) -> Result<Id> {
        let id = fragment.root().unwrap();
        self.storage.with_authored(|writer, _| {
            writer.commit(self.events, fragment)?;
            writer.ensure_downstream(self.events)?;
            Ok(id)
        })
    }
}

fn id_field(s: &str, field: &str) -> Id {
    let hex = s
        .split_once(field)
        .unwrap()
        .1
        .split_whitespace()
        .next()
        .unwrap();
    Id::from_hex(hex).unwrap()
}

// Independent replay using the host crate's BLAKE3 and 64-bit arithmetic.
fn replay(facts: &TribleSet, id: Id) -> impl FnMut(u64) -> i32 {
    let key = find!(k: Inline<U256BE>, pattern!(facts, [{ id @ table::seed: ?k }]))
        .next()
        .unwrap();
    let mut counter = 0u64;
    move |bound| {
        loop {
            let mut hash = blake3::Hasher::new();
            hash.update(&key.raw);
            hash.update(&(counter / 8).to_le_bytes());
            let offset = (counter % 8 * 4) as usize;
            counter += 1;
            let word = u32::from_le_bytes(
                hash.finalize().as_bytes()[offset..offset + 4]
                    .try_into()
                    .unwrap(),
            ) as u64;
            if word >= (1u64 << 32) % bound {
                return (word % bound) as i32;
            }
        }
    }
}

fn dice(t: &Table) -> Result<()> {
    for spec in ["0d6", "1d6+", "1d2>=3", "101d20", "1d1001", "2d6 + 4"] {
        assert!(t.call("dice_roll", json!({"spec":spec})).is_err());
    }
    assert!(t.facts()?.is_empty());
    for (spec, n, sides, first, modifier) in [
        ("4dF", 4, 3, -1, 0),
        ("2d20+9", 2, 20, 1, 9),
        ("3d4-8", 3, 4, 1, -8),
    ] {
        let s = t.call("dice_roll", json!({"spec":spec}))?;
        let facts = t.facts()?;
        let mut random = replay(&facts, id_field(&s, "roll="));
        let v: Vec<_> = (0..n).map(|_| random(sides) + first).collect();
        assert!(s.contains(&format!(
            "faces={v:?} total={}",
            v.iter().sum::<i32>() + modifier
        )));
    }
    let roll = t.call(
        "dice_roll",
        json!({"spec":"20d6>=6","actor":"Jo","label":"Gate"}),
    )?;
    let parent = id_field(&roll, "roll=");
    let pid = format!("{parent:x}");
    for bad in [
        json!({"spec":"20d6>=5","push_of":pid}),
        json!({"spec":"20d6>=6","push_of":&pid[..8]}),
        json!({"spec":"20d6>=6","push_of":format!("{:x}",genid().id)}),
    ] {
        assert!(t.call("dice_roll", bad).is_err());
    }
    let pushed = t.call(
        "dice_roll",
        json!({"spec":"20d6>=6","push_of":pid,"actor":"Jo"}),
    )?;
    let facts = t.facts()?;
    let child = id_field(&pushed, "roll=");
    assert!(exists!(pattern!(&facts, [{ child @
        metadata::tag: table::KIND_DICE_ROLL_ID,
        table::spec: "20d6>=6",
        table::push_of: parent,
    }])));
    let mut fresh = replay(&facts, parent);
    let mut retry = replay(&facts, child);
    let old: Vec<_> = (0..20).map(|_| fresh(6) + 1).collect();
    let new: Vec<_> = old
        .iter()
        .map(|&v| if v == 6 { 6 } else { retry(6) + 1 })
        .collect();
    assert!(roll.contains(&format!("faces={old:?}")));
    assert!(pushed.contains(&format!("faces={new:?}")));
    assert!(pushed.contains(&format!(
        "successes={}",
        new.iter().filter(|&&n| n == 6).count()
    )));
    let history = t.call("dice_history", json!({"actor":"Jo"}))?;
    assert_eq!(history.lines().count(), 2);
    assert!(history.contains(&format!("push_of={pid}")));
    assert!(history.contains("label=\"Gate\""));
    assert_eq!(
        t.call("dice_history", json!({"limit":1}))?.lines().count(),
        1
    );
    Ok(())
}

fn exhaustion(t: &Table) -> Result<()> {
    for bad in [
        json!({"name":"A","cards":[]}),
        json!({"name":"A","cards":["x"],"preset":"standard-52"}),
        json!({"name":"A","cards":[""]}),
    ] {
        assert!(t.call("deck_create", bad).is_err());
    }
    let created = t.call(
        "deck_create",
        json!({"name":"Poker","preset":"standard-52"}),
    )?;
    let deck = id_field(&created, "deck=");
    let shuffle = id_field(&created, "shuffle=");
    let facts = t.facts()?;
    let mut random = replay(&facts, shuffle);
    let h = find!(h: Inline<Handle<UTF8String>>, pattern!(&facts, [{ deck @ metadata::tag: table::KIND_DECK_ID, table::cards: ?h }]))
        .next()
        .unwrap();
    let input: String = t
        .storage
        .with_store(|store, _, _| read_text(&store.snapshot()?, h))?;
    let mut expected: Vec<_> = input.lines().collect();
    assert_eq!(expected.iter().collect::<BTreeSet<_>>().len(), 52);
    for i in (1..52).rev() {
        expected.swap(i, random(i as u64 + 1) as usize);
    }
    // Refusing a result before publication must leave the next card in place.
    let rev = &t.tools["deck_draw"];
    let host = prepare_scoped_host(t.workspace, &t.storage, rev)?;
    let handler = t.runtime.load(rev, &t.storage)?;
    let mut reject = |_: Part| bail!("response budget exhausted");
    let err = handler
        .invoke(
            &host,
            Bytes::from(serde_json::to_vec(&json!({"deck":"Poker"}))?),
            &mut Out::new(&mut reject),
        )
        .unwrap_err();
    assert!(
        format!("{err:#}").contains("response budget exhausted"),
        "{err:#}"
    );
    assert_eq!(facts, t.facts()?);
    let first = t.call("deck_draw", json!({"deck":"Poker","count":5}))?;
    assert!(first.contains(&format!("cards={:?}", &expected[..5])));
    let rest = t.call("deck_draw", json!({"deck":format!("{deck:X}"),"count":47}))?;
    assert!(rest.contains(&format!("remaining=0 cards={:?}", &expected[5..])));
    let err = t.call("deck_draw", json!({"deck":"Poker"})).unwrap_err();
    assert!(format!("{err:#}").contains("0 cards remaining"), "{err:#}");
    let new = t.call("deck_shuffle", json!({"deck":"Poker","label":"Again"}))?;
    assert!(new.contains(&format!("supersedes=[{shuffle:x}]")));
    let shown = t.call("deck_show", json!({"deck":"Poker"}))?;
    assert!(
        shown.contains("remaining=52") && shown.contains("remaining=0") && shown.contains("Again")
    );
    Ok(())
}

fn forks(t: &Table) -> Result<()> {
    let args = json!({"name":"Oracle","cards":["sun","moon","moon","lake"]});
    let created = t.call("deck_create", args.clone())?;
    let deck = id_field(&created, "deck=");
    let shuffle = id_field(&created, "shuffle=");
    let at = Inline::<NsTAIInterval>::new([0; 32]);
    let first = t.call("deck_draw", json!({"deck":"Oracle","count":2,"actor":"Jo"}))?;
    let left = id_field(&first, "draw=");
    let right = t.sibling(entity! { _ @
        metadata::tag: table::KIND_DRAW_ID,
        metadata::created_at: at,
        table::shuffle: shuffle,
        table::start: 0u64,
        table::count: 1u64,
        table::actor: "Kim",
    })?;
    let show = t.call("deck_show", json!({"deck":"Oracle"}))?;
    assert!(
        show.contains("overlap indices=0..1") && show.contains("remaining=2"),
        "{show}"
    );
    for id in [left, right] {
        assert!(show.contains(&format!("draw={id:x}")));
    }
    let next = t.call("deck_draw", json!({"deck":"Oracle","label":"after merge"}))?;
    assert!(next.contains("remaining=1"));
    let draw = id_field(&next, "draw=");
    let facts = t.facts()?;
    let parents: BTreeSet<_> =
        find!(p: Id, pattern!(&facts, [{ draw @ table::previous_draw: ?p }])).collect();
    assert_eq!(parents, BTreeSet::from([left, right]));
    let a = id_field(
        &t.call("deck_shuffle", json!({"deck":"Oracle"}))?,
        "shuffle=",
    );
    let b = t.sibling(entity! { _ @
        metadata::tag: table::KIND_SHUFFLE_ID,
        metadata::created_at: at,
        table::deck: deck,
        table::seed: Inline::<U256BE>::new([1;32]),
        metadata::supersedes: shuffle,
    })?;
    let list = t.call("deck_list", json!({}))?;
    let show = t.call("deck_show", json!({"deck":"Oracle"}))?;
    let error = t.call("deck_draw", json!({"deck":"Oracle"})).unwrap_err();
    assert!(list.contains("active=2") && show.contains("concurrent shuffles"));
    for id in [a, b] {
        let name = format!("{id:x}");
        assert!(
            list.contains(&name) && show.contains(&name) && format!("{error:#}").contains(&name)
        );
    }
    let reconciled = id_field(
        &t.call("deck_shuffle", json!({"deck":"Oracle"}))?,
        "shuffle=",
    );
    let facts = t.facts()?;
    let parents: BTreeSet<_> =
        find!(p: Id, pattern!(&facts, [{ reconciled @ metadata::supersedes: ?p }])).collect();
    assert_eq!(parents, BTreeSet::from([a, b]));
    assert!(
        t.call("deck_draw", json!({"deck":"Oracle","count":4}))?
            .contains("remaining=0")
    );
    t.call("deck_create", args)?;
    assert!(t.call("deck_show", json!({"deck":"Oracle"})).is_err());
    assert!(
        t.call("deck_show", json!({"deck":format!("{deck:x}")}))?
            .contains("after merge")
    );
    Ok(())
}

#[test]
fn tabletop_replays_and_reconciles_in_workspace_runtime() -> Result<()> {
    let t = Table::new()?;
    dice(&t)?;
    exhaustion(&t)?;
    forks(&t)
}
