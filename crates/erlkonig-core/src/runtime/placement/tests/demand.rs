//! Run the real node, rule clock, placement, claimed delivery and settlement.
//! Only the provider is scripted. No model or live workspace is involved.
use super::*;
use faculties::goals::{AddOptions, Goals};
use faculties::message::operations::{ListOptions, Message, MessageText};
use faculties::orient::ledger::{DeliveryLedger, DeliveryState};
use faculties::spawn::handoff::{Call, Handoff, Recipient, answer};
use std::fs;

// The test executable links exactly the same Faculties as the node. Invoke
// the production adapter without requiring an installed zooid binary.
#[test]
fn adapter_entry() -> Result<()> {
    // The generated hook supplies the exact run even when the prompt
    // finishes before the feeder has taken custody.
    if let Ok(run) = std::env::var("FIXTURE_IDLE_RUN") {
        let launch = LaunchConfig::under_home(Path::new(&std::env::var_os("HOME").unwrap()));
        let handoff = Handoff::new(&launch.state_dir, &std::env::var("FIXTURE_NAME")?);
        return handoff.stopped(Id::from_hex(&run).context("invalid hook run")?, true);
    }
    let Some(dir) = std::env::var_os("FIXTURE_PROFILE") else {
        return Ok(());
    };
    let recipient = Recipient::load(Path::new(&dir))?;
    let action = match std::env::var("FIXTURE_ACTION")?.as_str() {
        "deliver" => Call::Deliver,
        "lookup" => Call::Lookup,
        other => bail!("unexpected action {other}"),
    };
    let mut request = Vec::new();
    std::io::stdin().read_to_end(&mut request)?;
    println!("\nADAPTER {}", answer(&recipient, action, &request)?);
    Ok(())
}

fn fixture(dir: &Path) -> Result<Scratch> {
    let mut f = hosted_live_scratch(dir)?;
    let mut node = NodeStore::open_node(&f.layout.default_pile(), &f.layout.default_key())?;
    let config = node.config()?;
    node.put_settings(
        &config,
        &NodeSettings {
            mcp_port: 0,
            maintenance_enabled: true,
            relays: Some(Default::default()),
            mesh_seeds: Default::default(),
        },
    )?;
    let view = node.config()?;
    let mut ws = view.workspace(f.provision.workspace)?.unwrap();
    for (role, label) in faculties::collection_names::table() {
        if let std::collections::btree_map::Entry::Vacant(slot) = ws.routes.entry(role) {
            slot.insert(
                node.writer
                    .private_collection(&mut node.pile, label)?
                    .handle(),
            );
        }
    }
    f.provision.workspace = node.put_workspace(&view, &ws)?;
    node.close()?;
    let bin = dir.join("bin");
    std::os::unix::fs::symlink(std::env::current_exe()?, bin.join("adapter-test"))?;
    fs::write(
        bin.join("zooid"),
        format!(
            r#"#!/bin/bash
set -eo pipefail
if [ "$1" = inbox ] && [ "$3" = --run ] && [ "$6" = agy-idle ]; then
    export FIXTURE_IDLE_RUN="$4" FIXTURE_NAME="$2"
    exec "$(dirname "$0")/adapter-test" --exact '{0}::adapter_entry' --nocapture
fi
test "$1" = delivery-adapter && test "$3" = --data-dir || exit 2
export FIXTURE_PROFILE="$4" FIXTURE_ACTION="$2"
"$(dirname "$0")/adapter-test" --exact '{}::adapter_entry' --nocapture | sed -n 's/^ADAPTER //p'
"#,
            module_path!().split_once("::").unwrap().1
        ),
    )?;
    fs::write(
        bin.join("fake-claude"),
        r#"#!/usr/bin/env python3
import json, pathlib, sys
d=pathlib.Path(__file__).parent
session=sys.argv[sys.argv.index("--session-id")+1]
projects=pathlib.Path.home()/".claude/projects/scratch"
projects.mkdir(parents=True,exist_ok=True)
def emit(**event):
    print(json.dumps(dict(event,session_id=session)),flush=True)
fed="--input-format" in sys.argv
if fed:
    emit(type="system",subtype="init",model="fixture")
previous=None
def lines():
    if not fed:
        yield sys.stdin.read()
        return
    import select
    finish=d/"finish-current"
    while not finish.exists():
        if select.select([sys.stdin],[],[],0.1)[0]:
            line=sys.stdin.readline()
            if not line:
                return
            yield line
    finish.unlink()
for i,line in enumerate(lines()):
    msg=json.loads(line)["message"] if fed else {"role":"user","content":line}
    with (d/"inputs").open("a") as log:
        print(json.dumps([session,msg]),file=log)
    with (projects/(session+".jsonl")).open("a") as record:
        for role,body in [("user",msg),("assistant",{"role":"assistant","content":[{"type":"text","text":"ok"}]})]:
            uid=f"{session}-{i}-{role}"
            print(json.dumps(dict(type=role,sessionId=session,uuid=uid,parentUuid=previous,
                timestamp="2026-12-17T00:00:01Z",message=body)),file=record)
            previous=uid
    if (d/"fail-claude").exists():
        emit(type="result",subtype="success",terminal_reason="rate_limit",is_error=True,result="rate limited",usage={},modelUsage={})
        sys.exit(1)
    emit(type="result",subtype="success",is_error=False,result="ok")
"#,
    )?;
    let agy = bin.join("fake-agy");
    fs::write(
        &agy,
        r#"#!/usr/bin/env python3
import json, pathlib, subprocess, sys, uuid
d=pathlib.Path(__file__).parent
session=str(uuid.uuid4())
folder=pathlib.Path.home()/".gemini/antigravity-cli/brain"/session/".system_generated/logs"
folder.mkdir(parents=True,exist_ok=True)
print(json.dumps(dict(event="init",conversation_id=session)),flush=True)
for i,line in enumerate(sys.stdin):
    msg=json.loads(line)["message"]["content"]
    with (d/"agy-inputs").open("a") as log:
        print(json.dumps([session,msg]),file=log)
    with (folder/"transcript_full.jsonl").open("a") as log:
        print(json.dumps(dict(step_index=2*i,source="USER_EXPLICIT",type="USER_INPUT",
            content="<USER_REQUEST>\n"+msg.rstrip("\n")+"\n\n</USER_REQUEST>",status="DONE")),file=log)
        print(json.dumps(dict(step_index=2*i+1,source="MODEL",type="PLANNER_RESPONSE",
            input_tokens=1500,status="DONE",content="ok")),file=log)
    fail=(d/"fail-agy").exists()
    result=dict(conversation_id=session,status="ERROR" if fail else "SUCCESS",response="ok",num_turns=i+1)
    if fail:
        result.update(error="RESOURCE_EXHAUSTED: model quota exceeded",finished_reason="error")
    print(json.dumps(dict(event="result",result=result)),flush=True)
    if fail:
        sys.exit(1)
    subprocess.run(["/bin/bash", pathlib.Path.home().with_suffix(".sh"), "inbox", "agy-idle"],
        stdin=subprocess.DEVNULL, stdout=sys.stderr, check=True)
"#,
    )?;
    fs::set_permissions(&agy, fs::Permissions::from_mode(0o700))?;
    f.provision.launch.agy = agy;
    f.provision.launch.agy_token = None;
    Ok(f)
}

