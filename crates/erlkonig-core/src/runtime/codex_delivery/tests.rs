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
            observer: binding.persona,
            collection: CollectionHandle::new(*blake3::hash(b"synthetic receipt route").as_bytes()),
            events: vec![*genid()],
            habits: Vec::new(),
        },
        report: "News: complete synthetic report π\nsecond line".into(),
        claimed_at: 42,
        state: DeliveryState::Offered,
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
fn pending_lookup_is_bounded_and_stops_before_touching_another_offer() {
    let cancel = OwnerCancel::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = resolve_pending(Acknowledgement::Pending, &cancel, deadline, |limit| {
        assert_eq!(limit, deadline);
        Ok(Acknowledgement::Accepted)
    })
    .unwrap();
    assert_eq!(status, Acknowledgement::Accepted);
    let deadline = Instant::now() + Duration::from_millis(10);
    assert!(
        resolve_pending(Acknowledgement::Pending, &cancel, deadline, |_| {
            panic!("expired pending offer must not reach the adapter")
        })
        .is_err()
    );
    cancel.cancel();
    assert!(
        resolve_pending(
            Acknowledgement::Pending,
            &cancel,
            Instant::now() + ADAPTER_TIMEOUT,
            |_| { panic!("cancelled pending offer must not reach the adapter") }
        )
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
