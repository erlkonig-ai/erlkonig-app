//! Exercise the owner's real placement loop with a synthetic provider that
//! reads a single prompt, records entry and waits for permission to exit.
use super::*;
use faculties::goals::{AddOptions, Goals};
use faculties::spawn::{LaunchWish, OccurrenceWish, occurrence::Disposition};

// A published run can precede its maintained index. Only read operations
// are retried, and only while the requested observation is incomplete.
pub(super) fn observed<T>(mut read: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match read() {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => {}
            Err(err) if incomplete_read(&err) => {}
            Err(err) => return Err(err),
        }
        ensure!(
            Instant::now() < deadline,
            "timed out waiting for the scheduled turn"
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn scheduled_codex_exits_coalesces_and_does_not_replay() -> Result<()> {
    scheduled_turns(Provider::Codex, "fixture-scheduled-codex")
}

#[test]
fn scheduled_claude_exits_coalesces_and_does_not_replay() -> Result<()> {
    scheduled_turns(Provider::Claude, "fixture-scheduled-claude")
}

fn scheduled_turns(provider: Provider, name: &str) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let mut fixture = hosted_live_scratch(dir.path())?;
    // Include a valid receipts route. Missing delivery hardware must not
    // accidentally make this look like an unsubscribed run.
    let mut node = NodeStore::open_node(
        &fixture.layout.default_pile(),
        &fixture.layout.default_key(),
    )?;
    // The drain fixture normally disables maintenance. The actual owner
    // must evaluate the stored rule for the timer-only turn below.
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
    for role in ["orient-receipts", "compass", "rules"] {
        let view = node.config()?;
        let mut ws = view.workspace(fixture.provision.workspace)?.unwrap();
        let staging = node.add_private_role(&mut ws, role)?;
        fixture.provision.workspace = node.publish_workspace(&view, &ws, staging)?;
    }
    node.close()?;
    let script = dir.path().join("bin/fake-claude");
    fixture.provision.launch.codex = script.clone();
    fixture.provision.launch.codex_auth.clear();
    std::fs::write(
        &script,
        r#"#!/bin/bash
set -eu
d=$(dirname "$0")
case " $* " in *" --input-format stream-json "*) exit 61 ;; esac
if [[ "$1" == exec ]]; then
    while [[ "$1" != -o ]]; do shift; done
    report="$2"
else
    case " $* " in *" --output-format json "*) ;; *) exit 62 ;; esac
    while [[ "$1" != --session-id ]]; do shift; done
    session="$2"