fn connect(f: &Scratch, owner: &Runtime) -> Result<Spawn> {
    let storage = f.provision.open(&owner.node, owner.binding())?;
    Ok(f.provision.spawn(storage, f.provision.launch.clone()))
}

// The node can be maintaining an attached index during a read. Retry only
// the same typed incomplete-read error that placement itself tolerates.
fn snapshot(spawn: &Spawn, name: &str) -> Result<faculties::spawn::SpawnView> {
    scheduled::observed(|| spawn.show(name).map(Some))
}

fn goal(spawn: &Spawn, title: &str) -> Result<Id> {
    Ok(Goals::with_storage(spawn.storage().clone())
        .add(
            title,
            AddOptions {
                status: "committed",
                persona: Some(PUBLISHER),
                ..Default::default()
            },
        )?
        .goal)
}

fn presented(f: &Scratch, spawn: &Spawn, name: &str, goal: Id) -> Result<Id> {
    let messages = Message::with_storage(spawn.storage().clone());
    let id = format!("{goal:x}");
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Ok(inbox) = messages.list(&ListOptions {
            reader: name,
            unread: false,
            limit: 100,
        }) {
            let matching: Vec<_> = inbox
                .entries
                .iter()
                .filter(|row| matches!(&row.body,MessageText::Text(body) if body.contains(&id)))
                .collect();
            ensure!(matching.len() <= 1, "duplicate message for {goal:x}");
            if let [row] = matching.as_slice() {
                // Opening a ledger creates its directory. Wait for the owner to provision it.
                let path = DeliveryLedger::path(
                    &f.layout.dir.join("orient"),
                    &f.layout.default_pile(),
                    inbox.reader,
                )?;
                if !path.is_dir() {
                    ensure!(Instant::now() < deadline, "no delivery ledger for {name}");
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
                let ledger = DeliveryLedger::open(
                    &f.layout.dir.join("orient"),
                    &f.layout.default_pile(),
                    inbox.reader,
                )?;
                let entries = ledger.entries()?;
                if let Some(entry) = entries
                    .iter()
                    .find(|e| e.state == DeliveryState::Settled && e.claim.events.contains(&row.id))
                {
                    ensure!(entry.report.contains(&id));
                    return entry.binding.run.context("no delivery run");
                }
            }
        }
        ensure!(
            Instant::now() < deadline,
            "no presentation of {id} for {name}"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn existing_listener_keeps_general_news() -> Result<()> {
    listener_scope(false)
}

#[test]
fn demand_listener_leaves_general_news_unpresented() -> Result<()> {
    listener_scope(true)
}

fn listener_scope(addressed_only: bool) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let f = fixture(tmp.path())?;
    let mut runtime = f.start()?;
    let spawn = connect(&f, &runtime)?;
    let brief = format!(
        "On orientation finish quietly. Check quiet work. {}",
        tmp.path().display()
    );
    let name = faculties::spawn::name_for(faculties::spawn::text_handle(&brief));
    // A real attention event for this very recipient, outside direct Message.
    let other = Goals::with_storage(spawn.storage().clone()).add(
        "older work",
        AddOptions {
            tags: std::slice::from_ref(&name),
            persona: Some(PUBLISHER),
            ..Default::default()
        },
    )?;
    let created = spawn.spawn(&SpawnRequest {
        name: None,
        brief: Some(brief.clone()),
        spawner: PUBLISHER.into(),
        place: PlaceWish::Here,
        declare: DeclareWish {
            launch: faculties::spawn::LaunchWish {
                provider: Some(Provider::Claude),
                addressed_only,
                ..Default::default()
            },
            ..Default::default()
        },
        occurrence: None,
    })?;
    assert_eq!(name, created.name);
    let runs = wait_for_run_count(&spawn, &name, 1);
    let reader = runs[0].persona[0];
    let orient = faculties::orient::Orient::with_storage(spawn.storage().clone());
    let attention = scheduled::observed(|| orient.attention(&name))?;
    drop(orient);
    assert!(attention.iter().any(|e| e.id == other.status_event));
    let send = || -> Result<Id> {
        let id = *genid();
        Message::with_storage(spawn.storage().clone()).send(
            &faculties::message::operations::SendOptions {
                from: PUBLISHER,
                to: &name,
                text: &format!("quiet goal {id:x}"),
            },
        )?;
        presented(&f, &spawn, &name, id)
    };
    let first = send()?;
    // The rule must leave an independently placed recipient's provider
    // and feed alone, even though only Agy has reported capacity.
    quota(&spawn, faculties::schemas::quota::PROVIDER_GEMINI, 5.0)?;
    install_rule(&f, &spawn, &brief)?;
    let quiet = goal(&spawn, "independent recipient")?;
    assert_eq!(presented(&f, &spawn, &name, quiet)?, first);
    let view = snapshot(&spawn, &name)?;
    assert_eq!(view.runs.len(), 1);
    assert_eq!(view.declared.heads[0].id, created.declaring.declaration);
    assert_eq!(view.declared.heads[0].provider, ["claude"]);
    assert_eq!(view.declared.heads[0].addressed_only, addressed_only);
    let ledger = DeliveryLedger::open(
        &f.layout.dir.join("orient"),
        &f.layout.default_pile(),
        reader,
    )?;
    assert_eq!(
        ledger
            .entries()?
            .iter()
            .any(|e| e.state == DeliveryState::Settled
                && e.claim.events.contains(&other.status_event)),
        !addressed_only
    );
    drop(spawn);
    runtime.finish()?;
    Ok(())
}

fn quota(spawn: &Spawn, provider: Id, used_percent: f64) -> Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    faculties::quota::operations::Quota::with_storage(spawn.storage().clone()).record(
        faculties::quota::Observation {
            provider,
            account: "fixture".into(),
            window_secs: 604800,
            used_percent,
            resets_at: now + 86400,
            observed_at: now,
            host: "scratch".into(),
            bucket: None,
        },
    )?;
    Ok(())
}

fn install(f: &Scratch, spawn: &Spawn, brief: &str) -> Result<()> {
    quota(spawn, faculties::schemas::quota::PROVIDER_CLAUDE, 20.0)?;
    install_rule(f, spawn, brief)
}

fn install_rule(f: &Scratch, spawn: &Spawn, brief: &str) -> Result<()> {
    scheduled::observed(|| {
        faculties::rules::idle::install_brief(
            spawn.storage(),
            brief,
            PUBLISHER,
            f.signer.verifying_key().to_inline(),
            1,
        )?;
        Ok(Some(()))
    })
}

fn rest(spawn: &Spawn, name: &str) -> Result<Id> {
    let request = DespawnRequest {
        name: name.into(),
        persona: PUBLISHER.into(),
        reason: None,
        report: None,
    };
    // Like a plain rest, a reportless despawn reuses the same head.
    let stop = scheduled::observed(|| spawn.despawn(&request).map(Some))?;
    scheduled::observed(|| {
        let view = spawn.show(name)?;
        Ok(view.runs.iter().all(|r| r.ended()).then_some(()))
    })?;
    Ok(stop.declaration)
}

// A resting recipient may have a retired Relations entry. Read the
// publisher's outbox, which also sees sends made before the first launch.
fn sent(spawn: &Spawn) -> Result<std::collections::BTreeSet<Id>> {
    let messages = Message::with_storage(spawn.storage().clone());
    let list = scheduled::observed(|| {
        let list = messages.list(&ListOptions {
            reader: PUBLISHER,
            unread: false,
            limit: usize::MAX,
        })?;
        Ok(list.notes.is_empty().then_some(list))
    })?;
    Ok(list
        .entries
        .into_iter()
        .filter(|row| row.outgoing)
        .map(|row| row.id)
        .collect())
}

// An incomplete foundation read backs the idle observer off for 30s. Allow
// one retry plus the ordinary 20s launch budget for the first idle event.
const FIRST_IDLE_TIMEOUT: Duration = Duration::from_secs(30 + 20);

#[test]
fn unknown_and_exhausted_capacity_wait_for_agy_without_republishing() -> Result<()> {
    use faculties::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX, PROVIDER_GEMINI};
    let dir = tempfile::tempdir()?;
    let f = fixture(dir.path())?;
    let brief = format!("Inspect the quiet branch. {}", dir.path().display());
    let name = faculties::spawn::name_for(faculties::spawn::text_handle(&brief));
    let mut runtime = f.start()?;
    let spawn = connect(&f, &runtime)?;
    install_rule(&f, &spawn, &brief)?;
    let quiet = goal(&spawn, "wait for capacity")?;
    let start = Instant::now();
    let saved = loop {
        let out = sent(&spawn)?;
        ensure!(out.len() <= 1, "duplicate message for {quiet:x}");
        if !out.is_empty() {
            eprintln!("idle {quiet:x} message observed at {:?}", start.elapsed());
            break out;
        }
        ensure!(
            start.elapsed() < FIRST_IDLE_TIMEOUT,
            "idle {quiet:x} has no message after {FIRST_IDLE_TIMEOUT:?}, placement problem {:?}",
            runtime.status().zooid_placement_problem
        );
        thread::sleep(Duration::from_millis(100));
    };
    thread::sleep(Duration::from_secs(3));
    assert!(snapshot(&spawn, &name)?.runs.is_empty());
    for provider in [PROVIDER_CLAUDE, PROVIDER_CODEX, PROVIDER_GEMINI] {
        quota(&spawn, provider, 100.0)?;
    }
    thread::sleep(Duration::from_secs(3));
    assert!(snapshot(&spawn, &name)?.runs.is_empty());
    assert_eq!(sent(&spawn)?, saved);
    let available = Instant::now();
    quota(&spawn, PROVIDER_GEMINI, 40.0)?;
    let run = presented(&f, &spawn, &name, quiet)?;
    eprintln!(
        "idle {quiet:x} first presentation at {:?}, {:?} after capacity",
        start.elapsed(),
        available.elapsed()
    );
    assert_eq!(sent(&spawn)?, saved);
    let second = goal(&spawn, "another quiet branch")?;
    assert_eq!(presented(&f, &spawn, &name, second)?, run);
    let view = snapshot(&spawn, &name)?;
    assert_eq!(view.runs.len(), 1);
    assert_eq!(view.runs[0].provider, ["agy"]);
    assert!(view.declared.heads[0].addressed_only);
    drop(spawn);
    runtime.finish()?;
    Ok(())
}

