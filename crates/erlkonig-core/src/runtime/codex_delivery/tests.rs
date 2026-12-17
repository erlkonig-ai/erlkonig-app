use super::*;
use faculties::orient::{
    PresentationClaim,
    ledger::{DeliveryEntry, DeliveryState},
};
use serde_json::json;
use std::{
    fs::{self, File},
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};
use triblespace::{core::collection::records::CollectionHandle, prelude::genid};

fn binding() -> Binding {
    Binding {
        id: *genid(),
        workspace: *genid(),
        persona: *genid(),
        run: None,
        conversation: "synthetic-conversation".into(),
    }
}
fn entry(binding: &Binding) -> DeliveryEntry {
    DeliveryEntry {
        delivery: *genid(),
        binding: binding.clone(),
        claim: PresentationClaim {
            messages_only: false,
            observer: binding.persona,
            collection: CollectionHandle::new(*blake3::hash(b"synthetic receipt route").as_bytes()),
            events: vec![*genid()],
            habits: Vec::new(),
        },
        report: "News: complete synthetic report π\nsecond line".into(),
        claimed_at: 42,
        state: DeliveryState::Offered,
        withdrawal: None,
    }
}
fn setup() -> (tempfile::TempDir, Binding, DeliveryLedger, DeliveryEntry) {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("fixture.pile"), b"").unwrap();
    let binding = binding();
    let ledger = DeliveryLedger::open(
        dir.path(),
        &dir.path().join("fixture.pile"),
        binding.persona,
    )
    .unwrap();
    let entry = entry(&binding);
    ledger.offer(&entry).unwrap();
    (dir, binding, ledger, entry)
}
fn adapter(dir: &Path, script: &str, cancel: OwnerCancel) -> Adapter {
    let path = dir.join("adapter.py");
    fs::write(&path, script).unwrap();
    Adapter {
        path,
        data_dir: dir.to_owned(),
        cancel,
    }
}
impl Adapter {
    fn call(
        &self,
        action: Action,
        binding: &Binding,
        id: Id,
        report: Option<&str>,
    ) -> Result<Acknowledgement> {
        self.call_before(
            action,
            binding,
            id,
            report,
            Instant::now() + ADAPTER_TIMEOUT,
            false,
        )
    }
}

fn dispatch_and_confirm(
    action: Action,
    binding: &Binding,
    id: Id,
    report: Option<&str>,
    adapter: &Adapter,
    confirm: impl FnOnce(Id) -> Result<()>,
) -> Result<()> {
    require_accepted(adapter.call(action, binding, id, report)?)?;
    confirm(id)
}

fn response(binding: &Binding, id: Id, status: &str) -> serde_json::Value {
    json!({"delivery":format!("{id:x}"),"binding":format!("{:x}",binding.id),"status":status})
}