fi
cat > "$d/last-wake"
grep -q 'Read the current quiet goals once.' "$d/last-wake" || exit 64
echo started >> "$d/starts"
n=$(wc -l < "$d/starts" | tr -d '[:space:]')
for _ in $(seq 1 800);do
    if test -e "$d/finish$n";then
        if [[ -n ${report:-} ]]; then
            session=$(printf '11111111-2222-4333-8444-%012d' "$n")
            folder="$CODEX_HOME/sessions/2026/12/17"
            mkdir -p "$folder"
            cat > "$folder/rollout-2026-12-17T00-00-00-$session.jsonl" <<EOF
{"timestamp":"2026-12-17T00:00:00Z","type":"session_meta","payload":{"id":"$session","source":"exec"}}
{"timestamp":"2026-12-17T00:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"read goals"}]}}
{"timestamp":"2026-12-17T00:00:02Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"quiet"}]}}
EOF
            echo quiet > "$report"
        else
            folder="$HOME/.claude/projects/scratch"
            mkdir -p "$folder"
            cat > "$folder/$session.jsonl" <<EOF
{"type":"user","sessionId":"$session","uuid":"u$n","parentUuid":null,"timestamp":"2026-12-17T00:00:01Z","message":{"role":"user","content":"read goals"}}
{"type":"assistant","sessionId":"$session","uuid":"a$n","parentUuid":"u$n","timestamp":"2026-12-17T00:00:02Z","message":{"role":"assistant","content":[{"type":"text","text":"quiet"}]}}
EOF
            echo '{"type":"result","subtype":"success","is_error":false,"result":"quiet"}'
        fi
        exit 0
    fi
    sleep 0.05
done
exit 63
"#,
    )?;
    let mut runtime = fixture.start()?;
    // Use the very same owner and exact workspace as placement. A separate
    // scratch store handle can lag a newly maintained Spawn foundation.
    let connect = |owner: &Runtime| -> Result<Spawn> {
        let storage = fixture.provision.open(&owner.node, owner.binding())?;
        Ok(fixture
            .provision
            .spawn(storage, fixture.provision.launch.clone()))
    };
    let publisher = connect(&runtime)?;
    let brief = "Read the current quiet goals once.";
    seed_named_zooid(&publisher, name, brief)?;
    let declare = |publisher: &Spawn, slot: Option<&str>| {
        publisher.spawn(&SpawnRequest {
            name: Some(name.into()),
            brief: Some(brief.into()),
            spawner: PUBLISHER.into(),
            place: PlaceWish::Here,
            declare: DeclareWish {
                launch: LaunchWish {
                    provider: Some(provider),
                    scheduled: true,
                    ..Default::default()
                },
                ..Default::default()
            },
            occurrence: slot.map(|slot| OccurrenceWish {
                slot: slot.into(),
                workdir: None,
                reason: None,
            }),
        })
    };
    let first = declare(&publisher, None)?;
    let head = first.declaring.declaration;
    let slot = |publisher: &Spawn, label: &str| -> Result<Id> {
        let receipt = declare(publisher, Some(label))?;
        ensure!(receipt.declaring.already && receipt.declaring.declaration == head);
        Ok(receipt.submitted.context("no slot receipt")?.occurrence)
    };
    let starts = || {
        std::fs::read_to_string(dir.path().join("bin/starts"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let (addr, _, _) = mcp_endpoint(&runtime, &fixture.layout);
    let enter = |n: usize, quiet: &str| -> Result<(Id, PathBuf)> {
        let view = observed(|| {
            if starts() < n {
                return Ok(None);
            }
            let view = publisher.show(name)?;
            Ok((view.runs.len() == n).then_some(view))
        })?;
        let run = view
            .runs
            .iter()
            .find(|r| !r.ended())
            .context("no in-progress turn")?;
        assert_eq!(run.realises, vec![head]);
        // This is the ordinary scoped grant. No workspace argument, no node
        // credential, no profile to receive unrelated Orient/Discord news.
        let credential = fixture
            .layout
            .dir
            .join("hosted-mcp")
            .join(format!("{name}-{:x}.mcp-token", run.id));
        let token = std::fs::read_to_string(&credential)?;
        let sid = init_mcp(&addr, &token);
        let read = call_mcp_raw(&addr, &token, &sid, 2, "rules_idle_list", json!({}));
        assert_eq!(
            read["result"]["content"][0]["text"].as_str().map(str::trim),
            Some(quiet)
        );
        let admin = call_mcp_raw(&addr, &token, &sid, 3, "config_inspect", json!({}));
        assert!(admin.get("error").is_some() || admin["result"]["isError"] == true);
        assert!(
            !fixture
                .layout
                .dir
                .join("delivery-profiles")
                .join(name)
                .exists()
        );
        // A previous settlement may have left a fenced sidecar on disk.
        let handoff =
            faculties::spawn::handoff::Handoff::new(&fixture.provision.launch.state_dir, name);
        assert!(handoff.custody()?.is_none());
        assert!(handoff.offer()?.is_none());
        Ok((run.id, credential))
    };
    let finish = |n, (run, credential): (Id, PathBuf)| -> Result<()> {
        std::fs::write(dir.path().join(format!("bin/finish{n}")), [])?;
        let finished = observed(|| {
            let view = publisher.show(name)?;
            Ok(view
                .runs
                .into_iter()
                .find(|r| r.id == run && r.ended() && !r.archive_imported.is_empty()))
        })?;
        assert!(!credential.exists());
        assert_eq!(finished.exit_code, vec![0]);
        assert!(!finished.parent_stopped);
        Ok(())
    };
    let empty = "No current quiet goals.";
    finish(1, enter(1, empty)?)?;
    assert_eq!(
        observed(|| publisher.show(name).map(Some))?.declared.heads[0].id,
        head
    );
    thread::sleep(Duration::from_secs(2));
    assert_eq!(starts(), 1);
    let a = slot(&publisher, "a")?;
    let second = enter(2, empty)?;
    let b = slot(&publisher, "b")?;
    let c = slot(&publisher, "c")?;
    thread::sleep(Duration::from_secs(2));
    assert_eq!(starts(), 2);
    let states = observed(|| publisher.occurrences(first.zooid).map(Some))?;
    let state = |id| &states.iter().find(|o| o.id == id).unwrap().disposition;
    assert_eq!(
        state(a),
        &Disposition::Started {
            runs: vec![second.0],
            finished: false
        }
    );
    assert_eq!(state(b), &Disposition::Superseded { by: c });
    assert_eq!(state(c), &Disposition::Pending);
    finish(2, second)?;
    let third = enter(3, empty)?;
    finish(3, third.clone())?;
    let slots = observed(|| publisher.occurrences(first.zooid).map(Some))?;
    assert!(slots.iter().any(|o| o.id == c
        && o.disposition
            == Disposition::Started {
                runs: vec![third.0],
                finished: true
            }));
    // No synthetic settlement: let the actual clock and owner start and
    // settle the next run without writing another goal event.
    let goal = Goals::with_storage(publisher.storage().clone()).add(
        "scheduled",
        AddOptions {
            status: "committed",
            persona: Some(PUBLISHER),
            ..Default::default()
        },
    )?;
    faculties::rules::idle::install(
        publisher.storage(),
        first.zooid,
        head,
        fixture.signer.verifying_key().to_inline(),
        2,
    )?;
    let fourth = enter(4, &format!("{:x}", goal.goal))
        .with_context(|| format!("timer-only turn: {:?}", runtime.status()))?;
    finish(4, fourth)?;
    assert_eq!(
        observed(|| publisher.occurrences(first.zooid).map(Some))?.len(),
        4
    );
    drop(publisher);
    runtime.finish()?;
    let mut restarted = fixture.start()?;
    let publisher = connect(&restarted)?;
    assert_eq!(slot(&publisher, "c")?, c);
    thread::sleep(Duration::from_secs(3));
    assert_eq!(starts(), 4);
    publisher.despawn(&DespawnRequest {
        name: name.into(),
        persona: PUBLISHER.into(),
        report: None,
        reason: None,
    })?;
    Goals::with_storage(publisher.storage().clone()).add(
        "after rest",
        AddOptions {
            status: "committed",
            persona: Some(PUBLISHER),
            ..Default::default()
        },
    )?;
    thread::sleep(Duration::from_secs(4));
    assert_eq!(
        observed(|| publisher.occurrences(first.zooid).map(Some))?.len(),
        4
    );
    assert!(
        faculties::rules::idle::install(
            publisher.storage(),
            first.zooid,
            head,
            fixture.signer.verifying_key().to_inline(),
            1
        )
        .is_err()
    );
    assert_eq!(starts(), 4);
    drop(publisher);
    restarted.finish()?;
    Ok(())
}

#[test]
fn scheduled_occurrence_rule_fires_with_auto_provider_through_real_node_clock() -> Result<()> {
    clock_driven_schedule(false)
}

#[test]
fn direct_workspace_clock_fires_after_adoption_and_stops_when_disabled() -> Result<()> {
    clock_driven_schedule(true)
}

fn clock_driven_schedule(direct: bool) -> Result<()> {
    use faculties::quota::{operations::Quota, Observation};
    use faculties::rules::schedule::{self, Cadence, ScheduleSpec};
    use faculties::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};

    let dir = tempfile::tempdir()?;
    let mut fixture = hosted_live_scratch(dir.path())?;
    let mut node = fixture.node()?;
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
    for role in ["orient-receipts", "rules", "quota"] {
        let view = node.config()?;
        let mut ws = view.workspace(fixture.provision.workspace)?.unwrap();
        let staging = node.add_private_role(&mut ws, role)?;
        fixture.provision.workspace = node.publish_workspace(&view, &ws, staging)?;
    }
    node.close()?;
    if direct {
        adopt_direct(&mut fixture)?;
    }

    let script = dir.path().join("bin/fake-claude");
    fixture.provision.launch.codex = script.clone();
    fixture.provision.launch.codex_auth.clear();
    std::fs::write(
        &script,
        r#"#!/bin/bash
set -eu
d=$(dirname "$0")
while [[ $# -gt 0 && "$1" != --session-id ]]; do shift; done
session="$2"
cat > "$d/last-wake"
echo started >> "$d/starts"
n=$(wc -l < "$d/starts" | tr -d '[:space:]')
folder="$HOME/.claude/projects/scratch"
mkdir -p "$folder"
cat > "$folder/$session.jsonl" <<EOF
{"type":"user","sessionId":"$session","uuid":"u$n","parentUuid":null,"timestamp":"2026-12-18T00:00:01Z","message":{"role":"user","content":"run scheduled turn"}}
{"type":"assistant","sessionId":"$session","uuid":"a$n","parentUuid":"u$n","timestamp":"2026-12-18T00:00:02Z","message":{"role":"assistant","content":[{"type":"text","text":"done"}]}}
EOF
echo '{"type":"result","subtype":"success","is_error":false,"result":"done"}'
"#,
    )?;

    let mut runtime = fixture.start()?;
    let storage = fixture.provision.open(&runtime.node, runtime.binding())?;
    let publisher = fixture
        .provision
        .spawn(storage.clone(), fixture.provision.launch.clone());

    // Record fresh quota headroom (Claude 80% left, Codex 10% left) so provider="auto" resolves to Claude.
    let now_s = faculties::clock::now()?.to_unix_seconds().floor() as i64;
    let quota_fac = Quota::with_storage(storage.clone());
    quota_fac.record(Observation {
        provider: PROVIDER_CLAUDE,
        account: "sched-claude".into(),
        window_secs: 604_800,
        bucket: None,
        used_percent: 20.0,
        resets_at: now_s + 3_600,
        observed_at: now_s,
        host: "test".into(),
    })?;
    quota_fac.record(Observation {
        provider: PROVIDER_CODEX,
        account: "sched-codex".into(),
        window_secs: 604_800,
        bucket: None,
        used_percent: 90.0,
        resets_at: now_s + 3_600,
        observed_at: now_s,
        host: "test".into(),
    })?;

    let brief = format!("Scheduled clock-driven turn. {}", dir.path().display());
    let name = faculties::spawn::name_for(faculties::spawn::text_handle(&brief));
    let host = fixture.signer.verifying_key().to_inline();
    schedule::install(
        &storage,
        &ScheduleSpec {
            key: "clock-auto".into(),
            cadence: Cadence::Every { seconds: 2 },
            host,
            spawner: PUBLISHER.into(),
            name: None,
            brief: Some(brief),
            provider: Provider::Auto,
            effort: Some("medium".into()),
            relative_workdir: Some("scratch/clock-auto".into()),
            scheduled: true,
            reason: Some("clock-driven scheduled test".into()),
        },
    )?;

    let listed = schedule::list(&storage, faculties::clock::now()?)?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].provider, Provider::Auto);
    let zooid = listed[0].zooid;

    // Wait for two real clock-driven scheduled runs to complete.
    let finished_two = observed(|| {
        let Ok(view) = publisher.show(&name) else {
            return Ok(None);
        };
        let done: Vec<_> = view
            .runs
            .iter()
            .filter(|r| r.ended() && r.exit_code == vec![0] && !r.archive_imported.is_empty())
            .collect();
        Ok((done.len() >= 2).then_some(view))
    })?;
    assert!(finished_two.runs.len() >= 2);
    assert!(finished_two
        .runs
        .iter()
        .all(|r| r.provider == vec!["claude".to_owned()]));
    let occs_before_disable = publisher.occurrences(zooid)?.len();
    assert!(occs_before_disable >= 2);

    // Disable the schedule and verify no further occurrences are submitted.
    assert!(schedule::disable(&storage, host, "clock-auto")?);
    assert!(schedule::list(&storage, faculties::clock::now()?)?.is_empty());
    let settled_occs = publisher.occurrences(zooid)?.len();
    thread::sleep(Duration::from_secs(4));
    assert_eq!(publisher.occurrences(zooid)?.len(), settled_occs);

    drop(quota_fac);
    drop(publisher);
    drop(storage);
    runtime.finish()?;
    Ok(())
}

// Publish a new exact revision only after the scratch node has carried every
// selected source. No app, profile or service outside the fixture participates.
fn adopt_direct(fixture: &mut Scratch) -> Result<()> {
    use crate::node_schema as attrs;
    use faculties::schemas::{config::config, workspace::PROJECT_DESTINATION};
    use triblespace::core::{metadata, repo::StorageFlush};

    let mut node = fixture.node()?;
    let view = node.config()?;
    let old = view.workspace(fixture.provision.workspace)?.unwrap();
    let sources = old.routes.iter().map(|(&role, &root)| (role, root)).collect();
    let report = node.carry_workspace_sources(&view, &old, sources, vec![], None, true)?;
    assert_eq!((report.missing_after, report.outstanding_after), (Some(0), Some(0)));
    let target = report.target.unwrap();
    let route = entity! { metadata::tag: PROJECT_DESTINATION, config::selects: target };
    let edit = entity! {
        metadata::tag: attrs::WORKSPACE, config::anchor: old.anchor,
        metadata::name: old.label.as_str(), attrs::enrolled: true,
        metadata::supersedes: old.id, attrs::workspace_route*: route,
    };
    fixture.provision.workspace = edit.root().unwrap();
    node.writer.commit(&mut node.pile, node.config, edit)?;
    node.pile.flush()?;
    node.close()?;
    Ok(())
}

#[test]
fn direct_workspace_needs_explicit_redeclaration_to_keep_a_reader() -> Result<()> {
    use faculties::spawn::declaration::Rights;
    let dir = tempfile::tempdir()?;
    let mut fixture = hosted_live_scratch(dir.path())?;
    let name = "fixture-reader";
    let before = fixture.fixture_spawn()?;
    let read = |s: &Spawn| Rights::requested(s.storage(), &["read".into()]);
    let declare = |s: &Spawn| publish_with_rights(s, name, PlaceWish::Here, Some(read(s)?));
    let first = declare(&before)?;
    let check = |s: &Spawn| -> Result<_> {
        let placed = s.placed(s.local_host()?)?;
        let p = placed.here().next().context("missing placement")?;
        Rights::for_placement(s.storage(), p)
    };
    assert_eq!(check(&before)?, read(&before)?);
    before.storage().close()?;
    drop(before);
    adopt_direct(&mut fixture)?;
    let after = fixture.fixture_spawn()?;
    let err = check(&after).unwrap_err();
    assert!(err.to_string().contains("no READ for the complete wake workspace"), "{err:#}");
    let second = declare(&after)?;
    assert_ne!(first.declaring.declaration, second.declaring.declaration);
    assert_eq!(second.declaring.follows, vec![first.declaring.declaration]);
    let rights = check(&after)?;
    assert_eq!(rights, read(&after)?);
    assert_eq!(rights.read.len(), 1);
    assert!(rights.write.is_empty() && rights.delegate.is_empty());
    assert!(after.show(name)?.runs.is_empty());
    after.storage().close()?;
    Ok(())
}


#[test]
fn combine_pass_outcomes_surfaces_rule_errors_beside_placement_warnings_and_preserves_provision_lost()
{
    let err = super::super::combine_pass_outcomes(
        Err(anyhow::anyhow!("declaration abc: run has no READ")),
        Ok(()),
        Err(anyhow::anyhow!("forked Rules reading, peer-silence watch disabled")),
        Err(anyhow::anyhow!("forked Rules reading, scheduled occurrences disabled")),
    )
    .unwrap_err();
    let text = format!("{err:#}");
    assert!(text.contains("declaration abc: run has no READ"), "{text}");
    assert!(text.contains("observing peer silence"), "{text}");
    assert!(text.contains("observing scheduled occurrences"), "{text}");
    assert!(!super::super::is_provision_lost(&err));

    let lost = super::super::combine_pass_outcomes(
        Err(anyhow::Error::new(super::super::ProvisionLost(
            anyhow::anyhow!("workspace gone"),
        ))),
        Ok(()),
        Ok(()),
        Err(anyhow::anyhow!("schedule err")),
    )
    .unwrap_err();
    assert!(super::super::is_provision_lost(&lost));
    assert!(format!("{lost:#}").contains("observing scheduled occurrences"));
}