#[test]
fn provider_error_before_dispatch_recovers_on_agy() -> Result<()> {
    failed_orientation(false)
}

#[test]
fn two_failed_providers_do_not_loop_after_reopen() -> Result<()> {
    failed_orientation(true)
}

fn failed_orientation(both_fail: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let f = fixture(dir.path())?;
    let brief = format!("Look for idle goals. {}", dir.path().display());
    let name = faculties::spawn::name_for(faculties::spawn::text_handle(&brief));
    let pause = f.layout.dir.join("spawn-agy-delivery.paused");
    fs::write(&pause, [])?;
    fs::write(dir.path().join("bin/fail-claude"), [])?;
    if both_fail {
        fs::write(dir.path().join("bin/fail-agy"), [])?;
    }
    let mut runtime = f.start()?;
    let spawn = connect(&f, &runtime)?;
    // install() records Claude at 20% used. Give Agy less headroom so it is
    // available for failover without winning the initial placement.
    quota(&spawn, faculties::schemas::quota::PROVIDER_GEMINI, 40.0)?;
    install(&f, &spawn, &brief)?;
    let quiet = goal(&spawn, "failure before presentation")?;
    let start = Instant::now();
    let mut last_problem = None;
    loop {
        let problem = runtime.status().zooid_placement_problem;
        if problem.is_some() && last_problem != problem {
            eprintln!("idle {quiet:x} at {:?}: {problem:?}", start.elapsed());
            last_problem = problem;
        }
        let observed = match spawn.show(&name) {
            Ok(view) if !view.runs.is_empty() => {
                eprintln!(
                    "idle {quiet:x} first run {:x} observed at {:?}, prior problem {last_problem:?}",
                    view.runs[0].id,
                    start.elapsed()
                );
                break;
            }
            Ok(view) => format!("{} declaration heads, no runs", view.declared.heads.len()),
            Err(error) => format!("{error:#}"),
        };
        ensure!(
            start.elapsed() < FIRST_IDLE_TIMEOUT,
            "idle {quiet:x} for {name} after {FIRST_IDLE_TIMEOUT:?}: {observed}, last placement problem {last_problem:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
    // Only now start the separate budget for failover and archive settlement.
    let runs = scheduled::observed(|| {
        let runs = spawn.show(&name)?.runs;
        Ok((runs.len() >= 2).then_some(runs))
    })?;
    assert_eq!(runs.len(), 2);
    assert!(runs[0].provider_error_ended, "{:?}", runs[0].result);
    assert_eq!(runs[0].provider, ["claude"]);
    assert_eq!(runs[1].provider, ["agy"]);
    assert!(runs[1].previous_context.is_empty());
    assert_eq!(sent(&spawn)?.len(), 1);
    assert!(!fs::read_to_string(dir.path().join("bin/inputs"))?.contains(&format!("{quiet:x}")));
    if both_fail {
        scheduled::observed(|| {
            Ok(spawn.show(&name)?.runs[1]
                .provider_error_ended
                .then_some(()))
        })?;
        drop(spawn);
        runtime.finish()?;
        let mut runtime = f.start()?;
        let spawn = connect(&f, &runtime)?;
        thread::sleep(Duration::from_secs(4));
        assert_eq!(snapshot(&spawn, &name)?.runs.len(), 2);
        assert_eq!(sent(&spawn)?.len(), 1);
        drop(spawn);
        runtime.finish()?;
    } else {
        fs::remove_file(pause)?;
        assert_eq!(presented(&f, &spawn, &name, quiet)?, runs[1].id);
        eprintln!("idle {quiet:x} first presentation at {:?}", start.elapsed());
        assert_eq!(sent(&spawn)?.len(), 1);
        drop(spawn);
        runtime.finish()?;
    }
    Ok(())
}

#[test]
fn same_instructions_new_demand_after_rest_and_reopen() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let f = fixture(dir.path())?;
    let brief = format!(
        "End orientation quietly, then check addressed goals. {}",
        dir.path().display()
    );
    let (_, zooid, handle) = faculties::spawn::spawn_core(&brief)?;
    let name = faculties::spawn::name_for(handle);
    let mut runtime = f.start()?;
    let spawn = connect(&f, &runtime)?;
    install(&f, &spawn, &brief)?;
    let a = goal(&spawn, "first")?;
    let run = presented(&f, &spawn, &name, a)?;
    let b = goal(&spawn, "second")?;
    assert_eq!(presented(&f, &spawn, &name, b)?, run);
    let view = snapshot(&spawn, &name)?;
    assert_eq!(view.id, zooid);
    assert_eq!(view.runs.len(), 1);
    let prior = sent(&spawn)?;
    assert_eq!(prior.len(), 2);
    let rested = rest(&spawn, &name)?;
    drop(spawn);
    runtime.finish()?;

    let mut runtime = f.start()?;
    let spawn = connect(&f, &runtime)?;
    // Both prior goals remain due, and neither message was manually ACKed.
    scheduled::observed(|| {
        Ok(
            (faculties::rules::idle::list(spawn.storage(), faculties::clock::now()?)?.len() == 2)
                .then_some(()),
        )
    })?;
    thread::sleep(Duration::from_secs(3));
    let view = snapshot(&spawn, &name)?;
    assert_eq!(view.runs.len(), 1);
    assert_eq!(view.declared.heads[0].id, rested);
    assert_eq!(sent(&spawn)?, prior);
    let c = goal(&spawn, "after rest")?;
    let next = presented(&f, &spawn, &name, c)?;
    assert_ne!(next, run);
    let view = snapshot(&spawn, &name)?;
    assert_eq!(view.id, zooid);
    assert_eq!(view.runs.len(), 2);
    assert_eq!(view.runs[0].persona, view.runs[1].persona);
    assert_eq!(sent(&spawn)?.len(), 3);
    let inputs = fs::read_to_string(dir.path().join("bin/inputs"))?;
    for id in [a, b, c] {
        assert_eq!(
            inputs
                .lines()
                .filter(|line| line.contains(&format!("{id:x}")))
                .count(),
            1,
            "{inputs}"
        );
    }
    drop(spawn);
    runtime.finish()?;
    Ok(())
}

#[test]
fn demand_survives_owner_stop_before_dispatch() -> Result<()> {
    before_dispatch(true)
}

#[test]
fn listener_finishes_before_the_next_offer() -> Result<()> {
    before_dispatch(false)
}

fn before_dispatch(owner_stop: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let f = fixture(dir.path())?;
    let brief = format!("Receive messages. {}", dir.path().display());
    let name = faculties::spawn::name_for(faculties::spawn::text_handle(&brief));
    let mut runtime = f.start()?;
    let spawn = connect(&f, &runtime)?;
    install(&f, &spawn, &brief)?;
    let first = goal(&spawn, "before interruption")?;
    let run = presented(&f, &spawn, &name, first)?;
    let pause = f.layout.dir.join("spawn-agy-delivery.paused");
    fs::write(&pause, [])?;
    let pending = goal(&spawn, "while paused")?;
    let saved = scheduled::observed(|| {
        let ids = sent(&spawn)?;
        Ok((ids.len() == 2).then_some(ids))
    })?;
    if owner_stop {
        drop(spawn);
        runtime.finish()?;
    } else {
        fs::write(dir.path().join("bin/finish-current"), [])?;
        scheduled::observed(|| {
            Ok(spawn
                .show(&name)?
                .runs
                .iter()
                .any(|r| r.id == run && r.ended() && r.exit_code == [0] && !r.parent_stopped)
                .then_some(()))
        })?;
        drop(spawn);
    }
    let inputs = dir.path().join("bin/inputs");
    assert!(!fs::read_to_string(&inputs)?.contains(&format!("{pending:x}")));
    fs::remove_file(pause)?;
    if owner_stop {
        runtime = f.start()?;
    }
    let spawn = connect(&f, &runtime)?;
    let successor = presented(&f, &spawn, &name, pending)?;
    assert_ne!(run, successor);
    assert_eq!(snapshot(&spawn, &name)?.runs.len(), 2);
    assert_eq!(sent(&spawn)?, saved);
    // A successor's wake names its predecessor's unacknowledged messages, so
    // the pending goal can appear there too; only delivered news counts as a
    // delivery. The total of sent messages is checked above (`saved`).
    let inputs = fs::read_to_string(inputs)?;
    assert_eq!(
        inputs
            .lines()
            .filter(|line| line.contains("Orient report prepared"))
            .filter(|line| line.contains(&format!("{pending:x}")))
            .count(),
        1,
        "{inputs}"
    );
    drop(spawn);
    runtime.finish()?;
    Ok(())
}

#[test]
fn replacing_a_pinned_rule_does_not_repeat_the_consumed_spell() -> Result<()> {
    migrate_pinned(false)
}

#[test]
fn failed_legacy_slot_stays_at_plain_rest_until_a_new_event() -> Result<()> {
    migrate_pinned(true)
}

fn migrate_pinned(fail: bool) -> Result<()> {
    use faculties::spawn::{LaunchWish, occurrence::Disposition};
    let dir = tempfile::tempdir()?;
    let f = fixture(dir.path())?;
    let brief = format!("Check for quiet goals. {}", dir.path().display());
    let mut runtime = f.start()?;
    let spawn = connect(&f, &runtime)?;
    let legacy = spawn.spawn(&SpawnRequest {
        name: None,
        brief: Some(brief.clone()),
        spawner: PUBLISHER.into(),
        place: PlaceWish::Here,
        declare: DeclareWish {
            launch: LaunchWish {
                scheduled: true,
                ..Default::default()
            },
            ..Default::default()
        },
        occurrence: None,
    })?;
    let name = &legacy.name;
    scheduled::observed(|| {
        let v = spawn.show(name)?;
        Ok((v.runs.len() == 1 && v.runs[0].ended() && v.runs[0].exit_code == [0]).then_some(()))
    })?;
    if fail {
        fs::write(dir.path().join("bin/fail-claude"), [])?;
    }
    let old = goal(&spawn, "already handled")?;
    faculties::rules::idle::install(
        spawn.storage(),
        legacy.zooid,
        legacy.declaring.declaration,
        f.signer.verifying_key().to_inline(),
        1,
    )?;
    let original_slots = scheduled::observed(|| {
        let slots = spawn.occurrences(legacy.zooid)?;
        Ok((slots.len() == 1
            && matches!(
                slots[0].disposition,
                Disposition::Started { finished: true, .. }
            ))
        .then_some(slots))
    })?;
    let rested = if fail {
        let request = faculties::spawn::DeclareRequest {
            name: name.clone(),
            place: PlaceWish::At(Place::Rest),
            persona: PUBLISHER.into(),
            model_spec: None,
            model_label: None,
            reason: None,
        };
        // Plain rest is idempotent. A repeated declaration returns that head.
        let head = scheduled::observed(|| spawn.declare(&request).map(Some))?;
        let view = snapshot(&spawn, name)?;
        assert!(view.runs[1].provider_error_ended);
        fs::remove_file(dir.path().join("bin/fail-claude"))?;
        head.declaration
    } else {
        scheduled::observed(|| rest(&spawn, name).map(Some))?
    };
    let baseline = sent(&spawn)?;
    install(&f, &spawn, &brief)?;
    // Drop the old observer's in-memory frames. The new owner must derive
    // suppression from the original occurrence and rule facts alone.
    drop(spawn);
    runtime.finish()?;
    let mut runtime = f.start()?;
    let spawn = connect(&f, &runtime)?;
    scheduled::observed(|| {
        Ok(
            faculties::rules::idle::list(spawn.storage(), faculties::clock::now()?)?
                .contains(&old)
                .then_some(()),
        )
    })?;
    thread::sleep(Duration::from_secs(3));
    let view = snapshot(&spawn, name)?;
    assert_eq!(view.runs.len(), 2);
    assert_eq!(view.declared.heads[0].id, rested);
    assert_eq!(sent(&spawn)?, baseline);
    let slots = || scheduled::observed(|| spawn.occurrences(legacy.zooid).map(Some));
    assert_eq!(slots()?, original_slots);
    let fresh = goal(&spawn, "fresh after upgrade")?;
    presented(&f, &spawn, name, fresh)?;
    assert_eq!(sent(&spawn)?.len(), baseline.len() + 1);
    let view = snapshot(&spawn, name)?;
    assert_eq!(view.id, legacy.zooid);
    assert_eq!(view.runs.len(), 3);
    assert_eq!(view.runs[1].provider_error_ended, fail);
    assert_eq!(slots()?, original_slots);
    drop(spawn);
    runtime.finish()?;
    Ok(())
}

#[test]
fn peer_silence_rule_detects_outage_and_recovery_through_real_node_clock() -> Result<()> {
    let key = SigningKey::from_bytes(&[77; 32]).verifying_key();
    exercise_silence_watch(
        faculties::schemas::HealthEndpoint::Legacy(key.to_inline()),
        || triblespace_net::health_record::Recorder::new(key),
    )
}

#[test]
fn peer_silence_rule_detects_keyed_outage_and_recovery_through_real_node_clock() -> Result<()> {
    let signer = triblespace::core::signing::Signer::ml_dsa_44_from_seed(&[77; 32]).unwrap();
    let handle = signer.public_key().get_handle();
    exercise_silence_watch(faculties::schemas::HealthEndpoint::Keyed(handle), || {
        triblespace_net::health_record::Recorder::new_keyed(handle)
    })
}

fn exercise_silence_watch(
    peer: faculties::schemas::HealthEndpoint,
    recorder: impl Fn() -> triblespace_net::health_record::Recorder,
) -> Result<()> {
    use faculties::schemas::HealthEndpoint;
    use faculties::schemas::quota::PROVIDER_CLAUDE;
    use faculties::schemas::swarm_health::{
        self as health_schema, DEFAULT_SCOPE_ID as SWARM_HEALTH,
    };
    use triblespace::core::metadata;
    use triblespace::core::repo::StorageFlush;
    use triblespace::macros::{find, pattern};
    use triblespace_net::health_record::{Component, Condition, Recorder, State};

    let dir = tempfile::tempdir()?;
    let f = fixture(dir.path())?;
    let host = f.signer.verifying_key().to_inline();
    let retired_signer = SigningKey::from_bytes(&[88; 32]);
    let brief = format!("Watch peer silence. {}", dir.path().display());
    let name = faculties::spawn::name_for(faculties::spawn::text_handle(&brief));

    let mut runtime = f.start()?;
    let spawn = connect(&f, &runtime)?;
    quota(&spawn, PROVIDER_CLAUDE, 20.0)?;

    let write_report = |mut recorder: Recorder, at: hifitime::Epoch| -> Result<Id> {
        let mut frag = recorder.record(
            at,
            [Condition {
                component: Component::Host,
                collection: None,
                peer: None,
                state: State::Current,
                alert: false,
            }],
        )?;
        let report_id = find!(
            r: Id,
            pattern!(frag.facts(), [{ ?r @ metadata::tag: &health_schema::KIND_REPORT }])
        )
        .next()
        .context("health report id")?;
        frag += triblespace_net::health_record::vocabulary();
        spawn.storage().with_authored(|writer, rt| {
            let node = writer.key().id();
            let root = spawn.storage().open_collection_write_as(
                writer.store(),
                SWARM_HEALTH,
                &node,
                rt,
            )?;
            writer.commit(root, frag)?;
            writer.store().flush()?;
            Ok(())
        })?;
        Ok(report_id)
    };

    // Retain an unwatched historical legacy report next to the active reporter.
    // Watching the local signer must fail even though placement uses the old name.
    let own = HealthEndpoint::Keyed(f.typed_key()?.get_handle());
    let refused = faculties::rules::peer_silence::install(
        spawn.storage(),
        &brief,
        PUBLISHER,
        host,
        2,
        &[own],
    )
    .unwrap_err();
    assert!(
        refused.to_string().contains("cannot watch itself"),
        "{refused:#}"
    );
    let _retired = write_report(
        Recorder::new(retired_signer.verifying_key()),
        hifitime::Epoch::from_tai_seconds(10.0),
    )?;

    faculties::rules::peer_silence::install(spawn.storage(), &brief, PUBLISHER, host, 2, &[peer])?;

    // 1. Outage 1: publish r1 and verify actual settled listener presentation.
    let r1 = write_report(recorder(), faculties::clock::now()?)?;
    let run1 = presented(&f, &spawn, &name, r1)?;
    let status = scheduled::observed(|| {
        let s = faculties::rules::peer_silence::list(spawn.storage(), faculties::clock::now()?)?;
        Ok((s.silent.len() == 1 && s.silent[0].open_alert.is_some()).then_some(s))
    })?;
    assert_eq!(status.silent[0].peer, peer);
    assert_eq!(status.silent[0].report, r1);
    assert!(status.never_reported.is_empty());
    assert_eq!(sent(&spawn)?.len(), 1);

    // 2. Recovery: raise threshold to 60 s (> 30 s incomplete-read backoff),
    // publish fresh r2, and verify settled recovery presentation to the same listener.
    faculties::rules::peer_silence::install(spawn.storage(), &brief, PUBLISHER, host, 60, &[peer])?;
    let r2 = write_report(recorder(), faculties::clock::now()?)?;
    let run2 = presented(&f, &spawn, &name, r2)?;
    assert_eq!(
        run2, run1,
        "recovery should reach the same live listener run"
    );
    let cleared = scheduled::observed(|| {
        let s = faculties::rules::peer_silence::list(spawn.storage(), faculties::clock::now()?)?;
        Ok(s.silent.is_empty().then_some(s))
    })?;
    assert!(cleared.installed);
    assert!(cleared.silent.is_empty());
    assert_eq!(sent(&spawn)?.len(), 2);

    // 3. Outage 2 (Pisib 27a098ea): restore 2 s threshold, publish r3, let r3
    // go silent, and verify a second warning reaches the same listener.
    faculties::rules::peer_silence::install(spawn.storage(), &brief, PUBLISHER, host, 2, &[peer])?;
    let r3 = write_report(recorder(), faculties::clock::now()?)?;
    let run3 = presented(&f, &spawn, &name, r3)?;
    assert_eq!(run3, run1);
    assert_eq!(sent(&spawn)?.len(), 3);

    drop(spawn);
    runtime.finish()?;
    Ok(())
}