#[test]
fn codex_native_callback_hands_off_without_waiting_or_early_acceptance() {
    let (_dir, binding, ledger, offered) = setup();
    let (pending, dispatch) = mpsc::sync_channel(1);
    let checks = AtomicUsize::new(0);
    let authorized = || {
        checks.fetch_add(1, Ordering::SeqCst);
        Ok(())
    };
    let mut transport = Transport {
        binding: &binding,
        authorized: &authorized,
        pending,
    };
    let report = || ClaimedReport {
        delivery: offered.delivery,
        report: offered.report.clone(),
        events: offered.claim.events.clone(),
    };
    transport.admit(&report()).unwrap();
    // No dispatch thread exists yet: send must return rather than waiting on
    // the subprocess or trying to confirm under the native storage callback.
    let mut accepted = transport.send(report()).unwrap();
    assert_eq!(checks.load(Ordering::SeqCst), 1);
    assert!(matches!(
        accepted.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(ledger.unresolved().unwrap().len(), 1);
    assert!(transport.send(report()).is_err(), "handoff is bounded");
    let (queued, confirm) = dispatch.try_recv().unwrap();
    assert_eq!(queued.delivery, offered.delivery);
    assert_eq!(queued.report, offered.report);
    assert_eq!(queued.events, offered.claim.events);
    // An uncertain/cancelled dispatch drops acceptance and retains the claim.
    drop(confirm);
    assert!(matches!(
        accepted.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));
    assert_eq!(ledger.unresolved().unwrap().len(), 1);
}

#[test]
fn codex_ack_requires_matching_ids_exact_status_and_native_turn() {
    let b = binding();
    let id = *genid();
    let mut accepted = response(&b, id, "accepted");
    accepted["turn"] = json!("native-turn");
    assert_eq!(
        acknowledgement(&serde_json::to_vec(&accepted).unwrap(), &b, id).unwrap(),
        Acknowledgement::Accepted
    );
    for bad in [response(&b, id, "accepted"), response(&b, id, "unknown")] {
        assert!(acknowledgement(&serde_json::to_vec(&bad).unwrap(), &b, id).is_err());
    }
    for turn in [
        json!(null),
        json!(""),
        json!(" "),
        json!("turn\n"),
        json!(12),
    ] {
        let mut bad = accepted.clone();
        bad["turn"] = turn;
        assert!(acknowledgement(&serde_json::to_vec(&bad).unwrap(), &b, id).is_err());
    }
    for field in ["binding", "delivery"] {
        let mut bad = accepted.clone();
        bad[field] = json!(format!("{:X}", *genid()));
        assert!(acknowledgement(&serde_json::to_vec(&bad).unwrap(), &b, id).is_err());
    }
    {
        let mut reply = response(&b, id, "pending");
        assert_eq!(
            acknowledgement(&serde_json::to_vec(&reply).unwrap(), &b, id).unwrap(),
            Acknowledgement::Pending
        );
        reply["turn"] = json!("foreign-turn");
        assert!(acknowledgement(&serde_json::to_vec(&reply).unwrap(), &b, id).is_err());
    }
    let mut bad = accepted.clone();
    bad["credential"] = json!("not allowed");
    assert!(acknowledgement(&serde_json::to_vec(&bad).unwrap(), &b, id).is_err());
    let duplicate = format!(
        "{{\"delivery\":\"{id:x}\",\"delivery\":\"{id:x}\",\"binding\":\"{:x}\",\"status\":\"accepted\",\"turn\":\"t\"}}",
        b.id
    );
    assert!(acknowledgement(duplicate.as_bytes(), &b, id).is_err());
    let trailing = format!("{accepted}\n{accepted}");
    assert!(acknowledgement(trailing.as_bytes(), &b, id).is_err());
}

#[test]
fn codex_lookup_has_no_report_and_wire_ids_are_lowercase_with_nullable_run() {
    let mut b = binding();
    let id = *genid();
    let lookup: serde_json::Value =
        serde_json::from_slice(&request(&b, id, None, false).unwrap()).unwrap();
    assert!(lookup.get("report").is_none());
    assert!(lookup["run"].is_null());
    assert_eq!(lookup.as_object().unwrap().len(), 6);
    let predecessor: serde_json::Value =
        serde_json::from_slice(&request(&b, id, None, true).unwrap()).unwrap();
    assert_eq!(predecessor["predecessor"], true);
    assert_eq!(predecessor.as_object().unwrap().len(), 7);
    assert!(predecessor.get("report").is_none());
    b.run = Some(*genid());
    let fresh: serde_json::Value =
        serde_json::from_slice(&request(&b, id, Some("whole\nreport π"), false).unwrap()).unwrap();
    assert_eq!(fresh["report"], "whole\nreport π");
    for field in ["delivery", "binding", "workspace", "persona", "run"] {
        let value = fresh[field].as_str().unwrap();
        assert_eq!(value.len(), 32);
        assert!(
            value
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        );
    }
}

#[test]
fn codex_crash_after_native_accept_recovers_original_claim_by_lookup_only() {
    let (dir, b, ledger, e) = setup();
    let script = r#"import json,pathlib,sys
d=pathlib.Path(sys.argv[3]);q=json.load(sys.stdin);action=sys.argv[1]
with (d/'calls').open('a') as f:f.write(action+'\n')
receipt=d/'receipt.json'
if action=='deliver':
 assert q['report']=='News: complete synthetic report π\nsecond line'
 assert not receipt.exists()
 receipt.write_text(json.dumps({'delivery':q['delivery'],'binding':q['binding'],'status':'accepted','turn':'synthetic-native-turn'}))
else:
 assert action=='lookup' and 'report' not in q
print(receipt.read_text())
"#;
    let a = adapter(dir.path(), script, OwnerCancel::new());
    let failed = dispatch_and_confirm(Action::Deliver, &b, e.delivery, Some(&e.report), &a, |_| {
        bail!("simulated crash before native confirmation")
    });
    assert!(failed.is_err());
    assert_eq!(ledger.unresolved().unwrap().len(), 1);
    drop(ledger);
    let reopened =
        DeliveryLedger::open(dir.path(), &dir.path().join("fixture.pile"), b.persona).unwrap();
    let recorded = AtomicUsize::new(0);
    recover(&reopened, &b, None, |entry| {
        require_accepted(a.call(Action::Lookup, &entry.binding, entry.delivery, None)?)?;
        reopened.settle(&b, entry.delivery, |claim| {
            assert_eq!(claim.events, e.claim.events);
            recorded.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })?;
        Ok(())
    })
    .unwrap();
    recover(&reopened, &b, None, |_| {
        panic!("settled claim must not dispatch")
    })
    .unwrap();
    assert_eq!(recorded.load(Ordering::SeqCst), 1);
    assert_eq!(
        fs::read_to_string(dir.path().join("calls")).unwrap(),
        "deliver\nlookup\n"
    );
    assert!(reopened.unresolved().unwrap().is_empty());
}

#[test]
fn codex_unknown_and_definite_not_submitted_remain_distinct_held_claims() {
    for status in [Acknowledgement::Held, Acknowledgement::NotSubmitted] {
        let (_dir, b, ledger, e) = setup();
        let is_definite = status == Acknowledgement::NotSubmitted;
        let error = recover(&ledger, &b, None, |entry| {
            assert_eq!(entry.delivery, e.delivery);
            require_accepted(status)
        })
        .unwrap_err();
        assert_eq!(error.is::<delivery::KnownNotSubmitted>(), is_definite);
        assert_eq!(ledger.unresolved().unwrap().len(), 1);
    }
}

#[test]
fn codex_foreign_held_binding_never_reaches_adapter_or_confirm() {
    let (_dir, mut b, ledger, _) = setup();
    b.id = *genid();
    assert!(
        recover(&ledger, &b, None, |_| panic!(
            "foreign claim must not be looked up"
        ))
        .is_err()
    );
}

#[test]
fn codex_exit_zero_without_ack_and_nonzero_with_ack_never_confirm() {
    let dir = tempfile::tempdir().unwrap();
    let b = binding();
    let id = *genid();
    for script in [
        "",
        "import json,sys\nq=json.load(sys.stdin)\nprint(json.dumps(dict(delivery=q['delivery'],binding=q['binding'],status='accepted',turn='t')))\nsys.exit(1)\n",
    ] {
        let a = adapter(dir.path(), script, OwnerCancel::new());
        assert!(
            dispatch_and_confirm(Action::Deliver, &b, id, Some("report"), &a, |_| panic!(
                "process exit is not acceptance"
            ))
            .is_err()
        );
    }
}

#[test]
fn codex_cancel_settles_adapter_and_its_child_without_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let b = binding();
    let id = *genid();
    let cancel = OwnerCancel::new();
    let a = adapter(
        dir.path(),
        r#"import pathlib,subprocess,sys,time,os
d=pathlib.Path(sys.argv[3]);p=subprocess.Popen([sys.executable,'-c','import time;time.sleep(60)'])
(d/'pids.tmp').write_text(str(os.getpid())+' '+str(p.pid))
(d/'pids.tmp').replace(d/'pids')
time.sleep(60)
"#,
        cancel.clone(),
    );
    let worker = thread::spawn(move || {
        // The adapter does not read stdin: cancellation must also interrupt a
        // report larger than pipe capacity, not only a pending stdout read.
        let report = "x".repeat(MAX_REPORT);
        a.call(Action::Deliver, &b, id, Some(&report))
    });
    let end = Instant::now() + Duration::from_secs(5);
    while !dir.path().join("pids").exists() {
        assert!(Instant::now() < end);
        thread::sleep(POLL);
    }
    let pids: Vec<i32> = fs::read_to_string(dir.path().join("pids"))
        .unwrap()
        .split_whitespace()
        .map(|p| p.parse().unwrap())
        .collect();
    cancel.cancel();
    assert!(worker.join().unwrap().is_err());
    assert_eq!(
        unsafe { libc::kill(pids[0], 0) },
        -1,
        "direct adapter must be waited, not detached"
    );
    let end = Instant::now() + Duration::from_secs(5);
    while unsafe { libc::kill(pids[1], 0) } == 0 {
        assert!(Instant::now() < end, "adapter descendant must also settle");
        thread::sleep(POLL);
    }
}

#[test]
fn codex_adapter_final_grant_lock_observes_revoke_after_parent_precheck() {
    let dir = tempfile::tempdir().unwrap();
    let b = binding();
    let id = *genid();
    let lock = File::create(dir.path().join("delivery-grant.lock")).unwrap();
    lock.lock().unwrap();
    fs::write(dir.path().join("grant"), b"allowed").unwrap();
    let a = adapter(
        dir.path(),
        r#"import fcntl,json,pathlib,sys
d=pathlib.Path(sys.argv[3]);q=json.load(sys.stdin)
(d/'ready').write_text('1')
with (d/'delivery-grant.lock').open() as f:
 fcntl.flock(f,fcntl.LOCK_SH)
 allowed=(d/'grant').read_text()=='allowed'
 r=dict(delivery=q['delivery'],binding=q['binding'],status='accepted' if allowed else 'refused')
 if allowed:r['turn']='t'
 print(json.dumps(r))
"#,
        OwnerCancel::new(),
    );
    let child = thread::spawn(move || a.call(Action::Deliver, &b, id, Some("report")));
    let end = Instant::now() + Duration::from_secs(5);
    while !dir.path().join("ready").exists() {
        assert!(Instant::now() < end);
        thread::sleep(POLL);
    }
    fs::write(dir.path().join("grant"), b"revoked").unwrap();
    drop(lock);
    assert_eq!(child.join().unwrap().unwrap(), Acknowledgement::Held);
}

#[test]
fn codex_oversized_ack_is_held_without_confirming() {
    let dir = tempfile::tempdir().unwrap();
    let b = binding();
    let id = *genid();
    let a = adapter(
        dir.path(),
        "import sys\nsys.stdin.read()\nprint('x'*20000)\n",
        OwnerCancel::new(),
    );
    assert!(
        dispatch_and_confirm(Action::Deliver, &b, id, Some("report"), &a, |_| panic!(
            "oversized response cannot confirm"
        ))
        .is_err()
    );
}

#[test]
fn codex_recovery_uses_the_same_native_owner_lock_domain() {
    let (dir, b, _, _) = setup();
    let pile = dir.path().join("fixture.pile");
    let first = OwnerLock::acquire(dir.path(), &pile, b.persona).unwrap();
    assert!(OwnerLock::acquire(dir.path(), &pile, b.persona).is_err());
    drop(first);
    OwnerLock::acquire(dir.path(), &pile, b.persona).unwrap();
}

#[test]
fn pending_lookup_gets_a_fresh_bounded_call_and_stops_on_cancel() {
    let cancel = OwnerCancel::new();
    let mut previous = None;
    let status = resolve_pending(Acknowledgement::Pending, &cancel, |limit| {
        assert!(limit <= Instant::now() + ADAPTER_TIMEOUT);
        if let Some(previous) = previous {
            assert!(limit > previous, "each lookup gets its own deadline");
            Ok(Acknowledgement::Accepted)
        } else {
            previous = Some(limit);
            Ok(Acknowledgement::Pending)
        }
    })
    .unwrap();
    assert_eq!(status, Acknowledgement::Accepted);
    cancel.cancel();
    assert!(
        resolve_pending(Acknowledgement::Pending, &cancel, |_| {
            panic!("cancelled pending offer must not reach the adapter")
        })
        .is_err()
    );
}

#[test]
fn predecessor_recovery_requires_full_binding_and_original_observer() {
    let (_dir, previous, ledger, offered) = setup();
    let mut successor = previous.clone();
    successor.id = *genid();
    successor.conversation = "successor".into();
    for predecessor in [
        None,
        Some(Binding {
            run: Some(*genid()),
            ..previous.clone()
        }),
        Some(Binding {
            persona: *genid(),
            ..previous.clone()
        }),
    ] {
        assert!(
            recover(&ledger, &successor, predecessor.as_ref(), |_| {
                panic!("foreign offer must not be looked up")
            })
            .is_err()
        );
    }
    recover(&ledger, &successor, Some(&previous), |entry| {
        assert_eq!(entry, &offered);
        Ok(())
    })
    .unwrap();
    let mut foreign = entry(&previous);
    foreign.claim.observer = *genid();
    ledger.offer(&foreign).unwrap();
    assert!(
        recover(&ledger, &successor, Some(&previous), |_| {
            panic!("mixed custody must refuse all offers before an adapter call")
        })
        .is_err()
    );
}

#[test]
fn a_refusal_before_preparing_is_an_answer_only_to_a_spawn_deliver() {
    let b = binding();
    let id = *genid();
    let refused = response(&b, id, "refused_before_prepare");
    assert_eq!(
        acknowledgement(&serde_json::to_vec(&refused).unwrap(), &b, id).unwrap(),
        Acknowledgement::RefusedBeforePrepare
    );
    let mut with_turn = refused.clone();
    with_turn["turn"] = json!("t");
    assert!(acknowledgement(&serde_json::to_vec(&with_turn).unwrap(), &b, id).is_err());
    let mut foreign = refused.clone();
    foreign["delivery"] = json!(format!("{:x}", *genid()));
    assert!(acknowledgement(&serde_json::to_vec(&foreign).unwrap(), &b, id).is_err());
    let refusal = Acknowledgement::RefusedBeforePrepare;
    admissible(refusal, Provider::Spawn, Action::Deliver, false).unwrap();
    for (provider, action, predecessor) in [
        (Provider::Spawn, Action::Lookup, false),
        (Provider::Spawn, Action::Lookup, true),
        (Provider::Spawn, Action::Deliver, true),
        (Provider::CodexAppServer, Action::Deliver, false),
        (Provider::ClaudeChannel, Action::Deliver, false),
    ] {
        assert!(
            admissible(refusal, provider, action, predecessor).is_err(),
            "{provider:?} {action:?} predecessor={predecessor}"
        );
    }
    assert!(require_accepted(refusal).is_err());
}

#[test]
fn only_the_initial_deliver_of_a_first_dispatch_is_refused_before_preparing() {
    let cancel = OwnerCancel::new();
    assert_eq!(
        first_dispatch(Acknowledgement::RefusedBeforePrepare, &cancel, |_| {
            panic!("a refused offer is not looked up")
        })
        .unwrap(),
        Dispatched::RefusedBeforePrepare
    );
    // A lookup's answer cannot stand for the first call's.
    assert!(
        first_dispatch(Acknowledgement::Pending, &cancel, |_| {
            Ok(Acknowledgement::RefusedBeforePrepare)
        })
        .is_err()
    );
    assert_eq!(
        first_dispatch(Acknowledgement::Pending, &cancel, |_| {
            Ok(Acknowledgement::Accepted)
        })
        .unwrap(),
        Dispatched::Resolved(Acknowledgement::Accepted)
    );
    assert_eq!(
        first_dispatch(Acknowledgement::NotSubmitted, &cancel, |_| {
            panic!("a settled answer is not looked up")
        })
        .unwrap(),
        Dispatched::Resolved(Acknowledgement::NotSubmitted)
    );
}

#[test]
fn the_owner_withdraws_a_refused_first_dispatch_with_its_evidence() {
    let (dir, b, ledger, offered) = setup();
    let pile = dir.path().join("fixture.pile");
    let owner = OwnerLock::acquire(dir.path(), &pile, b.persona).unwrap();
    // Without an attested adapter, or for another binding, it stays held.
    assert!(withdraw_refused(&ledger, &owner, &b, offered.delivery, None).is_err());
    assert!(withdraw_refused(&ledger, &owner, &binding(), offered.delivery, Some("ab")).is_err());
    assert_eq!(ledger.unresolved().unwrap(), [offered.clone()]);
    withdraw_refused(&ledger, &owner, &b, offered.delivery, Some("ab")).unwrap();
    assert!(ledger.unresolved().unwrap().is_empty());
    let withdrawn = ledger.get(offered.delivery).unwrap().unwrap();
    assert_eq!(withdrawn.state, DeliveryState::Withdrawn);
    let evidence = withdrawn.withdrawal.unwrap();
    for part in [
        "refused_before_prepare".to_owned(),
        format!("{:x}", b.id),
        format!("{:x}", offered.delivery),
        "adapter sha256 ab".to_owned(),
    ] {
        assert!(evidence.contains(&part), "{evidence}");
    }
}

/// Control: the owner was lost after the refusal and before it withdrew.
/// The sidecar never held the offer, so the successor's predecessor lookup
/// answers held, and the claim stays held: a refusal is never inferred.
#[cfg(target_os = "linux")]
#[test]
fn owner_loss_after_a_refusal_leaves_the_claim_held_for_lookup() {
    use faculties::spawn::handoff::{Answer, Handoff};
    let (dir, previous, ledger, offered) = setup();
    let run = *genid();
    let handoff = Handoff::new(dir.path(), "refused");
    handoff.open(run, 0).unwrap();
    handoff.close(run).unwrap();
    let answer = handoff
        .lookup(previous.id, offered.delivery, true, |_| {
            panic!("no offer, no transcript")
        })
        .unwrap();
    assert_eq!(answer, Answer::Held);
    let mut successor = previous.clone();
    successor.id = *genid();
    let pile = dir.path().join("fixture.pile");
    let _owner = OwnerLock::acquire(dir.path(), &pile, previous.persona).unwrap();
    let result = recover(&ledger, &successor, Some(&previous), |entry| {
        assert_eq!(entry, &offered);
        let ack = match &answer {
            Answer::Held => Acknowledgement::Held,
            other => panic!("{other:?}"),
        };
        require_accepted(ack)
    });
    assert!(result.is_err());
    assert_eq!(ledger.unresolved().unwrap(), [offered]);
    // Nor does a lookup that answered a refusal count as one.
    assert!(
        admissible(
            Acknowledgement::RefusedBeforePrepare,
            Provider::Spawn,
            Action::Lookup,
            true
        )
        .is_err()
    );
}

#[test]
fn a_refusal_before_preparing_stands_after_its_binding_lost_its_grant() {
    let lost = || -> Result<()> { bail!("Codex delivery binding is no longer authorized") };
    let fine = || -> Result<()> { Ok(()) };
    let refusal = Acknowledgement::RefusedBeforePrepare;
    let deliver = (Provider::Spawn, Action::Deliver, false);
    assert_eq!(
        answered(refusal, deliver.0, deliver.1, deliver.2, lost, fine).unwrap(),
        refusal
    );
    // The adapter identity is still checked after the call.
    assert!(
        answered(refusal, deliver.0, deliver.1, deliver.2, fine, || {
            bail!("Codex adapter identity changed")
        })
        .is_err()
    );
    // Every other answer needs the binding still authorized.
    for answer in [
        Acknowledgement::Accepted,
        Acknowledgement::Pending,
        Acknowledgement::NotSubmitted,
        Acknowledgement::Held,
    ] {
        assert!(answered(answer, deliver.0, deliver.1, deliver.2, lost, fine).is_err());
        assert_eq!(
            answered(answer, deliver.0, deliver.1, deliver.2, fine, fine).unwrap(),
            answer
        );
    }
    // Nor does a lost grant admit a refusal anywhere but a first Deliver.
    assert!(answered(refusal, Provider::Spawn, Action::Lookup, false, lost, fine).is_err());
}

/// Control: the refusal's withdrawal never hides an independent failure
/// of the native owner, only the acceptance the dispatcher dropped.
#[test]
fn a_refusal_ends_with_any_independent_owner_failure() {
    let id = *genid();
    let dropped = || {
        let (sender, receiver) = tokio::sync::oneshot::channel::<()>();
        drop(sender);
        let closed = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(receiver)
            .unwrap_err();
        anyhow::Error::new(closed)
            .context("Orient complete report was not accepted for publication")
    };
    refusal_outcome(id, Ok(()), Ok(())).unwrap();
    refusal_outcome(id, Ok(()), Err::<(), _>(dropped())).unwrap();
    let independent = [
        anyhow::anyhow!("Orient complete report was not accepted for publication"),
        anyhow::anyhow!("disk unavailable")
            .context("Orient complete report was not accepted for publication"),
        anyhow::anyhow!(
            "Orient operation failed: complete Orient report was not accepted; \
             settling its selection also failed: frozen selection join failed"
        ),
        dropped().context("close the owner's pile"),
        anyhow::anyhow!("settle frozen Orient selection"),
    ];
    for owner in independent {
        let shown = format!("{owner:#}");
        let error = refusal_outcome(id, Ok(()), Err::<(), _>(owner)).unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains(&shown), "{text}");
        assert!(text.contains(&format!("{id:x} was withdrawn")), "{text}");
    }
    let error = refusal_outcome(id, Err(anyhow::anyhow!("ledger busy")), Ok(())).unwrap_err();
    assert_eq!(format!("{error:#}"), "ledger busy");
    let error = refusal_outcome(
        id,
        Err(anyhow::anyhow!("ledger busy")),
        Err::<(), _>(anyhow::anyhow!("settle frozen Orient selection")),
    )
    .unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("ledger busy") && text.contains("settle frozen Orient selection"),
        "{text}"
    );
    let error = refusal_outcome(
        id,
        Err(anyhow::anyhow!("ledger busy")),
        Err::<(), _>(dropped()),
    )
    .unwrap_err();
    assert_eq!(format!("{error:#}"), "ledger busy");
}
